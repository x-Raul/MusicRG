//! IA local para el buscador (Ctrl+Espacio). Plan y mediciones en
//! `docs/search-ai-plan.md`.
//!
//! - `config`: `%APPDATA%\MusicRG\ai.json` (motor y modelos; cambiar de
//!   modelo es editar ese archivo).
//! - `provider`: los traits `Embedder` y `Generator` y la implementación
//!   para servidores compatibles con `OpenAI`.
//! - `server`: `llama-server` como proceso hijo, solo mientras hace falta.
//! - `vectors` + `indexer`: índice vectorial de las carpetas del usuario.
//! - `nl`: frase en lenguaje natural → filtros.
//! - `speech`: micrófono → texto con `whisper-server` (Av Pág en el buscador).
//! - `image`: imágenes para el pie de foto (WIC); el indexador las describe
//!   con el modelo generativo + `mmproj` y embebe la frase.
//!
//! La IA nunca va en el camino de la tecla: el buscador clásico responde
//! primero y lo de aquí llega después, en otro hilo, si llega.

mod config;
mod http;
mod image;
mod indexer;
pub mod nl;
mod provider;
mod server;
pub mod speech;
mod vectors;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::json;

pub use provider::{AiError, Captioner, EmbedKind, Embedder, Generator, Lifecycle};
use crate::lock::lock;

/// Un resultado de la IA.
#[derive(Clone, Debug, PartialEq)]
pub struct AiHit {
    pub path: String,
    pub dir: bool,
    pub score: f32,
}

/// Lo que se devuelve a la ventana; puede llegar dos veces por consulta
/// (rápido sin el modelo generativo, y luego afinado con él).
#[derive(Clone, Debug, Default)]
pub struct Answer {
    pub hits: Vec<AiHit>,
    pub ms: f32,
    /// Ya pasó por el modelo generativo (o no hacía falta).
    pub final_: bool,
    pub error: Option<String>,
}

/// El buscador clásico: (término, cuántos) → (ruta, es carpeta).
pub type Classic<'a> = &'a dyn Fn(&str, usize) -> Vec<(String, bool)>;

pub struct Hub {
    cfg: config::Config,
    embedder: Option<Box<dyn Embedder>>,
    generator: Option<Box<dyn Generator>>,
    /// Pies de foto (solo el indexador, en reposo). `None` sin `mmproj`.
    captioner: Option<Box<dyn Captioner>>,
    /// Solo en memoria mientras se busca; usar `store()`.
    store: Mutex<LazyStore>,
    store_file: std::path::PathBuf,
    /// Archivos del índice la última vez que se pudo mirar.
    docs: AtomicUsize,
    wake: (Mutex<Wake>, Condvar),
}

/// El índice vectorial, o uno vacío mientras no está leído del disco.
struct LazyStore {
    store: vectors::Store,
    loaded: bool,
}

impl std::ops::Deref for LazyStore {
    type Target = vectors::Store;
    fn deref(&self) -> &vectors::Store {
        &self.store
    }
}

impl std::ops::DerefMut for LazyStore {
    fn deref_mut(&mut self) -> &mut vectors::Store {
        &mut self.store
    }
}

#[derive(Default)]
struct Wake {
    /// Se acaba de abrir el buscador.
    kick: bool,
    /// El buscador está abierto, o se cerró hace poco.
    awake: bool,
}

