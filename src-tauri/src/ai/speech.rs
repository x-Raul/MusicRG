//! Voz a texto para el buscador: se graba el micrófono mientras se mantiene
//! Av Pág y se transcribe con `whisper-server` (whisper.cpp), un proceso
//! hijo que solo vive mientras se usa, como `llama-server`.
//!
//! Diseño: `docs/superpowers/specs/2026-12-21-voice-search-design.md`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

use super::provider::AiError;
use super::server::Managed;
use super::{config, http};
use crate::audio::{Sample, EXTENSIBLE};

/// Lo que más se espera a Whisper por frase.
const TIMEOUT: Duration = Duration::from_secs(10);

/// `whisper-server`, listo para transcribir.
pub struct Voice {
    server: Arc<Managed>,
    language: String,
    /// Ya se habló en esta sesión: al abrir el buscador se precarga.
    used: AtomicBool,
}

/// La voz, si está encendida (ajustes, `ai.json`) y `whisper-server` y el
/// modelo están en disco. Se mira una vez por sesión.
pub fn voice() -> Option<Arc<Voice>> {
    static VOICE: OnceLock<Option<Arc<Voice>>> = OnceLock::new();
    if !super::enabled() {
        return None;
    }
    VOICE
        .get_or_init(|| {
            let cfg = config::load();
            let s = cfg.speech.filter(|_| cfg.enabled)?;
            if !s.exe.is_file() || !s.model.is_file() {
                return None;
            }
            let args = vec![
                "-m".to_string(),
                s.model.to_string_lossy().into_owned(),
                "-l".to_string(),
                s.language.clone(),
                "-t".to_string(),
                s.threads.to_string(),
            ];
            let server = Managed::new("whisper", s.exe, args, Duration::from_secs(cfg.idle_unload_secs), None);
            Some(Arc::new(Voice { server, language: s.language, used: AtomicBool::new(false) }))
        })
        .clone()
}

impl Voice {
    /// Se abrió el buscador: si ya se usó la voz, se carga sin esperar.
    pub fn window_opened(self: &Arc<Self>) {
        if !self.used.load(Ordering::Relaxed) || self.server.loaded() {
            return;
        }
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("rg-voice-warm".into()).spawn(move || {
            let _ = me.server.addr();
        });
    }

    /// Audio a 16 kHz mono → texto limpio. `None`: no se entendió nada.
    pub fn transcribe(&self, pcm16k: &[i16]) -> Result<Option<String>, AiError> {
        self.used.store(true, Ordering::Relaxed);
        if pcm16k.is_empty() {
            return Ok(None);
        }
        let addr = self.server.addr()?;
        let fields = [("language", self.language.as_str()), ("response_format", "json"), ("temperature", "0")];
        let v = http::post_multipart(&addr, "/inference", &fields, "voice.wav", &wav(pcm16k, RATE), TIMEOUT)?;
        self.server.touch();
        Ok(v["text"].as_str().and_then(clean))
    }
}

/// Lo grabado: muestras intercaladas, canales y frecuencia.
type Raw = (Vec<f32>, usize, u32);

/// Una grabación en marcha. Soltarla sin `finish` la cancela y libera el micrófono.
pub struct Recording {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<Raw, AiError>>>,
}

/// Empieza a grabar del micrófono predeterminado (como mucho `max`).
/// Falla enseguida si no hay micrófono.
pub fn record(max: Duration) -> Result<Recording, AiError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = sync_channel(1);
    let s = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("rg-voice-rec".into())
        // SAFETY: hilo nuevo y propio: `capture` inicia y cierra COM en él.
        .spawn(move || unsafe { capture(&s, max, &ready_tx) })
        .map_err(|e| AiError(format!("thread: {e}")))?;
    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(Recording { stop, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err(AiError("microphone did not start".into()))
        }
    }
}

impl Recording {
    /// Para y devuelve lo grabado a 16 kHz mono.
    pub fn finish(mut self) -> Result<Vec<i16>, AiError> {
        self.stop.store(true, Ordering::Relaxed);
        let t = self.thread.take().ok_or_else(|| AiError("no recording".into()))?;
        let (samples, channels, rate) = t.join().map_err(|_| AiError("recorder panicked".into()))??;
        Ok(to_16k_mono(&samples, channels, rate))
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            // Para en ≤ 10 ms: así el micrófono queda libre al volver.
            let _ = t.join();
        }
    }
}

fn win(e: &windows::core::Error) -> AiError {
    AiError(format!("microphone: {e}"))
}

/// # Safety
/// En un hilo propio: inicia COM en él y lo cierra al salir.
unsafe fn capture(stop: &AtomicBool, max: Duration, ready: &SyncSender<Result<(), AiError>>) -> Result<Raw, AiError> {
    if let Err(e) = CoInitializeEx(None, COINIT_MULTITHREADED).ok() {
        let _ = ready.send(Err(win(&e)));
        return Err(win(&e));
    }
    let out = (|| {
        let opened = open_mic();
        let (client, cap, sample, channels, rate) = match opened {
            Ok(v) => {
                let _ = ready.send(Ok(()));
                v
            }
            Err(e) => {
                let _ = ready.send(Err(AiError(e.0.clone())));
                return Err(e);
            }
        };
        let block = channels * sample.size();
        let mut samples = Vec::with_capacity(rate as usize * channels * 4);
        let t = Instant::now();
        while !stop.load(Ordering::Relaxed) && t.elapsed() < max {
            std::thread::sleep(Duration::from_millis(10));
            loop {
                let n = cap.GetNextPacketSize().map_err(|e| win(&e))?;
                if n == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&raw mut data, &raw mut frames, &raw mut flags, None, None).map_err(|e| win(&e))?;
                let frames_n = frames as usize;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned() != 0;
                if silent || data.is_null() {
                    samples.resize(samples.len() + frames_n * channels, 0.0);
                } else {
                    // SAFETY: WASAPI deja `frames` tramas de `block` bytes
                    // legibles en `data` hasta `ReleaseBuffer`; es `[u8]`, sin alineación.
                    let bytes = std::slice::from_raw_parts(data, frames_n * block);
                    samples.extend(bytes.chunks_exact(sample.size()).map(|b| sample.read(b)));
                }
                cap.ReleaseBuffer(frames).map_err(|e| win(&e))?;
            }
        }
        let _ = client.Stop();
        Ok((samples, channels, rate))
    })();
    CoUninitialize();
    out
}

