//! Rellena el índice vectorial con las carpetas del usuario (`folders` de
//! `ai.json`): el nombre de cada archivo y, para los de texto, su contenido.
//!
//! Va en un hilo en modo "background" (CPU y disco a baja prioridad), se
//! para con un juego o una presentación a pantalla completa, y solo calcula
//! lo nuevo o cambiado (por fecha y tamaño). Solo trabaja mientras se usa el
//! buscador: al abrirlo y cada media hora. Un rato después de cerrarlo para,
//! suelta el índice y cierra los modelos.
//!
//! Imágenes (si hay `mmproj`, ver `image.rs`): las de `folders` y las de la
//! carpeta Imágenes se describen en una frase con el modelo generativo y esa
//! frase se embebe junto al nombre (documento `Kind::Image`). Solo en
//! reposo: nadie toca ratón ni teclado desde hace 2 min, nada a pantalla
//! completa y enchufado. Como mucho `image_caption_per_run` por pasada, y el
//! modelo se cierra al acabar.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};

use super::image;
use super::provider::EmbedKind;
use super::vectors::{self, Doc, Kind};
use super::Hub;

const MAX_FILES: usize = 100_000;
const MAX_DEPTH: usize = 12;
/// Trozos por petición al modelo.
const BATCH: usize = 32;
/// Texto que se lee de cada archivo y tamaño de cada trozo (caracteres).
const READ_MAX: u64 = 256 * 1024;
const CHUNK: usize = 1200;
const MAX_CHUNKS: usize = 6;
const EVERY: Duration = Duration::from_mins(30);
/// Sin tocar ratón ni teclado este rato = en reposo (para los pies de foto).
const REST_MS: u32 = 120_000;
/// Con imágenes pendientes y el usuario delante: cada cuánto se vuelve a mirar.
const REST_POLL: Duration = Duration::from_mins(1);
/// Imágenes descritas entre guardado y guardado del índice.
const SAVE_EVERY: usize = 20;

const SKIP_DIRS: &[&str] =
    &["node_modules", "target", "__pycache__", "venv", ".venv", "$recycle.bin", "appdata", "bower_components", ".git", ".svn"];

pub fn run(hub: &Arc<Hub>) {
    // SAFETY: cambia la prioridad de este mismo hilo.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    loop {
        // Sin buscador no hay indexador: ni archivos, ni modelos, ni memoria.
        hub.wait_awake();
        while hub.awake() && super::enabled() {
            pass(hub);
        }
        // Apagada en los ajustes con el buscador abierto: se espera.
        hub.wait_kick(Duration::from_secs(30));
        if !hub.awake() {
            hub.unload();
        }
    }
}

/// Una pasada: lo nuevo o cambiado, los pies de foto si hay reposo, y esperar
/// a la siguiente (media hora, o que se vuelva a abrir el buscador). Acaba
/// antes si toca dormir.
fn pass(hub: &Hub) {
    let t = Instant::now();
    let (n, images) = sync_files(hub);
    #[cfg(debug_assertions)]
    eprintln!("[musicrg] ai: index sync, {n} files embedded in {:.1?}", t.elapsed());
    let _ = n;
    let resting = || hub.awake() && resting();
    if pending_captions(hub, &images) {
        // Pies de foto: solo en reposo. Si el usuario está delante, se
        // vuelve a mirar cada minuto hasta la próxima pasada.
        while hub.awake() {
            if resting() && !matches!(caption_pass(hub, &images, &resting).1, Pass::Interrupted) {
                break;
            }
            if t.elapsed() >= EVERY {
                break;
            }
            if hub.wait_kick(REST_POLL) {
                return;
            }
        }
    }
    hub.wait_kick(EVERY.saturating_sub(t.elapsed()));
}

/// En reposo: sin juegos/presentaciones, enchufado y sin tocar nada desde
/// hace `REST_MS`. (Un vídeo en el navegador también cuenta como "delante":
/// pide a Windows que no apague la pantalla y eso pone a cero el contador.)
pub fn resting() -> bool {
    !busy() && !on_battery() && idle_ms() >= REST_MS
}

