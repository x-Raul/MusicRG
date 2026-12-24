//! `%APPDATA%\MusicRG\ai.json`: qué motor y qué modelos usa la IA local.
//!
//! Cambiar de modelo o de motor es editar este archivo y reiniciar MusicRG;
//! no hace falta tocar código. Si no existe se crea con lo instalado en
//! `S:\MusicRG-AI` (ver `docs/search-ai-plan.md`). Lo que falte o tenga un
//! tipo raro se queda con el valor por defecto, como en `settings.rs`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Cómo se llega a un modelo.
#[derive(Clone, Debug, PartialEq)]
pub enum Engine {
    /// `llama-server` de llama.cpp, arrancado por MusicRG solo cuando hace falta.
    LlamaServer { exe: PathBuf, gpu_layers: i32, threads: u32 },
    /// Cualquier servidor ya en marcha con API compatible con `OpenAI`
    /// (`Ollama`, `LM Studio`, otro `llama-server`...): `http://host:puerto/v1`.
    OpenAi { base_url: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub engine: Engine,
    /// Ruta del `.gguf` (llama-server) o nombre del modelo (OpenAI/Ollama).
    #[allow(clippy::struct_field_names)]
    pub model: String,
    /// Identificador estable: va en la cabecera del índice vectorial.
    pub id: String,
    pub ctx: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EmbedderCfg {
    pub model: Model,
    /// Dimensiones que da el modelo.
    pub dims: usize,
    /// Las que se guardan (modelos con MRL, como Qwen3-Embedding): menos
    /// disco y RAM a cambio de muy poca calidad.
    pub keep_dims: usize,
    /// `last` para Qwen3-Embedding y Harrier; `mean` para E5/BGE...
    pub pooling: String,
    pub query_prefix: String,
    pub doc_prefix: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneratorCfg {
    pub model: Model,
    /// Para modelos con "thinking" (Qwen3.x): apagado va mucho más rápido.
    pub thinking: bool,
    /// Proyector de visión (`mmproj-*.gguf`) del mismo modelo: con él, el
    /// indexador describe las imágenes. Sin él (o sin el archivo), no. Si
    /// `ai.json` no lo dice, se busca un `mmproj*.gguf` junto al modelo.
    pub mmproj: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    /// Sin peticiones durante este rato, el proceso del modelo se cierra.
    pub idle_unload_secs: u64,
    pub embedder: Option<EmbedderCfg>,
    pub generator: Option<GeneratorCfg>,
    /// Carpetas cuyo contenido se indexa (nombres y texto).
    pub folders: Vec<PathBuf>,
    /// Extensiones de las que además se lee el texto.
    pub content_exts: Vec<String>,
    pub max_file_mb: u64,
    /// Imágenes que se describen como mucho en cada pasada del indexador.
    pub image_caption_per_run: usize,
    /// Voz a texto (Av Pág en el buscador). `None`: apagada.
    pub speech: Option<SpeechCfg>,
}

/// `whisper-server` de whisper.cpp, arrancado solo cuando se habla.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeechCfg {
    pub exe: PathBuf,
    pub model: PathBuf,
    /// Idioma fijo (`es`): Whisper acierta más que adivinándolo.
    pub language: String,
    pub threads: u32,
}

const ROOT: &str = "S:\\MusicRG-AI";

pub fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("MusicRG").join("ai.json"))
}

/// Lee `ai.json`; si no existe, lo crea con los valores por defecto.
pub fn load() -> Config {
    let Some(p) = path() else { return from_json(&default_json()) };
    if let Ok(s) = std::fs::read_to_string(&p) {
        serde_json::from_str::<Value>(&s).map_or_else(|_| from_json(&default_json()), |v| from_json(&v))
    } else {
        let v = default_json();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&p, serde_json::to_string_pretty(&v).unwrap_or_default());
        from_json(&v)
    }
}

