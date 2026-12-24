//! Lo que suena, para la tarjeta de arriba del mezclador: título, artista,
//! carátula, posición y controles, de los controles multimedia de Windows
//! (la misma fuente que el panel de volumen). Vale para MusicRG y para
//! cualquier otra app (Spotify, el navegador...).
//!
//! Solo existe mientras el mezclador está abierto, en su hilo. Windows avisa
//! de cada cambio (canción, play/pausa, posición, sesión actual) y el aviso
//! solo deja un mensaje en la ventana; la relectura se hace allí.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::HSTRING;
use windows::ApplicationModel::AppInfo;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Media::MediaPlaybackAutoRepeatMode as Repeat;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Cambió algo de lo que suena.
pub const WM_MEDIA: u32 = WM_APP + 13;

/// Unidades de los tiempos de `WinRT`: 100 ns.
const TICKS: f64 = 10_000_000.0;

/// Modo de repetición, en el orden en que se recorre al pulsar.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Loop {
    #[default]
    Off,
    All,
    One,
}

impl Loop {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

/// Lo que enseña la tarjeta.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Default, Debug)]
pub struct Now {
    /// Nombre de la app que suena ("Spotify", "MusicRG"...).
    pub app: String,
    pub title: String,
    pub artist: String,
    /// Identifica la carátula: cambia con la canción.
    pub art_key: String,
    pub playing: bool,
    /// Segundos.
    pub position: f64,
    pub duration: f64,
    /// Cuándo valía `position` (para avanzar sola mientras suena).
    pub at: Option<Instant>,
    pub can_prev: bool,
    pub can_next: bool,
    pub can_play: bool,
    pub can_seek: bool,
    /// Inicio de la línea de tiempo (segundos): `TryChangePlaybackPositionAsync`
    /// pide la posición absoluta, no desde cero.
    pub start: f64,
    /// La sesión es la del reproductor de MusicRG (su WebView2).
    pub own: bool,
    /// `None` si la app no deja cambiarlo.
    pub shuffle: Option<bool>,
    pub repeat: Option<Loop>,
}

impl Now {
    /// Posición ahora (segundos), contando lo que ha sonado desde el aviso.
    pub fn position_now(&self) -> f64 {
        let run = match (self.playing, self.at) {
            (true, Some(at)) => at.elapsed().as_secs_f64(),
            _ => 0.0,
        };
        let p = self.position + run;
        if self.duration > 0.0 {
            p.clamp(0.0, self.duration)
        } else {
            p.max(0.0)
        }
    }
}

/// "3:07", "1:02:03".
pub fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Ventana del mezclador abierto (0 si no hay): ahí avisa `page_time`.
static OPEN: AtomicIsize = AtomicIsize::new(0);

/// Lo último que contó la página del reproductor (Apple Music) de su línea
/// de tiempo. La sesión de Windows del reproductor no sirve para eso: el
/// `<audio>` de `MusicKit` es un `MediaSource` y su "duración" es lo que lleva
/// cargado (crece durante la canción, sigue la de la anterior al cambiar o
/// es 0 hasta que carga).
struct PageTime {
    title: String,
    pos: f64,
    dur: f64,
    at: Instant,
}
static PAGE_TIME: Mutex<Option<PageTime>> = Mutex::new(None);

/// La página avisó (`now_playing`): guarda su posición y duración y, si el
/// mezclador está abierto, que vuelva a leer.
pub fn page_time(title: &str, pos: f64, dur: f64) {
    *crate::lock::lock(&PAGE_TIME) = Some(PageTime { title: title.to_owned(), pos, dur, at: Instant::now() });
    let h = OPEN.load(Ordering::Relaxed);
    if h != 0 {
        post(h);
    }
}

/// Con Apple Music, la línea de tiempo del reproductor la da su página (si
/// habla de la misma canción y sabe la duración).
fn apply_page_time(now: &mut Now) {
    if !(now.own && crate::media::OWN_FROM_PAGE.load(Ordering::Relaxed)) {
        return;
    }
    if let Some(p) = &*crate::lock::lock(&PAGE_TIME) {
        if p.dur > 0.0 && p.title.trim() == now.title.trim() {
            now.duration = p.dur;
            now.position = p.pos.clamp(0.0, p.dur);
            now.start = 0.0;
            now.at = Some(p.at);
        }
    }
}

/// Lo que se tolera que la sesión que se enseña deje de sonar (cambio de
/// canción) antes de pasar a otra que suene.
const STICKY: Duration = Duration::from_secs(3);

struct Hook {
    session: Session,
    tokens: [i64; 3],
}

pub struct Media {
    hwnd: isize,
    mgr: Manager,
    tokens: [i64; 2],
    hook: Option<Hook>,
    session: Option<Session>,
    /// Cuándo sonaba por última vez la sesión que se enseña.
    heard: Option<Instant>,
    pub now: Now,
    /// Carátula de `now.art_key` (bytes de la imagen tal cual).
    pub art: Option<Vec<u8>>,
}

fn post(hwnd: isize) {
    // SAFETY: sin punteros; si la ventana ya no existe solo falla.
    let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_MEDIA, WPARAM(0), LPARAM(0)) };
}