/// El micrófono predeterminado, abierto y grabando con su formato de mezcla.
unsafe fn open_mic() -> Result<(IAudioClient, IAudioCaptureClient, Sample, usize, u32), AiError> {
    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| win(&e))?;
    let dev = en.GetDefaultAudioEndpoint(eCapture, eConsole).map_err(|e| win(&e))?;
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| win(&e))?;
    let pf = client.GetMixFormat().map_err(|e| win(&e))?;
    // `WAVEFORMATEX` es `packed`: se copia entero en vez de tomar referencias.
    let f = pf.read_unaligned();
    let sub = (f.wFormatTag == EXTENSIBLE).then(|| pf.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned().SubFormat.data1);
    let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, pf, None);
    CoTaskMemFree(Some(pf.cast_const().cast()));
    r.map_err(|e| win(&e))?;
    let sample = Sample::from_wave(f.wFormatTag, f.wBitsPerSample, sub).ok_or_else(|| AiError("microphone: unsupported format".into()))?;
    let cap: IAudioCaptureClient = client.GetService().map_err(|e| win(&e))?;
    client.Start().map_err(|e| win(&e))?;
    Ok((client, cap, sample, usize::from(f.nChannels.max(1)), f.nSamplesPerSec))
}

/// Frecuencia que espera Whisper.
pub const RATE: u32 = 16_000;

/// Un WAV PCM mono de 16 bits.
pub fn wav(pcm: &[i16], rate: u32) -> Vec<u8> {
    let data = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + pcm.len() * 2);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    for s in pcm {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

/// Muestras intercaladas a `rate` → mono a 16 kHz en i16 (remuestreo
/// lineal: para voz sobra).
pub fn to_16k_mono(samples: &[f32], channels: usize, rate: u32) -> Vec<i16> {
    let ch = channels.max(1);
    let mono: Vec<f32> = samples.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect();
    if mono.is_empty() || rate == 0 {
        return Vec::new();
    }
    let n = (mono.len() as u64 * u64::from(RATE) / u64::from(rate)) as usize;
    let step = f64::from(rate) / f64::from(RATE);
    (0..n)
        .map(|i| {
            let pos = i as f64 * step;
            let a = pos as usize;
            let t = (pos - a as f64) as f32;
            let x = mono[a.min(mono.len() - 1)] * (1.0 - t) + mono[(a + 1).min(mono.len() - 1)] * t;
            (x.clamp(-1.0, 1.0) * 32_767.0).round() as i16
        })
        .collect()
}

/// Lo que devuelve Whisper, limpio: sin espacios de más, sin el punto final
/// y en minúsculas. `None` si es silencio o ruido (`[BLANK_AUDIO]`, `(música)`...).
pub fn clean(text: &str) -> Option<String> {
    let t = text.trim();
    let wrapped = |a: char, b: char| t.starts_with(a) && t.ends_with(b);
    if wrapped('[', ']') || wrapped('(', ')') || !t.chars().any(char::is_alphanumeric) {
        return None;
    }
    let t = t.trim_end_matches(['.', '…']).trim();
    Some(t.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "micrófono y whisper-server reales"]
    #[allow(clippy::expect_used)]
    fn record_and_transcribe() {
        let v = voice().expect("voz configurada");
        let r = record(Duration::from_secs(15)).expect("micrófono");
        eprintln!("habla 3 s…");
        std::thread::sleep(Duration::from_secs(3));
        let pcm = r.finish().expect("grabación");
        assert!(pcm.len() > 40_000);
        eprintln!("{:?}", v.transcribe(&pcm));
    }

    #[test]
    fn wav_header() {
        let w = wav(&[0, 1, -1], 16_000);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(w[24..28], 16_000u32.to_le_bytes());
        assert_eq!(w[34..36], 16u16.to_le_bytes());
        assert_eq!(w.len(), 44 + 6);
    }

    #[test]
    fn resamples_48k_stereo() {
        let s: Vec<f32> = std::iter::repeat_n([0.5, 0.5], 48_000).flatten().collect();
        let out = to_16k_mono(&s, 2, 48_000);
        assert_eq!(out.len(), 16_000);
        assert!((i32::from(out[100]) - 16_384).abs() < 2);
    }

    #[test]
    fn clean_trims_and_lowercases() {
        assert_eq!(clean(" Abre Spotify."), Some("abre spotify".into()));
        assert_eq!(clean(" Abre Spotify.\n"), Some("abre spotify".into()));
    }

    #[test]
    fn clean_drops_noise() {
        for n in ["", "  ", "[BLANK_AUDIO]", "(música)", "[Music]", "...", "¿?"] {
            assert_eq!(clean(n), None, "{n:?}");
        }
    }
}