fn idle_ms() -> u32 {
    let mut li = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `li` es local y lleva su tamaño, como pide la API.
    if !unsafe { GetLastInputInfo(&raw mut li) }.as_bool() {
        return 0;
    }
    // SAFETY: sin argumentos.
    unsafe { GetTickCount() }.wrapping_sub(li.dwTime)
}

fn on_battery() -> bool {
    let mut ps = SYSTEM_POWER_STATUS::default();
    // SAFETY: escribe en `ps`, local.
    unsafe { GetSystemPowerStatus(&raw mut ps) }.is_ok() && ps.ACLineStatus == 0
}

/// Un juego, una presentación o "no molestar": mejor no usar la GPU.
pub fn busy() -> bool {
    // SAFETY: solo escribe el estado que devuelve.
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_BUSY || s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE)
}

#[derive(Clone)]
pub struct Found {
    pub path: String,
    pub mtime: u64,
    pub size: u64,
}

#[cfg(test)]
pub(super) fn sync(hub: &Hub) -> usize {
    sync_files(hub).0
}

/// Embebe lo nuevo o cambiado de `folders` y devuelve también las imágenes
/// vistas (de `folders` y de Imágenes), para los pies de foto.
pub(super) fn sync_files(hub: &Hub) -> (usize, Vec<Found>) {
    let Some(emb) = hub.embedder.as_ref() else { return (0, Vec::new()) };
    let mut files = Vec::new();
    for root in &hub.cfg.folders {
        walk(root, 0, &mut files);
    }
    let images = if hub.captioner.is_some() { image_files(hub, &files) } else { Vec::new() };
    // Lo que ya no está.
    let mut removed = false;
    {
        let mut seen: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
        seen.extend(images.iter().map(|f| f.path.as_str()));
        let mut st = hub.store();
        for p in st.paths() {
            if !seen.contains(p.as_str()) {
                st.remove(&p);
                removed = true;
            }
        }
    }
    let todo: Vec<&Found> = {
        let st = hub.store();
        files.iter().filter(|f| st.get(&f.path).is_none_or(|d| d.mtime != f.mtime || d.size != f.size)).collect()
    };
    let max_bytes = hub.cfg.max_file_mb * 1024 * 1024;
    let mut done = 0usize;
    let mut since_save = 0usize;
    let mut batch: Vec<(&Found, Vec<String>)> = Vec::new();
    let mut pending_chunks = 0usize;
    let flush = |batch: &mut Vec<(&Found, Vec<String>)>| -> usize {
        while busy() {
            std::thread::sleep(Duration::from_secs(30));
        }
        let texts: Vec<String> = batch.iter().flat_map(|(_, c)| c.iter().cloned()).collect();
        let Ok(vecs) = emb.embed(&texts, EmbedKind::Document) else {
            batch.clear();
            return 0;
        };
        let mut it = vecs.into_iter();
        let mut st = hub.store();
        let n = batch.len();
        for (f, chunks) in batch.drain(..) {
            let v: Vec<Vec<f32>> = it.by_ref().take(chunks.len()).collect();
            st.put(Doc { path: f.path.clone(), mtime: f.mtime, size: f.size, kind: Kind::File }, &v);
        }
        n
    };
    for f in todo {
        let mut chunks = vec![name_text(&f.path)];
        if f.size <= max_bytes && is_text(&f.path, &hub.cfg.content_exts) {
            chunks.extend(content_chunks(Path::new(&f.path)));
        }
        if pending_chunks + chunks.len() > BATCH && !batch.is_empty() {
            done += flush(&mut batch);
            pending_chunks = 0;
        }
        pending_chunks += chunks.len();
        batch.push((f, chunks));
        if done >= since_save + 500 {
            since_save = done;
            vectors::save(&hub.store_file, &mut hub.store());
        }
    }
    if !batch.is_empty() {
        done += flush(&mut batch);
    }
    // Sin cambios no se reescribe: son decenas de MB cada vez.
    if done > since_save || removed {
        vectors::save(&hub.store_file, &mut hub.store());
    }
    (done, images)
}

