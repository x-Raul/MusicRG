//! Ciclo de vida del reproductor (el WebView2 con la web de música):
//! - Qué web abre: Apple Music (por defecto), Spotify, `YouTube Music`, una
//!   dirección propia o ninguna (Off: sin procesos de WebView2).
//! - "Free memory when idle": con la ventana cerrada y nada sonando durante
//!   los minutos elegidos, se destruye entero (WebView2 suelta sus procesos, unos
//!   100 MB) y MusicRG vuelve a ocupar lo mismo que al arrancar con Windows.
//!   Se vuelve a crear al abrirlo desde la bandeja. Con "Instant" (0 minutos)
//!   se destruye al cerrar la ventana, aunque esté sonando; con "Off", nunca.
//!
//! Un solo hilo (`rg-idle`) espera la cuenta atrás con una `Condvar`: sin
//! sondeo, y dormido del todo mientras no hay cuenta atrás.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};

use crate::lock::lock;
use crate::overlay::NowPlaying;
use crate::settings::{self, Player};

#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct Idle {
    hidden: bool,
    own_playing: bool,
    ext_playing: bool,
    /// Desde cuándo está cerrado y en silencio.
    since: Option<Instant>,
    /// Cuándo se descarga, si se cumplen las condiciones.
    deadline: Option<Instant>,
}

struct Watch {
    state: Mutex<Idle>,
    wake: Condvar,
    app: AppHandle,
}

static WATCH: OnceLock<Watch> = OnceLock::new();

/// Arranca la vigilancia (una vez, en el `setup`).
pub fn init(app: &AppHandle) {
    let watch = Watch { state: Mutex::new(Idle::default()), wake: Condvar::new(), app: app.clone() };
    if WATCH.set(watch).is_ok() {
        let _ = std::thread::Builder::new().name("rg-idle".into()).spawn(idle_loop);
    }
}

/// ¿Corre la cuenta atrás? Con "Off" (`None`), nunca; con "Instant" (cero)
/// basta con que esté cerrado.
fn counts(st: &Idle, after: Option<Duration>) -> bool {
    after.is_some_and(|d| st.hidden && (d.is_zero() || (!st.own_playing && !st.ext_playing)))
}

fn update(f: impl FnOnce(&mut Idle)) {
    let Some(w) = WATCH.get() else { return };
    let mut st = lock(&w.state);
    f(&mut st);
    let idle = counts(&st, idle_after());
    // La cuenta atrás sigue desde que empezó, aunque cambien los minutos.
    st.since = idle.then(|| st.since.unwrap_or_else(Instant::now));
    st.deadline = st.since.zip(idle_after()).map(|(t, d)| t + d);
    w.wake.notify_one();
}

/// La ventana del reproductor se escondió (`true`) o se mostró.
pub fn set_hidden(hidden: bool) {
    update(|s| s.hidden = hidden);
}

/// Lo que cuenta la propia MusicRG (página o su sesión multimedia).
pub fn set_own_playing(playing: bool) {
    update(|s| s.own_playing = playing);
}

/// Otra app sonando: no se descarga nada por si es el propio reproductor
/// con un servicio que no se identifica.
pub fn set_ext_playing(playing: bool) {
    update(|s| s.ext_playing = playing);
}

/// Cambiaron los minutos: se rehace la cuenta atrás.
pub fn minutes_changed() {
    update(|_| {});
}

#[cfg(debug_assertions)]
fn idle_after() -> Option<Duration> {
    // Solo en desarrollo: MUSICRG_IDLE_SECS=10 para probarlo sin esperar.
    std::env::var("MUSICRG_IDLE_SECS").ok().and_then(|s| s.parse().ok()).map_or_else(chosen, |s| Some(Duration::from_secs(s)))
}

#[cfg(not(debug_assertions))]
fn idle_after() -> Option<Duration> {
    chosen()
}

/// Cuánto espera cerrado y en silencio antes de descargar el reproductor;
/// `None`: no se descarga.
fn chosen() -> Option<Duration> {
    settings::free_after_minutes().map(|m| Duration::from_secs(u64::from(m) * 60))
}

fn idle_loop() {
    let Some(w) = WATCH.get() else { return };
    let mut st = lock(&w.state);
    loop {
        st = match st.deadline {
            None => w.wake.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    st.deadline = None;
                    st.since = None;
                    let app = w.app.clone();
                    let _ = w.app.run_on_main_thread(move || unload(&app));
                    st
                } else {
                    w.wake.wait_timeout(st, d - now).unwrap_or_else(std::sync::PoisonError::into_inner).0
                }
            }
        };
    }
}

/// Destruye el reproductor si sigue escondido. Hilo principal.
fn unload(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else { return };
    if win.is_visible().unwrap_or(true) {
        return;
    }
    #[cfg(debug_assertions)]
    eprintln!("[musicrg] player: unloaded after being idle");
    forget(app);
    let _ = win.destroy();
    if idle_after().is_some_and(|d| d.is_zero()) {
        // Pudo cerrarse sonando: la página ya no avisa de que paró.
        set_own_playing(false);
        app.state::<crate::tray::Header>().set_own(&NowPlaying::default());
        app.state::<crate::overlay::Overlay>().now_playing(NowPlaying::default());
    }
}

