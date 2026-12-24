//! La interfaz común de los modelos y su implementación para servidores con
//! API compatible con `OpenAI` (`llama-server`, `Ollama`, `LM Studio`...).
//!
//! El resto de MusicRG solo ve `Embedder` y `Generator`: otro motor (uno
//! embebido con ONNX Runtime o `candle`, por ejemplo) es otro `impl` y una
//! entrada nueva en `ai.json`, sin tocar quien los usa.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::config::{EmbedderCfg, Engine, GeneratorCfg, Model};
use super::http;
use super::server::Managed;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiError(pub String);

impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedKind {
    /// Lo que escribe el usuario (lleva la instrucción del modelo).
    Query,
    /// Lo que se indexa.
    Document,
}

/// Ciclo de vida del modelo: cargado bajo demanda, descargado tras un rato.
/// (`loaded`/`unload` los usan los tests y quien quiera liberar a mano.)
#[allow(dead_code)]
pub trait Lifecycle: Send + Sync {
    /// Lo carga ya (bloquea hasta que esté listo).
    fn ensure_loaded(&self) -> Result<(), AiError>;
    fn loaded(&self) -> bool;
    fn unload(&self);
}

pub trait Embedder: Lifecycle {
    /// Identificador estable (va en la cabecera del índice vectorial).
    fn id(&self) -> &str;
    /// Dimensiones de los vectores que devuelve (ya recortados).
    fn dims(&self) -> usize;
    /// Vectores normalizados (norma 1), uno por texto.
    fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>, AiError>;
}

#[allow(dead_code)]
pub trait Generator: Lifecycle {
    fn id(&self) -> &str;
    /// Respuesta JSON que cumple `schema` (el motor restringe la salida).
    fn generate_json(&self, system: &str, user: &str, schema: &Value, max_tokens: u32) -> Result<Value, AiError>;
}

/// Describe imágenes en una frase (modelo multimodal con su proyector).
pub trait Captioner: Lifecycle {
    /// `jpeg`: la imagen ya reducida. Devuelve la frase limpia.
    fn caption(&self, jpeg: &[u8]) -> Result<String, AiError>;
}

/// Dónde está el servidor: uno nuestro que se arranca solo, o uno externo.
enum Endpoint {
    Managed(Arc<Managed>),
    External { addr: String, prefix: String },
}

impl Endpoint {
    fn base(&self) -> Result<(String, String), AiError> {
        match self {
            Self::Managed(m) => Ok((m.addr()?, "/v1".to_string())),
            Self::External { addr, prefix } => Ok((addr.clone(), prefix.clone())),
        }
    }

    fn touch(&self) {
        if let Self::Managed(m) = self {
            m.touch();
        }
    }

    fn post(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value, AiError> {
        let (addr, prefix) = self.base()?;
        let r = http::post_json(&addr, &format!("{prefix}{path}"), body, timeout);
        self.touch();
        r
    }
}

impl Lifecycle for Endpoint {
    fn ensure_loaded(&self) -> Result<(), AiError> {
        self.base().map(|_| ())
    }

    fn loaded(&self) -> bool {
        match self {
            Self::Managed(m) => m.loaded(),
            Self::External { .. } => true,
        }
    }

    fn unload(&self) {
        if let Self::Managed(m) = self {
            m.stop();
        }
    }
}

fn endpoint(m: &Model, name: &'static str, extra: &[&str], idle: Duration, warmup: Option<(String, Value)>) -> Result<Endpoint, AiError> {
    match &m.engine {
        Engine::LlamaServer { exe, gpu_layers, threads } => {
            let mut args: Vec<String> = vec![
                "-m".into(),
                m.model.clone(),
                "-ngl".into(),
                gpu_layers.to_string(),
                "-t".into(),
                threads.to_string(),
                "-c".into(),
                m.ctx.to_string(),
                "--no-webui".into(),
            ];
            args.extend(extra.iter().map(|s| (*s).to_string()));
            Ok(Endpoint::Managed(Managed::new(name, exe.clone(), args, idle, warmup)))
        }
        Engine::OpenAi { base_url } => {
            let (addr, prefix) = http::split_url(base_url).ok_or_else(|| AiError(format!("bad base_url {base_url}")))?;
            Ok(Endpoint::External { addr, prefix })
        }
    }
}

// ---------------------------------------------------------------------------

pub struct OpenAiEmbedder {
    ep: Endpoint,
    cfg: EmbedderCfg,
}

impl OpenAiEmbedder {
    pub fn new(cfg: EmbedderCfg, idle: Duration) -> Result<Self, AiError> {
        let ctx = cfg.model.ctx.to_string();
        let warm = ("/v1/embeddings".to_string(), json!({ "input": ["hola"], "model": cfg.model.model }));
        let ep = endpoint(
            &cfg.model,
            "embed",
            // En modo embedding un texto no se trocea: el lote físico tiene que
            // poder con el más largo.
            &["--embedding", "--pooling", &cfg.pooling, "-ub", &ctx, "-b", &ctx],
            idle,
            Some(warm),
        )?;
        Ok(Self { ep, cfg })
    }
}

impl Lifecycle for OpenAiEmbedder {
    fn ensure_loaded(&self) -> Result<(), AiError> {
        self.ep.ensure_loaded()
    }
    fn loaded(&self) -> bool {
        self.ep.loaded()
    }
    fn unload(&self) {
        self.ep.unload();
    }
}

impl Embedder for OpenAiEmbedder {
    fn id(&self) -> &str {
        &self.cfg.model.id
    }