pub fn default_json() -> Value {
    json!({
        "enabled": true,
        "idle_unload_secs": 300,
        "engines": {
            "llamacpp": {
                "kind": "llama-server",
                "exe": format!("{ROOT}\\llama.cpp\\llama-server.exe"),
                "gpu_layers": 99,
                "threads": 8
            },
            "ollama": { "kind": "openai", "base_url": "http://127.0.0.1:11434/v1" }
        },
        "embedder": {
            "engine": "llamacpp",
            "model": format!("{ROOT}\\models\\Qwen3-Embedding-0.6B-Q8_0.gguf"),
            "id": "qwen3-embedding-0.6b@q8",
            "ctx": 4096,
            "dims": 1024,
            "keep_dims": 512,
            "pooling": "last",
            "query_prefix": "Instruct: Dada una búsqueda de archivos, encuentra los archivos relevantes\nQuery: ",
            "doc_prefix": ""
        },
        "generator": {
            "engine": "llamacpp",
            "model": format!("{ROOT}\\models\\Qwen3.5-4B-Q4_K_M.gguf"),
            "id": "qwen3.5-4b@q4km",
            "ctx": 4096,
            "thinking": false,
            "mmproj": format!("{ROOT}\\models\\mmproj-F16.gguf")
        },
        "folders": ["%USERPROFILE%\\Documents", "%USERPROFILE%\\Desktop", "%USERPROFILE%\\Downloads"],
        "content_exts": ["txt", "md", "csv", "log", "json", "html", "htm", "xml", "ini", "srt"],
        "max_file_mb": 20,
        "image_caption_per_run": 200,
        "speech": {
            "enabled": true,
            "exe": format!("{ROOT}\\whisper.cpp\\whisper-server.exe"),
            "model": format!("{ROOT}\\models\\ggml-large-v3-turbo-q5_0.bin"),
            "language": "es",
            "threads": 4
        }
    })
}

pub fn from_json(v: &Value) -> Config {
    let engines = &v["engines"];
    let model = |m: &Value| -> Option<Model> {
        let name = m["engine"].as_str()?;
        let e = &engines[name];
        let engine = match e["kind"].as_str()? {
            "llama-server" => Engine::LlamaServer {
                exe: PathBuf::from(expand(e["exe"].as_str()?)),
                gpu_layers: e["gpu_layers"].as_i64().map_or(99, |n| n as i32),
                threads: e["threads"].as_u64().map_or(8, |n| n as u32),
            },
            "openai" => Engine::OpenAi { base_url: e["base_url"].as_str()?.trim_end_matches('/').to_string() },
            _ => return None,
        };
        let model = expand(m["model"].as_str()?);
        Some(Model {
            engine,
            id: m["id"].as_str().map_or_else(|| model.clone(), str::to_string),
            model,
            ctx: m["ctx"].as_u64().map_or(4096, |n| n as u32),
        })
    };
    let e = &v["embedder"];
    let embedder = model(e).map(|m| {
        let dims = e["dims"].as_u64().map_or(1024, |n| n as usize);
        EmbedderCfg {
            model: m,
            dims,
            keep_dims: e["keep_dims"].as_u64().map_or(dims, |n| (n as usize).clamp(32, dims)),
            pooling: e["pooling"].as_str().unwrap_or("last").to_string(),
            query_prefix: e["query_prefix"].as_str().unwrap_or("").to_string(),
            doc_prefix: e["doc_prefix"].as_str().unwrap_or("").to_string(),
        }
    });
    let g = &v["generator"];
    let generator = model(g).map(|m| GeneratorCfg {
        // Sin la clave (un `ai.json` de antes), se busca junto al modelo;
        // vacía (`""`), apagado a propósito.
        mmproj: match g["mmproj"].as_str() {
            Some(s) => Some(s.trim()).filter(|s| !s.is_empty()).map(|s| PathBuf::from(expand(s))),
            None => detect_mmproj(&m),
        },
        model: m,
        thinking: g["thinking"].as_bool().unwrap_or(false),
    });
    Config {
        enabled: v["enabled"].as_bool().unwrap_or(true),
        idle_unload_secs: v["idle_unload_secs"].as_u64().unwrap_or(300).max(10),
        embedder,
        generator,
        folders: v["folders"]
            .as_array()
            .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).map(|s| PathBuf::from(expand(s))).collect()),
        content_exts: v["content_exts"]
            .as_array()
            .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).map(str::to_ascii_lowercase).collect()),
        max_file_mb: v["max_file_mb"].as_u64().unwrap_or(20),
        image_caption_per_run: v["image_caption_per_run"].as_u64().map_or(200, |n| n as usize),
        speech: speech(&v["speech"]),
    }
}