/// Lo que dependía de la página abierta deja de valer.
fn forget(app: &AppHandle) {
    crate::audio::BROWSER_PID.store(0, Ordering::Relaxed);
    lock(&app.state::<crate::tray::Pins>().state).live = false;
}

/// La dirección que abre el reproductor según los ajustes; `None` si el
/// reproductor está apagado (Off): entonces no se crea ningún WebView2.
pub fn url(app: &AppHandle) -> Option<String> {
    // Solo en desarrollo: MUSICRG_PLAYER_URL abre esa web sin tocar los
    // ajustes guardados (para probar el puente de medios con una página propia).
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("MUSICRG_PLAYER_URL") {
        return Some(u);
    }
    let prefs = crate::tray::current(app);
    let default = || Player::AppleMusic.url().unwrap_or_default().to_string();
    match (prefs.player, prefs.player.url()) {
        (Player::Off, _) => None,
        (_, Some(u)) => Some(u.to_string()),
        (_, None) => {
            Some(app.path().config_dir().ok().and_then(|d| settings::load_custom_url(&d)).unwrap_or_else(default))
        }
    }
}

/// ¿Está apagado el reproductor?
pub fn off(app: &AppHandle) -> bool {
    crate::tray::current(app).player == Player::Off
}

/// ¿Es Apple Music? Solo a esa web se le inyectan el tema y `shell.js` (y
/// solo ella puede llamar a los comandos de la app, ver `capabilities`).
pub fn is_apple(url: &str) -> bool {
    tauri::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some("music.apple.com"))
}

/// Qué se inyecta en la web del reproductor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Scripts {
    /// `media-bridge.js`: `window.__rg` (play/pausa, siguiente, seek) sin
    /// acceso a la app. Va en todas las webs.
    pub bridge: bool,
    /// `shell.js` y el tema: solo Apple Music (va después del puente y lo
    /// usa de respaldo).
    pub shell: bool,
}

pub fn scripts(url: &str) -> Scripts {
    Scripts { bridge: true, shell: is_apple(url) }
}

/// Cambió el servicio: si el reproductor existe, se rehace con la web nueva
/// (visible si lo estaba). Si no existe, la próxima vez ya abre la nueva.
pub fn reload(app: &AppHandle) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(win) = handle.get_webview_window("main") else { return };
        if BUSY.swap(true, Ordering::SeqCst) {
            return;
        }
        let visible = win.is_visible().unwrap_or(false);
        forget(&handle);
        let _ = win.destroy();
        // La ventana se va del todo un poco después: se espera fuera del
        // hilo principal y entonces se crea la nueva.
        std::thread::spawn(move || {
            for _ in 0..60 {
                if handle.get_webview_window("main").is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            BUSY.store(false, Ordering::SeqCst);
            crate::open_player(&handle, visible);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{counts, is_apple, scripts, Idle, Scripts};
    use std::time::Duration;

    #[test]
    fn instant_unloads_on_close_even_while_playing() {
        let st = |hidden, own_playing, ext_playing| Idle { hidden, own_playing, ext_playing, ..Idle::default() };
        let (instant, minutes) = (Some(Duration::ZERO), Some(Duration::from_secs(300)));
        assert!(counts(&st(true, true, true), instant));
        assert!(!counts(&st(false, false, false), instant), "abierto no se toca");
        assert!(!counts(&st(true, false, false), None), "con Off no se descarga");
        // Con minutos, solo cerrado y en silencio.
        assert!(counts(&st(true, false, false), minutes));
        assert!(!counts(&st(true, true, false), minutes) && !counts(&st(true, false, true), minutes));
    }

    const BRIDGE: &str = include_str!("../inject/media-bridge.js");
    const SHELL: &str = include_str!("../inject/shell.js");

    #[test]
    fn every_player_gets_the_bridge_and_only_apple_the_shell() {
        let apple = Scripts { bridge: true, shell: true };
        let other = Scripts { bridge: true, shell: false };
        assert_eq!(scripts("https://music.apple.com/es/browse"), apple);
        assert_eq!(scripts("https://music.youtube.com/"), other);
        assert_eq!(scripts("https://open.spotify.com/"), other);
        assert_eq!(scripts("https://example.com/radio"), other);
        assert_eq!(scripts("https://music.apple.com.evil.com/"), other);
    }

    #[test]
    fn the_bridge_never_talks_to_the_app() {
        // Va en webs de terceros: nada de la IPC de Tauri.
        assert!(!BRIDGE.contains("__TAURI"));
        assert!(!BRIDGE.contains("invoke"));
        for api in ["cmd(", "seek(", "hasBridge", "setActionHandler"] {
            assert!(BRIDGE.contains(api), "falta {api} en media-bridge.js");
        }
    }

    #[test]
    fn the_shell_mounts_on_top_of_the_bridge() {
        // El puente ya dejó `window.__rg`: `shell.js` no puede retirarse al verlo.
        assert!(!SHELL.contains("|| window.__rg) return"));
        assert!(SHELL.contains("__rgShell"));
    }

    #[test]
    fn only_apple_music_gets_the_shell() {
        assert!(is_apple("https://music.apple.com/"));
        assert!(is_apple("https://music.apple.com/es/browse"));
        assert!(!is_apple("http://music.apple.com/"));
        assert!(!is_apple("https://music.apple.com.evil.com/"));
        assert!(!is_apple("https://open.spotify.com/"));
    }
}