    #[allow(clippy::misnamed_getters)] // son las dimensiones ya recortadas
    fn dims(&self) -> usize {
        self.cfg.keep_dims
    }

    fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>, AiError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let prefix = match kind {
            EmbedKind::Query => &self.cfg.query_prefix,
            EmbedKind::Document => &self.cfg.doc_prefix,
        };
        let input: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        let v = self.ep.post("/embeddings", &json!({ "input": input, "model": self.cfg.model.model }), Duration::from_secs(120))?;
        let data = v["data"].as_array().ok_or_else(|| AiError("no data".into()))?;
        let mut out = vec![Vec::new(); texts.len()];
        for (k, d) in data.iter().enumerate() {
            let i = d["index"].as_u64().map_or(k, |i| i as usize);
            let e: Vec<f32> = d["embedding"].as_array().map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_f64).map(|x| x as f32).collect());
            if let Some(slot) = out.get_mut(i) {
                *slot = truncate_normalize(e, self.cfg.keep_dims);
            }
        }
        if out.iter().any(Vec::is_empty) {
            return Err(AiError("missing embeddings".into()));
        }
        Ok(out)
    }
}

/// Recorta (MRL) y vuelve a normalizar.
pub fn truncate_normalize(mut v: Vec<f32>, keep: usize) -> Vec<f32> {
    v.truncate(keep);
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in &mut v {
            *x /= n;
        }
    }
    v
}

// ---------------------------------------------------------------------------

pub struct OpenAiGenerator {
    ep: Endpoint,
    cfg: GeneratorCfg,
}