/// Las imágenes que se podrían describir: las de `files` y las de la carpeta
/// Imágenes (aunque no esté en `folders`), sin repetir.
fn image_files(hub: &Hub, files: &[Found]) -> Vec<Found> {
    let mut out: Vec<Found> = files.iter().filter(|f| image::is_candidate(&f.path, f.size)).cloned().collect();
    if let Some(pics) = image::pictures_dir() {
        let mut more = Vec::new();
        if !hub.cfg.folders.iter().any(|f| pics.starts_with(f)) {
            walk(&pics, 0, &mut more);
        }
        let have: HashSet<String> = out.iter().map(|f| f.path.clone()).collect();
        out.extend(more.into_iter().filter(|f| image::is_candidate(&f.path, f.size) && !have.contains(&f.path)));
    }
    out
}

/// ¿Hay que (re)describir esta imagen? Nueva, cambiada, o solo con el nombre.
pub fn needs_caption(doc: Option<&Doc>, f: &Found) -> bool {
    image::is_candidate(&f.path, f.size)
        && doc.is_none_or(|d| d.mtime != f.mtime || d.size != f.size || d.kind == Kind::File)
}

fn pending_captions(hub: &Hub, images: &[Found]) -> bool {
    if hub.captioner.is_none() || hub.cfg.image_caption_per_run == 0 {
        return false;
    }
    let st = hub.store();
    images.iter().any(|f| needs_caption(st.get(&f.path), f))
}

/// Cómo acabó una pasada de pies de foto.
#[derive(Debug, PartialEq, Eq)]
pub enum Pass {
    /// Sin pendientes, o llegó al tope de la pasada.
    Done,
    /// El usuario volvió (o empezó un juego): se sigue en otro rato.
    Interrupted,
    /// El servidor no arrancó o no responde: se reintenta en la próxima pasada.
    Failed,
}

/// Describe hasta `image_caption_per_run` imágenes (las más nuevas primero)
/// mientras `keep_going()`. Devuelve cuántas guardó y cómo acabó.
pub(super) fn caption_pass(hub: &Hub, images: &[Found], keep_going: &dyn Fn() -> bool) -> (usize, Pass) {
    let (Some(cap), Some(emb)) = (hub.captioner.as_ref(), hub.embedder.as_ref()) else { return (0, Pass::Done) };
    let mut todo: Vec<&Found> = {
        let st = hub.store();
        images.iter().filter(|f| needs_caption(st.get(&f.path), f)).collect()
    };
    todo.sort_by_key(|f| std::cmp::Reverse(f.mtime));
    todo.truncate(hub.cfg.image_caption_per_run);
    let mut done = 0usize;
    let mut end = Pass::Done;
    for f in todo {
        if !keep_going() {
            end = Pass::Interrupted;
            break;
        }
        let t = Instant::now();
        let name = name_text(&f.path);
        let (kind, texts) = match image::jpeg_for_caption(&f.path) {
            Ok(jpeg) => match cap.caption(&jpeg) {
                Ok(c) => (Kind::Image, vec![name, caption_text(&c)]),
                Err(e) if caption_error_is_fatal(&e) => {
                    end = Pass::Failed;
                    break;
                }
                // Cosa de esta imagen: no se reintenta hasta que cambie.
                Err(_) => (Kind::ImageSkipped, vec![name]),
            },
            Err(_) => (Kind::ImageSkipped, vec![name]),
        };
        let Ok(vecs) = emb.embed(&texts, EmbedKind::Document) else {
            end = Pass::Failed;
            break;
        };
        #[cfg(debug_assertions)]
        eprintln!("[musicrg] ai: caption {:.1?} {:?} {}", t.elapsed(), kind, texts.get(1).map_or("", String::as_str));
        let _ = t;
        hub.store().put(Doc { path: f.path.clone(), mtime: f.mtime, size: f.size, kind }, &vecs);
        done += 1;
        if done.is_multiple_of(SAVE_EVERY) {
            vectors::save(&hub.store_file, &mut hub.store());
        }
    }
    // Se libera la VRAM ya: el modelo con visión no lo usa nadie más.
    cap.unload();
    if done > 0 {
        vectors::save(&hub.store_file, &mut hub.store());
    }
    (done, end)
}

