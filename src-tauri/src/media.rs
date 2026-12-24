//! Lo que suena en otras apps (el navegador, Spotify, VLC...), leído de los
//! controles multimedia de Windows: la misma fuente que el panel de volumen.
//!
//! Todo por eventos: Windows avisa cuando cambia una sesión, su canción o su
//! estado (play/pausa) y entonces se vuelve a mirar. Sin sondeo. Con Apple
//! Music, la sesión de la propia MusicRG se ignora: esa ya la cuenta la
//! página (`shell.js`). Con otro servicio (Spotify, `YouTube Music`...) la
//! página no cuenta nada, así que su sesión se lee de aquí y se marca como
//! propia.
//!
//! La sesión del reproductor se registra con el AUMID genérico
//! `msedgewebview2.exe` (igual que cualquier otra app con WebView2, p.ej. la
//! búsqueda de Windows), así que se reconoce por los procesos: el audio que
//! sale del árbol de WebView2 de MusicRG (`audio::BROWSER_PID`) frente al de
//! otros árboles de WebView2 (ver `is_own_session`).

use std::cell::OnceCell;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

use crate::lock::lock;
use crate::overlay::{Action, NowPlaying};

/// Carátula de la canción actual: (clave, bytes de la imagen tal cual).
/// El widget la decodifica al tamaño que necesita (`art::decode_bytes`).
static THUMB: Mutex<Option<(String, Vec<u8>)>> = Mutex::new(None);
/// Las claves de carátula de este módulo empiezan así (en vez de "https://").
pub const ART_PREFIX: &str = "media:";

pub fn thumbnail(key: &str) -> Option<Vec<u8>> {
    match &*lock(&THUMB) {
        Some((k, bytes)) if k == key => Some(bytes.clone()),
        _ => None,
    }
}

/// ¿La página del reproductor cuenta ella misma lo que suena (Apple Music)?
/// Solo eso: los botones del reproductor van por su página (`window.__rg`,
/// el puente de medios) con cualquier servicio.
pub static OWN_FROM_PAGE: AtomicBool = AtomicBool::new(true);

/// Qué deja hacer la sesión que se enseña (para atenuar botones).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Caps {
    pub next: bool,
    /// Se puede mover la línea de tiempo.
    pub seek: bool,
}

impl Caps {
    fn bits(self) -> u8 {
        u8::from(self.next) | u8::from(self.seek) << 1
    }
    fn from_bits(b: u8) -> Self {
        Self { next: b & 1 != 0, seek: b & 2 != 0 }
    }
}

/// `Caps` de la sesión propia (con otro servicio que Apple) y de la de
/// otra app, tal como las dejó el último `evaluate`.
static OWN_CAPS: AtomicU8 = AtomicU8::new(0);
static EXT_CAPS: AtomicU8 = AtomicU8::new(0);

/// Lo que deja hacer lo que suena: el reproductor propio (`own`) u otra app.
/// Con Apple Music manda la página (MusicKit): siempre se puede.
pub fn caps(own: bool) -> Caps {
    if own && OWN_FROM_PAGE.load(Ordering::Relaxed) {
        return Caps { next: true, seek: true };
    }
    Caps::from_bits(if own { &OWN_CAPS } else { &EXT_CAPS }.load(Ordering::Relaxed))
}

/// Ejecuta JS en la página del reproductor (lo registra `main` al arrancar).
type PageEval = Box<dyn Fn(&str) + Send + Sync>;
static PAGE: OnceLock<PageEval> = OnceLock::new();

/// Registra cómo hablar con la página del reproductor (`win.eval`).
pub fn set_page(eval: impl Fn(&str) + Send + Sync + 'static) {
    let _ = PAGE.set(Box::new(eval));
}

/// La página del reproductor toma el acento de la app.
pub fn page_accent() {
    if let Some(eval) = PAGE.get() {
        let c = crate::settings::css_hex(crate::settings::accent());
        eval(&format!("window.__rg&&window.__rg.setAccent&&window.__rg.setAccent('{c}')"));
    }
}