/// El bloque `speech`; si falta (un `ai.json` de antes), con los valores por defecto.
fn speech(s: &Value) -> Option<SpeechCfg> {
    if s["enabled"].as_bool() == Some(false) {
        return None;
    }
    let path = |key: &str, def: String| PathBuf::from(expand(s[key].as_str().unwrap_or(&def)));
    Some(SpeechCfg {
        exe: path("exe", format!("{ROOT}\\whisper.cpp\\whisper-server.exe")),
        model: path("model", format!("{ROOT}\\models\\ggml-large-v3-turbo-q5_0.bin")),
        language: s["language"].as_str().map_or_else(|| "es".to_string(), str::to_string),
        threads: s["threads"].as_u64().map_or(4, |n| n as u32),
    })
}

/// `%USERPROFILE%\Documents` → `C:\Users\...\Documents`.
pub fn expand(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        let Some(b) = after.find('%') else {
            out.push_str(&rest[a..]);
            return out;
        };
        let name = &after[..b];
        match std::env::var(name) {
            Ok(val) if !name.is_empty() => out.push_str(&val),
            _ => {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
        }
        rest = &after[b + 1..];
    }
    out.push_str(rest);
    out
}

/// El modelo está en disco (o es un servidor externo, que no se comprueba aquí).
pub fn available(m: &Model) -> bool {
    match &m.engine {
        Engine::LlamaServer { exe, .. } => exe.is_file() && Path::new(&m.model).is_file(),
        Engine::OpenAi { .. } => true,
    }
}

/// Entre los archivos de una carpeta, el proyector de visión: `mmproj*.gguf`,
/// mejor el F16 (no el BF16); si no, el primero por nombre.
pub fn pick_mmproj(names: &[String]) -> Option<String> {
    let mut c: Vec<&String> = names
        .iter()
        .filter(|n| {
            n.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("mmproj"))
                && Path::new(n.as_str()).extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
        })
        .collect();
    c.sort();
    let f16 = |n: &&String| {
        let l = n.to_ascii_lowercase();
        l.contains("f16") && !l.contains("bf16")
    };
    c.iter().find(|n| f16(n)).or_else(|| c.first()).map(|n| (*n).clone())
}

/// `generator.mmproj` no está en `ai.json`: se busca junto al modelo.
fn detect_mmproj(model: &Model) -> Option<PathBuf> {
    if !matches!(model.engine, Engine::LlamaServer { .. }) {
        return None;
    }
    let dir = Path::new(&model.model).parent()?;
    let names: Vec<String> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    pick_mmproj(&names).map(|n| dir.join(n))
}