impl Media {
    /// COM (MTA) iniciado en el hilo que llama.
    pub fn new(hwnd: HWND) -> Option<Self> {
        let h = hwnd.0 as isize;
        let mgr = Manager::RequestAsync().ok()?.join().ok()?;
        let a = mgr
            .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                post(h);
                Ok(())
            }))
            .ok()?;
        let b = mgr
            .SessionsChanged(&TypedEventHandler::new(move |_, _| {
                post(h);
                Ok(())
            }))
            .unwrap_or_default();
        let mut m = Self {
            hwnd: h,
            mgr,
            tokens: [a, b],
            hook: None,
            session: None,
            heard: None,
            now: Now::default(),
            art: None,
        };
        OPEN.store(h, Ordering::Relaxed);
        m.refresh();
        Some(m)
    }

    /// Elige la sesión que manda y la vuelve a leer.
    pub fn refresh(&mut self) {
        let session = self.pick();
        let same = match (&session, &self.hook) {
            (Some(s), Some(h)) => s == &h.session,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.unhook();
            if let Some(s) = &session {
                self.hook = hook(s, self.hwnd);
            }
        }
        if !same || session.as_ref().is_some_and(playing) {
            self.heard = session.as_ref().filter(|s| playing(s)).map(|_| Instant::now());
        }
        self.session = session;
        self.now = self.session.as_ref().map_or_default(read);
        apply_page_time(&mut self.now);
        // La carátula se vuelve a leer siempre: el navegador cambia primero
        // el título y la imagen llega después (o sigue la de la canción
        // anterior un momento). La clave lleva su huella, así que el
        // mezclador la vuelve a convertir solo si cambió.
        self.art = self.session.as_ref().and_then(thumbnail);
        self.now.art_key = art_key(&self.now.art_key, self.art.as_deref());
    }

    /// La que se enseña mientras suene (o acabe de sonar: entre canción y
    /// canción se para un momento); si no, la "actual" de Windows si suena;
    /// si no, la primera que suene; si nada suena, la que se enseñaba o la
    /// actual (en pausa). Así un vídeo que se reproduce solo un momento en
    /// el navegador no le quita el sitio a la música.
    fn pick(&self) -> Option<Session> {
        // La sesión que se enseña se guarda tal cual: Windows da objetos
        // distintos para la misma sesión en `GetCurrentSession` y en
        // `GetSessions` (no se pueden comparar). Si ya se cerró, no responde.
        let shown = self.session.as_ref().filter(|s| s.GetPlaybackInfo().is_ok());
        let recent = self.heard.is_some_and(|t| t.elapsed() < STICKY);
        if let Some(s) = shown.filter(|s| recent || playing(s)) {
            return Some(s.clone());
        }
        let current = self.mgr.GetCurrentSession().ok();
        if current.as_ref().is_some_and(playing) {
            return current;
        }
        let all: Vec<Session> = self.mgr.GetSessions().map_or_default(|l| l.into_iter().collect());
        all.iter().find(|s| playing(s)).cloned().or_else(|| shown.cloned()).or(current).or_else(|| all.into_iter().next())
    }

    fn unhook(&mut self) {
        if let Some(h) = self.hook.take() {
            let _ = h.session.RemovePlaybackInfoChanged(h.tokens[0]);
            let _ = h.session.RemoveMediaPropertiesChanged(h.tokens[1]);
            let _ = h.session.RemoveTimelinePropertiesChanged(h.tokens[2]);
        }
    }

    // Órdenes: se lanzan y no se espera la respuesta (llega por aviso). Las
    // del reproductor propio van por su página (el puente de medios,
    // `window.__rg`): Apple Music no atiende todas las de Windows.

    pub fn toggle(&self) {
        if self.now.own && crate::media::page_cmd("toggle") {
            return;
        }
        if let Some(s) = &self.session {
            let _ = s.TryTogglePlayPauseAsync();
        }
    }

    pub fn next(&self) {
        if !self.now.can_next {
            return;
        }
        if self.now.own && crate::media::page_cmd("next") {
            return;
        }
        if let Some(s) = &self.session {
            let _ = s.TrySkipNextAsync();
        }
    }

    pub fn prev(&self) {
        if !self.now.can_prev {
            return;
        }
        if self.now.own && crate::media::page_cmd("prev") {
            return;
        }
        if let Some(s) = &self.session {
            let _ = s.TrySkipPreviousAsync();
        }
    }

    pub fn shuffle(&self) {
        if let (Some(s), Some(on)) = (&self.session, self.now.shuffle) {
            let _ = s.TryChangeShuffleActiveAsync(!on);
        }
    }

    pub fn repeat(&self) {
        if let (Some(s), Some(r)) = (&self.session, self.now.repeat) {
            let mode = match r.next() {
                Loop::Off => Repeat::None,
                Loop::All => Repeat::List,
                Loop::One => Repeat::Track,
            };
            let _ = s.TryChangeAutoRepeatModeAsync(mode);
        }
    }

    /// Salta a la fracción `f` (0-1) de la canción. Devuelve los segundos
    /// pedidos, o `None` si la app no deja moverse.
    ///
    /// El reproductor propio se mueve por su página (`media::page_seek`, o el
    /// `seek_player` del mezclador si aún no hay): Apple Music no atiende el
    /// seek de Windows. Otra app, por su sesión, en posición absoluta
    /// (`start + secs`; Chromium pone `start` = 0).
    pub fn seek(&mut self, f: f64) -> Option<f64> {
        let s = self.session.as_ref()?;
        if !(self.now.can_seek || self.now.own) || self.now.duration <= 0.0 {
            return None;
        }
        let secs = self.now.duration * f.clamp(0.0, 1.0);
        if !(self.now.own && crate::media::page_seek(secs)) {
            let _ = s.TryChangePlaybackPositionAsync(((self.now.start + secs) * TICKS) as i64);
        }
        // Se ve ya en su sitio, sin esperar al aviso.
        self.now.position = secs;
        self.now.at = Some(Instant::now());
        Some(secs)
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = OPEN.compare_exchange(self.hwnd, 0, Ordering::Relaxed, Ordering::Relaxed);
        self.unhook();
        let _ = self.mgr.RemoveCurrentSessionChanged(self.tokens[0]);
        let _ = self.mgr.RemoveSessionsChanged(self.tokens[1]);
    }
}