/// Orden al puente de medios de la página: "toggle", "next" o "prev".
/// `false` si aún no hay cómo hablar con la página.
pub fn page_cmd(name: &str) -> bool {
    let Some(eval) = PAGE.get() else { return false };
    if matches!(name, "toggle" | "next" | "prev") {
        eval(&format!("window.__rg&&window.__rg.cmd('{name}')"));
    }
    true
}

/// Mueve el reproductor propio a `secs` por su página.
pub fn page_seek(secs: f64) -> bool {
    let Some(eval) = PAGE.get() else { return false };
    if secs.is_finite() && secs >= 0.0 {
        eval(&format!("window.__rg&&window.__rg.seek({secs:.3})"));
    }
    true
}

/// Lanza el hilo. `report` recibe cada cambio de lo que suena y si es de la
/// propia MusicRG (solo cuando la página no lo cuenta).
pub fn spawn(report: impl Fn(NowPlaying, bool) + Send + 'static) {
    let _ = std::thread::Builder::new().name("rg-media".into()).spawn(move || {
        // SAFETY: hilo nuevo y propio; COM queda iniciado para toda su vida.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if let Err(e) = run(&report) {
            log(&format!("media: {e}"));
        }
    });
}

#[cfg(debug_assertions)]
fn log(s: &str) {
    eprintln!("[musicrg] {s}");
}
#[cfg(not(debug_assertions))]
fn log(_: &str) {}

/// Suscripciones a una sesión, para quitarlas cuando cambia la lista.
struct Hook {
    session: Session,
    playback: i64,
    media: i64,
    timeline: i64,
}

fn run(report: &dyn Fn(NowPlaying, bool)) -> windows::core::Result<()> {
    let mgr = Manager::RequestAsync()?.join()?;
    let (tx, rx) = channel::<bool>(); // true = cambió la lista de sesiones

    let t = tx.clone();
    mgr.SessionsChanged(&TypedEventHandler::new(move |_, _| {
        let _ = t.send(true);
        Ok(())
    }))?;
    let t = tx.clone();
    mgr.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
        let _ = t.send(false);
        Ok(())
    }))?;

    let mut hooks: Vec<Hook> = Vec::new();
    let mut last = (NowPlaying::default(), false);
    let mut last_caps = (0, 0);
    let mut rehook = true;
    loop {
        if rehook {
            for h in hooks.drain(..) {
                let _ = h.session.RemovePlaybackInfoChanged(h.playback);
                let _ = h.session.RemoveMediaPropertiesChanged(h.media);
                let _ = h.session.RemoveTimelinePropertiesChanged(h.timeline);
            }
            if let Ok(list) = mgr.GetSessions() {
                for session in list {
                    let (a, b, c) = (tx.clone(), tx.clone(), tx.clone());
                    let playback = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                        let _ = a.send(false);
                        Ok(())
                    }));
                    let media = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                        let _ = b.send(false);
                        Ok(())
                    }));
                    // Al saltar a otro punto de la canción.
                    let timeline = session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                        let _ = c.send(false);
                        Ok(())
                    }));
                    if let (Ok(playback), Ok(media), Ok(timeline)) = (playback, media, timeline) {
                        hooks.push(Hook { session, playback, media, timeline });
                    }
                }
            }
        }
        let now = evaluate(&mgr).unwrap_or_default();
        let caps = (OWN_CAPS.load(Ordering::Relaxed), EXT_CAPS.load(Ordering::Relaxed));
        if now != last || caps != last_caps {
            last_caps = caps;
            log(&format!("media: playing={} own={} {:?} - {:?}", now.0.playing, now.1, now.0.title, now.0.artist));
            report(now.0.clone(), now.1);
            last = now;
        }
        rehook = wait(&rx)?;
    }
}

/// Espera al siguiente aviso y agrupa los que llegan seguidos (al cambiar de
/// canción Windows manda varios en pocos milisegundos).
fn wait(rx: &Receiver<bool>) -> windows::core::Result<bool> {
    let Ok(mut rehook) = rx.recv() else {
        return Err(windows::core::Error::empty());
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(r) => rehook |= r,
            Err(RecvTimeoutError::Timeout) => return Ok(rehook),
            Err(RecvTimeoutError::Disconnected) => return Err(windows::core::Error::empty()),
        }
    }
}