/// Se pueden describir imágenes: `llama-server` con su `mmproj` en disco
/// (los servidores externos aún no). Sin eso, la parte de imágenes se apaga.
pub fn vision(g: &GeneratorCfg) -> bool {
    matches!(g.model.engine, Engine::LlamaServer { .. }) && g.mmproj.as_ref().is_some_and(|p| p.is_file()) && available(&g.model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_reads_back() {
        let c = from_json(&default_json());
        assert!(c.enabled);
        let e = c.embedder.as_ref().map(|e| (e.dims, e.keep_dims, e.pooling.as_str()));
        assert_eq!(e, Some((1024, 512, "last")));
        assert!(c.generator.is_some());
        assert_eq!(c.folders.len(), 3);
    }

    #[test]
    fn switching_engine_is_only_config() {
        let mut v = default_json();
        v["embedder"]["engine"] = json!("ollama");
        v["embedder"]["model"] = json!("qwen3-embedding:0.6b");
        let c = from_json(&v);
        let m = c.embedder.map(|e| e.model);
        assert_eq!(
            m.map(|m| (m.engine, m.model)),
            Some((Engine::OpenAi { base_url: "http://127.0.0.1:11434/v1".into() }, "qwen3-embedding:0.6b".into()))
        );
    }

    #[test]
    fn speech_defaults_when_block_missing() {
        let c = from_json(&json!({ "enabled": true }));
        let s = c.speech.as_ref();
        assert_eq!(s.map(|s| (s.language.as_str(), s.threads)), Some(("es", 4)));
        assert!(s.is_some_and(|s| s.model.ends_with("ggml-large-v3-turbo-q5_0.bin")));
        assert!(s.is_some_and(|s| s.exe.ends_with("whisper-server.exe")));
    }

    #[test]
    fn speech_can_be_turned_off() {
        let c = from_json(&json!({ "speech": { "enabled": false } }));
        assert!(c.speech.is_none());
    }

    #[test]
    fn speech_reads_language() {
        let c = from_json(&json!({ "speech": { "language": "en", "threads": 2 } }));
        assert_eq!(c.speech.map(|s| (s.language, s.threads)), Some(("en".to_string(), 2)));
    }

    #[test]
    fn bad_or_missing_values_use_defaults() {
        let c = from_json(&json!({ "enabled": "yes", "embedder": { "engine": "nope" } }));
        assert!(c.enabled);
        assert!(c.embedder.is_none());
        assert_eq!(c.idle_unload_secs, 300);
    }

    #[test]
    fn mmproj_and_caption_budget() {
        // Por defecto: el proyector junto a los modelos y 200 imágenes por pasada.
        let c = from_json(&default_json());
        assert_eq!(c.image_caption_per_run, 200);
        let mm = c.generator.as_ref().and_then(|g| g.mmproj.clone());
        assert_eq!(mm, Some(PathBuf::from("S:\\MusicRG-AI\\models\\mmproj-F16.gguf")));
        // Vacía: sin visión, sin errores (sin la clave se busca junto al modelo).
        for mm in [json!(""), json!("  ")] {
            let mut v = default_json();
            v["generator"]["mmproj"] = mm;
            v.as_object_mut().map(|o| o.remove("image_caption_per_run"));
            let c = from_json(&v);
            assert!(c.generator.as_ref().is_some_and(|g| g.mmproj.is_none() && !vision(g)));
            assert_eq!(c.image_caption_per_run, 200);
        }
        // Con ruta que no existe: configurada, pero apagada.
        let mut v = default_json();
        v["generator"]["mmproj"] = json!("Z:\\no\\mmproj.gguf");
        v["image_caption_per_run"] = json!(0);
        let c = from_json(&v);
        assert!(c.generator.as_ref().is_some_and(|g| g.mmproj.is_some() && !vision(g)));
        assert_eq!(c.image_caption_per_run, 0);
    }

    #[test]
    fn picks_mmproj_preferring_f16() {
        let n = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(pick_mmproj(&n(&["a.gguf", "mmproj-BF16.gguf", "mmproj-F16.gguf", "mmproj-F32.gguf"])), Some("mmproj-F16.gguf".into()));
        assert_eq!(pick_mmproj(&n(&["MMPROJ-Q8_0.GGUF", "x.gguf"])), Some("MMPROJ-Q8_0.GGUF".into()));
        assert_eq!(pick_mmproj(&n(&["mmproj-b.gguf", "mmproj-a.gguf"])), Some("mmproj-a.gguf".into()));
        assert_eq!(pick_mmproj(&n(&["Qwen3.5-4B-Q4_K_M.gguf", "mmproj.txt"])), None);
    }

    #[test]
    fn mmproj_is_found_next_to_the_model() {
        let dir = std::env::temp_dir().join("musicrg-ai-mmproj-test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        for f in ["gen.gguf", "mmproj-BF16.gguf", "mmproj-F16.gguf"] {
            let _ = std::fs::write(dir.join(f), b"x");
        }
        let mut v = default_json();
        v["generator"]["model"] = json!(dir.join("gen.gguf").to_string_lossy());
        // Sin la clave (un ai.json de antes): se busca junto al modelo.
        v["generator"].as_object_mut().map(|o| o.remove("mmproj"));
        let c = from_json(&v);
        assert_eq!(c.generator.as_ref().and_then(|g| g.mmproj.clone()), Some(dir.join("mmproj-F16.gguf")));
        // Vacía: apagado a propósito, aunque haya uno.
        v["generator"]["mmproj"] = json!("");
        assert!(from_json(&v).generator.is_some_and(|g| g.mmproj.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expands_env_vars() {
        std::env::set_var("RG_AI_TEST", "X");
        assert_eq!(expand("%RG_AI_TEST%\\a"), "X\\a");
        assert_eq!(expand("100%"), "100%");
        assert_eq!(expand("%NO_SUCH_VAR_RG%"), "%NO_SUCH_VAR_RG%");
    }
}