/// Interruptor de los ajustes ("Local AI search"). Apagado, el buscador no
/// usa la IA y el indexador se queda quieto; el modelo se descarga solo por
/// inactividad (`idle_unload_secs`).
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_enabled(on: bool) {
    ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// La IA, si está encendida en los ajustes y en `ai.json`, y el modelo de
/// embeddings existe.
pub fn hub() -> Option<Arc<Hub>> {
    static HUB: OnceLock<Option<Arc<Hub>>> = OnceLock::new();
    if !enabled() {
        return None;
    }
    HUB.get_or_init(|| {
        let h = Hub::new(config::load(), vectors::path()?)?;
        let me = Arc::new(h);
        let ix = Arc::clone(&me);
        let _ = std::thread::Builder::new().name("rg-ai-index".into()).spawn(move || indexer::run(&ix));
        Some(me)
    })
    .clone()
}

impl Hub {
    fn new(cfg: config::Config, store_file: std::path::PathBuf) -> Option<Self> {
        if !cfg.enabled {
            return None;
        }
        let idle = Duration::from_secs(cfg.idle_unload_secs);
        let embedder: Option<Box<dyn Embedder>> = cfg
            .embedder
            .clone()
            .filter(|e| config::available(&e.model))
            .and_then(|e| provider::OpenAiEmbedder::new(e, idle).ok())
            .map(|e| Box::new(e) as Box<dyn Embedder>);
        let generator: Option<Box<dyn Generator>> = cfg
            .generator
            .clone()
            .filter(|g| config::available(&g.model))
            .and_then(|g| provider::OpenAiGenerator::new(g, idle).ok())
            .map(|g| Box::new(g) as Box<dyn Generator>);
        let captioner: Option<Box<dyn Captioner>> = cfg
            .generator
            .clone()
            .filter(|g| cfg.image_caption_per_run > 0 && config::vision(g))
            .and_then(|g| provider::OpenAiCaptioner::new(g, idle).ok())
            .map(|c| Box::new(c) as Box<dyn Captioner>);
        let e = embedder.as_ref()?;
        let store = LazyStore { store: vectors::Store::new(e.id(), e.dims()), loaded: false };
        Some(Self {
            cfg,
            embedder,
            generator,
            captioner,
            store: Mutex::new(store),
            store_file,
            docs: AtomicUsize::new(0),
            wake: (Mutex::new(Wake::default()), Condvar::new()),
        })
    }

    /// El índice vectorial; lo lee del disco si no está en memoria.
    fn store(&self) -> MutexGuard<'_, LazyStore> {
        let mut g = lock(&self.store);
        if !g.loaded {
            if let Some(e) = &self.embedder {
                g.store = vectors::load(&self.store_file, e.id(), e.dims());
            }
            g.loaded = true;
        }
        g
    }

    /// Suelta el índice vectorial (ya guardado) y cierra los modelos. Solo
    /// lo llama el indexador, que es quien escribe en el índice.
    fn unload(&self) {
        if let Some(e) = &self.embedder {
            let mut g = lock(&self.store);
            g.store = vectors::Store::new(e.id(), e.dims());
            g.loaded = false;
            drop(g);
            e.unload();
        }
        if let Some(g) = &self.generator {
            g.unload();
        }
        if let Some(c) = &self.captioner {
            c.unload();
        }
        #[cfg(debug_assertions)]
        eprintln!("[musicrg] ai: asleep");
    }

    /// Se abrió el buscador: carga el modelo de embeddings sin esperar y
    /// avisa al indexador para que mire si hay archivos nuevos.
    pub fn window_opened(self: &Arc<Self>) {
        if !enabled() {
            return;
        }
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("rg-ai-warm".into()).spawn(move || {
            if let Some(e) = &me.embedder {
                let _ = e.ensure_loaded();
            }
        });
        let (m, cv) = &self.wake;
        *lock(m) = Wake { kick: true, awake: true };
        cv.notify_all();
    }

    /// El buscador lleva un rato cerrado: el indexador para y suelta todo.
    pub fn window_idle(&self) {
        let (m, cv) = &self.wake;
        *lock(m) = Wake::default();
        cv.notify_all();
    }

    fn awake(&self) -> bool {
        lock(&self.wake.0).awake
    }

    /// Duerme (sin gastar nada) hasta que se abra el buscador.
    fn wait_awake(&self) {
        let (m, cv) = &self.wake;
        let mut k = lock(m);
        while !k.awake {
            k = cv.wait(k).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        k.kick = false;
    }

    /// Espera a que se abra otra vez el buscador, a que toque dormir o a que
    /// pase `max`. `true` si se abrió.
    fn wait_kick(&self, max: Duration) -> bool {
        let (m, cv) = &self.wake;
        let mut k = lock(m);
        let t = Instant::now();
        while !k.kick && k.awake && t.elapsed() < max {
            k = cv.wait_timeout(k, max.saturating_sub(t.elapsed())).map_or_else(|e| e.into_inner().0, |r| r.0);
        }
        std::mem::take(&mut k.kick)
    }

    /// Se le puede preguntar sobre este archivo (es de texto y hay modelo generativo).
    pub fn can_ask(&self, path: &str) -> bool {
        self.generator.is_some() && indexer::is_text(path, &self.cfg.content_exts)
    }

    /// Archivos indexados (para el pie de la ventana). No espera ni carga
    /// nada: mientras se lee el índice da la última cuenta conocida.
    pub fn indexed(&self) -> usize {
        if let Ok(g) = self.store.try_lock() {
            if g.loaded {
                self.docs.store(g.docs(), Ordering::Relaxed);
            }
        }
        self.docs.load(Ordering::Relaxed)
    }

    /// La consulta de la IA. `classic(término, n)` es el buscador de siempre
    /// (ruta, carpeta). `emit` recibe la respuesta rápida y, si hace falta el
    /// modelo generativo, otra más afinada. `stale()` dice si el usuario ya
    /// escribió otra cosa (entonces no se sigue).
    pub fn ask(
        &self,
        text: &str,
        classic: Classic<'_>,
        stale: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(Answer),
    ) {
        let t = Instant::now();
        let mut f = nl::parse(text, nl::today());
        let qv = match self.embedder.as_ref().map(|e| e.embed(&[text.to_string()], EmbedKind::Query)) {
            Some(Ok(mut v)) => v.pop(),
            Some(Err(e)) => {
                emit(Answer { error: Some(e.0), final_: true, ..Answer::default() });
                return;
            }
            None => None,
        };
        let words = text.split_whitespace().count();
        let wants_model = self.generator.is_some() && (words >= 3 || f.structured);
        let hits = self.rank(&f, qv.as_deref(), classic);
        emit(Answer { hits, ms: t.elapsed().as_secs_f32() * 1000.0, final_: !wants_model, error: None });
        if !wants_model || stale() {
            return;
        }
        let Some(g) = &self.generator else { return };
        match g.generate_json(GEN_SYSTEM, text, &gen_schema(), 160) {
            Ok(v) => {
                let list = |k: &str| -> Vec<String> {
                    v[k].as_array().map_or_else(Vec::new, |a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                };
                nl::merge_model(&mut f, &list("terms"));
                if stale() {
                    return;
                }
                let hits = self.rank(&f, qv.as_deref(), classic);
                emit(Answer { hits, ms: t.elapsed().as_secs_f32() * 1000.0, final_: true, error: None });
            }
            Err(e) => emit(Answer { error: Some(e.0), final_: true, ..Answer::default() }),
        }
    }

    fn rank(&self, f: &nl::Filters, qv: Option<&[f32]>, classic: Classic<'_>) -> Vec<AiHit> {
        struct Cand {
            dir: bool,
            sem: Option<f32>,
            terms: u32,
            mtime: Option<u64>,
        }
        let mut cands: HashMap<String, Cand> = HashMap::new();
        // 1. Lo parecido en el índice vectorial (nombres y contenido).
        if let Some(q) = qv {
            let st = self.store();
            for (d, s) in st.search(q, 150) {
                let doc = st.doc(d);
                cands.insert(doc.path.clone(), Cand { dir: false, sem: Some(s), terms: 0, mtime: Some(doc.mtime) });
            }
        }
        // 2. Cada término (y sinónimo) por separado en todo el disco.
        for term in f.terms.iter().take(10) {
            for (p, dir) in classic(term, 120) {
                let c = cands.entry(p).or_insert(Cand { dir, sem: None, terms: 0, mtime: None });
                c.terms += 1;
            }
        }
        // 3. Filtros: tipo y fecha.
        let range = f.after.zip(f.before);
        let mut kept: Vec<(String, Cand)> = cands
            .into_iter()
            .filter(|(p, c)| {
                f.exts.is_empty() || (!c.dir && f.exts.contains(&indexer::ext_of(p)))
            })
            .collect();
        // Lo prometedor primero, para no mirar fechas de miles de archivos.
        kept.sort_by(|a, b| {
            let k = |c: &Cand| c.sem.unwrap_or(0.0) + 0.1 * c.terms as f32;
            k(&b.1).total_cmp(&k(&a.1))
        });
        kept.truncate(300);
        if let Some((a, b)) = range {
            kept.retain_mut(|(p, c)| {
                let m = c.mtime.or_else(|| mtime(p));
                c.mtime = m;
                m.is_some_and(|m| (a..b).contains(&m))
            });
        }
        // 4. Los que vinieron solo por nombre: también se comparan con la
        //    consulta (embeddings de su nombre), para ordenarlos por sentido.
        if let (Some(q), Some(e)) = (qv, &self.embedder) {
            let need: Vec<usize> = kept.iter().enumerate().filter(|(_, (_, c))| c.sem.is_none()).map(|(i, _)| i).take(64).collect();
            if !need.is_empty() {
                let texts: Vec<String> = need.iter().map(|&i| indexer::name_text(&kept[i].0)).collect();
                if let Ok(vs) = e.embed(&texts, EmbedKind::Document) {
                    for (&i, v) in need.iter().zip(vs) {
                        kept[i].1.sem = Some(v.iter().zip(q).map(|(a, b)| a * b).sum());
                    }
                }
            }
        }
        let mut out: Vec<AiHit> = kept
            .into_iter()
            .filter_map(|(path, c)| {
                let sem = c.sem.unwrap_or(0.0);
                let ok = sem >= 0.5 || c.terms >= 2 || (c.terms >= 1 && f.structured && sem >= 0.35);
                ok.then(|| AiHit { path, dir: c.dir, score: sem + 0.06 * c.terms.min(4) as f32 })
            })
            .collect();
        out.sort_by(|a, b| b.score.total_cmp(&a.score));
        out.truncate(8);
        out
    }

    /// Fase 4: pregunta sobre un archivo de texto. Busca los trozos más
    /// parecidos a la pregunta y se los da al modelo generativo.
    pub fn ask_file(&self, path: &str, question: &str) -> Result<String, AiError> {
        let g = self.generator.as_ref().ok_or_else(|| AiError("no generator".into()))?;
        let text = indexer::read_text(Path::new(path), 2 * 1024 * 1024).ok_or_else(|| AiError("not a text file".into()))?;
        let chunks = indexer::chunk_text(&text, 1200, 400);
        let picked: Vec<String> = match (&self.embedder, chunks.len() > 4) {
            (Some(e), true) => {
                let q = e.embed(&[question.to_string()], EmbedKind::Query)?.pop().unwrap_or_default();
                let mut scored: Vec<(f32, usize)> = Vec::new();
                for (k, part) in chunks.chunks(32).enumerate() {
                    let vs = e.embed(part, EmbedKind::Document)?;
                    scored.extend(vs.iter().enumerate().map(|(i, v)| (v.iter().zip(&q).map(|(a, b)| a * b).sum(), k * 32 + i)));
                }
                scored.sort_by(|a, b| b.0.total_cmp(&a.0));
                let mut idx: Vec<usize> = scored.iter().take(4).map(|s| s.1).collect();
                idx.sort_unstable();
                idx.into_iter().map(|i| chunks[i].clone()).collect()
            }
            _ => chunks.into_iter().take(4).collect(),
        };
        let name = path.rsplit('\\').next().unwrap_or(path);
        let user = format!("Archivo: {name}\n\nFragmentos:\n{}\n\nPregunta: {question}", picked.join("\n---\n"));
        let v = g.generate_json(ASK_SYSTEM, &user, &json!({ "type": "object", "properties": { "answer": { "type": "string" } }, "required": ["answer"] }), 400)?;
        v["answer"].as_str().map(str::to_string).ok_or_else(|| AiError("empty answer".into()))
    }
}

fn mtime(path: &str) -> Option<u64> {
    std::fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

const GEN_SYSTEM: &str = "Eres el buscador de archivos de un PC con Windows. Con la búsqueda del usuario, \
devuelve en `terms` las palabras que probablemente aparecen en el NOMBRE del archivo buscado: las palabras \
clave de la búsqueda y sinónimos, marcas o abreviaturas típicas (por ejemplo, luz → electricidad, iberdrola, \
endesa; gym → gimnasio). Nada de artículos, meses ni años.";

const ASK_SYSTEM: &str = "Responde en español, breve y solo con lo que dicen los fragmentos del archivo. \
Si no está en ellos, dilo.";

fn gen_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "terms": { "type": "array", "items": { "type": "string" }, "maxItems": 8 }
        },
        "required": ["terms"]
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod bench {
    //! `cargo test ai::bench -- --ignored --nocapture`: necesita los modelos
    //! de `ai.json` instalados. Mide el arranque, la latencia y el orden.
    use super::*;

    #[test]
    #[ignore = "arranca llama-server de verdad"]
    fn real_models() {
        let cfg = config::from_json(&config::default_json());
        let idle = Duration::from_secs(60);
        let e = provider::OpenAiEmbedder::new(cfg.embedder.clone().expect("embedder"), idle).expect("embedder");
        let t = Instant::now();
        e.ensure_loaded().expect("load");
        println!("embedder cold start + warmup: {:.2?}", t.elapsed());
        let q = e.embed(&["el pdf de la factura de la luz de marzo".into()], EmbedKind::Query).expect("q").remove(0);
        let names = [
            "C:\\Users\\r\\Documents\\Hogar\\recibo luz marzo 2026.pdf",
            "C:\\Users\\r\\Documents\\Factura_Iberdrola_electricidad_2026-03.pdf",
            "C:\\Users\\r\\Documents\\Factura agua Canal Isabel II febrero.pdf",
            "C:\\Users\\r\\Documents\\contrato_alquiler_piso.docx",
            "C:\\Users\\r\\Videos\\Valorant ACE montage final.mp4",
        ];
        let texts: Vec<String> = names.iter().map(|n| indexer::name_text(n)).collect();
        let t = Instant::now();
        let vs = e.embed(&texts, EmbedKind::Document).expect("docs");
        println!("5 names: {:.2?}", t.elapsed());
        let mut lat = Vec::new();
        for i in 0..20 {
            let t = Instant::now();
            let _ = e.embed(&[format!("fotos del perro en la playa {i}")], EmbedKind::Query);
            lat.push(t.elapsed());
        }
        lat.sort();
        println!("query p50: {:.2?}", lat[10]);
        for (n, v) in names.iter().zip(&vs) {
            println!("{:.3}  {n}", v.iter().zip(&q).map(|(a, b)| a * b).sum::<f32>());
        }
        e.unload();
        assert!(!e.loaded());

        let g = provider::OpenAiGenerator::new(cfg.generator.clone().expect("gen"), idle).expect("gen");
        let t = Instant::now();
        g.ensure_loaded().expect("load gen");
        println!("generator cold start: {:.2?}", t.elapsed());
        for text in ["el pdf de la factura de la luz de marzo", "fotos del cumple de mi hermana del año pasado"] {
            let t = Instant::now();
            let v = g.generate_json(GEN_SYSTEM, text, &gen_schema(), 160).expect("json");
            println!("{:>6.0?}  {text} → {v}", t.elapsed());
        }
        g.unload();
    }

    /// VRAM usada en la GPU (MiB), si hay `nvidia-smi`.
    fn vram_mib() -> Option<u32> {
        let out = std::process::Command::new("nvidia-smi").args(["--query-gpu=memory.used", "--format=csv,noheader,nounits"]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).lines().next()?.trim().parse().ok()
    }

    /// Pies de foto de punta a punta con los fondos de Windows: reduce,
    /// describe, embebe y busca por lo que se ve. Mide tiempo por imagen y VRAM.
    /// Necesita `mmproj` en `ai.json` por defecto. No toca el índice de verdad.
    #[test]
    #[ignore = "arranca llama-server de verdad"]
    fn image_captions() {
        let dir = std::env::temp_dir().join("musicrg-ai-img");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let mut src = Vec::new();
        indexer::walk(Path::new("C:\\Windows\\Web"), 0, &mut src);
        src.retain(|f| image::is_candidate(&f.path, f.size) && !f.path.contains("touchkeyboard"));
        src.truncate(12);
        for (i, f) in src.iter().enumerate() {
            std::fs::copy(&f.path, dir.join(format!("img{i:02}.jpg"))).expect("copy");
        }
        let mut v = config::default_json();
        v["folders"] = json!([dir.to_string_lossy()]);
        let idx = std::env::temp_dir().join("musicrg-ai-img.idx");
        let _ = std::fs::remove_file(&idx);
        let hub = Hub::new(config::from_json(&v), idx.clone()).expect("hub");
        assert!(hub.captioner.is_some(), "mmproj missing");
        let mut images = Vec::new();
        indexer::walk(&dir, 0, &mut images);
        images.retain(|f| image::is_candidate(&f.path, f.size));

        // Reducir a JPEG, aparte.
        let t = Instant::now();
        let sizes: Vec<usize> = images.iter().filter_map(|f| image::jpeg_for_caption(&f.path).ok()).map(|j| j.len()).collect();
        println!("wic resize: {} images in {:.2?}, jpeg {}..{} bytes", sizes.len(), t.elapsed(), sizes.iter().min().unwrap_or(&0), sizes.iter().max().unwrap_or(&0));

        let base = vram_mib();
        let cap = hub.captioner.as_ref().expect("cap");
        let t = Instant::now();
        cap.ensure_loaded().expect("load vision");
        println!("vision server cold start: {:.2?}; VRAM {base:?} -> {:?} MiB", t.elapsed(), vram_mib());
        let mut lat = Vec::new();
        for f in &images {
            let j = image::jpeg_for_caption(&f.path).expect("jpeg");
            let t = Instant::now();
            let c = cap.caption(&j).expect("caption");
            lat.push(t.elapsed());
            println!("{:>7.0?}  {}  {c}", t.elapsed(), f.path.rsplit('\\').next().unwrap_or(""));
        }
        println!("VRAM while captioning: {:?} MiB (baseline {base:?})", vram_mib());
        lat.sort();
        println!("caption per image: p50 {:.2?}, max {:.2?} (first includes shader warmup)", lat[lat.len() / 2], lat[lat.len() - 1]);
        cap.unload();

        // La pasada de verdad (con embeddings y guardado).
        let t = Instant::now();
        let (n, end) = indexer::caption_pass(&hub, &images, &|| true);
        println!("caption_pass: {n} images in {:.2?} ({:.2?}/image), {end:?}", t.elapsed(), t.elapsed() / n.max(1) as u32);
        assert_eq!(end, indexer::Pass::Done);
        assert_eq!(n, images.len());
        assert!(!cap.loaded(), "vision model unloaded after the pass");
        assert_eq!(indexer::caption_pass(&hub, &images, &|| true).0, 0, "second pass does nothing");
        let back = vectors::load(&idx, hub.embedder.as_ref().expect("e").id(), 512);
        assert_eq!(back.docs(), images.len());

        for q in ["fotos de montañas", "playa con el mar", "flores", "paisaje de noche"] {
            let mut answers = Vec::new();
            hub.ask(q, &|_, _| Vec::new(), &|| false, &mut |a| answers.push(a));
            let a = answers.last().expect("answer");
            let names: Vec<String> = a.hits.iter().take(3).map(|h| format!("{} ({:.2})", h.path.rsplit('\\').next().unwrap_or(""), h.score)).collect();
            println!("{q:>22}: {}", names.join(" | "));
        }
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&idx);
    }

    /// De punta a punta con una carpeta de prueba: indexa, busca con
    /// filtros y pregunta sobre un archivo. No toca el índice de verdad.
    #[test]
    #[ignore = "arranca llama-server de verdad"]
    fn end_to_end() {
        let dir = std::env::temp_dir().join("musicrg-ai-e2e");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Hogar")).expect("dir");
        let files = [
            "Hogar\\recibo luz marzo 2026.pdf",
            "Hogar\\Factura_Iberdrola_electricidad_2026-03.pdf",
            "Hogar\\Factura agua Canal Isabel II.pdf",
            "factura_movil_marzo.pdf",
            "contrato_alquiler_piso.docx",
            "Valorant ACE montage final.mp4",
            "lista de la compra.txt",
        ];
        for f in files {
            std::fs::write(dir.join(f), b"x").expect("write");
        }
        std::fs::write(
            dir.join("notas gimnasio.txt"),
            "Rutina de los lunes: sentadilla 5x5 con 80 kg, press banca 4x8 con 60 kg. Los miércoles toca correr 5 km. \
             El entrenador se llama Marcos y la cuota del gimnasio son 35 euros al mes.",
        )
        .expect("write");
        let mut v = config::default_json();
        v["folders"] = json!([dir.to_string_lossy()]);
        let idx = std::env::temp_dir().join("musicrg-ai-e2e.idx");
        let _ = std::fs::remove_file(&idx);
        let hub = Hub::new(config::from_json(&v), idx.clone()).expect("hub");

        let t = Instant::now();
        let n = indexer::sync(&hub);
        println!("indexed {n} files in {:.2?} ({} docs)", t.elapsed(), hub.indexed());
        assert_eq!(n, files.len() + 1);
        assert_eq!(indexer::sync(&hub), 0, "second pass only does what changed");

        // Sin buscador clásico (solo el índice vectorial), y con él simulado.
        let all: Vec<String> = files.iter().map(|f| dir.join(f).to_string_lossy().to_string()).collect();
        let classic = |t: &str, _n: usize| -> Vec<(String, bool)> {
            all.iter().filter(|p| nl::fold(p).contains(&nl::fold(t))).map(|p| (p.clone(), false)).collect()
        };
        let now = std::time::SystemTime::now();
        for q in ["el pdf de la factura de la luz", "electricidad", "donde apunto lo del gym", "video de valorant"] {
            let mut answers = Vec::new();
            hub.ask(q, &classic, &|| false, &mut |a| answers.push(a));
            for a in &answers {
                let names: Vec<String> = a.hits.iter().map(|h| format!("{} ({:.2})", h.path.rsplit('\\').next().unwrap_or(""), h.score)).collect();
                println!("{q:>32} [{:>5.0} ms{}] {}", a.ms, if a.final_ { "" } else { ", fast" }, names.join(" | "));
                assert!(a.error.is_none(), "{:?}", a.error);
            }
            let last = answers.last().expect("answer");
            let top = last.hits.first().map_or_default(|h| h.path.clone());
            match q {
                "el pdf de la factura de la luz" | "electricidad" => assert!(top.contains("luz") || top.contains("Iberdrola"), "{q}: {top}"),
                "donde apunto lo del gym" => assert!(top.contains("gimnasio"), "{q}: {top}"),
                _ => assert!(top.contains("Valorant"), "{q}: {top}"),
            }
        }
        // Filtro de fecha: los archivos son de hoy, así que "de marzo" no da nada.
        let mut answers = Vec::new();
        hub.ask("la factura de la luz de marzo de 2024", &classic, &|| false, &mut |a| answers.push(a));
        assert!(answers.last().is_some_and(|a| a.hits.is_empty()), "nothing was modified in March 2024");
        let _ = now;

        let t = Instant::now();
        let r = hub.ask_file(&dir.join("notas gimnasio.txt").to_string_lossy(), "¿cuánto cuesta el gimnasio?").expect("answer");
        println!("ask_file in {:.2?}: {r}", t.elapsed());
        assert!(r.contains("35"));
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&idx);
    }
}