/// `ctx` se calcula una vez por vuelta (procesos y audio), solo si hace falta.
fn is_own(session: &Session, ctx: &OnceCell<OwnCtx>) -> bool {
    let id = session.SourceAppUserModelId().unwrap_or_default().to_string();
    let lower = id.to_lowercase();
    if lower.contains("musicrg") || !lower.contains("msedgewebview2") {
        return decide_own(&id, false, OwnCtx::default());
    }
    decide_own(&id, is_playing(session), *ctx.get_or_init(own_ctx))
}

/// Lo que se sabe de los procesos para reconocer el reproductor propio.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct OwnCtx {
    /// El reproductor (su WebView2) existe.
    pub player: bool,
    /// Sale audio del árbol de procesos de WebView2 de MusicRG.
    pub ours_audible: bool,
    /// Sale audio de otro `msedgewebview2.exe` (otra app con WebView2).
    pub others_audible: bool,
}

/// ¿Es del reproductor de MusicRG la sesión con este AUMID? WebView2 no usa
/// el AUMID de la app sino el genérico `msedgewebview2.exe` (comprobado en
/// A1), así que con ese se decide por el audio de los procesos: sonando,
/// es nuestra si suena nuestro árbol o si no suena ninguna otra app con
/// WebView2; en pausa, si ninguna otra app con WebView2 suena.
pub fn decide_own(aumid: &str, playing: bool, ctx: OwnCtx) -> bool {
    let id = aumid.to_lowercase();
    if id.contains("musicrg") {
        return true;
    }
    if !id.contains("msedgewebview2") || !ctx.player {
        return false;
    }
    if playing {
        ctx.ours_audible || !ctx.others_audible
    } else {
        !ctx.others_audible
    }
}

/// `decide_own` con lo que dicen los procesos ahora. Solo mira procesos
/// y audio si el AUMID es el genérico de WebView2.
pub fn is_own_session(aumid: &str, playing: bool) -> bool {
    let id = aumid.to_lowercase();
    if id.contains("musicrg") || !id.contains("msedgewebview2") {
        return decide_own(aumid, playing, OwnCtx::default());
    }
    decide_own(aumid, playing, own_ctx())
}

/// ¿`pid` es `root` o desciende de él? `parents`: (pid, pid del padre).
fn in_tree(pid: u32, root: u32, parents: &[(u32, u32)]) -> bool {
    if root == 0 || pid == 0 {
        return false;
    }
    let mut cur = pid;
    // Tope de saltos: los PID se reciclan y podría haber ciclos.
    for _ in 0..16 {
        if cur == root {
            return true;
        }
        match parents.iter().find(|(p, _)| *p == cur) {
            Some(&(_, parent)) if parent != 0 && parent != cur => cur = parent,
            _ => return false,
        }
    }
    false
}

/// Con las sesiones de audio activas (pid) y los procesos (pid, padre,
/// ¿es msedgewebview2.exe?), qué suena de qué árbol.
fn audible(browser: u32, active: &[u32], procs: &[(u32, u32, bool)]) -> OwnCtx {
    let parents: Vec<(u32, u32)> = procs.iter().map(|&(p, parent, _)| (p, parent)).collect();
    let webview = |pid: u32| procs.iter().any(|&(p, _, w)| p == pid && w);
    let ours_audible = active.iter().any(|&pid| in_tree(pid, browser, &parents));
    let others_audible = active.iter().any(|&pid| webview(pid) && !in_tree(pid, browser, &parents));
    OwnCtx { player: browser != 0, ours_audible, others_audible }
}

fn own_ctx() -> OwnCtx {
    let browser = crate::audio::BROWSER_PID.load(Ordering::Relaxed);
    if browser == 0 {
        return OwnCtx::default();
    }
    // SAFETY: COM ya está iniciado en los hilos que llaman (rg-media,
    // rg-media-cmd y el del mezclador); solo se leen listas.
    let (active, procs) = unsafe { (active_audio_pids(), processes()) };
    audible(browser, &active, &procs)
}