/// ¿Un error al describir una imagen corta la pasada? Sí si el servidor no
/// está (arranque, conexión, tiempo agotado) o falla él (HTTP 5xx, 404...):
/// se reintenta en la próxima. No si es cosa de esta imagen (400/413/415/422,
/// respuesta vacía o rara): se marca `ImageSkipped` y se sigue con las demás,
/// para que una imagen mala no bloquee la cola para siempre.
pub fn caption_error_is_fatal(e: &super::provider::AiError) -> bool {
    let m = e.0.as_str();
    if let Some(rest) = m.strip_prefix("HTTP ") {
        let code = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|c| c.parse::<u16>().ok());
        return !matches!(code, Some(400 | 413 | 415 | 422));
    }
    ["connect ", "send:", "read:", "address ", "port:", "start "].iter().any(|p| m.starts_with(p))
        || m.ends_with("did not start")
        || m.ends_with("not found")
}

/// Lo que se embebe del pie de foto.
pub fn caption_text(caption: &str) -> String {
    format!("Foto: {caption}")
}

pub(super) fn walk(dir: &Path, depth: usize, out: &mut Vec<Found>) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            let lower = name.to_ascii_lowercase();
            if name.starts_with('.') || SKIP_DIRS.contains(&lower.as_str()) || meta.file_type().is_symlink() {
                continue;
            }
            walk(&e.path(), depth + 1, out);
        } else if meta.is_file() {
            if name.starts_with('~') || name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("thumbs.db") {
                continue;
            }
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            out.push(Found { path: e.path().to_string_lossy().to_string(), mtime, size: meta.len() });
            if out.len() >= MAX_FILES {
                return;
            }
        }
    }
}

pub fn ext_of(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    name.rfind('.').filter(|&i| i > 0).map_or_else(String::new, |i| name[i + 1..].to_ascii_lowercase())
}

pub fn is_text(path: &str, exts: &[String]) -> bool {
    let e = ext_of(path);
    !e.is_empty() && exts.contains(&e)
}

/// Lo que se embebe del nombre: "factura luz marzo 2026 (pdf) · en Hogar, Documents".
pub fn name_text(path: &str) -> String {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    let name = parts.last().copied().unwrap_or(path);
    let (stem, ext) = name.rfind('.').filter(|&i| i > 0).map_or((name, ""), |i| (&name[..i], &name[i + 1..]));
    let words = split_words(stem);
    let folders: Vec<&str> = parts.iter().rev().skip(1).take(2).copied().collect();
    let mut s = words;
    if !ext.is_empty() {
        s.push_str(" (");
        s.push_str(&ext.to_ascii_lowercase());
        s.push(')');
    }
    if !folders.is_empty() {
        s.push_str(" · en ");
        s.push_str(&folders.join(", "));
    }
    s
}

/// "Factura_Iberdrola-2026_03" → "Factura Iberdrola 2026 03"; "reciboLuzMarzo" → "recibo Luz Marzo".
fn split_words(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len() + 8);
    let mut prev: Option<char> = None;
    for c in stem.chars() {
        if matches!(c, '_' | '-' | '.' | '+') {
            out.push(' ');
        } else {
            if let Some(p) = prev {
                if (p.is_lowercase() && c.is_uppercase()) || (p.is_alphabetic() && c.is_ascii_digit()) || (p.is_ascii_digit() && c.is_alphabetic()) {
                    out.push(' ');
                }
            }
            out.push(c);
        }
        prev = Some(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// El texto de un archivo (UTF-8, UTF-16 o Latin-1), en trozos.
pub fn read_text(path: &Path, max: u64) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(max).read_to_end(&mut buf).ok()?;
    if buf.starts_with(&[0xFF, 0xFE]) {
        let u: Vec<u16> = buf[2..].as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
        return Some(String::from_utf16_lossy(&u));
    }
    let b = buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&buf);
    if b.iter().take(4096).filter(|&&c| c == 0).count() > 8 {
        return None; // binario
    }
    match std::str::from_utf8(b) {
        Ok(s) => Some(s.to_string()),
        // Cortado a mitad de carácter, o Latin-1/Windows-1252.
        Err(e) if e.error_len().is_none() => Some(String::from_utf8_lossy(&b[..e.valid_up_to()]).to_string()),
        Err(_) => Some(b.iter().map(|&c| char::from(c)).collect()),
    }
}