fn playing(s: &Session) -> bool {
    s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).is_ok_and(|st| st == Status::Playing)
}

fn hook(s: &Session, hwnd: isize) -> Option<Hook> {
    let a = s
        .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            post(hwnd);
            Ok(())
        }))
        .ok()?;
    let b = s
        .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
            post(hwnd);
            Ok(())
        }))
        .ok()?;
    let c = s
        .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
            post(hwnd);
            Ok(())
        }))
        .ok()?;
    Some(Hook { session: s.clone(), tokens: [a, b, c] })
}

/// Nombre visible de la app de una sesión (`own`: es la del reproductor).
fn app_name(aumid: &str, own: bool) -> String {
    if own {
        return "RG".into();
    }
    if let Ok(name) = AppInfo::GetFromAppUserModelId(&HSTRING::from(aumid))
        .and_then(|a| a.DisplayInfo())
        .and_then(|d| d.DisplayName())
    {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    fallback_name(aumid)
}

/// "C:\...\Spotify.exe" o "Spotify.exe" → "Spotify"; "Editor!App" → "Editor".
fn fallback_name(aumid: &str) -> String {
    let last = aumid.rsplit(['\\', '/']).next().unwrap_or(aumid);
    let last = last.split('!').next().unwrap_or(last);
    let stem = last.strip_suffix(".exe").or_else(|| last.strip_suffix(".EXE")).unwrap_or(last);
    let mut c = stem.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

fn read(s: &Session) -> Now {
    let aumid = s.SourceAppUserModelId().unwrap_or_default().to_string();
    // WebView2 se registra como `msedgewebview2.exe`, igual que otras apps con
    // WebView2: `media` decide por los procesos que suenan.
    let own = crate::media::is_own_session(&aumid, playing(s));
    let mut now = Now { app: app_name(&aumid, own), own, ..Now::default() };
    if let Ok(p) = s.TryGetMediaPropertiesAsync().and_then(|op| op.join()) {
        now.title = p.Title().map_or_default(|t| t.to_string());
        now.artist = p.Artist().map_or_default(|t| t.to_string());
        if now.artist.is_empty() {
            now.artist = p.AlbumArtist().map_or_default(|t| t.to_string());
        }
    }
    now.art_key = format!("{aumid}|{}|{}", now.title, now.artist);
    if let Ok(info) = s.GetPlaybackInfo() {
        now.playing = info.PlaybackStatus().is_ok_and(|st| st == Status::Playing);
        if let Ok(c) = info.Controls() {
            now.can_prev = c.IsPreviousEnabled().unwrap_or(false);
            now.can_next = c.IsNextEnabled().unwrap_or(false);
            now.can_play = c.IsPlayPauseToggleEnabled().unwrap_or(false)
                || c.IsPlayEnabled().unwrap_or(false)
                || c.IsPauseEnabled().unwrap_or(false);
            now.can_seek = c.IsPlaybackPositionEnabled().unwrap_or(false);
            if c.IsShuffleEnabled().unwrap_or(false) {
                now.shuffle = Some(info.IsShuffleActive().and_then(|r| r.Value()).unwrap_or(false));
            }
            if c.IsRepeatEnabled().unwrap_or(false) {
                now.repeat = Some(match info.AutoRepeatMode().and_then(|r| r.Value()) {
                    Ok(Repeat::List) => Loop::All,
                    Ok(Repeat::Track) => Loop::One,
                    _ => Loop::Off,
                });
            }
        }
    }
    if let Ok(t) = s.GetTimelineProperties() {
        let start = t.StartTime().map_or(0, |v| v.Duration);
        let end = t.EndTime().map_or(0, |v| v.Duration);
        let pos = t.Position().map_or(0, |v| v.Duration);
        now.duration = (end - start).max(0) as f64 / TICKS;
        now.position = (pos - start).max(0) as f64 / TICKS;
        now.start = start as f64 / TICKS;
        // La posición valía en `LastUpdatedTime`: lo que ha pasado desde
        // entonces se suma mientras suena.
        let since = t.LastUpdatedTime().ok().map_or(0.0, |d| (now_ticks() - d.UniversalTime).max(0) as f64 / TICKS);
        let since = if now.playing && since < 6.0 * 3600.0 { since } else { 0.0 };
        now.at = Instant::now().checked_sub(std::time::Duration::from_secs_f64(since));
    }
    // El reproductor propio se mueve por su página (el puente de medios),
    // aunque su sesión no lo diga.
    now.can_seek |= now.own && now.duration > 0.0;
    // Con Apple Music manda MusicKit (por la página): siempre se puede.
    if now.own && crate::media::OWN_FROM_PAGE.load(std::sync::atomic::Ordering::Relaxed) {
        now.can_prev = true;
        now.can_next = true;
        now.can_play = true;
    }
    now
}

/// Ahora, en el reloj de `WinRT` (100 ns desde 1601, UTC).
fn now_ticks() -> i64 {
    // SAFETY: sin argumentos; siempre válida.
    let ft = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (i64::from(ft.dwHighDateTime) << 32) | i64::from(ft.dwLowDateTime)
}

/// Clave de la carátula: la de la canción más una huella de la imagen.
fn art_key(song: &str, art: Option<&[u8]>) -> String {
    use std::hash::{Hash, Hasher};
    let Some(bytes) = art else { return format!("{song}|-") };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    format!("{song}|{:016x}", h.finish())
}

fn thumbnail(s: &Session) -> Option<Vec<u8>> {
    let p = s.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
    let stream = p.Thumbnail().ok()?.OpenReadAsync().ok()?.join().ok()?;
    crate::media::read_all(&stream)
}

#[cfg(test)]
mod tests {
    use super::{apply_page_time, art_key, clock, fallback_name, page_time, Loop, Now};

    #[test]
    fn art_key_changes_with_the_image() {
        let none = art_key("a|T|A", None);
        let one = art_key("a|T|A", Some(&[1, 2, 3]));
        assert_ne!(none, one);
        assert_ne!(one, art_key("a|T|A", Some(&[1, 2, 4])));
        assert_eq!(one, art_key("a|T|A", Some(&[1, 2, 3])));
        assert!(one.starts_with("a|T|A|"));
    }

    #[test]
    fn own_timeline_comes_from_the_page_for_the_same_song() {
        crate::media::OWN_FROM_PAGE.store(true, std::sync::atomic::Ordering::Relaxed);
        page_time("OLIVIA LA FLAKA", 12.0, 201.0);
        // La sesión de Windows trae la duración de lo cargado (o 0).
        let mut own = Now { own: true, title: "OLIVIA LA FLAKA".into(), duration: 0.0, ..Now::default() };
        apply_page_time(&mut own);
        assert!((own.duration - 201.0).abs() < 1e-9 && (own.position - 12.0).abs() < 1e-9);
        // Otra canción (la página aún no avisó) u otra app: se deja tal cual.
        let mut other = Now { own: true, title: "Otra".into(), duration: 522.0, ..Now::default() };
        apply_page_time(&mut other);
        assert!((other.duration - 522.0).abs() < 1e-9);
        let mut ext = Now { own: false, title: "OLIVIA LA FLAKA".into(), ..Now::default() };
        apply_page_time(&mut ext);
        assert!(ext.duration.abs() < 1e-9);
    }

    #[test]
    fn clock_formats_minutes_and_hours() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(187.4), "3:07");
        assert_eq!(clock(3723.0), "1:02:03");
    }

    #[test]
    fn names_from_app_ids() {
        assert_eq!(fallback_name("Spotify.exe"), "Spotify");
        assert_eq!(fallback_name(r"C:\Program Files\VLC\vlc.exe"), "Vlc");
        assert_eq!(fallback_name("Microsoft.ZuneMusic!Microsoft.ZuneMusic"), "Microsoft.ZuneMusic");
    }

    #[test]
    fn repeat_cycles_off_all_one() {
        assert_eq!(Loop::Off.next(), Loop::All);
        assert_eq!(Loop::All.next(), Loop::One);
        assert_eq!(Loop::One.next(), Loop::Off);
    }

    #[test]
    fn position_runs_only_while_playing_and_stops_at_the_end() {
        let at = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(10));
        let paused = Now { position: 30.0, duration: 200.0, at, ..Now::default() };
        assert!((paused.position_now() - 30.0).abs() < 0.01);
        let playing = Now { playing: true, ..paused.clone() };
        assert!((playing.position_now() - 40.0).abs() < 0.5);
        let near_end = Now { position: 195.0, ..playing };
        assert!((near_end.position_now() - 200.0).abs() < 0.01);
    }
}