/// PID de las sesiones de audio activas en todas las salidas.
unsafe fn active_audio_pids() -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
        return out;
    };
    let Ok(devices) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
    for d in 0..devices.GetCount().unwrap_or(0) {
        let Ok(dev) = devices.Item(d) else { continue };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(list) = mgr.GetSessionEnumerator() else { continue };
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(ctl) = list.GetSession(i) else { continue };
            if ctl.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            if let Ok(pid) = windows::core::Interface::cast::<IAudioSessionControl2>(&ctl).and_then(|c| c.GetProcessId())
            {
                out.push(pid);
            }
        }
    }
    out
}

/// (pid, pid del padre, ¿es msedgewebview2.exe?) de todos los procesos.
unsafe fn processes() -> Vec<(u32, u32, bool)> {
    let mut out = Vec::new();
    let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
    let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut ok = Process32FirstW(snap, &raw mut e).is_ok();
    while ok {
        let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
        let name = String::from_utf16_lossy(&e.szExeFile[..len]);
        out.push((e.th32ProcessID, e.th32ParentProcessID, name.eq_ignore_ascii_case("msedgewebview2.exe")));
        ok = Process32NextW(snap, &raw mut e).is_ok();
    }
    let _ = CloseHandle(snap);
    out
}

/// Lo que deja hacer una sesión: siguiente si la app lo dice; la línea de
/// tiempo si hay duración y la app deja moverla (o, la propia, siempre:
/// el puente de la página mueve el `<video>/<audio>`).
fn session_caps(session: &Session, own: bool, dur: f64) -> Caps {
    let controls = session.GetPlaybackInfo().and_then(|i| i.Controls()).ok();
    let next = controls.as_ref().is_some_and(|c| c.IsNextEnabled().unwrap_or(false));
    let position = controls.as_ref().is_some_and(|c| c.IsPlaybackPositionEnabled().unwrap_or(false));
    Caps { next, seek: dur > 0.0 && (position || (own && PAGE.get().is_some())) }
}

fn is_playing(session: &Session) -> bool {
    session.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).is_ok_and(|s| s == Status::Playing)
}

/// La sesión que manda: la "actual" de Windows si está sonando; si no, la
/// primera que esté sonando. Si no suena nada, `playing: false`. El `bool`
/// dice si es la de MusicRG.
fn evaluate(mgr: &Manager) -> windows::core::Result<(NowPlaying, bool)> {
    let mut candidates: Vec<Session> = Vec::new();
    if let Ok(cur) = mgr.GetCurrentSession() {
        candidates.push(cur);
    }
    for s in mgr.GetSessions()? {
        candidates.push(s);
    }
    #[cfg(debug_assertions)]
    for s in &candidates {
        log(&format!(
            "media: session {:?} playing={}",
            s.SourceAppUserModelId().unwrap_or_default().to_string(),
            is_playing(s)
        ));
    }
    let skip_own = OWN_FROM_PAGE.load(Ordering::Relaxed);
    let ctx = OnceCell::new();
    let Some(session) = candidates.into_iter().find(|s| !(skip_own && is_own(s, &ctx)) && is_playing(s)) else {
        return Ok((NowPlaying::default(), false));
    };
    let own = is_own(&session, &ctx);
    let store = |caps: Caps| if own { &OWN_CAPS } else { &EXT_CAPS }.store(caps.bits(), Ordering::Relaxed);
    let props = session.TryGetMediaPropertiesAsync()?.join()?;
    let title = props.Title().map_or_default(|s| s.to_string());
    let mut artist = props.Artist().map_or_default(|s| s.to_string());
    if artist.is_empty() {
        artist = props.AlbumArtist().map_or_default(|s| s.to_string());
    }
    if title.is_empty() {
        return Ok((NowPlaying::default(), false));
    }
    let app = session.SourceAppUserModelId().unwrap_or_default();
    let key = format!("{ART_PREFIX}{app}|{title}|{artist}");
    let art = if thumbnail(&key).is_some() {
        key
    } else {
        match props.Thumbnail().ok().and_then(|t| read_all(&t.OpenReadAsync().ok()?.join().ok()?)) {
            Some(bytes) => {
                *lock(&THUMB) = Some((key.clone(), bytes));
                key
            }
            None => String::new(),
        }
    };
    let (pos, dur) = timeline(&session);
    store(session_caps(&session, own, dur));
    Ok((NowPlaying { playing: true, title: clip(&title), artist: clip(&artist), art, pos, dur }, own))
}