pub fn chunk_text(text: &str, size: usize, max: usize) -> Vec<String> {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = Vec::new();
    let mut cur = String::new();
    for w in clean.split(' ') {
        if cur.chars().count() + w.chars().count() + 1 > size && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            if out.len() >= max {
                return out;
            }
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
    }
    if cur.chars().count() > 20 && out.len() < max {
        out.push(cur);
    }
    out
}

fn content_chunks(path: &Path) -> Vec<String> {
    read_text(path, READ_MAX).map_or_else(Vec::new, |t| chunk_text(&t, CHUNK, MAX_CHUNKS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_words() {
        assert_eq!(
            name_text("C:\\Users\\r\\Documents\\Hogar\\Factura_Iberdrola-2026_03.PDF"),
            "Factura Iberdrola 2026 03 (pdf) · en Hogar, Documents"
        );
        assert_eq!(split_words("reciboLuzMarzo2026"), "recibo Luz Marzo 2026");
        assert_eq!(ext_of("C:\\a\\.gitignore"), "");
        assert_eq!(ext_of("C:\\a.b\\notas.MD"), "md");
    }

    #[test]
    fn which_images_need_a_caption() {
        let f = |p: &str, size: u64| Found { path: p.into(), mtime: 10, size };
        let doc = |kind| Doc { path: "x".into(), mtime: 10, size: 500, kind };
        let img = f("C:\\P\\playa.jpg", 500);
        assert!(needs_caption(None, &img), "new");
        assert!(needs_caption(Some(&doc(Kind::File)), &img), "only the name so far");
        assert!(!needs_caption(Some(&doc(Kind::Image)), &img), "already described");
        assert!(!needs_caption(Some(&doc(Kind::ImageSkipped)), &img), "failed before, unchanged");
        assert!(needs_caption(Some(&Doc { mtime: 9, ..doc(Kind::Image) }), &img), "changed");
        assert!(needs_caption(Some(&Doc { size: 1, ..doc(Kind::ImageSkipped) }), &img), "changed");
        assert!(!needs_caption(None, &f("C:\\P\\notas.txt", 500)), "not an image");
        assert!(!needs_caption(None, &f("C:\\P\\escaneo.tif", 30 * 1024 * 1024)), "too big");
        assert_eq!(caption_text("Un perro en la playa."), "Foto: Un perro en la playa.");
    }

    #[test]
    fn caption_errors_skip_the_image_or_stop_the_pass() {
        use super::super::provider::AiError;
        let fatal = |m: &str| caption_error_is_fatal(&AiError(m.into()));
        // El servidor no está: se reintenta en la próxima pasada.
        assert!(fatal("connect 127.0.0.1:5000: refused"));
        assert!(fatal("send: broken pipe"));
        assert!(fatal("read: timed out"));
        assert!(fatal("port: in use"));
        assert!(fatal("start vision: not found"));
        assert!(fatal("vision did not start"));
        assert!(fatal("S:\\x\\llama-server.exe not found"));
        // Transitorio del servidor: no se descarta la imagen.
        assert!(fatal("HTTP 500: out of memory"));
        assert!(fatal("HTTP 503: Loading model"));
        // Problema de esta imagen: se salta y se sigue con las demás.
        assert!(!fatal("HTTP 400: failed to process image"));
        assert!(!fatal("HTTP 413: too large"));
        assert!(!fatal("HTTP 422: bad image"));
        assert!(!fatal("empty caption"));
        assert!(!fatal("no content"));
        assert!(!fatal("json (200): EOF"));
    }

    #[test]
    fn chunks_are_bounded() {
        let text = "palabra ".repeat(2000);
        let c = chunk_text(&text, 100, 3);
        assert_eq!(c.len(), 3);
        assert!(c.iter().all(|s| s.chars().count() <= 100));
        assert_eq!(chunk_text("corto", 100, 3), Vec::<String>::new());
    }
}
