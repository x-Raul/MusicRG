//! Registro de errores: `%LOCALAPPDATA%\MusicRG\logs\rgtools.log`.
//!
//! En release no hay consola, así que sin esto un fallo no deja rastro. Solo
//! errores y arranques, nunca datos del usuario: ni canciones, ni búsquedas,
//! ni rutas de archivos, ni lo dictado. No sale del PC.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows::Win32::System::SystemInformation::GetLocalTime;

/// Al pasar de aquí, el registro pasa a `rgtools.old.log` y empieza otro.
const MAX_BYTES: u64 = 512 * 1024;

static WRITE: Mutex<()> = Mutex::new(());

pub fn dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("MusicRG").join("logs"))
}

/// Una línea en el registro (y en la consola, en desarrollo).
pub fn line(text: &str) {
    #[cfg(debug_assertions)]
    eprintln!("[musicrg] {text}");
    if cfg!(test) {
        return; // las pruebas no tocan el registro de verdad
    }
    // `try_lock`: si el pánico salta mientras se escribe, no se espera a uno mismo.
    let _one = WRITE.try_lock();
    if let Some(d) = dir() {
        let _ = append(&d, &format!("{} {text}", stamp()), MAX_BYTES);
    }
}

fn append(dir: &Path, text: &str, max: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join("rgtools.log");
    if std::fs::metadata(&file).is_ok_and(|m| m.len() >= max) {
        std::fs::rename(&file, dir.join("rgtools.old.log"))?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
    // De una vez y en una sola línea, aunque el error traiga saltos.
    f.write_all(format!("{}\n", text.replace(['\r', '\n'], " ")).as_bytes())
}

/// Hora local: `2026-12-24 16:49:03`.
fn stamp() -> String {
    // SAFETY: sin parámetros; devuelve la estructura por valor.
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Apunta la versión y, desde ahora, dónde ocurre cualquier pánico. Con
/// `panic = "abort"` el gancho se ejecuta igual, justo antes de cerrar.
pub fn init() {
    line(&format!("start v{}", env!("CARGO_PKG_VERSION")));
    std::panic::set_hook(Box::new(|info| {
        let at = info.location().map_or_else(|| "?".to_string(), |l| format!("{}:{}", l.file(), l.line()));
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        line(&format!("PANIC at {at} in {thread}: {}", safe(info.payload_as_str().unwrap_or(""))));
    }));
}

/// El mensaje de un pánico sin lo que pueda ser del usuario: los de `str`
/// citan el texto entre comillas invertidas, así que se corta en la primera.
fn safe(msg: &str) -> String {
    msg.split('`').next().unwrap_or("").chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::{append, safe};

    #[test]
    fn rotates_and_keeps_one_old_file() {
        let dir = std::env::temp_dir().join(format!("musicrg-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for t in ["one", "two\nlines", "three"] {
            assert!(append(&dir, t, 10).is_ok());
        }
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap_or_default();
        assert_eq!(read("rgtools.old.log"), "one\ntwo lines\n");
        assert_eq!(read("rgtools.log"), "three\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panic_text_never_quotes_user_data() {
        assert!(!safe("byte index 3 is not a char boundary; it is inside 'x' of `mi búsqueda`").contains("búsqueda"));
        assert_eq!(safe("sin comillas"), "sin comillas");
    }
}