/// Posición y duración (s) según la sesión; (0, 0) si no las da. La
/// posición es la del último aviso de la app, así que se le suma lo que
/// lleva sonando desde entonces.
fn timeline(session: &Session) -> (f64, f64) {
    let Ok(t) = session.GetTimelineProperties() else { return (0.0, 0.0) };
    let ticks = |r: windows::core::Result<windows::Foundation::TimeSpan>| r.map_or(0, |d| d.Duration);
    let start = ticks(t.StartTime());
    let dur = (ticks(t.EndTime()) - start) as f64 / 1e7;
    if dur < 1.0 {
        return (0.0, 0.0);
    }
    let mut pos = (ticks(t.Position()) - start) as f64 / 1e7;
    if is_playing(session) {
        if let Ok(at) = t.LastUpdatedTime() {
            // FILETIME: centenas de ns desde 1601, como `UniversalTime`.
            let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            let now = (unix.as_nanos() / 100) as i64 + 116_444_736_000_000_000;
            let age = (now - at.UniversalTime) as f64 / 1e7;
            if (0.0..86_400.0).contains(&age) {
                pos += age;
            }
        }
    }
    (pos.clamp(0.0, dur), dur)
}

/// Orden a una sesión de los controles multimedia de Windows.
#[derive(Clone, Copy, Debug)]
enum Order {
    Toggle,
    Next,
    /// Segundos desde el principio de la canción.
    Seek(f64),
}

/// Botones del widget para otra app (o para MusicRG con otro servicio):
/// van a su sesión de los controles multimedia de Windows. `own` elige la
/// sesión de MusicRG o la de otra app; se prefiere la que está sonando.
pub fn control(action: Action, own: bool) {
    match action {
        Action::Next => send(Order::Next, own),
        Action::Toggle => send(Order::Toggle, own),
        Action::Open | Action::Style(_) => {}
    }
}

/// Mueve lo que suena a `secs` (la línea de tiempo del widget). El
/// reproductor propio, por su página (Apple Music no atiende el seek de
/// Windows); otra app, por su sesión.
pub fn seek(secs: f64, own: bool) {
    #[cfg(debug_assertions)]
    log(&format!("media: seek {secs:.1}s own={own}"));
    if own && page_seek(secs) {
        return;
    }
    send(Order::Seek(secs), own);
}

fn send(order: Order, own: bool) {
    let _ = std::thread::Builder::new().name("rg-media-cmd".into()).spawn(move || {
        // SAFETY: hilo nuevo y propio; COM queda iniciado para toda su vida (corta).
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let run = || -> windows::core::Result<()> {
            let mgr = Manager::RequestAsync()?.join()?;
            let mut list: Vec<Session> = Vec::new();
            if let Ok(cur) = mgr.GetCurrentSession() {
                list.push(cur);
            }
            list.extend(mgr.GetSessions()?);
            let ctx = OnceCell::new();
            let mine = |s: &&Session| is_own(s, &ctx) == own;
            let Some(s) = list.iter().filter(mine).find(|s| is_playing(s)).or_else(|| list.iter().find(mine)) else {
                log(&format!("media: {order:?} own={own}: no session"));
                return Ok(());
            };
            let ok = match order {
                Order::Next => s.TrySkipNextAsync()?.join(),
                Order::Toggle => s.TryTogglePlayPauseAsync()?.join(),
                Order::Seek(secs) => {
                    // La posición es absoluta: desde `StartTime` (0 en Chromium).
                    let start = s.GetTimelineProperties().and_then(|t| t.StartTime()).map_or(0, |t| t.Duration);
                    s.TryChangePlaybackPositionAsync(start + (secs * 1e7) as i64)?.join()
                }
            };
            log(&format!("media: {order:?} own={own} -> {ok:?}"));
            Ok(())
        };
        if let Err(e) = run() {
            log(&format!("media: control {e}"));
        }
    });
}