impl OpenAiGenerator {
    pub fn new(cfg: GeneratorCfg, idle: Duration) -> Result<Self, AiError> {
        let extra: &[&str] = if cfg.thinking { &[] } else { &["--reasoning-budget", "0"] };
        // Una respuesta JSON corta al cargar: la primera con gramática compila
        // los shaders (lento) y así no la paga la primera búsqueda.
        let warm = (
            "/v1/chat/completions".to_string(),
            json!({
                "model": cfg.model.model,
                "messages": [ { "role": "user", "content": "hola" } ],
                "response_format": { "type": "json_schema", "json_schema": { "name": "w", "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } }, "required": ["ok"] } } },
                "max_tokens": 8,
                "chat_template_kwargs": { "enable_thinking": cfg.thinking }
            }),
        );
        let ep = endpoint(&cfg.model, "chat", extra, idle, Some(warm))?;
        Ok(Self { ep, cfg })
    }
}

impl Lifecycle for OpenAiGenerator {
    fn ensure_loaded(&self) -> Result<(), AiError> {
        self.ep.ensure_loaded()
    }
    fn loaded(&self) -> bool {
        self.ep.loaded()
    }
    fn unload(&self) {
        self.ep.unload();
    }
}

impl Generator for OpenAiGenerator {
    fn id(&self) -> &str {
        &self.cfg.model.id
    }

    fn generate_json(&self, system: &str, user: &str, schema: &Value, max_tokens: u32) -> Result<Value, AiError> {
        let body = json!({
            "model": self.cfg.model.model,
            "messages": [ { "role": "system", "content": system }, { "role": "user", "content": user } ],
            "response_format": { "type": "json_schema", "json_schema": { "name": "out", "schema": schema } },
            "temperature": 0,
            "max_tokens": max_tokens,
            // Ollama/llama-server con plantillas Qwen3.x: sin "pensar".
            "chat_template_kwargs": { "enable_thinking": self.cfg.thinking },
            "think": self.cfg.thinking
        });
        let v = self.ep.post("/chat/completions", &body, Duration::from_secs(60))?;
        let text = v["choices"][0]["message"]["content"].as_str().ok_or_else(|| AiError("no content".into()))?;
        serde_json::from_str(text.trim()).map_err(|e| AiError(format!("bad json from model: {e}")))
    }
}

// ---------------------------------------------------------------------------

/// Lo que se le pide al modelo por cada imagen.
pub const CAPTION_PROMPT: &str = "Describe esta imagen en una sola frase corta en español (máximo 15 palabras): \
qué se ve y dónde. Sin empezar por \"La imagen muestra\".";
/// Tokens de la respuesta: de sobra para 15 palabras, y corta si divaga.
const CAPTION_TOKENS: u32 = 48;

/// El mismo modelo generativo, en otro proceso con `--mmproj`: así la
/// consulta normal no carga el proyector y este se cierra al acabar la pasada.
pub struct OpenAiCaptioner {
    ep: Endpoint,
    cfg: GeneratorCfg,
}

impl OpenAiCaptioner {
    pub fn new(cfg: GeneratorCfg, idle: Duration) -> Result<Self, AiError> {
        let mm = cfg.mmproj.as_ref().ok_or_else(|| AiError("no mmproj".into()))?.to_string_lossy().to_string();
        let mut extra = vec!["--mmproj", mm.as_str()];
        if !cfg.thinking {
            extra.extend(["--reasoning-budget", "0"]);
        }
        let ep = endpoint(&cfg.model, "vision", &extra, idle, None)?;
        Ok(Self { ep, cfg })
    }
}

impl Lifecycle for OpenAiCaptioner {
    fn ensure_loaded(&self) -> Result<(), AiError> {
        self.ep.ensure_loaded()
    }
    fn loaded(&self) -> bool {
        self.ep.loaded()
    }
    fn unload(&self) {
        self.ep.unload();
    }
}

impl Captioner for OpenAiCaptioner {
    fn caption(&self, jpeg: &[u8]) -> Result<String, AiError> {
        let body = caption_request(&self.cfg.model.model, jpeg, self.cfg.thinking);
        let v = self.ep.post("/chat/completions", &body, Duration::from_secs(120))?;
        let text = v["choices"][0]["message"]["content"].as_str().ok_or_else(|| AiError("no content".into()))?;
        clean_caption(text).ok_or_else(|| AiError("empty caption".into()))
    }
}

/// El cuerpo de `/v1/chat/completions` con la imagen en línea (base64).
pub fn caption_request(model: &str, jpeg: &[u8], thinking: bool) -> Value {
    json!({
        "model": model,
        "messages": [ {
            "role": "user",
            "content": [
                { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{}", base64(jpeg)) } },
                { "type": "text", "text": CAPTION_PROMPT }
            ]
        } ],
        "temperature": 0,
        "max_tokens": CAPTION_TOKENS,
        "chat_template_kwargs": { "enable_thinking": thinking },
        "think": thinking
    })
}

/// La primera línea, sin comillas, viñetas ni "La imagen muestra...", y
/// con un tope de longitud. `None` si no queda nada.
pub fn clean_caption(raw: &str) -> Option<String> {
    let line = raw.trim().lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = line.trim_start_matches(['-', '*', '•', ' ']).trim_matches(['"', '\'', '«', '»', '“', '”', ' ']).to_string();
    for lead in ["la imagen muestra ", "en la imagen se ve ", "en la imagen hay ", "la foto muestra ", "se ve "] {
        if s.get(..lead.len()).is_some_and(|p| p.eq_ignore_ascii_case(lead)) {
            s = s[lead.len()..].to_string();
            break;
        }
    }
    let s = s.trim();
    let s: String = s.chars().take(200).collect();
    let mut c = s.chars();
    let first = c.next()?;
    Some(first.to_uppercase().chain(c).collect())
}

/// Base64 estándar (con `=`): solo para mandar la imagen al servidor local.
pub fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        let cases = [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")];
        for (i, o) in cases {
            assert_eq!(base64(i.as_bytes()), o);
        }
        assert_eq!(base64(&[0xFF, 0xFE, 0x00]), "//4A");
    }

    #[test]
    fn caption_request_carries_image_and_settings() {
        let v = caption_request("m.gguf", b"foo", false);
        assert_eq!(v["model"], "m.gguf");
        assert_eq!(v["temperature"], 0);
        assert_eq!(v["max_tokens"], CAPTION_TOKENS);
        assert_eq!(v["chat_template_kwargs"]["enable_thinking"], false);
        let content = &v["messages"][0]["content"];
        assert_eq!(v["messages"][0]["role"], "user");
        assert_eq!(content[0]["type"], "image_url");
        assert_eq!(content[0]["image_url"]["url"], "data:image/jpeg;base64,Zm9v");
        assert_eq!(content[1]["text"], CAPTION_PROMPT);
    }

    #[test]
    fn captions_are_cleaned() {
        assert_eq!(clean_caption("  \"La imagen muestra un perro marrón en la playa.\"\nOtra línea").as_deref(), Some("Un perro marrón en la playa."));
        assert_eq!(clean_caption("- gato durmiendo sobre un sofá").as_deref(), Some("Gato durmiendo sobre un sofá"));
        assert_eq!(clean_caption("\n\n  ").as_deref(), None);
        assert_eq!(clean_caption(&"a".repeat(500)).map(|s| s.chars().count()), Some(200));
    }

    #[test]
    fn truncates_and_renormalizes() {
        let v = truncate_normalize(vec![3.0, 4.0, 12.0], 2);
        assert_eq!(v.len(), 2);
        assert!((v[0] - 0.6).abs() < 1e-6 && (v[1] - 0.8).abs() < 1e-6);
    }
}