pub(crate) fn read_all(stream: &windows::Storage::Streams::IRandomAccessStreamWithContentType) -> Option<Vec<u8>> {
    let size = stream.Size().ok()?;
    if size == 0 || size > 8 * 1024 * 1024 {
        return None;
    }
    let reader = DataReader::CreateDataReader(stream).ok()?;
    let n = reader.LoadAsync(size as u32).ok()?.join().ok()?;
    let mut buf = vec![0u8; n as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

fn clip(s: &str) -> String {
    s.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::{audible, decide_own, in_tree, Caps, Manager, OwnCtx, Session};

    const WV: &str = "msedgewebview2.exe";

    #[test]
    fn webview2_of_another_app_is_not_ours() {
        // El reproductor no existe: ningún WebView2 es nuestro.
        assert!(!decide_own(WV, true, OwnCtx::default()));
        let only_others = OwnCtx { player: true, ours_audible: false, others_audible: true };
        assert!(!decide_own(WV, true, only_others));
        assert!(!decide_own(WV, false, only_others));
    }

    #[test]
    fn webview2_session_is_ours_when_our_tree_sounds() {
        let ours = OwnCtx { player: true, ours_audible: true, others_audible: false };
        assert!(decide_own(WV, true, ours));
        // Los dos suenan: la sesión que suena puede ser la nuestra.
        let both = OwnCtx { player: true, ours_audible: true, others_audible: true };
        assert!(decide_own(WV, true, both));
        // Recién empieza a sonar (aún sin audio) y nadie más suena.
        let quiet = OwnCtx { player: true, ours_audible: false, others_audible: false };
        assert!(decide_own(WV, true, quiet));
        // En pausa y sin otro WebView2 sonando.
        assert!(decide_own(WV, false, quiet));
        assert!(decide_own(r"C:\Program Files\EdgeWebView\Application\msedgewebview2.exe", true, ours));
    }

    #[test]
    fn other_apps_and_our_own_id() {
        let ours = OwnCtx { player: true, ours_audible: true, others_audible: false };
        assert!(!decide_own("Brave", true, ours));
        assert!(!decide_own("Spotify.exe", true, ours));
        assert!(!decide_own("Chrome", true, ours));
        assert!(decide_own("com.xraul.musicrg", false, OwnCtx::default()));
        assert!(decide_own(r"C:\Program Files\MusicRG\musicrg.exe", true, OwnCtx::default()));
    }

    #[test]
    fn process_trees() {
        // 10 = musicrg, 20 = su WebView2, 21/22 = hijos; 30 = SearchHost, 40 = su WebView2, 41 = hijo.
        let parents = [(10, 1), (20, 10), (21, 20), (22, 20), (30, 1), (40, 30), (41, 40)];
        assert!(in_tree(20, 20, &parents));
        assert!(in_tree(22, 20, &parents));
        assert!(!in_tree(41, 20, &parents));
        assert!(!in_tree(10, 20, &parents));
        assert!(!in_tree(21, 0, &parents));
        // Ciclo (PID reciclado): termina.
        assert!(!in_tree(5, 20, &[(5, 6), (6, 5)]));
    }

    #[test]
    fn who_is_audible() {
        let procs = [(10, 1, false), (20, 10, true), (22, 20, true), (40, 30, true), (41, 40, true), (50, 1, false)];
        assert_eq!(
            audible(20, &[22], &procs),
            OwnCtx { player: true, ours_audible: true, others_audible: false }
        );
        assert_eq!(
            audible(20, &[41, 50], &procs),
            OwnCtx { player: true, ours_audible: false, others_audible: true }
        );
        assert_eq!(audible(0, &[41], &procs), OwnCtx { player: false, ours_audible: false, others_audible: true });
    }

    #[test]
    fn caps_round_trip() {
        for next in [false, true] {
            for seek in [false, true] {
                let c = Caps { next, seek };
                assert_eq!(Caps::from_bits(c.bits()), c);
            }
        }
    }

    fn describe(s: &Session) -> String {
        let id = s.SourceAppUserModelId().unwrap_or_default().to_string();
        let info = s.GetPlaybackInfo().ok();
        let status = info.as_ref().and_then(|i| i.PlaybackStatus().ok()).map(|st| st.0);
        let c = info.as_ref().and_then(|i| i.Controls().ok());
        let flag = |f: &dyn Fn(&windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackControls) -> windows::core::Result<bool>| {
            c.as_ref().and_then(|c| f(c).ok()).unwrap_or(false)
        };
        let (next, prev, toggle, seek) = (
            flag(&|c| c.IsNextEnabled()),
            flag(&|c| c.IsPreviousEnabled()),
            flag(&|c| c.IsPlayPauseToggleEnabled()),
            flag(&|c| c.IsPlaybackPositionEnabled()),
        );
        let (start, end, pos) = s.GetTimelineProperties().map_or((0, 0, 0), |t| {
            let ticks = |r: windows::core::Result<windows::Foundation::TimeSpan>| r.map_or(0, |d| d.Duration);
            (ticks(t.StartTime()), ticks(t.EndTime()), ticks(t.Position()))
        });
        let title = s
            .TryGetMediaPropertiesAsync()
            .and_then(|op| op.join())
            .and_then(|p| p.Title())
            .map_or_else(|_| String::new(), |t| t.to_string());
        format!(
            "aumid={id:?} title={title:?} status={status:?} next={next} prev={prev} toggle={toggle} \
             seek={seek} start={:.1}s end={:.1}s pos={:.1}s",
            start as f64 / 1e7,
            end as f64 / 1e7,
            pos as f64 / 1e7
        )
    }

    /// A1: qué expone cada sesión de los controles multimedia de Windows.
    /// `cargo test media::tests::list_smtc_sessions -- --ignored --nocapture`
    #[test]
    #[ignore = "lee las sesiones multimedia reales del equipo"]
    fn list_smtc_sessions() {
        let Ok(mgr) = Manager::RequestAsync().and_then(|op| op.join()) else { panic!("sin gestor de sesiones") };
        if let Ok(cur) = mgr.GetCurrentSession() {
            println!("current: {}", describe(&cur));
        }
        for s in mgr.GetSessions().into_iter().flatten() {
            println!("session: {}", describe(&s));
        }
    }

    /// A1: manda una orden por los controles de Windows a la sesión cuyo
    /// AUMID contiene `RG_SMTC_AUMID` y dice qué cambió. `RG_SMTC_CMD`:
    /// `next`, `toggle` o `seek:<segundos>`.
    #[test]
    #[ignore = "manda órdenes a una sesión multimedia real"]
    fn send_smtc_command() {
        let want = std::env::var("RG_SMTC_AUMID").unwrap_or_default().to_lowercase();
        let cmd = std::env::var("RG_SMTC_CMD").unwrap_or_else(|_| "next".into());
        let Ok(mgr) = Manager::RequestAsync().and_then(|op| op.join()) else { panic!("sin gestor de sesiones") };
        let found = mgr.GetSessions().into_iter().flatten().find(|s| {
            s.SourceAppUserModelId().is_ok_and(|id| id.to_string().to_lowercase().contains(&want))
        });
        let Some(s) = found else { panic!("ninguna sesión con {want:?}") };
        println!("antes:   {}", describe(&s));
        let ok = match cmd.split_once(':') {
            Some(("seek", secs)) => {
                let secs: f64 = secs.parse().unwrap_or(0.0);
                s.TryChangePlaybackPositionAsync((secs * 1e7) as i64).and_then(|op| op.join())
            }
            _ if cmd == "toggle" => s.TryTogglePlayPauseAsync().and_then(|op| op.join()),
            _ => s.TrySkipNextAsync().and_then(|op| op.join()),
        };
        println!("orden {cmd}: {ok:?}");
        std::thread::sleep(std::time::Duration::from_millis(1500));
        println!("después: {}", describe(&s));
    }
}
