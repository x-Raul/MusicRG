//! Mezclador de volumen por app, como `EarTrumpet`: nativo (Win32 + Direct2D
//! por software), de cristal esmerilado sobre el escritorio.
//!
//! Como la ventana de ajustes, no existe hasta que se abre: entonces se lanza
//! un hilo `rg-mixer` con su ventana, su bucle de mensajes y las sesiones de
//! audio (`mixer_audio`); al cerrarse (Esc o al perder el foco) se suelta todo
//! y el hilo termina. Cerrado no ocupa memoria ni CPU.
//!
//! Sale encima de la bandeja, junto al reloj, como el control de volumen de
//! Windows. Los cambios de fuera (sesiones nuevas, volúmenes) llegan por
//! avisos de Core Audio; los medidores se leen a 60 Hz mientras algo se mueve
//! y a 10 Hz (sin repintar) cuando todo está quieto, y solo con la ventana
//! abierta.
//!
//! El cristal: en Windows 11 (22H2+), el fondo acrílico del sistema
//! (`DWMWA_SYSTEMBACKDROP_TYPE`); antes, el acrílico de
//! `SetWindowCompositionAttribute` (Windows 10); si ninguno va, un fondo
//! opaco. Se pinta con alfa por píxel en un DIB de 32 bits y se copia a la
//! ventana, con el marco de DWM extendido a toda ella: lo transparente deja
//! ver el cristal.
//!
//! Sobre `unsafe`: todo lo `unsafe` de este módulo envuelve Win32, Direct2D,
//! DirectWrite y WIC, y solo se llama desde el hilo `rg-mixer`, con los
//! objetos que posee `Ui`, que viven tanto como la ventana.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::f32::consts::PI;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, IWICPalette, WICBitmapDitherTypeNone,
    WICBitmapPaletteTypeMedianCut,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL, VK_DOWN, VK_END,
    VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{SHDefExtractIconW, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::audio::Source;
use crate::bars::{self, Bars};
use crate::settings::{accent, flat_bars, WidgetStyle};
use crate::swell::Swell;
use crate::waves::Waves;
use crate::mixer_audio::{App, IconSrc, Mixer, WM_DEVICE, WM_SESSIONS, WM_VOLUME};
use crate::mixer_media::{clock, Loop, Media, Now, WM_MEDIA};

static HWND_OPEN: AtomicIsize = AtomicIsize::new(0);
/// Solo para probarlo a mano (test `open_and_wait`): no se cierra al perder
/// el foco.
static PINNED: AtomicBool = AtomicBool::new(false);
/// Medidores y animaciones (solo con la ventana abierta).
const T_METER: usize = 1;
/// Agrupa una ráfaga de avisos de sesiones en una sola relectura.
const T_REFRESH: usize = 2;
/// Periodo del temporizador mientras algo se mueve (60 Hz) y en reposo
/// (10 Hz: solo lee los picos para ver si algo empieza a sonar; no repinta).
const FAST_MS: u32 = 16;
const IDLE_MS: u32 = 100;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// `MK_CONTROL` en el `wParam` de la rueda.
const MK_CTRL: usize = 0x0008;

/// Cuándo se cerró por última vez. Pulsar el widget con el mezclador
/// abierto primero lo cierra (pierde el foco) y luego pide abrirlo: si se
/// acaba de cerrar, esa petición no lo vuelve a abrir. Así el widget lo abre
/// y lo cierra, como el icono de volumen de Windows.
static CLOSED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Lo que el mezclador pide al resto de la app. Se llaman en el hilo del
/// mezclador: no deben esperar al hilo principal.
pub struct Hooks {
    /// Abre el servicio de música elegido; `None` si está en "Off" (entonces
    /// el pie no lleva ese botón).
    pub open_player: Option<Box<dyn Fn() + Send>>,
    pub open_settings: Box<dyn Fn() + Send>,
}

/// Abre el mezclador, o lo cierra si ya está abierto.
pub fn open(hooks: Hooks) {
    #[cfg(debug_assertions)]
    eprintln!("[musicrg] mixer: open (abierto={})", HWND_OPEN.load(Ordering::Acquire) != 0);
    if crate::lock::lock(&CLOSED_AT).is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
        return;
    }
    let anchor = widget_under_cursor();
    let h = HWND_OPEN.load(Ordering::Acquire);
    if h != 0 {
        // Ya abierto: se cierra (el widget no toma el foco al pulsarlo, así
        // que el mezclador no se entera de que se ha pulsado fuera).
        // SAFETY: sin punteros; si la ventana ya no existe solo falla.
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rg-mixer".into())
        // SAFETY: este hilo nuevo es el hilo `rg-mixer`.
        .spawn(move || unsafe { thread_main(hooks, anchor) });
}

/// Si se pulsó el widget, su rectángulo: el mezclador sale pegado a él.
/// Desde la bandeja no hay ancla y va a la esquina, junto al reloj.
fn widget_under_cursor() -> Option<RECT> {
    // SAFETY: llamadas de user32 con punteros a locales.
    unsafe {
        let mut p = POINT::default();
        GetCursorPos(&raw mut p).ok()?;
        let h = WindowFromPoint(p);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&raw mut pid));
        if h.is_invalid() || pid != std::process::id() {
            return None;
        }
        let mut buf = [0u16; 64];
        let n = usize::try_from(GetWindowTextW(h, &mut buf)).unwrap_or(0);
        if !String::from_utf16_lossy(&buf[..n]).contains("now playing") {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(h, &raw mut r).ok()?;
        Some(r)
    }
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

// ---------------------------------------------------------------------------
// Paleta: la de la ventana de ajustes. Sobre el cristal, las placas son luz
// blanca con poca opacidad: dejan ver el esmerilado de detrás.

const BG: u32 = 0x000b_0b0f;
/// Opacidad del tinte del cristal (0-255): lo bastante baja para que se vea
/// lo de detrás desenfocado, como en la barra de tareas.
const GLASS_TINT: u32 = 0x1c;
const WHITE: u32 = 0x00ff_ffff;
const BLACK: u32 = 0x0000_0000;
const LO: u32 = 0x007e_7e8a;
const MID: u32 = 0x00b4_b4bf;
const HI: u32 = 0x00f2_f2f5;
/// Fondo del menú de salidas y de la burbuja de tiempo: casi opaco.
const POP: u32 = 0x001c_1c22;

fn rgba(hex: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((hex >> 16) & 0xff) as f32 / 255.0,
        g: ((hex >> 8) & 0xff) as f32 / 255.0,
        b: (hex & 0xff) as f32 / 255.0,
        a,
    }
}

fn rgb(hex: u32) -> D2D1_COLOR_F {
    rgba(hex, 1.0)
}

fn fade(c: D2D1_COLOR_F, k: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { a: c.a * k, ..c }
}

// ---------------------------------------------------------------------------
// Medidas (DIP: 1 = 1 px a escala 100 %)

/// Ancho del panel, y también el de la tarjeta de la barra de tareas
/// (`overlay`): uno encima de la otra, miden lo mismo.
pub const W: f32 = 344.0;
/// De la ventana a las placas.
const PAD: f32 = 12.0;
/// Del borde de la placa al icono, y del icono al texto.
const INSET: f32 = 14.0;
const ICON: f32 = 28.0;
const TEXT_X: f32 = PAD + INSET + ICON + 12.0;
/// Botón de silencio: cuadrado a la derecha de cada placa.
const MUTE: f32 = 30.0;
const MUTE_R: f32 = W - PAD - 4.0;
/// El porcentaje va entre el deslizador y el botón de silencio.
const PCT_R: f32 = MUTE_R - MUTE - 1.0;
const SLIDER_R: f32 = PCT_R - 26.0;
const THUMB_R: f32 = 5.0;
const ROW: f32 = 60.0;
const GAP: f32 = 6.0;
/// Rótulo "APPS" entre el dispositivo y las apps.
const CAPTION: f32 = 30.0;
/// Del cristal al borde de la zona de trabajo (junto a la bandeja).
const MARGIN: f32 = 12.0;
/// Tarjeta de lo que suena, arriba del todo; compacta si no suena nada.
const NOW_H: f32 = 200.0;
const NOW_MINI: f32 = 56.0;
const ART: f32 = 100.0;
const ART_R: f32 = 10.0;
/// Línea de tiempo y fila de controles (desde `PAD`).
const SEEK_Y: f32 = PAD + 140.0;
const CTL_Y: f32 = PAD + 176.0;
/// Medio alto del área de clic de la línea de tiempo (20 px en total).
const SEEK_HIT: f32 = 10.0;
/// Hueco de cada tiempo, a los lados de la línea de tiempo.
#[cfg(test)]
const TIME_W: f32 = 36.0;
const CTL_GAP: f32 = 50.0;
const PLAY_R: f32 = 18.0;
/// Pie: "Open MusicRG" y el botón de ajustes.
const FOOT: f32 = 40.0;
/// Alto de cada salida en el menú de salidas.
const MENU_ROW: f32 = 30.0;
/// Duraciones de las animaciones (s): icono de play/pausa, alto de la
/// ventana y entrada de filas nuevas.
const T_ICON: f32 = 0.12;
const T_GROW: f32 = 0.16;
const T_FADE: f32 = 0.16;
/// Las olas de la línea de tiempo al sonar o parar.
const T_WAVE: f32 = 0.45;
/// Al cambiar de canción: fundido de la carátula y entrada de los textos.
const T_SWAP: f32 = 0.45;
/// Tamaño de la carátula en pausa (sonando: 1).
const ART_PAUSED: f32 = 0.86;
/// Lado del ambiente: la carátula reducida a tan pocos píxeles que, estirada
/// a toda la tarjeta, queda como un desenfoque.
const AMBIENT: usize = 16;
/// Alto máximo de las olas (DIP), sobre la línea.
const HILL_H: f32 = 20.0;
/// Del borde de arriba de la fila al centro de su deslizador.
const SLIDER_DY: f32 = 42.0;
/// Las barritas que forman el deslizador de cada fila, centradas en él.
const BARS_L: f32 = (TEXT_X + SLIDER_R - bars::WIDTH) / 2.0;

/// La línea de tiempo: entre los dos tiempos, y de punta a punta igual que
/// los deslizadores de volumen de debajo.
const SEEK_L: f32 = TEXT_X;
const SEEK_R: f32 = SLIDER_R;

// El botón de play cabe en la tarjeta, la línea de tiempo no pisa la
// carátula ni los controles, y el porcentaje cabe entre el deslizador y el
// botón de silencio.
const _: () = assert!(CTL_Y + PLAY_R <= PAD + NOW_H);
const _: () = assert!(PAD + INSET + ART < SEEK_Y - SEEK_HIT && SEEK_Y + SEEK_HIT < CTL_Y - 20.0);
const _: () = assert!(SLIDER_R < PCT_R && PCT_R < MUTE_R - MUTE);
// Las barritas llenan el deslizador sin salirse.
const _: () = assert!(BARS_L >= TEXT_X && BARS_L < TEXT_X + 3.0);
// Con todo el sonido no llegan al nombre (acaba a 29) ni al borde (a 60).
const _: () = assert!(SLIDER_DY - bars::MAX_H / 2.0 > 29.0 && SLIDER_DY + bars::MAX_H / 2.0 < ROW - 4.0);

/// Qué cristal hay detrás.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Glass {
    /// Acrílico del sistema (Windows 11 22H2+).
    Backdrop,
    /// Acrílico de `SetWindowCompositionAttribute` (Windows 10).
    Accent,
    /// Sin cristal: fondo opaco.
    Solid,
}

/// Parte de una fila bajo el ratón.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    Row,
    Slider,
    Mute,
    /// El porcentaje (doble clic: 100 %).
    Pct,
    /// El nombre del dispositivo (fila 0): abre la lista de salidas.
    Device,
}

/// Controles de la tarjeta de lo que suena.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctl {
    Shuffle,
    Prev,
    Play,
    Next,
    Repeat,
    Seek,
}

const CTLS: [Ctl; 5] = [Ctl::Shuffle, Ctl::Prev, Ctl::Play, Ctl::Next, Ctl::Repeat];
/// Orden del tabulador por la tarjeta.
const TAB_CTLS: [Ctl; 6] = [Ctl::Seek, Ctl::Shuffle, Ctl::Prev, Ctl::Play, Ctl::Next, Ctl::Repeat];

/// Lo que hay bajo el ratón.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Row(usize, Part),
    Ctl(Ctl),
    /// "Open RG": los ajustes de RG Tools.
    Settings,
    /// La nota del pie: el servicio de música.
    Music,
    /// Una entrada del menú de salidas (la última: "Sound settings").
    Menu(usize),
}

/// Dónde está el foco del teclado.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Ctl(Ctl),
    Row(usize),
}

fn now_h(mini: bool) -> f32 {
    if mini {
        NOW_MINI
    } else {
        NOW_H
    }
}

/// Fila `i`: 0 es el dispositivo; 1.. las apps. `mini`: tarjeta compacta.
fn row_top(i: usize, mini: bool) -> f32 {
    let dev = PAD + now_h(mini) + 8.0;
    if i == 0 {
        dev
    } else {
        dev + ROW + CAPTION + (i - 1) as f32 * (ROW + GAP)
    }
}

/// Dónde empieza el pie con `apps` apps (sin apps, una placa con el aviso).
fn foot_top(apps: usize, mini: bool) -> f32 {
    row_top(apps.max(1), mini) + ROW + 10.0
}

fn content_h(apps: usize, mini: bool) -> f32 {
    foot_top(apps, mini) + FOOT + PAD
}

/// Centro del control `c` de la fila de controles.
fn ctl_x(c: Ctl) -> f32 {
    let k = CTLS.iter().position(|&x| x == c).unwrap_or(2) as f32 - 2.0;
    W / 2.0 + k * CTL_GAP
}

fn seek_value(x: f32) -> f64 {
    f64::from(((x - SEEK_L) / (SEEK_R - SEEK_L)).clamp(0.0, 1.0))
}

/// Pico lineal (0-1) a sonoridad (0-1) en decibelios, de -60 dB a 0: el oído
/// es logarítmico, y un pico de 0,01 (-40 dB) ya se oye bien.
fn loudness(peak: f32) -> f32 {
    if peak <= 0.001 {
        return 0.0;
    }
    ((20.0 * peak.min(1.0).log10() + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Lo que debe marcar cada medidor, de (pico, silenciado) de cada fila: el
/// de la fila `i` sale solo de su propio pico.
fn meter_targets(peaks: &[(f32, bool)]) -> Vec<f32> {
    peaks.iter().map(|&(p, muted)| if muted { 0.0 } else { loudness(p) }).collect()
}

/// El medidor sube al momento y cae suave.
fn fall(shown: f32, target: f32, dt: f32) -> f32 {
    if target >= shown {
        target
    } else {
        (shown - dt * 1.8).max(target)
    }
}

/// Del 0 al 1 según la x del ratón sobre el deslizador.
fn slider_value(x: f32) -> f32 {
    ((x - TEXT_X - THUMB_R) / (SLIDER_R - TEXT_X - 2.0 * THUMB_R)).clamp(0.0, 1.0)
}

fn thumb_x(v: f32) -> f32 {
    TEXT_X + THUMB_R + (SLIDER_R - TEXT_X - 2.0 * THUMB_R) * v
}

/// Línea central del deslizador de una fila que empieza en `t`.
fn slider_y(t: f32) -> f32 {
    t + SLIDER_DY
}

/// Qué hay en (x, y) del contenido (ya con el desplazamiento sumado).
/// `music`: el pie lleva el botón del servicio de música.
fn hit(x: f32, y: f32, apps: usize, mini: bool, music: bool) -> Option<Hit> {
    if !(PAD..=W - PAD).contains(&x) {
        return None;
    }
    if !mini {
        if (SEEK_Y - SEEK_HIT..=SEEK_Y + SEEK_HIT).contains(&y) && (SEEK_L - 6.0..=SEEK_R + 6.0).contains(&x) {
            return Some(Hit::Ctl(Ctl::Seek));
        }
        if (CTL_Y - 20.0..=CTL_Y + 20.0).contains(&y) {
            return CTLS.into_iter().find(|&c| (x - ctl_x(c)).abs() <= 20.0).map(Hit::Ctl);
        }
    }
    let ft = foot_top(apps, mini);
    if (ft..=ft + FOOT).contains(&y) {
        return Some(if music && x >= W - PAD - FOOT { Hit::Music } else { Hit::Settings });
    }
    row_hit(x, y, apps + 1, mini).map(|(i, p)| Hit::Row(i, p))
}

fn row_hit(x: f32, y: f32, rows: usize, mini: bool) -> Option<(usize, Part)> {
    let i = (0..rows).find(|&i| (row_top(i, mini)..row_top(i, mini) + ROW).contains(&y))?;
    let t = row_top(i, mini);
    let mid = t + ROW / 2.0;
    let part = if (MUTE_R - MUTE..=MUTE_R).contains(&x) && (mid - MUTE / 2.0..=mid + MUTE / 2.0).contains(&y) {
        Part::Mute
    } else if y >= t + 26.0 {
        if (SLIDER_R + 6.0..=PCT_R + 2.0).contains(&x) {
            Part::Pct
        } else if (TEXT_X - 4.0..SLIDER_R + 6.0).contains(&x) {
            Part::Slider
        } else {
            Part::Row
        }
    } else if i == 0 && (TEXT_X - 4.0..=PCT_R).contains(&x) {
        Part::Device
    } else {
        Part::Row
    };
    Some((i, part))
}

/// El menú de salidas (`n` salidas más "Sound settings"), bajo el nombre
/// del dispositivo: (izquierda, arriba, derecha, abajo).
fn menu_rect(n: usize, mini: bool) -> (f32, f32, f32, f32) {
    let t = row_top(0, mini) + 28.0;
    (TEXT_X - 8.0, t, W - PAD - 8.0, t + 12.0 + (n + 1) as f32 * MENU_ROW)
}

fn menu_hit(x: f32, y: f32, n: usize, mini: bool) -> Option<usize> {
    let (l, t, r, b) = menu_rect(n, mini);
    if !(l..=r).contains(&x) || !(t + 6.0..b - 6.0).contains(&y) {
        return None;
    }
    Some((((y - t - 6.0) / MENU_ROW) as usize).min(n))
}

/// Lo que recorre el tabulador: los controles que se pueden usar y luego
/// las filas.
fn focus_ring(ctls: &[Ctl], rows: usize) -> Vec<Focus> {
    ctls.iter().map(|&c| Focus::Ctl(c)).chain((0..rows).map(Focus::Row)).collect()
}

/// El siguiente (o el anterior) de `cur` en el anillo; si `cur` ya no está
/// (un control que dejó de poder usarse), el primero.
fn focus_step(ring: &[Focus], cur: Focus, back: bool) -> Focus {
    let n = ring.len();
    let Some(i) = ring.iter().position(|&f| f == cur) else {
        return ring.first().copied().unwrap_or(Focus::Row(0));
    };
    ring[if back { (i + n - 1) % n } else { (i + 1) % n }]
}

/// Si la rueda sobre esa parte de una fila cambia su volumen (si no,
/// desplaza la lista). Con scroll, el icono y el nombre dejan desplazar.
fn wheel_sets_volume(part: Part, scrollable: bool) -> bool {
    !scrollable || matches!(part, Part::Slider | Part::Pct | Part::Mute)
}

/// Desplazamiento al arrastrar la barra `dy` DIP desde `start`.
fn thumb_scroll(start: f32, dy: f32, content: f32, client: f32, max: f32) -> f32 {
    (start + dy * content / client.max(1.0)).clamp(0.0, max)
}

fn ease_out(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Un valor que va a su destino en `dur` segundos con salida suave. Se puede
/// cambiar de destino a medio camino: sigue desde donde iba.
#[derive(Clone, Copy, Debug)]
struct Anim {
    from: f32,
    to: f32,
    at: Instant,
    dur: f32,
}

impl Anim {
    fn new(v: f32) -> Self {
        Self { from: v, to: v, at: Instant::now(), dur: 0.0 }
    }

    fn progress(&self) -> f32 {
        if self.dur <= 0.0 {
            1.0
        } else {
            (self.at.elapsed().as_secs_f32() / self.dur).min(1.0)
        }
    }

    fn value(&self) -> f32 {
        self.from + (self.to - self.from) * ease_out(self.progress())
    }

    fn set(&mut self, to: f32, dur: f32) {
        if (to - self.to).abs() < 1e-4 {
            return;
        }
        self.from = self.value();
        self.to = to;
        self.at = Instant::now();
        self.dur = dur;
    }

    fn busy(&self) -> bool {
        self.progress() < 1.0
    }
}

/// Un muelle: llega a su destino pasándose un poco y se puede cambiar de
/// destino a medio camino sin perder la velocidad.
#[derive(Clone, Copy, Debug)]
struct Spring {
    x: f32,
    v: f32,
    to: f32,
}

impl Spring {
    const fn new(x: f32) -> Self {
        Self { x, v: 0.0, to: x }
    }

    /// Avanza `dt` segundos, en pasos cortos para que sea estable.
    fn step(&mut self, dt: f32) {
        const STIFFNESS: f32 = 300.0;
        const DAMPING: f32 = 24.0;
        // Tras un rato en reposo el primer tick llega tarde: sin saltos.
        let dt = dt.min(0.034);
        let n = (dt * 240.0).ceil().max(1.0);
        let h = dt / n;
        for _ in 0..n as usize {
            self.v += ((self.to - self.x) * STIFFNESS - self.v * DAMPING) * h;
            self.x += self.v * h;
        }
        if !self.busy() {
            (self.x, self.v) = (self.to, 0.0);
        }
    }

    fn busy(&self) -> bool {
        (self.x - self.to).abs() > 0.002 || self.v.abs() > 0.02
    }
}

/// El ambiente de la tarjeta: `px`×`px` píxeles BGRA reducidos a
/// `AMBIENT`×`AMBIENT`, difuminados y opacos.
fn ambient(bgra: &[u8], px: usize) -> Vec<u8> {
    const N: usize = AMBIENT;
    if px < N || bgra.len() < px * px * 4 {
        return Vec::new();
    }
    let mut cells = vec![[0f32; 3]; N * N];
    for (i, cell) in cells.iter_mut().enumerate() {
        let (cx, cy) = (i % N, i / N);
        let (x0, x1) = (cx * px / N, (cx + 1) * px / N);
        let (y0, y1) = (cy * px / N, (cy + 1) * px / N);
        for y in y0..y1 {
            for x in x0..x1 {
                for (c, v) in cell.iter_mut().enumerate() {
                    *v += f32::from(bgra[(y * px + x) * 4 + c]);
                }
            }
        }
        let area = ((x1 - x0) * (y1 - y0)) as f32;
        for v in cell.iter_mut() {
            *v /= area;
        }
    }
    // Media de cada celda con sus vecinas, unas cuantas veces.
    for _ in 0..4 {
        let old = cells.clone();
        for (i, cell) in cells.iter_mut().enumerate() {
            let (cx, cy) = (i % N, i / N);
            let mut sum = [0f32; 4];
            for y in cy.saturating_sub(1)..=(cy + 1).min(N - 1) {
                for x in cx.saturating_sub(1)..=(cx + 1).min(N - 1) {
                    for c in 0..3 {
                        sum[c] += old[y * N + x][c];
                    }
                    sum[3] += 1.0;
                }
            }
            *cell = [sum[0] / sum[3], sum[1] / sum[3], sum[2] / sum[3]];
        }
    }
    cells.iter().flat_map(|c| [c[0] as u8, c[1] as u8, c[2] as u8, 255]).collect()
}

/// Dónde va la ventana: en la esquina de la zona de trabajo junto a la
/// bandeja (la barra de tareas puede estar en cualquier lado).
/// Con `anchor` (el widget), alineado con él a lo largo de la barra, sin
/// salirse de la pantalla.
fn corner(mon: RECT, work: RECT, w: i32, h: i32, m: i32, anchor: Option<RECT>) -> (i32, i32) {
    let right = work.right - w - m;
    let bottom = work.bottom - h - m;
    let along_x = |x: i32| anchor.map_or(x, |a| a.left.clamp(work.left, right.max(work.left)));
    let along_y = |y: i32| anchor.map_or(y, |a| a.top.clamp(work.top + m, bottom.max(work.top + m)));
    if work.top > mon.top {
        (along_x(right), work.top + m)
    } else if work.left > mon.left {
        (work.left + m, along_y(bottom))
    } else if work.right < mon.right {
        (right, along_y(bottom))
    } else {
        (along_x(right), bottom)
    }
}

struct Fmts {
    title: IDWriteTextFormat,
    time_l: IDWriteTextFormat,
    time_r: IDWriteTextFormat,
    bubble: IDWriteTextFormat,
    button: IDWriteTextFormat,
    name: IDWriteTextFormat,
    /// Entradas del menú de salidas (centradas a lo alto).
    item: IDWriteTextFormat,
    pct: IDWriteTextFormat,
    cap: IDWriteTextFormat,
    letter: IDWriteTextFormat,
    note: IDWriteTextFormat,
    tiny: IDWriteTextFormat,
}

/// Geometrías de los iconos, hechas una vez y dibujadas con una
/// transformación (posición y escala): no se crean en cada fotograma.
struct Geos {
    /// Cuerpo del altavoz (rejilla de 16 centrada en 0,0).
    speaker: ID2D1PathGeometry,
    /// Sus tres ondas.
    waves: [ID2D1PathGeometry; 3],
    /// Triángulo de play.
    play: ID2D1PathGeometry,
    /// Triángulo de siguiente (anterior: el mismo en espejo).
    skip: ID2D1PathGeometry,
}

/// La carátula de lo que suena, ya en Direct2D.
struct Art {
    /// `Now::art_key` de la canción.
    key: String,
    brush: ID2D1BitmapBrush,
    /// La carátula difuminada, para el fondo de la tarjeta.
    ambient: Option<ID2D1BitmapBrush>,
    /// Colores de las olas, los mismos que en el widget (vacío: acento).
    pal: Vec<D2D1_COLOR_F>,
}

/// DIB de 32 bits donde se pinta con alfa antes de copiarlo a la ventana.
struct Surface {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    w: i32,
    h: i32,
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: objetos GDI de esta superficie, que ya no se usan.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

// Banderas de estado de la interacción (teclado, ratón, animación): no son un modo.
#[allow(clippy::struct_excessive_bools)]
struct Ui {
    hwnd: HWND,
    hooks: Hooks,
    mixer: Mixer,
    /// Lo que suena (si Windows deja leer los controles multimedia).
    media: Option<Media>,
    art: Option<Art>,
    rt: ID2D1DCRenderTarget,
    dw: IDWriteFactory,
    brush: ID2D1SolidColorBrush,
    round: ID2D1StrokeStyle,
    geos: Geos,
    /// Para el fundido de las filas nuevas.
    layer: ID2D1Layer,
    fmts: Fmts,
    surface: Option<Surface>,
    glass: Glass,
    /// Opacidad del velo oscuro sobre el cristal (`veil`), según lo que había
    /// detrás al abrir.
    veil: f32,
    dpi: u32,
    /// Iconos ya convertidos, por app (`App::key`); `None` si no tiene.
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    /// Ancho del nombre del dispositivo (para poner la flecha detrás).
    dev_w: f32,
    /// Lo que marca cada medidor (fila 0 = dispositivo), 0-1, con caída suave.
    shown: Vec<f32>,
    last_tick: Instant,
    hover: Option<Hit>,
    /// x del ratón (para la burbuja de tiempo).
    mouse_x: f32,
    /// Fila cuyo deslizador se está arrastrando.
    drag: Option<usize>,
    /// Arrastrando la línea de tiempo: la fracción (0-1) bajo el ratón.
    seeking: Option<f32>,
    /// Arrastrando la barra de desplazamiento: (y del ratón en la ventana,
    /// desplazamiento) al empezar.
    scroll_drag: Option<(f32, f32)>,
    /// Alto (DIP) puesto a la ventana la última vez.
    applied_h: f32,
    /// Había algo animándose en el tick anterior: hace falta una pintura más
    /// con el estado final aunque el tick llegue tarde.
    animating: bool,
    /// Botón pulsado (se activa al soltar encima).
    pressed: Option<Hit>,
    focus: Focus,
    /// El foco se dibuja solo si se usa el teclado.
    keyboard: bool,
    tracking: bool,
    scroll: f32,
    /// La ventana de delante al abrir (el menú de la bandeja o el escritorio).
    /// Si Windows no deja traer el mezclador al frente, se cierra en cuanto
    /// pase delante otra ventana: así nunca se queda abierto sin foco.
    fg_at_open: HWND,
    /// El widget pulsado, si se abrió desde él.
    anchor: Option<RECT>,
    /// Play (0) a pausa (1).
    play_t: Anim,
    /// Carátula en pausa (0) o sonando (1): crece y se encoge con rebote.
    lift: Spring,
    /// Cada control (como `CTLS`): bajo el ratón y pulsado (0-1).
    ctl_hot: [Anim; 5],
    ctl_down: [Spring; 5],
    /// La carátula anterior, mientras se funde con la nueva (`swap`, 0-1).
    prev_art: Option<Art>,
    swap: Anim,
    /// Entrada del título y el artista al cambiar de canción (0-1).
    text_in: Anim,
    /// La canción de esa entrada.
    text_of: String,
    /// La línea de tiempo engorda bajo el ratón (0-1).
    seek_hot: Anim,
    /// Alto de las olas de lo escuchado (0 = recta): suben al sonar,
    /// bajan en pausa o al arrastrar.
    wave: Anim,
    /// Olas de Dynamic, con el espectro de la salida (solo sonando).
    waves: Waves,
    /// La canción de esas olas.
    song: String,
    /// El acento de Windows, como en el widget.
    /// Y las de Pro.
    swell: Swell,
    /// Las barritas de cada fila, por su clave (`row_key`): al reordenar
    /// siguen a su app.
    row_bars: HashMap<String, Bars>,
    /// Para las geometrías de cada fotograma (las olas).
    d2d: ID2D1Factory,
    /// Título o artista que no caben: corren en bucle desde `marquee_at`
    /// (vuelve a empezar al cambiar de canción, `marquee_key`).
    marquee: Cell<bool>,
    marquee_at: Cell<Instant>,
    marquee_key: RefCell<String>,
    /// Alto del contenido (DIP), animado al entrar o salir apps.
    height: Anim,
    /// Filas que acaban de entrar (fundido), por `App::key`.
    appeared: HashMap<String, Instant>,
    /// Menú de salidas abierto: (nombre, si es la predeterminada).
    outputs: Option<Vec<(String, bool)>>,
    /// Una app sonó por primera vez durante un arrastre: se reordena al soltar.
    resort_pending: bool,
    /// El temporizador va a 60 Hz.
    fast: Cell<bool>,
    /// Píxel y segundo de la línea de tiempo pintados: se repinta solo si cambian.
    last_pos: (i32, i64),
}

/// # Safety
/// Solo desde el hilo `rg-mixer`.
unsafe fn thread_main(hooks: Hooks, anchor: Option<RECT>) {
    // MTA: sin él, Core Audio no avisa de las sesiones nuevas.
    let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
    if let Some(hwnd) = create_window() {
        if let Some(mut ui) = Ui::new(hwnd, hooks) {
            ui.anchor = anchor;
            UI.with(|u| *u.borrow_mut() = Some(ui));
            HWND_OPEN.store(hwnd.0 as isize, Ordering::Release);
            with_ui(|ui| {
                ui.place(false);
                // Aún escondida: en la pantalla está lo que quedará detrás.
                ui.veil = veil(brightness_behind(hwnd));
            });
            let _ = ShowWindow(hwnd, SW_SHOW);
            let fg = SetForegroundWindow(hwnd).as_bool();
            #[cfg(debug_assertions)]
            eprintln!("[musicrg] mixer: shown, foreground={fg}, anchor={anchor:?}");
            SetTimer(Some(hwnd), T_METER, FAST_MS, None);
            let mut msg = MSG::default();
            while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        } else {
            #[cfg(debug_assertions)]
            eprintln!("[musicrg] mixer: audio/Direct2D setup failed");
            let _ = DestroyWindow(hwnd);
        }
    } else {
        #[cfg(debug_assertions)]
        eprintln!("[musicrg] mixer: window creation failed");
    }
    HWND_OPEN.store(0, Ordering::Release);
    *crate::lock::lock(&CLOSED_AT) = Some(Instant::now());
    // Quita los avisos de Core Audio y suelta Direct2D antes de cerrar COM.
    UI.with(|u| drop(u.borrow_mut().take()));
    if com {
        CoUninitialize();
    }
}

unsafe fn create_window() -> Option<HWND> {
    let hinst = GetModuleHandleW(None).ok()?;
    let class = w!("MusicRGMixer");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        // Doble clic en el porcentaje: 100 %.
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        ..Default::default()
    };
    // La segunda vez falla y vale la clase de la primera.
    RegisterClassExW(&raw const wc);
    // Escondida en el monitor del ratón (el de la bandeja): `place` la mide
    // con el DPI de ese monitor y la pone en su esquina.
    let mut pt = POINT::default();
    let _ = GetCursorPos(&raw mut pt);
    CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        class,
        w!("Volume mixer"),
        WS_POPUP,
        pt.x,
        pt.y,
        1,
        1,
        None,
        None,
        Some(hinst.into()),
        None,
    )
    .ok()
}

/// Pone el cristal detrás de la ventana y dice cuál quedó.
unsafe fn apply_glass(hwnd: HWND) -> Glass {
    let attr = |a, v: *const std::ffi::c_void, n: usize| DwmSetWindowAttribute(hwnd, a, v, n as u32).is_ok();
    let on = BOOL(1);
    attr(DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const on).cast(), 4);
    let corner = DWMWCP_ROUND;
    attr(DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const corner).cast(), 4);
    // El marco de DWM ocupa toda la ventana: lo que se pinta transparente
    // deja ver lo que DWM pone detrás.
    let all = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    if DwmExtendFrameIntoClientArea(hwnd, &raw const all).is_err() {
        return Glass::Solid;
    }
    // Primero el desenfoque de la barra de tareas, con un tinte ligero que
    // deja ver lo de detrás; el acrílico del sistema (Windows 11) tiene un
    // tinte fijo casi opaco y queda de reserva.
    if accent_acrylic(hwnd) {
        return Glass::Accent;
    }
    let backdrop = DWMSBT_TRANSIENTWINDOW;
    if attr(DWMWA_SYSTEMBACKDROP_TYPE, (&raw const backdrop).cast(), 4) {
        Glass::Backdrop
    } else {
        Glass::Solid
    }
}

/// Velo oscuro para un fondo de brillo medio `lum` (0-1): nada sobre lo
/// oscuro, bastante sobre lo blanco, para que el texto claro se lea.
fn veil(lum: f32) -> f32 {
    ((lum - 0.2) / 0.8).clamp(0.0, 1.0).sqrt() * 0.68
}

/// Brillo medio (0-1) de la pantalla donde va la ventana, aún escondida.
/// Los píxeles se promedian y se sueltan aquí mismo. Si falla, 0,5.
unsafe fn brightness_behind(hwnd: HWND) -> f32 {
    const N: i32 = 16;
    let mut r = RECT::default();
    if GetWindowRect(hwnd, &raw mut r).is_err() {
        return 0.5;
    }
    let screen = GetDC(None);
    let mut lum = 0.5;
    if let Some(s) = surface(screen, N, N) {
        SetStretchBltMode(s.dc, HALFTONE);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if StretchBlt(s.dc, 0, 0, N, N, Some(screen), r.left, r.top, w, h, SRCCOPY).as_bool() {
            let mut sum = 0.0;
            for i in 0..N * N {
                let c = GetPixel(s.dc, i % N, i / N).0;
                let ch = |sh: u32| ((c >> sh) & 0xff) as f32 / 255.0;
                sum += 0.299 * ch(0) + 0.587 * ch(8) + 0.114 * ch(16);
            }
            lum = sum / (N * N) as f32;
        }
    }
    ReleaseDC(None, screen);
    lum
}

/// Cristal esmerilado como el de la barra de tareas: desenfoque de lo que hay
/// detrás con un tinte ligero (API sin documentar de user32, la que usan la
/// barra de tareas, `TranslucentTB` y `EarTrumpet`; va de Windows 10 en
/// adelante). Devuelve si se pudo poner.
unsafe fn accent_acrylic(hwnd: HWND) -> bool {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        /// AABBGGRR: el tinte del acrílico.
        color: u32,
        animation: u32,
    }
    #[repr(C)]
    struct CompositionData {
        attribute: u32,
        data: *mut std::ffi::c_void,
        size: usize,
    }
    type SetWca = unsafe extern "system" fn(HWND, *mut CompositionData) -> BOOL;
    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
    let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else { return false };
    let Some(f) = GetProcAddress(user32, windows::core::s!("SetWindowCompositionAttribute")) else {
        return false;
    };
    // SAFETY: la firma es la de `SetWindowCompositionAttribute`.
    let set: SetWca = std::mem::transmute::<unsafe extern "system" fn() -> isize, SetWca>(f);
    // Tinte: el fondo de la app con poca opacidad (`GLASS_TINT`).
    let tint = GLASS_TINT << 24 | (BG & 0xff) << 16 | (BG & 0xff00) | (BG >> 16) & 0xff;
    let mut policy = AccentPolicy { state: ACCENT_ENABLE_ACRYLICBLURBEHIND, flags: 0, color: tint, animation: 0 };
    let mut data = CompositionData {
        attribute: WCA_ACCENT_POLICY,
        data: (&raw mut policy).cast(),
        size: std::mem::size_of::<AccentPolicy>(),
    };
    set(hwnd, &raw mut data).as_bool()
}

/// Una geometría hecha con `f`.
unsafe fn geometry(d2d: &ID2D1Factory, f: impl FnOnce(&ID2D1GeometrySink)) -> Option<ID2D1PathGeometry> {
    let geo = d2d.CreatePathGeometry().ok()?;
    let sink = geo.Open().ok()?;
    f(&sink);
    sink.Close().ok()?;
    Some(geo)
}

unsafe fn polygon(d2d: &ID2D1Factory, pts: &[Vector2], filled: bool) -> Option<ID2D1PathGeometry> {
    let (first, rest) = pts.split_first()?;
    geometry(d2d, |s| {
        s.BeginFigure(*first, if filled { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
        s.AddLines(rest);
        s.EndFigure(D2D1_FIGURE_END_CLOSED);
    })
}

/// Arco de radio `r` alrededor de (0, 0), de -45° a 45°.
unsafe fn arc(d2d: &ID2D1Factory, r: f32) -> Option<ID2D1PathGeometry> {
    let at = |a: f32| pt(a.cos() * r, a.sin() * r);
    let seg = D2D1_ARC_SEGMENT {
        point: at(PI / 4.0),
        size: D2D_SIZE_F { width: r, height: r },
        rotationAngle: 0.0,
        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
        arcSize: D2D1_ARC_SIZE_SMALL,
    };
    geometry(d2d, |s| {
        s.BeginFigure(at(-PI / 4.0), D2D1_FIGURE_BEGIN_HOLLOW);
        s.AddArc(&raw const seg);
        s.EndFigure(D2D1_FIGURE_END_OPEN);
    })
}

unsafe fn geos(d2d: &ID2D1Factory) -> Option<Geos> {
    let body: Vec<Vector2> = [(1.5, 6.0), (4.5, 6.0), (8.0, 3.0), (8.0, 13.0), (4.5, 10.0), (1.5, 10.0)]
        .into_iter()
        .map(|(x, y)| pt(x - 8.0, y - 8.0))
        .collect();
    Some(Geos {
        speaker: polygon(d2d, &body, false)?,
        waves: [arc(d2d, 2.8)?, arc(d2d, 5.1)?, arc(d2d, 7.4)?],
        play: polygon(d2d, &[pt(-4.0, -7.0), pt(7.0, 0.0), pt(-4.0, 7.0)], true)?,
        skip: polygon(d2d, &[pt(-5.0, -6.0), pt(4.0, 0.0), pt(-5.0, 6.0)], true)?,
    })
}

impl Ui {
    unsafe fn new(hwnd: HWND, hooks: Hooks) -> Option<Self> {
        let mixer = Mixer::new(hwnd)?;
        let media = Media::new(hwnd);
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            // Por software, como el resto: ni GPU ni Direct3D en memoria.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            // Con alfa: lo transparente deja ver el cristal.
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            ..Default::default()
        };
        let rt = d2d.CreateDCRenderTarget(&raw const props).ok()?;
        // ClearType necesita un fondo opaco; sobre el cristal, en grises.
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let brush = rt.CreateSolidColorBrush(&rgb(HI), None).ok()?;
        let sp = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_FLAT,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 10.0,
            dashStyle: D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        };
        let round = d2d.CreateStrokeStyle(&raw const sp, None).ok()?;
        let geos = geos(&d2d)?;
        let layer = rt.CreateLayer(None).ok()?;
        let fmts = fmts(&dw)?;
        let glass = apply_glass(hwnd);
        let rows = mixer.apps.len() + 1;
        let playing = media.as_ref().is_some_and(|m| m.now.playing);
        let mut ui = Self {
            hwnd,
            hooks,
            mixer,
            media,
            art: None,
            rt,
            dw,
            brush,
            round,
            geos,
            layer,
            fmts,
            surface: None,
            glass,
            veil: 0.0,
            dpi: GetDpiForWindow(hwnd).max(96),
            icons: HashMap::new(),
            dev_w: 0.0,
            shown: vec![0.0; rows],
            last_tick: Instant::now(),
            hover: None,
            mouse_x: 0.0,
            drag: None,
            seeking: None,
            scroll_drag: None,
            applied_h: 0.0,
            animating: false,
            pressed: None,
            focus: Focus::Row(0),
            keyboard: false,
            tracking: false,
            scroll: 0.0,
            fg_at_open: GetForegroundWindow(),
            anchor: None,
            play_t: Anim::new(if playing { 1.0 } else { 0.0 }),
            lift: Spring::new(if playing { 1.0 } else { 0.0 }),
            ctl_hot: [Anim::new(0.0); 5],
            ctl_down: [Spring::new(0.0); 5],
            prev_art: None,
            swap: Anim::new(1.0),
            text_in: Anim::new(1.0),
            text_of: String::new(),
            seek_hot: Anim::new(0.0),
            wave: Anim::new(if playing { 1.0 } else { 0.0 }),
            waves: Waves::default(),
            song: String::new(),
            swell: Swell::default(),
            row_bars: HashMap::new(),
            d2d,
            marquee: Cell::new(false),
            marquee_at: Cell::new(Instant::now()),
            marquee_key: RefCell::new(String::new()),
            height: Anim::new(0.0),
            appeared: HashMap::new(),
            outputs: None,
            resort_pending: false,
            fast: Cell::new(true),
            last_pos: (-1, -1),
        };
        ui.load_art();
        ui.measure_device();
        Some(ui)
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn rows(&self) -> usize {
        self.mixer.apps.len() + 1
    }

    /// Lo que suena, si hay algo con título.
    fn now(&self) -> Option<&Now> {
        self.media.as_ref().map(|m| &m.now).filter(|n| !n.title.is_empty())
    }

    /// Tarjeta compacta: no suena nada.
    fn mini(&self) -> bool {
        self.now().is_none()
    }

    fn content_h(&self) -> f32 {
        content_h(self.mixer.apps.len(), self.mini())
    }

    /// Mide la ventana para lo que hay. Con `animate`, el alto va hasta el
    /// nuevo en `T_GROW`; si no, salta.
    unsafe fn place(&mut self, animate: bool) {
        let h = self.content_h();
        if animate && self.height.to > 0.0 {
            self.height.set(h, T_GROW);
        } else {
            self.height = Anim::new(h);
        }
        self.apply_size();
        self.invalidate();
    }

    /// Pone la ventana con el alto de este momento junto a la bandeja. Si no
    /// cabe en la pantalla, el contenido se desplaza con la rueda.
    unsafe fn apply_size(&mut self) {
        let mon = match &self.anchor {
            Some(r) => MonitorFromRect(r, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
        };
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &raw mut mi).as_bool() {
            return;
        }
        let s = self.scale();
        let m = (MARGIN * s).round() as i32;
        let w = (W * s).round() as i32;
        let max_h = (mi.rcWork.bottom - mi.rcWork.top - 2 * m).max(1);
        self.applied_h = self.height.value();
        let h = ((self.applied_h * s).round() as i32).min(max_h);
        let (x, y) = corner(mi.rcMonitor, mi.rcWork, w, h, m, self.anchor);
        let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
    }

    unsafe fn client_h(&self) -> f32 {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        (cr.bottom - cr.top) as f32 / self.scale()
    }

    unsafe fn max_scroll(&self) -> f32 {
        (self.content_h() - self.client_h()).max(0.0)
    }

    /// Repinta y pone el temporizador a 60 Hz (puede haber algo animándose).
    unsafe fn invalidate(&self) {
        let _ = InvalidateRect(Some(self.hwnd), None, false);
        if !self.fast.replace(true) {
            SetTimer(Some(self.hwnd), T_METER, FAST_MS, None);
        }
    }

    /// Mide el nombre del dispositivo (una vez por dispositivo).
    unsafe fn measure_device(&mut self) {
        let name = self.mixer.device.as_ref().map_or("No output device", |d| d.name.as_str());
        let wide: Vec<u16> = name.encode_utf16().collect();
        let mut m = DWRITE_TEXT_METRICS::default();
        self.dev_w = match self.dw.CreateTextLayout(&wide, &self.fmts.name, 1000.0, 30.0) {
            Ok(l) if l.GetMetrics(&raw mut m).is_ok() => m.widthIncludingTrailingWhitespace,
            _ => PCT_R - TEXT_X,
        };
    }

    /// La lista de apps cambió: los medidores siguen a su app, no a su fila.
    unsafe fn refresh(&mut self) {
        let before = self.levels_by_key();
        self.keep_rows(|ui| ui.mixer.refresh());
        self.after_change(&before);
    }

    fn levels_by_key(&self) -> HashMap<String, f32> {
        self.mixer.apps.iter().zip(self.shown.iter().skip(1)).map(|(a, &v)| (a.key.clone(), v)).collect()
    }

    /// Clave de la app de la fila enfocada, para seguirla si cambia el orden.
    fn focus_key(&self) -> Option<String> {
        match self.focus {
            Focus::Row(i) if i > 0 => self.mixer.apps.get(i - 1).map(|a| a.key.clone()),
            _ => None,
        }
    }

    fn refocus(&mut self, key: Option<String>) {
        if let Some(k) = key {
            if let Some(i) = self.mixer.apps.iter().position(|a| a.key == k) {
                self.focus = Focus::Row(i + 1);
            }
        }
    }

    /// Clave estable de la fila `i` (la del dispositivo, vacía).
    fn row_key(&self, i: usize) -> Option<String> {
        if i == 0 {
            Some(String::new())
        } else {
            self.mixer.apps.get(i - 1).map(|a| a.key.clone())
        }
    }

    fn row_of(&self, key: &str) -> Option<usize> {
        if key.is_empty() {
            Some(0)
        } else {
            self.mixer.apps.iter().position(|a| a.key == key).map(|i| i + 1)
        }
    }

    /// Cambia la lista con `f` sin cambiar la app de lo que está en curso:
    /// el arrastre y el foco siguen a su app (por clave, no por fila); una
    /// pulsación a medias se anula.
    unsafe fn keep_rows(&mut self, f: impl FnOnce(&mut Self)) {
        let drag = self.drag.and_then(|i| self.row_key(i));
        let focus = self.focus_key();
        f(self);
        let was = drag.is_some();
        self.drag = drag.and_then(|k| self.row_of(&k));
        if was && self.drag.is_none() {
            let _ = ReleaseCapture();
        }
        self.refocus(focus);
        self.pressed = None;
        self.hover = None;
    }

    /// Los medidores de cada fila, siguiendo a su app (`before`: por clave).
    fn relevel(&mut self, before: &HashMap<String, f32>) {
        let dev = self.shown.first().copied().unwrap_or(0.0);
        self.shown = std::iter::once(dev)
            .chain(self.mixer.apps.iter().map(|a| before.get(&a.key).copied().unwrap_or(0.0)))
            .collect();
    }

    unsafe fn after_change(&mut self, before: &HashMap<String, f32>) {
        let now = Instant::now();
        for a in &self.mixer.apps {
            if !before.contains_key(&a.key) {
                self.appeared.insert(a.key.clone(), now);
            }
        }
        self.relevel(before);
        let rows = self.rows();
        if let Focus::Row(i) = self.focus {
            self.focus = Focus::Row(i.min(rows - 1));
        }
        if self.drag.is_some_and(|d| d >= rows) {
            self.drag = None;
            let _ = ReleaseCapture();
        }
        self.place(true);
    }

    /// Reordena las filas (una app sonó por primera vez): los medidores y el
    /// foco siguen a su app.
    unsafe fn resort(&mut self) {
        self.resort_pending = false;
        let before = self.levels_by_key();
        self.keep_rows(|ui| ui.mixer.resort());
        self.relevel(&before);
        self.invalidate();
    }

    // -- Volumen -------------------------------------------------------------

    fn volume(&self, i: usize) -> (f32, bool) {
        if i == 0 {
            self.mixer.device.as_ref().map_or((0.0, false), |d| (d.volume, d.muted))
        } else {
            self.mixer.apps.get(i - 1).map_or((0.0, false), |a| (a.volume, a.muted))
        }
    }

    /// Mover el volumen quita el silencio, como el control de Windows.
    fn set_volume(&mut self, i: usize, v: f32) {
        if i == 0 {
            if let Some(d) = &mut self.mixer.device {
                d.set_volume(v);
                if d.muted && v > 0.0 {
                    d.set_muted(false);
                }
            }
        } else if let Some(a) = self.mixer.apps.get_mut(i - 1) {
            a.set_volume(v);
            if a.muted && v > 0.0 {
                a.set_muted(false);
            }
        }
    }

    fn nudge(&mut self, i: usize, dv: f32) {
        let (v, _) = self.volume(i);
        // En pasos enteros de porcentaje, como el control de Windows.
        let v = ((v + dv) * 100.0).round() / 100.0;
        self.set_volume(i, v);
    }

    fn toggle_mute(&mut self, i: usize) {
        if i == 0 {
            if let Some(d) = &mut self.mixer.device {
                d.set_muted(!d.muted);
            }
        } else if let Some(a) = self.mixer.apps.get_mut(i - 1) {
            a.set_muted(!a.muted);
        }
    }

    /// Lee los picos y los deja caer suave, y avanza las animaciones.
    /// Devuelve si hay que repintar.
    unsafe fn tick(&mut self) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().clamp(0.004, 0.1);
        self.last_tick = now;
        // Una app apartada por callada vuelve a sonar: entra ya. Sin temporizador:
        // cada fotograma lo pondría a cero y no entraría hasta un silencio.
        if self.mixer.idle_woke() {
            self.refresh();
        }
        let peaks: Vec<f32> = self.mixer.apps.iter().map(App::peak).collect();
        if self.mixer.hear(&peaks) {
            self.resort_pending = true;
        }
        let mut src = Vec::with_capacity(self.rows());
        src.push(self.mixer.device.as_ref().map_or((0.0, false), |d| (d.peak(), d.muted)));
        src.extend(self.mixer.apps.iter().zip(&peaks).map(|(a, &p)| (p, a.muted)));
        let mut moved = false;
        for (s, t) in self.shown.iter_mut().zip(meter_targets(&src)) {
            let next = fall(*s, t, dt);
            if (next - *s).abs() > 0.001 {
                moved = true;
            }
            *s = next;
        }
        // Una app que suena por primera vez sube, salvo a mitad de arrastre.
        if self.resort_pending && self.drag.is_none() {
            self.resort();
            moved = true;
        }
        // Hasta llegar al alto final, aunque el tick llegue tarde.
        if self.height.busy() || (self.applied_h - self.height.to).abs() > 0.01 {
            self.apply_size();
            moved = true;
        }
        self.appeared.retain(|_, t| t.elapsed().as_secs_f32() < T_FADE);
        let playing = self.now().is_some_and(|n| n.playing);
        self.play_t.set(if playing { 1.0 } else { 0.0 }, T_ICON);
        self.lift.to = if playing { 1.0 } else { 0.0 };
        self.lift.step(dt);
        for (i, c) in CTLS.into_iter().enumerate() {
            let hot = self.enabled(c) && self.hover == Some(Hit::Ctl(c));
            let down = hot && self.pressed == Some(Hit::Ctl(c));
            self.ctl_hot[i].set(if hot { 1.0 } else { 0.0 }, 0.14);
            self.ctl_down[i].to = if down { 1.0 } else { 0.0 };
            self.ctl_down[i].step(dt);
        }
        if !self.swap.busy() {
            self.prev_art = None;
        }
        let wavy = playing && self.seeking.is_none() && self.now().is_some_and(|n| n.duration > 0.0);
        self.wave.set(if wavy { 1.0 } else { 0.0 }, T_WAVE);
        // Las barritas de cada fila, con el espectro de su propio sonido.
        let mut old = std::mem::take(&mut self.row_bars);
        let mut rows_sound = false;
        for (i, &m) in self.shown.iter().enumerate() {
            let Some(key) = self.row_key(i) else { continue };
            let mut b = old.remove(&key).unwrap_or_default();
            // De quién oír el sonido: la salida entera o el proceso de la app.
            let from = match i.checked_sub(1) {
                None => Some(Source::Output),
                Some(a) => self.mixer.apps.get(a).and_then(|a| a.sounding(b.pid())).map(Source::App),
            };
            rows_sound |= b.step(dt, m, from);
            self.row_bars.insert(key, b);
        }
        // Las olas de la canción siguen el espectro de la salida.
        let title = self.now().map_or("", |n| n.title.as_str()).to_owned();
        if title != self.song {
            self.waves.song(&title);
            self.song = title;
        }
        let bands = self.row_bars.get("").map_or([0.0; crate::audio::BANDS], |b| *b.bands());
        let loud = bands.iter().copied().fold(0.0, f32::max);
        self.swell.step(dt, if playing { loud } else { 0.0 }, playing);
        self.waves.step(dt, &bands, playing);
        // Una pintura más al acabar una animación: la última sale completa.
        // Con la ola en marcha se pinta cada fotograma (corre sola).
        let anim = !self.appeared.is_empty()
            || self.play_t.busy()
            || self.lift.busy()
            || self.ctl_hot.iter().any(Anim::busy)
            || self.ctl_down.iter().any(Spring::busy)
            || self.swap.busy()
            || self.text_in.busy()
            || self.seek_hot.busy()
            || self.wave.busy()
            || self.wave.value() > 0.01
            || rows_sound
            || self.marquee.get();
        moved |= anim || self.animating;
        self.animating = anim;
        // La línea de tiempo: solo si cambia su píxel o el segundo del reloj.
        let pos = self.now().filter(|n| n.duration > 0.0).map_or((-1, -1), |n| {
            let p = n.position_now();
            let px = (p / n.duration) as f32 * (SEEK_R - SEEK_L) * self.scale();
            (px as i32, p as i64)
        });
        if pos != self.last_pos {
            self.last_pos = pos;
            moved = true;
        }
        moved
    }

    /// Convierte la carátula de lo que suena si cambió de canción, y pone en
    /// marcha las transiciones de una canción a otra.
    unsafe fn load_art(&mut self) {
        let song = self.now().map_or_else(String::new, |n| format!("{}|{}", n.title, n.artist));
        if song != self.text_of {
            // Al abrir ya está puesto: solo entra al cambiar de canción.
            if !self.text_of.is_empty() {
                self.text_in = Anim::new(0.0);
                self.text_in.set(1.0, T_SWAP);
            }
            self.text_of = song;
        }
        let Some(m) = &self.media else {
            self.art = None;
            return;
        };
        if self.art.as_ref().is_some_and(|a| a.key == m.now.art_key) {
            return;
        }
        let px = (ART * self.scale()).round() as u32;
        let pixels = m.art.as_deref().and_then(|bytes| crate::art::decode_bytes(bytes, px));
        let art = pixels.and_then(|pixels| {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: self.dpi as f32,
                dpiY: self.dpi as f32,
            };
            let size = D2D_SIZE_U { width: px, height: px };
            let bmp = self.rt.CreateBitmap(size, Some(pixels.as_ptr().cast()), px * 4, &raw const props).ok()?;
            let brush = self.rt.CreateBitmapBrush(&bmp, None, None).ok()?;
            // A 96 ppp: un píxel del ambiente es un DIP, y se escala al pintar.
            let small = ambient(&pixels, px as usize);
            let n = AMBIENT as u32;
            let flat = D2D1_BITMAP_PROPERTIES { dpiX: 96.0, dpiY: 96.0, ..props };
            let ambient = (!small.is_empty())
                .then(|| {
                    let size = D2D_SIZE_U { width: n, height: n };
                    let bmp = self.rt.CreateBitmap(size, Some(small.as_ptr().cast()), n * 4, &raw const flat).ok()?;
                    self.rt.CreateBitmapBrush(&bmp, None, None).ok()
                })
                .flatten();
            Some(Art { key: m.now.art_key.clone(), brush, ambient, pal: crate::art::swatches(&pixels).into_iter().map(rgb).collect() })
        });
        let old = std::mem::replace(&mut self.art, art);
        if old.is_some() {
            self.prev_art = old;
            self.swap = Anim::new(0.0);
            self.swap.set(1.0, T_SWAP);
        } else if self.art.is_some() && self.prev_art.is_none() && !self.text_of.is_empty() {
            // Llega después que el título: aparece sobre el hueco.
            self.swap = Anim::new(0.0);
            self.swap.set(1.0, T_SWAP);
        }
    }

    /// Los colores de la canción: los de la carátula o, si es gris o en
    /// Classic, tonos del acento de la app (como en el widget).
    fn tones(&self) -> Vec<D2D1_COLOR_F> {
        match &self.art {
            Some(a) if WidgetStyle::active().colorful() && !a.pal.is_empty() => a.pal.clone(),
            _ => {
                let a = rgb(accent());
                vec![a, lerp(a, rgb(WHITE), 0.3), a, lerp(a, rgb(BLACK), 0.2), lerp(a, rgb(WHITE), 0.75)]
            }
        }
    }

    /// Si el control `c` se puede usar ahora.
    fn enabled(&self, c: Ctl) -> bool {
        self.now().is_some_and(|n| match c {
            Ctl::Shuffle => n.shuffle.is_some(),
            Ctl::Prev => n.can_prev,
            Ctl::Play => n.can_play,
            Ctl::Next => n.can_next,
            Ctl::Repeat => n.repeat.is_some(),
            Ctl::Seek => (n.can_seek || n.own) && n.duration > 0.0,
        })
    }

    /// Pulsar un control de la tarjeta. `f`: a qué fracción saltar (seek).
    fn control(&mut self, c: Ctl, f: f64) {
        if !self.enabled(c) {
            return;
        }
        let Some(m) = &mut self.media else { return };
        match c {
            Ctl::Shuffle => m.shuffle(),
            Ctl::Prev => m.prev(),
            Ctl::Play => m.toggle(),
            Ctl::Next => m.next(),
            Ctl::Repeat => m.repeat(),
            // Una sola orden: `Media::seek` ya mueve también la página del
            // reproductor propio (Apple Music no atiende el seek de Windows).
            Ctl::Seek => {
                let _ = m.seek(f.clamp(0.0, 1.0));
            }
        }
    }

    /// Salta `secs` segundos desde donde va (teclado en la línea de tiempo).
    fn seek_by(&mut self, secs: f64) {
        let Some(n) = self.now() else { return };
        if n.duration > 0.0 {
            let f = (n.position_now() + secs) / n.duration;
            self.control(Ctl::Seek, f);
        }
    }

    /// Ajustes y música: se cierra el mezclador y se abre lo otro.
    unsafe fn footer(&self, h: Hit) {
        self.close();
        match h {
            Hit::Settings => (self.hooks.open_settings)(),
            Hit::Music => {
                if let Some(open) = &self.hooks.open_player {
                    open();
                }
            }
            _ => {}
        }
    }

    /// Windows no tiene una forma pública de cambiar la salida
    /// predeterminada (`IPolicyConfig` no está documentada): se abre la
    /// página de sonido de Configuración, donde se elige.
    unsafe fn sound_settings(&self) {
        let _ = ShellExecuteW(None, w!("open"), w!("ms-settings:sound"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        self.close();
    }

    // -- Entrada ---------------------------------------------------------------

    fn dip(&self, lp: LPARAM) -> (f32, f32) {
        let x = f32::from(lp.0 as u16 as i16);
        let y = f32::from((lp.0 >> 16) as u16 as i16);
        let s = self.scale();
        (x / s, y / s + self.scroll)
    }

    /// Qué hay bajo (x, y): el menú de salidas, si está abierto, va encima.
    fn hit_at(&self, x: f32, y: f32) -> Option<Hit> {
        let mini = self.mini();
        if let Some(o) = &self.outputs {
            return menu_hit(x, y, o.len(), mini).map(Hit::Menu);
        }
        hit(x, y, self.mixer.apps.len(), mini, self.hooks.open_player.is_some())
    }

    unsafe fn close(&self) {
        let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }

    /// El foco a la vista si se movió con el teclado fuera de ella.
    unsafe fn reveal(&mut self) {
        let mini = self.mini();
        let (t, b) = match self.focus {
            Focus::Row(i) => (row_top(i, mini) - PAD, row_top(i, mini) + ROW + PAD),
            Focus::Ctl(_) => (0.0, PAD + now_h(mini)),
        };
        let h = self.client_h();
        if t < self.scroll {
            self.scroll = t.max(0.0);
        } else if b > self.scroll + h {
            self.scroll = (b - h).min(self.max_scroll());
        }
    }

    fn ring(&self) -> Vec<Focus> {
        let ctls: Vec<Ctl> = TAB_CTLS.into_iter().filter(|&c| self.enabled(c)).collect();
        focus_ring(&ctls, self.rows())
    }

    /// Mueve el foco entre los controles de la tarjeta (izquierda/derecha).
    fn step_ctl(&mut self, c: Ctl, back: bool) {
        let ctls: Vec<Focus> = CTLS.into_iter().filter(|&c| self.enabled(c)).map(Focus::Ctl).collect();
        if !ctls.is_empty() {
            self.focus = focus_step(&ctls, Focus::Ctl(c), back);
        }
    }

    unsafe fn key(&mut self, vk: u16) {
        let rows = self.rows();
        let big = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
        let step = if big { 0.1 } else { 0.01 };
        self.keyboard = true;
        if vk == VK_ESCAPE.0 {
            if self.outputs.take().is_none() {
                self.close();
            }
            self.invalidate();
            return;
        }
        // Un control que dejó de poder usarse suelta el foco.
        if let Focus::Ctl(c) = self.focus {
            if !self.enabled(c) {
                self.focus = Focus::Row(0);
            }
        }
        let activate = vk == VK_SPACE.0 || vk == VK_RETURN.0;
        match (self.focus, vk) {
            (_, v) if v == VK_TAB.0 => {
                let back = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
                self.focus = focus_step(&self.ring(), self.focus, back);
            }
            (Focus::Ctl(_), v) if v == VK_DOWN.0 => self.focus = Focus::Row(0),
            (Focus::Ctl(Ctl::Seek), v) if v == VK_RIGHT.0 => self.seek_by(if big { 30.0 } else { 5.0 }),
            (Focus::Ctl(Ctl::Seek), v) if v == VK_LEFT.0 => self.seek_by(if big { -30.0 } else { -5.0 }),
            (Focus::Ctl(c), v) if v == VK_RIGHT.0 || v == VK_LEFT.0 => self.step_ctl(c, v == VK_LEFT.0),
            (Focus::Ctl(Ctl::Seek), _) if activate => {}
            (Focus::Ctl(c), _) if activate => self.control(c, 0.0),
            (Focus::Row(0), v) if v == VK_UP.0 && self.enabled(Ctl::Play) => self.focus = Focus::Ctl(Ctl::Play),
            (Focus::Row(i), v) if v == VK_UP.0 => self.focus = Focus::Row(i.saturating_sub(1)),
            (Focus::Row(i), v) if v == VK_DOWN.0 => self.focus = Focus::Row((i + 1).min(rows - 1)),
            (Focus::Row(i), v) if v == VK_RIGHT.0 => self.nudge(i, step),
            (Focus::Row(i), v) if v == VK_LEFT.0 => self.nudge(i, -step),
            (Focus::Row(i), v) if v == VK_PRIOR.0 => self.nudge(i, 0.1),
            (Focus::Row(i), v) if v == VK_NEXT.0 => self.nudge(i, -0.1),
            (Focus::Row(i), v) if v == VK_HOME.0 => self.set_volume(i, 0.0),
            (Focus::Row(i), v) if v == VK_END.0 => self.set_volume(i, 1.0),
            // Espacio, Intro o M: silencio.
            (Focus::Row(i), v) if activate || v == u16::from(b'M') => self.toggle_mute(i),
            _ => return,
        }
        self.reveal();
        self.invalidate();
    }

    /// La línea de tiempo engorda bajo el ratón o mientras se arrastra.
    fn sync_seek_hot(&mut self) {
        let hot = self.hover == Some(Hit::Ctl(Ctl::Seek)) || self.seeking.is_some();
        self.seek_hot.set(if hot { 1.0 } else { 0.0 }, 0.1);
    }

    unsafe fn button_down(&mut self, x: f32, y: f32) {
        self.keyboard = false;
        // La barra de desplazamiento, en el margen derecho, se arrastra.
        if x >= W - PAD && self.outputs.is_none() && self.max_scroll() > 0.0 {
            self.scroll_drag = Some((y - self.scroll, self.scroll));
            SetCapture(self.hwnd);
            return;
        }
        let h = self.hit_at(x, y);
        // Con el menú de salidas abierto, un clic fuera solo lo cierra.
        if self.outputs.is_some() {
            match h {
                Some(m @ Hit::Menu(_)) => self.pressed = Some(m),
                _ => self.outputs = None,
            }
            self.invalidate();
            return;
        }
        match h {
            Some(Hit::Row(i, Part::Slider)) => {
                self.focus = Focus::Row(i);
                self.drag = Some(i);
                SetCapture(self.hwnd);
                self.set_volume(i, slider_value(x));
            }
            Some(Hit::Row(i, Part::Row | Part::Pct)) => self.focus = Focus::Row(i),
            // La línea de tiempo se arrastra y salta al soltar (una sola orden).
            Some(Hit::Ctl(Ctl::Seek)) if self.enabled(Ctl::Seek) => {
                self.seeking = Some(seek_value(x) as f32);
                SetCapture(self.hwnd);
            }
            Some(Hit::Ctl(c)) if !self.enabled(c) => {}
            Some(h @ Hit::Row(i, Part::Mute | Part::Device)) => {
                self.focus = Focus::Row(i);
                self.pressed = Some(h);
            }
            Some(h) => self.pressed = Some(h),
            None => {}
        }
        self.sync_seek_hot();
        self.invalidate();
    }

    unsafe fn button_up(&mut self, x: f32, y: f32) {
        if self.scroll_drag.take().is_some() {
            let _ = ReleaseCapture();
        }
        let mut resort = false;
        if self.drag.take().is_some() {
            let _ = ReleaseCapture();
            resort = self.resort_pending;
        }
        if let Some(f) = self.seeking.take() {
            let _ = ReleaseCapture();
            self.control(Ctl::Seek, f64::from(f));
        }
        let h = self.hit_at(x, y);
        if let Some(p) = self.pressed.take() {
            if h == Some(p) {
                match p {
                    Hit::Row(0, Part::Device) => self.outputs = Some(self.mixer.outputs()),
                    Hit::Row(i, _) => self.toggle_mute(i),
                    Hit::Ctl(c) => self.control(c, seek_value(x)),
                    Hit::Settings | Hit::Music => self.footer(p),
                    Hit::Menu(_) => self.sound_settings(),
                }
            }
        }
        self.hover = self.hit_at(x, y);
        self.sync_seek_hot();
        if resort {
            self.resort();
        }
        self.invalidate();
    }

    #[allow(clippy::too_many_lines)]
    unsafe fn on_msg(&mut self, m: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match m {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(self.hwnd, &raw mut ps);
                self.paint(dc);
                let _ = EndPaint(self.hwnd, &raw const ps);
            }
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_ACTIVATE => {
                // Como los menús y el control de volumen: se va al perder el foco.
                if u32::from(wp.0 as u16) == WA_INACTIVE && !PINNED.load(Ordering::Relaxed) {
                    self.close();
                }
                self.invalidate();
            }
            WM_TIMER => match wp.0 {
                T_METER => {
                    let fg = GetForegroundWindow();
                    if fg != self.hwnd && fg != self.fg_at_open && !PINNED.load(Ordering::Relaxed) {
                        self.close();
                    }
                    let busy = self.drag.is_some() || self.seeking.is_some() || self.scroll_drag.is_some();
                    if self.tick() {
                        // Vuelve a 60 Hz si estaba en reposo.
                        self.invalidate();
                    } else if !busy && self.fast.replace(false) {
                        // Nada se mueve: a 10 Hz y sin repintar.
                        SetTimer(Some(self.hwnd), T_METER, IDLE_MS, None);
                    }
                }
                T_REFRESH => {
                    let _ = KillTimer(Some(self.hwnd), T_REFRESH);
                    self.refresh();
                }
                _ => {}
            },
            WM_SESSIONS => {
                SetTimer(Some(self.hwnd), T_REFRESH, 60, None);
            }
            WM_VOLUME => {
                self.mixer.reload_volumes();
                self.invalidate();
            }
            WM_MEDIA => {
                let mini = self.mini();
                if let Some(m) = &mut self.media {
                    m.refresh();
                }
                self.load_art();
                if self.mini() != mini {
                    if self.mini() && matches!(self.focus, Focus::Ctl(_)) {
                        self.focus = Focus::Row(0);
                    }
                    self.hover = None;
                    self.place(true);
                }
                self.invalidate();
            }
            WM_DEVICE => {
                let before = HashMap::new();
                self.outputs = None;
                self.keep_rows(|ui| ui.mixer.open_device());
                // Las capturas eran de la salida anterior.
                self.row_bars.clear();
                self.measure_device();
                self.after_change(&before);
            }
            WM_DPICHANGED => {
                self.dpi = u32::from((wp.0 >> 16) as u16).max(96);
                self.icons.clear();
                self.art = None;
                self.load_art();
                self.place(false);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => self.key(wp.0 as u16),
            WM_MOUSEMOVE => {
                let (x, y) = self.dip(lp);
                self.mouse_x = x;
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    self.tracking = TrackMouseEvent(&raw mut tme).is_ok();
                }
                if let Some((y0, s0)) = self.scroll_drag {
                    let (content, client) = (self.content_h(), self.client_h());
                    self.scroll = thumb_scroll(s0, y - self.scroll - y0, content, client, self.max_scroll());
                    self.invalidate();
                } else if let Some(i) = self.drag {
                    self.set_volume(i, slider_value(x));
                    self.invalidate();
                } else if self.seeking.is_some() {
                    // Mientras se arrastra solo se enseña dónde caería.
                    self.seeking = Some(seek_value(x) as f32);
                    self.invalidate();
                } else {
                    let h = self.hit_at(x, y);
                    // Sobre la línea de tiempo la burbuja sigue al ratón.
                    if h != self.hover || h == Some(Hit::Ctl(Ctl::Seek)) {
                        self.hover = h;
                        self.sync_seek_hot();
                        self.invalidate();
                    }
                }
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.drag.is_none() && self.seeking.is_none() && self.scroll_drag.is_none() {
                    self.hover = None;
                    self.pressed = None;
                    self.sync_seek_hot();
                    self.invalidate();
                }
            }
            WM_LBUTTONDOWN => {
                let (x, y) = self.dip(lp);
                self.button_down(x, y);
            }
            WM_LBUTTONDBLCLK => {
                // Doble clic en el porcentaje: al 100 %. En lo demás cuenta
                // como un clic más (dos "siguiente" seguidos, por ejemplo).
                let (x, y) = self.dip(lp);
                match self.hit_at(x, y) {
                    Some(Hit::Row(i, Part::Pct)) if self.outputs.is_none() => {
                        self.set_volume(i, 1.0);
                        self.invalidate();
                    }
                    // El primer clic ya mandó su seek: el segundo no manda otro.
                    Some(Hit::Ctl(Ctl::Seek)) => {}
                    _ => self.button_down(x, y),
                }
            }
            WM_LBUTTONUP => {
                let (x, y) = self.dip(lp);
                self.button_up(x, y);
            }
            WM_MBUTTONDOWN => {
                // Clic central en una fila: silencio.
                let (x, y) = self.dip(lp);
                if let Some(Hit::Row(i, _)) = self.hit_at(x, y) {
                    self.focus = Focus::Row(i);
                    self.toggle_mute(i);
                    self.invalidate();
                }
            }
            WM_CAPTURECHANGED => {
                self.drag = None;
                self.seeking = None;
                self.scroll_drag = None;
                self.sync_seek_hot();
                self.invalidate();
            }
            WM_MOUSEWHEEL => {
                // La rueda sobre una fila mueve su volumen (2 % por muesca,
                // 10 % con Ctrl); en otro sitio, desplaza la lista.
                let notches = f32::from((wp.0 >> 16) as u16 as i16) / 120.0;
                let step = if wp.0 & MK_CTRL != 0 { 0.1 } else { 0.02 };
                let mut p = POINT { x: i32::from(lp.0 as u16 as i16), y: i32::from((lp.0 >> 16) as u16 as i16) };
                let _ = ScreenToClient(self.hwnd, &raw mut p);
                let s = self.scale();
                let x = p.x as f32 / s;
                let scrollable = self.max_scroll() > 0.0;
                match self.hit_at(x, p.y as f32 / s + self.scroll) {
                    Some(Hit::Row(i, part)) if wheel_sets_volume(part, scrollable) => self.nudge(i, notches * step),
                    _ if self.outputs.is_some() => {}
                    _ => {
                        self.scroll = (self.scroll - notches * 48.0).clamp(0.0, self.max_scroll());
                        self.hover = self.hit_at(x, p.y as f32 / s + self.scroll);
                    }
                }
                self.invalidate();
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    // -- Pintado -----------------------------------------------------------------

    /// Pinta en el DIB con alfa y lo copia a la ventana.
    unsafe fn paint(&mut self, dc: HDC) {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        let (w, h) = (cr.right - cr.left, cr.bottom - cr.top);
        if w <= 0 || h <= 0 {
            return;
        }
        self.load_icons();
        if self.surface.as_ref().is_none_or(|s| s.w != w || s.h != h) {
            self.surface = None;
            self.surface = surface(dc, w, h);
        }
        let Some(surf) = &self.surface else { return };
        if self.rt.BindDC(surf.dc, &raw const cr).is_err() {
            return;
        }
        let dpi = self.dpi as f32;
        self.rt.SetDpi(dpi, dpi);
        self.rt.BeginDraw();
        self.rt.Clear(Some(&match self.glass {
            // Un velo del fondo de la app sobre el acrílico, para el contraste.
            Glass::Backdrop => rgba(BG, 0.35),
            // Solo lo que haga falta para leerlo sobre un fondo claro.
            Glass::Accent => rgba(BG, self.veil),
            Glass::Solid => rgb(BG),
        }));
        self.rt.SetTransform(&self.base());
        self.paint_rows();
        self.rt.SetTransform(&Matrix3x2::identity());
        self.paint_scrollbar();
        let _ = self.rt.EndDraw(None, None);
        let _ = BitBlt(dc, 0, 0, w, h, Some(surf.dc), 0, 0, SRCCOPY);
    }

    /// La transformación del contenido (con el desplazamiento).
    fn base(&self) -> Matrix3x2 {
        Matrix3x2::translation(0.0, -self.scroll)
    }

    /// Dibuja con `f` en (cx, cy) con escala (kx, ky): para las geometrías de
    /// `Geos`, hechas alrededor de (0, 0).
    unsafe fn at(&self, cx: f32, cy: f32, kx: f32, ky: f32, f: impl FnOnce(&Self)) {
        let m = Matrix3x2 { M11: kx, M12: 0.0, M21: 0.0, M22: ky, M31: cx, M32: cy - self.scroll };
        self.rt.SetTransform(&raw const m);
        f(self);
        self.rt.SetTransform(&self.base());
    }

    unsafe fn fill_geo(&self, g: &ID2D1PathGeometry, cx: f32, cy: f32, kx: f32, ky: f32, c: D2D1_COLOR_F) {
        self.at(cx, cy, kx, ky, |s| s.rt.FillGeometry(g, s.color(c), None));
    }

    unsafe fn stroke_geo(&self, g: &ID2D1PathGeometry, cx: f32, cy: f32, k: f32, w: f32, c: D2D1_COLOR_F) {
        self.at(cx, cy, k, k, |s| s.rt.DrawGeometry(g, s.color(c), w / k, &s.round));
    }

    unsafe fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        self.brush.SetColor(&raw const c);
        &self.brush
    }

    unsafe fn text(&self, s: &str, fmt: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F) {
        let wide: Vec<u16> = s.encode_utf16().collect();
        self.rt.DrawText(
            &wide,
            fmt,
            &raw const r,
            self.color(c),
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    unsafe fn fill_rr(&self, l: f32, t: f32, r: f32, b: f32, rad: f32, c: D2D1_COLOR_F) {
        let rr = rrect(l, t, r, b, rad);
        self.rt.FillRoundedRectangle(&raw const rr, self.color(c));
    }

    /// Borde de `w` px por dentro del rectángulo.
    #[allow(clippy::too_many_arguments)]
    unsafe fn edge_rr(&self, l: f32, t: f32, r: f32, b: f32, rad: f32, c: D2D1_COLOR_F, w: f32) {
        let h = w / 2.0;
        let rr = rrect(l + h, t + h, r - h, b - h, rad - h);
        self.rt.DrawRoundedRectangle(&raw const rr, self.color(c), w, None);
    }

    /// Convierte los iconos que faltan (una vez por app).
    unsafe fn load_icons(&mut self) {
        let missing: Vec<(String, IconSrc)> = self
            .mixer
            .apps
            .iter()
            .filter(|a| !self.icons.contains_key(&a.key))
            .map(|a| (a.key.clone(), a.icon.clone()))
            .collect();
        for (key, src) in missing {
            let bmp = self.load_icon(&src);
            self.icons.insert(key, bmp);
        }
    }

    unsafe fn paint_rows(&self) {
        let mini = self.mini();
        self.paint_now(mini);
        self.paint_row(0, mini);
        let cap_t = row_top(0, mini) + ROW;
        self.text("APPS", &self.fmts.cap, rect(PAD + 4.0, cap_t + 12.0, W - PAD, cap_t + CAPTION), rgb(LO));
        if self.mixer.apps.is_empty() {
            let t = row_top(1, mini);
            self.plate(t, false, false);
            self.text("No apps are playing sound", &self.fmts.note, rect(PAD, t, W - PAD, t + ROW), rgb(LO));
        }
        for i in 1..self.rows() {
            // Las filas nuevas entran con un fundido.
            let alpha = self
                .mixer
                .apps
                .get(i - 1)
                .and_then(|a| self.appeared.get(&a.key))
                .map_or(1.0, |t| ease_out(t.elapsed().as_secs_f32() / T_FADE));
            if alpha < 1.0 {
                let params = D2D1_LAYER_PARAMETERS {
                    contentBounds: rect(-f32::MAX, -f32::MAX, f32::MAX, f32::MAX),
                    geometricMask: ManuallyDrop::new(None),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Matrix3x2::identity(),
                    opacity: alpha,
                    opacityBrush: ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS_NONE,
                };
                self.rt.PushLayer(&raw const params, &self.layer);
                self.paint_row(i, mini);
                self.rt.PopLayer();
            } else {
                self.paint_row(i, mini);
            }
        }
        self.paint_footer(mini);
        if let Some(o) = &self.outputs {
            self.paint_menu(o, mini);
        }
    }

    /// Pie: "Open RG" (los ajustes) de lado a lado y, a la derecha, la música
    /// si hay un servicio elegido.
    unsafe fn paint_footer(&self, mini: bool) {
        let t = foot_top(self.mixer.apps.len(), mini);
        let sl = W - PAD - FOOT;
        let music = self.hooks.open_player.is_some();
        let main_r = if music { sl - 6.0 } else { W - PAD };
        let buttons = [(Hit::Settings, PAD, main_r), (Hit::Music, sl, W - PAD)];
        for (h, l, r) in buttons.into_iter().take(if music { 2 } else { 1 }) {
            let hot = self.hover == Some(h);
            let down = hot && self.pressed == Some(h);
            let a = if down {
                0.05
            } else if hot {
                0.12
            } else {
                0.08
            };
            self.fill_rr(l, t, r, t + FOOT, 8.0, rgba(WHITE, a));
            self.edge_rr(l, t, r, t + FOOT, 8.0, rgba(WHITE, 0.06), 1.0);
        }
        self.text("Open RG", &self.fmts.button, rect(PAD, t, main_r, t + FOOT), rgb(HI));
        if !music {
            return;
        }
        // Dos corcheas unidas: el icono de música de los ajustes.
        let (cx, cy) = (sl + FOOT / 2.0, t + FOOT / 2.0);
        let c = self.color(rgb(if self.hover == Some(Hit::Music) { HI } else { MID }));
        let bar = [pt(cx - 3.0, cy + 5.0), pt(cx - 3.0, cy - 6.0), pt(cx + 6.0, cy - 6.0), pt(cx + 6.0, cy + 3.5)];
        for w in bar.windows(2) {
            self.rt.DrawLine(w[0], w[1], c, 1.2, &self.round);
        }
        self.rt.FillRectangle(&rect(cx - 6.5, cy + 3.5, cx - 2.4, cy + 7.0), c);
        self.rt.FillRectangle(&rect(cx + 2.5, cy + 2.0, cx + 6.6, cy + 5.5), c);
    }

    /// El menú de salidas, encima de todo, bajo el nombre del dispositivo.
    unsafe fn paint_menu(&self, outputs: &[(String, bool)], mini: bool) {
        let (l, t, r, b) = menu_rect(outputs.len(), mini);
        for (g, dy, a) in [(1.0, 2.0, 0.2), (4.0, 6.0, 0.1)] {
            self.fill_rr(l - g, t - g + dy, r + g, b + g + dy, 10.0 + g, rgba(BLACK, a));
        }
        self.fill_rr(l, t, r, b, 10.0, rgba(POP, 0.97));
        self.edge_rr(l, t, r, b, 10.0, rgba(WHITE, 0.09), 1.0);
        for k in 0..=outputs.len() {
            let it = t + 6.0 + k as f32 * MENU_ROW;
            if self.hover == Some(Hit::Menu(k)) {
                let a = if self.pressed == Some(Hit::Menu(k)) { 0.05 } else { 0.08 };
                self.fill_rr(l + 4.0, it, r - 4.0, it + MENU_ROW, 6.0, rgba(WHITE, a));
            }
            let tr = rect(l + 14.0, it, r - 34.0, it + MENU_ROW);
            if let Some((name, def)) = outputs.get(k) {
                self.text(name, &self.fmts.item, tr, rgb(if *def { HI } else { MID }));
                if *def {
                    // Marca de la predeterminada.
                    let (cx, cy) = (r - 20.0, it + MENU_ROW / 2.0);
                    let c = self.color(rgb(accent()));
                    self.rt.DrawLine(pt(cx - 4.5, cy), pt(cx - 1.5, cy + 3.0), c, 1.6, &self.round);
                    self.rt.DrawLine(pt(cx - 1.5, cy + 3.0), pt(cx + 4.5, cy - 3.5), c, 1.6, &self.round);
                }
            } else {
                self.rt.DrawLine(pt(l + 10.0, it), pt(r - 10.0, it), self.color(rgba(WHITE, 0.08)), 1.0, None);
                self.text("Sound settings\u{2026}", &self.fmts.item, tr, rgb(MID));
            }
        }
    }

    /// El icono de la app que suena (14 px junto a su nombre), si está en
    /// la lista de apps.
    fn now_icon(&self, n: &Now) -> Option<&ID2D1Bitmap> {
        let key = if n.own {
            Some("musicrg")
        } else {
            self.mixer.apps.iter().find(|a| a.name.eq_ignore_ascii_case(&n.app)).map(|a| a.key.as_str())
        }?;
        self.icons.get(key)?.as_ref()
    }

    /// Tarjeta de lo que suena: carátula con sombra, app, título y artista,
    /// la línea de tiempo con sus tiempos y los controles. Sin nada sonando,
    /// compacta.
    unsafe fn paint_now(&self, mini: bool) {
        let (l, t, r, b) = (PAD, PAD, W - PAD, PAD + now_h(mini));
        self.fill_rr(l, t, r, b, 12.0, rgba(WHITE, 0.07));
        // Detrás, la carátula difuminada: más viva sonando que en pausa, y
        // fundida con la de la canción anterior.
        if !mini {
            let (swap, lift) = (self.swap.value(), self.lift.x.clamp(0.0, 1.0));
            for (art, k) in [(&self.prev_art, 1.0 - swap), (&self.art, swap)] {
                let Some(brush) = art.as_ref().and_then(|a| a.ambient.as_ref()).filter(|_| k > 0.01) else { continue };
                let z = (r - l) / AMBIENT as f32;
                let dy = t - ((r - l) - (b - t)) / 2.0;
                brush.SetTransform(&Matrix3x2 { M11: z, M12: 0.0, M21: 0.0, M22: z, M31: l, M32: dy });
                brush.SetOpacity(k * (0.16 + 0.16 * lift));
                let card = rrect(l, t, r, b, 12.0);
                self.rt.FillRoundedRectangle(&raw const card, brush);
            }
        }
        self.edge_rr(l, t, r, b, 12.0, rgba(WHITE, 0.06), 1.0);
        let Some(now) = self.now() else {
            let (ax, ay) = (PAD + 12.0, PAD + 12.0);
            self.fill_rr(ax, ay, ax + 32.0, ay + 32.0, 8.0, rgba(WHITE, 0.08));
            self.note(ax + 16.0, ay + 16.0, 0.7, rgba(WHITE, 0.4));
            self.text("Nothing playing", &self.fmts.name, rect(ax + 46.0, ay + 7.0, r - INSET, ay + 27.0), rgb(MID));
            return;
        };
        let (ax, ay) = (PAD + INSET, PAD + INSET);
        self.paint_cover(ax + ART / 2.0, ay + ART / 2.0);
        // La app (icono y nombre), el título y el artista, centrados a lo
        // alto de la carátula.
        let tx = ax + ART + 16.0;
        let tr = W - PAD - INSET;
        let my = ay + ART / 2.0;
        let mut lx = tx;
        if let Some(icon) = self.now_icon(now) {
            let ir = rect(tx, my - 33.0, tx + 14.0, my - 19.0);
            self.rt.DrawBitmap(icon, Some(&raw const ir), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
            lx += 19.0;
        }
        self.text(&now.app, &self.fmts.cap, rect(lx, my - 34.0, tr, my - 18.0), rgb(LO));
        // Si no caben, corren en bucle (de nuevo desde el principio al cambiar
        // de canción).
        if *self.marquee_key.borrow() != now.title {
            self.marquee_key.replace(now.title.clone());
            self.marquee_at.set(Instant::now());
        }
        self.marquee.set(false);
        // Al cambiar de canción entran desde la derecha, el artista detrás.
        let p = if self.text_in.busy() { self.text_in.progress() } else { 1.0 };
        let (e1, e2) = (ease_out(p / 0.75), ease_out((p - 0.25) / 0.75));
        let (d1, d2) = (12.0 * (1.0 - e1), 12.0 * (1.0 - e2));
        self.text_run(&now.title, &self.fmts.title, rect(tx + d1, my - 14.0, tr + d1, my + 7.0), rgba(HI, e1));
        self.text_run(&now.artist, &self.fmts.name, rect(tx + d2, my + 9.0, tr + d2, my + 28.0), rgba(MID, e2));
        self.paint_timeline(now);
        for c in CTLS {
            self.paint_ctl(c, now);
        }
    }

    /// La carátula centrada en (cx, cy): en pausa se encoge, se apaga un poco
    /// y pierde sombra; al sonar crece con un rebote corto. Al cambiar de
    /// canción, la nueva se funde sobre la anterior.
    unsafe fn paint_cover(&self, cx: f32, cy: f32) {
        let lift = self.lift.x;
        let lit = lift.clamp(0.0, 1.0);
        let k = ART_PAUSED + (1.0 - ART_PAUSED) * lift;
        let swap = self.swap.value();
        let h = ART / 2.0;
        self.at(cx, cy, k, k, |s| {
            for (g, dy, a) in [(1.0, 1.0, 0.16), (3.0, 3.0, 0.09), (6.0, 6.0, 0.06), (10.0, 9.0, 0.035)] {
                let a = a * (0.45 + 0.55 * lit);
                s.fill_rr(-h - g, -h - g + dy, h + g, h + g + dy, ART_R + g, rgba(BLACK, a));
            }
            let tile = rrect(-h, -h, h, h, ART_R);
            // El hueco vacío, si no hay carátula o aún se está fundiendo.
            if s.art.is_none() || (swap < 1.0 && s.prev_art.is_none()) {
                s.fill_rr(-h, -h, h, h, ART_R, rgb(0x0024_2429));
            }
            // La anterior se queda entera debajo; sin nueva, se va ella.
            let under = if s.art.is_some() { 1.0 } else { 1.0 - swap };
            for (art, o) in [(&s.prev_art, under), (&s.art, swap)] {
                if let Some(a) = art.as_ref().filter(|_| o > 0.0) {
                    a.brush.SetTransform(&Matrix3x2::translation(-h, -h));
                    a.brush.SetOpacity(o);
                    s.rt.FillRoundedRectangle(&raw const tile, &a.brush);
                }
            }
            if lit < 1.0 {
                s.fill_rr(-h, -h, h, h, ART_R, rgba(BLACK, 0.22 * (1.0 - lit)));
            }
            s.edge_rr(-h, -h, h, h, ART_R, rgba(WHITE, 0.1), 1.0);
        });
        if self.art.is_none() {
            self.note(cx, cy, k, rgba(WHITE, 0.4 * swap));
        }
    }

    /// Línea de tiempo: pista de 4 px (6 bajo el ratón), lo sonado en el
    /// acento, los tiempos a los lados y, al pasar o arrastrar, una burbuja
    /// con el tiempo bajo el cursor.
    unsafe fn paint_timeline(&self, now: &Now) {
        let dur = now.duration;
        if dur <= 0.0 {
            return;
        }
        let seek = self.enabled(Ctl::Seek);
        let dragging = self.seeking;
        let f = dragging.unwrap_or((now.position_now() / dur).clamp(0.0, 1.0) as f32);
        let pos = f64::from(f) * dur;
        let fx = SEEK_L + (SEEK_R - SEEK_L) * f;
        let hot = self.seek_hot.value();
        let th = 4.0 + 1.5 * hot;
        // El mismo efecto y los mismos colores que el widget: los de la
        // carátula o, si es gris o en Classic, el acento de la app.
        let style = WidgetStyle::active();
        let tones = self.tones();
        let pal = &tones[..];
        let main = pal[0];
        let r = 5.5 + 1.0 * hot;
        match style {
            WidgetStyle::Classic => self.paint_seek_bars(fx, main),
            WidgetStyle::Dynamic => {
                if fx + r < SEEK_R {
                    // Lo que falta: una línea fina.
                    let tw = th - 1.5;
                    self.fill_rr(fx, SEEK_Y - tw / 2.0, SEEK_R, SEEK_Y + tw / 2.0, tw / 2.0, rgba(WHITE, 0.16));
                }
                self.paint_waves(fx, pal);
            }
            WidgetStyle::V2 => {
                self.paint_swell(fx, th, r, main);
                self.fill_rr(SEEK_L, SEEK_Y - th / 2.0, fx.max(SEEK_L + th), SEEK_Y + th / 2.0, th / 2.0, main);
            }
        }
        let v2 = style == WidgetStyle::V2;
        // Las barras planas llevan el pomo apoyado en su base.
        let ky = bars::knob_y(SEEK_Y, r, style == WidgetStyle::Classic && flat_bars());
        self.rt.FillEllipse(&circle(fx, ky + 0.5, r + 1.0), self.color(rgba(BLACK, 0.22)));
        self.rt.FillEllipse(&circle(fx, ky, r), self.color(main));
        self.rt.DrawEllipse(&circle(fx, ky, r), self.color(rgba(WHITE, if v2 { 1.0 } else { 0.3 })), if v2 { 1.6 } else { 0.6 }, None);
        if self.keyboard && self.focus == Focus::Ctl(Ctl::Seek) {
            self.edge_rr(SEEK_L - 6.0, SEEK_Y - 9.0, SEEK_R + 6.0, SEEK_Y + 9.0, 9.0, rgb(HI), 1.5);
        }
        let ty = rect(PAD + INSET - 8.0, SEEK_Y - 8.0, SEEK_L - 8.0, SEEK_Y + 8.0);
        self.text(&clock(pos), &self.fmts.time_r, ty, rgb(MID));
        let ty = rect(SEEK_R + 8.0, SEEK_Y - 8.0, W - PAD - INSET + 4.0, SEEK_Y + 8.0);
        self.text(&clock(dur), &self.fmts.time_l, ty, rgb(LO));
        // Burbuja: dónde caería el salto.
        let over = self.hover == Some(Hit::Ctl(Ctl::Seek));
        if seek && (dragging.is_some() || over) {
            let bf = dragging.unwrap_or(seek_value(self.mouse_x) as f32);
            let bx = (SEEK_L + (SEEK_R - SEEK_L) * bf).clamp(PAD + 30.0, W - PAD - 30.0);
            let (bt, bb) = (SEEK_Y - 32.0, SEEK_Y - 12.0);
            self.fill_rr(bx - 25.0, bt + 1.0, bx + 25.0, bb + 2.0, 7.0, rgba(BLACK, 0.25));
            self.fill_rr(bx - 24.0, bt, bx + 24.0, bb, 6.0, rgba(POP, 0.96));
            self.edge_rr(bx - 24.0, bt, bx + 24.0, bb, 6.0, rgba(WHITE, 0.1), 1.0);
            self.text(&clock(f64::from(bf) * dur), &self.fmts.bubble, rect(bx - 24.0, bt, bx + 24.0, bb), rgb(HI));
        }
    }

    /// Pro (`swell`): lo que falta, tan grueso como lo escuchado y tras un
    /// hueco, y las olas rellenas hasta `fx`. `th`: grosor de la línea; `r`:
    /// radio del punto.
    unsafe fn paint_swell(&self, fx: f32, th: f32, r: f32, main: D2D1_COLOR_F) {
        let white = rgb(WHITE);
        let from = fx + r + 1.1 + 3.0;
        if from + th < SEEK_R {
            let rest = D2D1_COLOR_F { a: 0.42, ..lerp(main, white, 0.7) };
            self.fill_rr(from, SEEK_Y - th / 2.0, SEEK_R, SEEK_Y + th / 2.0, th / 2.0, rest);
        }
        let (span, amp) = (fx - SEEK_L, self.wave.value());
        if amp < 0.01 || span < 4.0 {
            return;
        }
        // Cada medio píxel, para que las crestas salgan lisas.
        let n = (span * 2.0).ceil() as usize;
        for l in &crate::swell::LAYERS {
            let mut pts: Vec<_> = (0..=n)
                .map(|i| {
                    let u = i as f32 / n as f32;
                    // Se apoyan en el borde de arriba de la línea.
                    let top = SEEK_Y - th * 0.4 * (u * span / th).min(1.0);
                    pt(SEEK_L + span * u, top - amp * self.swell.height(l, u, span, HILL_H))
                })
                .collect();
            pts.push(pt(fx, SEEK_Y));
            pts.push(pt(SEEK_L, SEEK_Y));
            if let Some(g) = polygon(&self.d2d, &pts, true) {
                self.rt.FillGeometry(&g, self.color(D2D1_COLOR_F { a: l.alpha, ..lerp(main, white, l.white) }), None);
            }
        }
    }

    /// Dynamic (`waves`): cinco olas chicas, cada una de un color de la
    /// carátula, y una base que engorda hacia el punto.
    unsafe fn paint_waves(&self, fx: f32, pal: &[D2D1_COLOR_F]) {
        let (span, amp) = (fx - SEEK_L, self.wave.value());
        if amp > 0.01 && span > 12.0 {
            let n = span.ceil() as usize;
            for i in 0..crate::waves::COUNT {
                let mut pts: Vec<_> = (0..=n)
                    .map(|k| {
                        let x = span * k as f32 / n as f32;
                        pt(SEEK_L + x, SEEK_Y - amp * HILL_H * 0.9 * self.waves.height(i, x, span))
                    })
                    .collect();
                pts.push(pt(fx, SEEK_Y));
                pts.push(pt(SEEK_L, SEEK_Y));
                if let Some(g) = polygon(&self.d2d, &pts, true) {
                    // Cada una se aclara hacia arriba.
                    let c = pal[i % pal.len()];
                    let stops = [
                        D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { a: 0.5, ..c } },
                        D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { a: 0.9, ..c } },
                    ];
                    let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: pt(0.0, SEEK_Y - amp * HILL_H * 0.9 * self.waves.crest(i)),
                        endPoint: pt(0.0, SEEK_Y),
                    };
                    let grad = self
                        .rt
                        .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                        .and_then(|s| self.rt.CreateLinearGradientBrush(&raw const props, None, &s));
                    if let Ok(b) = grad {
                        self.rt.FillGeometry(&g, &b, None);
                    }
                }
            }
        }
        let band = [pt(SEEK_L, SEEK_Y - 1.4), pt(fx, SEEK_Y - 2.2), pt(fx, SEEK_Y + 2.2), pt(SEEK_L, SEEK_Y + 1.4)];
        if let Some(g) = polygon(&self.d2d, &band, true) {
            self.rt.FillGeometry(&g, self.color(pal[0]), None);
        }
    }

    /// Classic: las barritas del widget, con el espectro en lo escuchado y
    /// puntitos en lo que falta.
    unsafe fn paint_seek_bars(&self, fx: f32, main: D2D1_COLOR_F) {
        let still = Bars::default();
        let bars = self.row_bars.get("").unwrap_or(&still);
        let lit = (0..bars::COUNT).filter(|&i| BARS_L + bars::x(i) + bars::BAR_W / 2.0 <= fx).count();
        let amp = self.wave.value();
        for (i, h) in bars.heights(lit).into_iter().enumerate() {
            let l = BARS_L + bars::x(i);
            let h = bars::BAR_W + (h - bars::BAR_W) * amp;
            let c = if i < lit { fade(bars::tone(main, h), bars::alpha(h)) } else { rgba(WHITE, 0.24) };
            let (t, b) = bars::span(SEEK_Y, h, flat_bars());
            self.fill_rr(l, t, l + bars::BAR_W, b, bars::BAR_W / 2.0, c);
        }
    }

    /// Texto en una línea dentro de `r`; si no cabe, corre en bucle hacia la
    /// izquierda con los bordes fundidos (`marquee`).
    unsafe fn text_run(&self, s: &str, fmt: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F) {
        let wide: Vec<u16> = s.encode_utf16().collect();
        let Ok(layout) = self.dw.CreateTextLayout(&wide, fmt, 4000.0, r.bottom - r.top) else {
            return self.text(s, fmt, r, c);
        };
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = layout.GetMetrics(&raw mut m);
        let room = r.right - r.left;
        if m.widthIncludingTrailingWhitespace <= room {
            return self.text(s, fmt, r, c);
        }
        self.marquee.set(true);
        let (off, period) = marquee_offset(self.marquee_at.get().elapsed().as_secs_f32(), m.width);
        let edge = (12.0 / room).clamp(0.0, 0.4);
        let k = |a: f32| D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a };
        let stops = [
            D2D1_GRADIENT_STOP { position: 0.0, color: k(if off > 0.5 { 0.0 } else { 1.0 }) },
            D2D1_GRADIENT_STOP { position: edge, color: k(1.0) },
            D2D1_GRADIENT_STOP { position: 1.0 - edge, color: k(1.0) },
            D2D1_GRADIENT_STOP { position: 1.0, color: k(0.0) },
        ];
        let mask = self
            .rt
            .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
            .and_then(|coll| {
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: pt(r.left, 0.0), endPoint: pt(r.right, 0.0) };
                self.rt.CreateLinearGradientBrush(&raw const props, None, &coll)
            })
            .and_then(|b| windows::core::Interface::cast::<ID2D1Brush>(&b))
            .ok();
        let params = D2D1_LAYER_PARAMETERS {
            contentBounds: r,
            geometricMask: ManuallyDrop::new(None),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: ManuallyDrop::new(mask),
            layerOptions: D2D1_LAYER_OPTIONS_NONE,
        };
        self.rt.PushLayer(&raw const params, &self.layer);
        for x in [r.left - off, r.left - off + period] {
            self.rt.DrawTextLayout(pt(x, r.top), &layout, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
        self.rt.PopLayer();
        drop(ManuallyDrop::into_inner(params.opacityBrush));
    }

    unsafe fn paint_ctl(&self, c: Ctl, now: &Now) {
        let (cx, cy) = (ctl_x(c), CTL_Y);
        let enabled = self.enabled(c);
        let i = CTLS.iter().position(|&x| x == c).unwrap_or(2);
        let (hot, down) = (self.ctl_hot[i].value(), self.ctl_down[i].x);
        let focused = self.keyboard && self.focus == Focus::Ctl(c);
        let off = rgba(WHITE, 0.25);
        if c == Ctl::Play {
            // Crece un poco bajo el ratón y se hunde al pulsarlo, con rebote.
            let k = 1.0 + 0.05 * hot - 0.12 * down;
            let face = if enabled { lerp(rgb(HI), rgb(WHITE), hot) } else { rgba(WHITE, 0.25) };
            if enabled {
                for (g, dy, a) in [(1.0, 1.0, 0.14), (3.0, 2.5, 0.07)] {
                    self.rt.FillEllipse(&circle(cx, cy + dy, PLAY_R * k + g), self.color(rgba(BLACK, a)));
                }
            }
            self.rt.FillEllipse(&circle(cx, cy, PLAY_R * k), self.color(face));
            if focused {
                self.rt.DrawEllipse(&circle(cx, cy, PLAY_R + 3.5), self.color(rgb(HI)), 1.5, None);
            }
            // Play y pausa se funden uno en otro (120 ms).
            let p = self.play_t.value();
            let ink = rgb(BG);
            if p > 0.01 {
                let s = (0.6 + 0.4 * p) * k;
                for dx in [-3.5, 3.5] {
                    let x = cx + dx * s;
                    self.fill_rr(x - 1.75 * s, cy - 6.5 * s, x + 1.75 * s, cy + 6.5 * s, 1.0, fade(ink, p));
                }
            }
            if p < 0.99 {
                let s = (0.6 + 0.4 * (1.0 - p)) * k;
                // Un poco a la derecha: el triángulo centrado se ve corrido.
                self.fill_geo(&self.geos.play, cx + 1.0, cy, s, s, fade(ink, 1.0 - p));
            }
            return;
        }
        if hot > 0.01 {
            let disc = circle(cx, cy, 13.0 + 3.0 * hot - 1.5 * down);
            self.rt.FillEllipse(&raw const disc, self.color(rgba(WHITE, 0.1 * hot)));
        }
        if focused {
            self.rt.DrawEllipse(&circle(cx, cy, 17.0), self.color(rgb(HI)), 1.5, None);
        }
        // En reposo algo apagados: el botón de play manda.
        let ink = if enabled { rgba(HI, 0.78 + 0.22 * hot) } else { off };
        // Activos, del color de la línea de tiempo y con un punto debajo.
        let lit = if enabled { self.tones()[0] } else { off };
        let active = match c {
            Ctl::Shuffle => now.shuffle == Some(true),
            Ctl::Repeat => now.repeat.unwrap_or_default() != Loop::Off,
            _ => false,
        };
        if active {
            self.rt.FillEllipse(&circle(cx, cy + 12.0, 1.5), self.color(lit));
        }
        let line =
            |a: Vector2, b: Vector2, col: D2D1_COLOR_F| self.rt.DrawLine(a, b, self.color(col), 1.4, &self.round);
        match c {
            Ctl::Prev | Ctl::Next => {
                let s = if c == Ctl::Next { 1.0 } else { -1.0 };
                // Pulsado, empuja hacia donde va.
                let cx = cx + 3.0 * down * s;
                self.fill_geo(&self.geos.skip, cx, cy, s, 1.0, ink);
                let bx = cx + 4.5 * s;
                self.fill_rr(bx - 1.0, cy - 6.0, bx + 1.0, cy + 6.0, 0.8, ink);
            }
            Ctl::Shuffle => {
                let col = if now.shuffle == Some(true) { lit } else { ink };
                line(pt(cx - 7.0, cy - 4.0), pt(cx - 3.0, cy - 4.0), col);
                line(pt(cx - 3.0, cy - 4.0), pt(cx + 3.0, cy + 4.0), col);
                line(pt(cx + 3.0, cy + 4.0), pt(cx + 7.0, cy + 4.0), col);
                line(pt(cx - 7.0, cy + 4.0), pt(cx - 3.0, cy + 4.0), col);
                line(pt(cx - 3.0, cy + 4.0), pt(cx + 3.0, cy - 4.0), col);
                line(pt(cx + 3.0, cy - 4.0), pt(cx + 7.0, cy - 4.0), col);
                for y in [-4.0, 4.0] {
                    line(pt(cx + 5.0, cy + y - 2.0), pt(cx + 7.0, cy + y), col);
                    line(pt(cx + 5.0, cy + y + 2.0), pt(cx + 7.0, cy + y), col);
                }
            }
            Ctl::Repeat => {
                let mode = now.repeat.unwrap_or_default();
                let col = if mode == Loop::Off { ink } else { lit };
                let r = rrect(cx - 7.0, cy - 4.5, cx + 7.0, cy + 4.5, 3.5);
                self.rt.DrawRoundedRectangle(&raw const r, self.color(col), 1.4, None);
                // Flecha en el lado de arriba.
                line(pt(cx + 1.0, cy - 7.0), pt(cx + 3.5, cy - 4.5), col);
                line(pt(cx + 1.0, cy - 2.0), pt(cx + 3.5, cy - 4.5), col);
                if mode == Loop::One {
                    self.rt.FillEllipse(&circle(cx + 8.0, cy + 5.0, 4.0), self.color(lit));
                    self.text("1", &self.fmts.tiny, rect(cx + 4.0, cy + 0.5, cx + 12.0, cy + 9.5), rgb(BG));
                }
            }
            Ctl::Play | Ctl::Seek => {}
        }
    }

    /// Nota musical (escala `k`), para la carátula vacía.
    unsafe fn note(&self, cx: f32, cy: f32, k: f32, c: D2D1_COLOR_F) {
        let p = |x: f32, y: f32| pt(cx + x * k, cy + y * k);
        let head = D2D1_ELLIPSE { point: p(-4.0, 7.0), radiusX: 5.0 * k, radiusY: 4.0 * k };
        self.rt.FillEllipse(&raw const head, self.color(c));
        self.rt.DrawLine(p(0.5, 7.0), p(0.5, -9.0), self.color(c), 1.6 * k, &self.round);
        self.rt.DrawLine(p(0.5, -9.0), p(7.0, -6.0), self.color(c), 1.6 * k, &self.round);
    }

    unsafe fn plate(&self, t: f32, device: bool, hovered: bool) {
        let fill = if device { 0.085 } else { 0.05 } + if hovered { 0.03 } else { 0.0 };
        self.fill_rr(PAD, t, W - PAD, t + ROW, 8.0, rgba(WHITE, fill));
        self.edge_rr(PAD, t, W - PAD, t + ROW, 8.0, rgba(WHITE, 0.06), 1.0);
    }

    unsafe fn paint_row(&self, i: usize, mini: bool) {
        let t = row_top(i, mini);
        let mid = t + ROW / 2.0;
        let part = match self.hover {
            Some(Hit::Row(r, p)) if r == i => Some(p),
            _ => None,
        };
        self.plate(t, i == 0, part.is_some() || self.drag == Some(i));
        if self.keyboard && self.focus == Focus::Row(i) {
            self.edge_rr(PAD - 1.5, t - 1.5, W - PAD + 1.5, t + ROW + 1.5, 9.5, rgb(HI), 1.5);
        }
        let (vol, muted) = self.volume(i);
        let app = if i == 0 { None } else { self.mixer.apps.get(i - 1) };
        // Las apps que no han sonado con el mezclador abierto, atenuadas.
        let quiet = app.is_some_and(|a| !self.mixer.heard.contains(&a.key));
        // Icono.
        let (ix, iy) = (PAD + INSET, mid - ICON / 2.0);
        if let Some(a) = app {
            self.paint_icon(a, ix, iy, muted, quiet);
        } else {
            self.speaker(ix + ICON / 2.0, iy + ICON / 2.0, 1.45, vol, muted, rgb(HI));
        }
        // Arriba el nombre; abajo el deslizador y el porcentaje.
        let top = t + 9.0;
        if i == 0 {
            // El dispositivo, con su flecha: abre la lista de salidas.
            let name = self.mixer.device.as_ref().map_or("No output device", |d| d.name.as_str());
            let open = self.outputs.is_some();
            let hot = part == Some(Part::Device) || open;
            let nr = (TEXT_X + self.dev_w).min(PCT_R - 16.0);
            self.text(name, &self.fmts.name, rect(TEXT_X, top, nr, top + 20.0), rgb(if hot { WHITE } else { HI }));
            let (cx, cy) = (nr + 9.0, top + 10.0);
            let dy = if open { -2.0 } else { 2.0 };
            let c = self.color(rgb(if hot { HI } else { LO }));
            self.rt.DrawLine(pt(cx - 3.5, cy - dy), pt(cx, cy + dy), c, 1.4, &self.round);
            self.rt.DrawLine(pt(cx, cy + dy), pt(cx + 3.5, cy - dy), c, 1.4, &self.round);
        } else if let Some(a) = app {
            let c = if quiet || muted { MID } else { HI };
            self.text(&a.name, &self.fmts.name, rect(TEXT_X, top, PCT_R, top + 20.0), rgb(c));
        }
        // Porcentaje, alineado a la derecha (las cifras de Segoe UI son
        // tabulares: no baila al cambiar).
        let sy = slider_y(t);
        if part == Some(Part::Pct) {
            self.fill_rr(SLIDER_R + 6.0, sy - 10.0, PCT_R + 3.0, sy + 10.0, 5.0, rgba(WHITE, 0.07));
        }
        let pct = format!("{}", (vol * 100.0).round() as u32);
        let pc = if muted { LO } else { MID };
        self.text(&pct, &self.fmts.pct, rect(SLIDER_R + 4.0, sy - 8.5, PCT_R, sy + 10.0), rgb(pc));
        // Deslizador.
        let grab = self.drag == Some(i);
        let still = Bars::default();
        let bars = self.row_key(i).and_then(|k| self.row_bars.get(&k)).unwrap_or(&still);
        self.slider(sy, vol, bars, muted, part == Some(Part::Slider) || grab, grab);
        // Botón de silencio.
        let (ml, mt) = (MUTE_R - MUTE, mid - MUTE / 2.0);
        if part == Some(Part::Mute) {
            let a = if self.pressed == Some(Hit::Row(i, Part::Mute)) { 0.04 } else { 0.08 };
            self.fill_rr(ml, mt, MUTE_R, mt + MUTE, 6.0, rgba(WHITE, a));
        }
        let c = if muted { rgb(accent()) } else { rgb(MID) };
        self.speaker(ml + MUTE / 2.0, mid, 1.0, vol, muted, c);
    }

    /// Deslizador hecho de barritas: hasta el pomo, en el acento, suben con
    /// el sonido de la fila (en silencio, puntitos); lo que falta hasta el
    /// 100, puntitos grises. Silenciado: todo gris.
    unsafe fn slider(&self, cy: f32, v: f32, bars: &Bars, muted: bool, hot: bool, grab: bool) {
        let tx = thumb_x(v);
        let flat = flat_bars();
        let rest = rgba(WHITE, 0.24);
        let fill = if muted { rgba(WHITE, 0.4) } else { rgb(accent()) };
        // El espectro entero cabe en lo marcado, sea cual sea el volumen.
        let lit = (0..bars::COUNT).filter(|&i| BARS_L + bars::x(i) + bars::BAR_W / 2.0 <= tx).count();
        for (i, h) in bars.heights(lit).into_iter().enumerate() {
            let l = BARS_L + bars::x(i);
            let r = l + bars::BAR_W;
            // Silenciada, gris liso.
            let c = match i < lit {
                true if muted => fade(fill, bars::alpha(h)),
                true => fade(bars::tone(fill, h), bars::alpha(h)),
                false => rest,
            };
            let (t, b) = bars::span(cy, h, flat);
            self.fill_rr(l, t, r, b, bars::BAR_W / 2.0, c);
        }
        // Al arrastrar, el pomo engorda.
        let r = if grab {
            6.5
        } else if hot {
            5.5
        } else {
            4.5
        };
        let cy = bars::knob_y(cy, r, flat);
        self.rt.FillEllipse(&circle(tx, cy, r + 1.5), self.color(rgba(BLACK, 0.25)));
        let knob = if muted { rgb(MID) } else { rgb(WHITE) };
        self.rt.FillEllipse(&circle(tx, cy, r), self.color(knob));
    }

    /// Altavoz de líneas (rejilla de 16, escalada `k`) con una, dos o tres
    /// ondas según el volumen, o una cruz si está en silencio.
    unsafe fn speaker(&self, cx: f32, cy: f32, k: f32, v: f32, muted: bool, c: D2D1_COLOR_F) {
        let sw = 1.2 * k.sqrt();
        self.stroke_geo(&self.geos.speaker, cx, cy, k, sw, c);
        let p = |x: f32, y: f32| pt(cx + (x - 8.0) * k, cy + (y - 8.0) * k);
        if muted {
            self.rt.DrawLine(p(11.0, 6.0), p(15.0, 10.0), self.color(c), sw, &self.round);
            self.rt.DrawLine(p(15.0, 6.0), p(11.0, 10.0), self.color(c), sw, &self.round);
            return;
        }
        let waves = if v <= 0.0 {
            0
        } else if v < 0.34 {
            1
        } else if v < 0.67 {
            2
        } else {
            3
        };
        for g in &self.geos.waves[..waves] {
            self.stroke_geo(g, cx, cy, k, sw, c);
        }
    }

    unsafe fn paint_icon(&self, app: &App, x: f32, y: f32, muted: bool, quiet: bool) {
        let opacity = if muted {
            0.45
        } else if quiet {
            0.6
        } else {
            1.0
        };
        if let Some(Some(bmp)) = self.icons.get(&app.key) {
            let r = rect(x, y, x + ICON, y + ICON);
            self.rt.DrawBitmap(bmp, Some(&raw const r), opacity, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        } else {
            self.fill_rr(x, y, x + ICON, y + ICON, 7.0, rgba(WHITE, 0.09));
            if app.icon == IconSrc::System {
                self.speaker(x + ICON / 2.0, y + ICON / 2.0, 1.0, 1.0, false, rgba(HI, opacity));
            } else {
                let letter: String =
                    app.name.chars().find(|c| c.is_alphanumeric()).into_iter().flat_map(char::to_uppercase).collect();
                self.text(&letter, &self.fmts.letter, rect(x, y, x + ICON, y + ICON), rgba(HI, opacity));
            }
        }
        // Silenciada: el icono tachado.
        if muted {
            let (a, b) = (pt(x + 3.0, y + ICON - 3.0), pt(x + ICON - 3.0, y + 3.0));
            self.rt.DrawLine(a, b, self.color(rgba(BG, 0.85)), 4.0, &self.round);
            self.rt.DrawLine(a, b, self.color(rgb(accent())), 1.8, &self.round);
        }
    }

    /// Indicador fino a la derecha, solo si hay algo que desplazar.
    unsafe fn paint_scrollbar(&self) {
        let max = self.max_scroll();
        if max <= 0.0 {
            return;
        }
        let h = self.client_h();
        let total = h + max;
        let len = (h * h / total).max(24.0);
        let top = (h - len) * self.scroll / max;
        self.fill_rr(W - 5.0, top + 4.0, W - 2.5, top + len - 4.0, 1.5, rgba(WHITE, 0.25));
    }

    /// El icono de una app, como mapa de bits de Direct2D (al tamaño en
    /// píxeles de la pantalla, para que no se vea borroso).
    unsafe fn load_icon(&self, src: &IconSrc) -> Option<ID2D1Bitmap> {
        let px = (ICON * self.scale()).round() as i32;
        let hicon = match src {
            IconSrc::Own => {
                let hinst = GetModuleHandleW(None).ok()?;
                // El icono de la app (recurso 32512, el que pone tauri-build).
                let h = LoadImageW(Some(hinst.into()), PCWSTR(32512 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR).ok()?;
                HICON(h.0)
            }
            IconSrc::File(path) => {
                let mut large = HICON::default();
                let file = HSTRING::from(path.as_os_str());
                SHDefExtractIconW(&file, 0, 0, Some(&raw mut large), None, px as u32).ok().ok()?;
                large
            }
            IconSrc::System | IconSrc::Letter => return None,
        };
        if hicon.is_invalid() {
            return None;
        }
        let bmp = self.hicon_to_bitmap(hicon);
        let _ = DestroyIcon(hicon);
        bmp
    }

    unsafe fn hicon_to_bitmap(&self, hicon: HICON) -> Option<ID2D1Bitmap> {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let src = wic.CreateBitmapFromHICON(hicon).ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        let format = GUID_WICPixelFormat32bppPBGRA;
        conv.Initialize(
            &src,
            &raw const format,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )
        .ok()?;
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // Píxeles de pantalla: se pinta a 96 ppp en DIP y cuadra 1:1.
            dpiX: self.dpi as f32,
            dpiY: self.dpi as f32,
        };
        self.rt.CreateBitmapFromWicBitmap(&conv, Some(&raw const props)).ok()
    }
}

unsafe fn surface(dc: HDC, w: i32, h: i32) -> Option<Surface> {
    let mem = CreateCompatibleDC(Some(dc));
    if mem.is_invalid() {
        return None;
    }
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // de arriba abajo
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let Ok(bmp) = CreateDIBSection(Some(mem), &raw const bi, DIB_RGB_COLORS, &raw mut bits, None, 0) else {
        let _ = DeleteDC(mem);
        return None;
    };
    let old = SelectObject(mem, bmp.into());
    Some(Surface { dc: mem, bmp, old, w, h })
}

unsafe fn fmts(dw: &IDWriteFactory) -> Option<Fmts> {
    let mut coll = None;
    dw.GetSystemFontCollection(&raw mut coll, false).ok()?;
    let has = |name: &HSTRING| {
        let (mut i, mut ok) = (0u32, BOOL(0));
        coll.as_ref().is_some_and(|c| c.FindFamilyName(name, &raw mut i, &raw mut ok).is_ok() && ok.as_bool())
    };
    let ui = {
        let v = HSTRING::from("Segoe UI Variable Text");
        if has(&v) {
            v
        } else {
            HSTRING::from("Segoe UI")
        }
    };
    let f = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT, para: DWRITE_PARAGRAPH_ALIGNMENT| {
        let fmt = dw
            .CreateTextFormat(
                &ui,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(para);
        if let Ok(sign) = dw.CreateEllipsisTrimmingSign(&fmt) {
            let trim =
                DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = fmt.SetTrimming(&raw const trim, &sign);
        }
        Some(fmt)
    };
    let (l, r, c) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_ALIGNMENT_CENTER);
    let (near, center) = (DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    Some(Fmts {
        title: f(15.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, l, near)?,
        time_l: f(11.0, DWRITE_FONT_WEIGHT_NORMAL, l, center)?,
        time_r: f(11.0, DWRITE_FONT_WEIGHT_NORMAL, r, center)?,
        bubble: f(11.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, c, center)?,
        button: f(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, c, center)?,
        name: f(13.0, DWRITE_FONT_WEIGHT_NORMAL, l, near)?,
        item: f(13.0, DWRITE_FONT_WEIGHT_NORMAL, l, center)?,
        pct: f(12.0, DWRITE_FONT_WEIGHT_NORMAL, r, near)?,
        cap: f(11.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, l, near)?,
        letter: f(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, c, center)?,
        note: f(12.0, DWRITE_FONT_WEIGHT_NORMAL, c, center)?,
        tiny: f(7.5, DWRITE_FONT_WEIGHT_BOLD, c, center)?,
    })
}

fn pt(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

fn rrect(l: f32, t: f32, r: f32, b: f32, rad: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: rect(l, t, r, b), radiusX: rad, radiusY: rad }
}

/// De `a` a `b` (0-1), color a color.
fn lerp(a: D2D1_COLOR_F, b: D2D1_COLOR_F, k: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: a.r + (b.r - a.r) * k, g: a.g + (b.g - a.g) * k, b: a.b + (b.b - a.b) * k, a: a.a + (b.a - a.a) * k }
}

/// Texto que corre: quieto un momento al principio de cada vuelta, luego a
/// velocidad fija. Devuelve el desplazamiento y lo que mide una vuelta
/// (texto + hueco), donde va la segunda copia.
fn marquee_offset(t: f32, width: f32) -> (f32, f32) {
    const HOLD: f32 = 1.6;
    const SPEED: f32 = 30.0;
    let period = width + 40.0;
    let cycle = HOLD + period / SPEED;
    let u = t % cycle;
    (if u < HOLD { 0.0 } else { (u - HOLD) * SPEED }, period)
}

fn circle(x: f32, y: f32, r: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE { point: pt(x, y), radiusX: r, radiusY: r }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if let Some(r) = with_ui(|ui| if ui.hwnd == h { ui.on_msg(m, wp, lp) } else { None }).flatten() {
        return r;
    }
    DefWindowProcW(h, m, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marquee_loops() {
        // Quieto al principio; una vuelta entera vuelve a cero.
        assert!(marquee_offset(0.5, 200.0).0.abs() < f32::EPSILON);
        let (_, period) = marquee_offset(0.0, 200.0);
        let cycle = 1.6 + period / 30.0;
        assert!(marquee_offset(cycle + 0.1, 200.0).0.abs() < f32::EPSILON);
        assert!(marquee_offset(3.0, 200.0).0 > 0.0);
    }

    #[test]
    fn loudness_is_zero_in_silence_and_grows_in_decibels() {
        assert!(loudness(0.0).abs() < f32::EPSILON);
        assert!((loudness(1.0) - 1.0).abs() < 1e-4);
        assert!((loudness(0.01) - 1.0 / 3.0).abs() < 1e-3);
        assert!(loudness(0.1) > loudness(0.01));
    }

    /// Bug B1: el medidor de cada fila sale solo de su propio pico.
    #[test]
    fn each_meter_follows_only_its_own_peak() {
        let quiet = [(0.3, false), (0.0, false), (0.5, false), (0.0, false)];
        let mut loud = quiet;
        loud[2].0 = 1.0;
        let (a, b) = (meter_targets(&quiet), meter_targets(&loud));
        for i in [0, 1, 3] {
            assert!((a[i] - b[i]).abs() < f32::EPSILON, "la fila {i} se movió con otra");
        }
        assert!(b[2] > a[2]);
        assert!(b[1].abs() < f32::EPSILON && b[3].abs() < f32::EPSILON);
        // Silenciada no marca nada aunque suene.
        assert!(meter_targets(&[(1.0, true)])[0].abs() < f32::EPSILON);
        // Sube al momento y cae suave.
        assert!((fall(0.2, 0.9, 0.016) - 0.9).abs() < f32::EPSILON);
        let down = fall(0.9, 0.0, 0.016);
        assert!(down < 0.9 && down > 0.8);
    }

    #[test]
    fn slider_maps_both_ends_and_clamps() {
        assert!(slider_value(thumb_x(0.0)).abs() < 1e-4);
        assert!((slider_value(thumb_x(1.0)) - 1.0).abs() < 1e-4);
        assert!((slider_value(thumb_x(0.37)) - 0.37).abs() < 1e-4);
        assert!(slider_value(-100.0).abs() < f32::EPSILON);
        assert!((slider_value(W + 100.0) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn rows_do_not_overlap_and_fit_the_content() {
        for mini in [false, true] {
            // El dispositivo, bajo la tarjeta de lo que suena.
            assert!(row_top(0, mini) >= PAD + now_h(mini));
            for n in 0..6 {
                for i in 1..=n.max(1) {
                    assert!(row_top(i, mini) >= row_top(i - 1, mini) + ROW, "fila {i} pisa la anterior");
                }
                assert!(foot_top(n, mini) >= row_top(n.max(1), mini) + ROW, "el pie pisa la última fila");
                assert!((content_h(n, mini) - (foot_top(n, mini) + FOOT + PAD)).abs() < 0.01);
            }
        }
        // Sin nada sonando, la tarjeta es compacta (no 200 px vacíos).
        assert!(content_h(3, false) - content_h(3, true) >= NOW_H - NOW_MINI - 0.01);
    }

    #[test]
    fn hit_finds_slider_mute_and_percent_of_each_row() {
        for mini in [false, true] {
            let t = row_top(2, mini);
            let sy = slider_y(t);
            assert_eq!(hit(thumb_x(0.5), sy, 2, mini, true), Some(Hit::Row(2, Part::Slider)));
            assert_eq!(hit(thumb_x(1.0), sy, 2, mini, true), Some(Hit::Row(2, Part::Slider)));
            assert_eq!(hit(MUTE_R - MUTE / 2.0, t + ROW / 2.0, 2, mini, true), Some(Hit::Row(2, Part::Mute)));
            assert_eq!(hit(f32::midpoint(SLIDER_R, PCT_R) + 4.0, sy, 2, mini, true), Some(Hit::Row(2, Part::Pct)));
            assert_eq!(hit(PAD + 2.0, t + 4.0, 2, mini, true), Some(Hit::Row(2, Part::Row)));
            // Entre filas y fuera de las placas, nada.
            assert_eq!(hit(thumb_x(0.5), t - GAP / 2.0, 2, mini, true), None);
            assert_eq!(hit(2.0, t + 10.0, 2, mini, true), None);
            // Debajo del pie no hay nada.
            assert_eq!(hit(thumb_x(0.5), content_h(2, mini) + 5.0, 2, mini, true), None);
        }
    }

    #[test]
    fn only_the_device_name_opens_the_outputs() {
        let t0 = row_top(0, false);
        assert_eq!(hit(TEXT_X + 20.0, t0 + 18.0, 2, false, true), Some(Hit::Row(0, Part::Device)));
        let t1 = row_top(1, false);
        assert_eq!(hit(TEXT_X + 20.0, t1 + 18.0, 2, false, true), Some(Hit::Row(1, Part::Row)));
        // El menú: cada salida y, al final, "Sound settings".
        let (l, t, r, b) = menu_rect(2, false);
        assert!(b - t >= 3.0 * MENU_ROW && r > l);
        assert_eq!(menu_hit(l + 20.0, t + 6.0 + MENU_ROW / 2.0, 2, false), Some(0));
        assert_eq!(menu_hit(l + 20.0, t + 6.0 + 1.5 * MENU_ROW, 2, false), Some(1));
        assert_eq!(menu_hit(l + 20.0, t + 6.0 + 2.5 * MENU_ROW, 2, false), Some(2));
        assert_eq!(menu_hit(l - 5.0, t + 20.0, 2, false), None);
        assert_eq!(menu_hit(l + 20.0, b + 5.0, 2, false), None);
    }

    #[test]
    fn hit_finds_the_player_controls_and_the_footer() {
        for c in CTLS {
            assert_eq!(hit(ctl_x(c), CTL_Y, 2, false, true), Some(Hit::Ctl(c)));
            // Con la tarjeta compacta no hay controles.
            assert_ne!(hit(ctl_x(c), CTL_Y, 2, true, true), Some(Hit::Ctl(c)));
        }
        let ft = foot_top(2, false) + FOOT / 2.0;
        assert_eq!(hit(W / 2.0, ft, 2, false, true), Some(Hit::Settings));
        assert_eq!(hit(W - PAD - FOOT / 2.0, ft, 2, false, true), Some(Hit::Music));
        // Sin servicio de música, "Open RG" ocupa todo el pie.
        assert_eq!(hit(W - PAD - FOOT / 2.0, ft, 2, false, false), Some(Hit::Settings));
        // Los controles caben en la tarjeta y no se pisan.
        assert!(ctl_x(Ctl::Shuffle) - 20.0 >= PAD && ctl_x(Ctl::Repeat) + 20.0 <= W - PAD);
    }

    /// La línea de tiempo: 20 px de alto para el clic, de punta a punta
    /// entre los dos tiempos.
    #[test]
    fn timeline_has_a_20px_hit_area_between_the_times() {
        assert_eq!(hit(W / 2.0, SEEK_Y, 2, false, true), Some(Hit::Ctl(Ctl::Seek)));
        assert_eq!(hit(W / 2.0, SEEK_Y - 10.0, 2, false, true), Some(Hit::Ctl(Ctl::Seek)));
        assert_eq!(hit(W / 2.0, SEEK_Y + 10.0, 2, false, true), Some(Hit::Ctl(Ctl::Seek)));
        assert_ne!(hit(W / 2.0, SEEK_Y - 11.0, 2, false, true), Some(Hit::Ctl(Ctl::Seek)));
        assert_ne!(hit(W / 2.0, SEEK_Y + 11.0, 2, false, true), Some(Hit::Ctl(Ctl::Seek)));
        assert!(seek_value(SEEK_L).abs() < 1e-6 && (seek_value(SEEK_R) - 1.0).abs() < 1e-6);
        assert!((seek_value(f32::midpoint(SEEK_L, SEEK_R)) - 0.5).abs() < 1e-6);
        // Los tiempos tienen su hueco a los lados.
        const { assert!(SEEK_L - 8.0 - (PAD + 6.0) >= TIME_W && W - PAD - 6.0 - (SEEK_R + 8.0) >= TIME_W) };
    }

    /// Sin scroll, la rueda sobre cualquier parte de una fila mueve su
    /// volumen; con scroll, sobre el icono o el nombre desplaza la lista.
    #[test]
    fn wheel_scrolls_over_the_name_when_the_list_scrolls() {
        for p in [Part::Row, Part::Slider, Part::Pct, Part::Mute, Part::Device] {
            assert!(wheel_sets_volume(p, false), "{p:?} sin scroll");
        }
        assert!(!wheel_sets_volume(Part::Row, true));
        assert!(!wheel_sets_volume(Part::Device, true));
        for p in [Part::Slider, Part::Pct, Part::Mute] {
            assert!(wheel_sets_volume(p, true), "{p:?} con scroll");
        }
    }

    /// Arrastrar la barra: lo que se mueve el ratón, a escala del contenido.
    #[test]
    fn dragging_the_scrollbar_scales_to_the_content() {
        assert!((thumb_scroll(0.0, 10.0, 1000.0, 500.0, 500.0) - 20.0).abs() < 1e-4);
        assert!(thumb_scroll(100.0, -500.0, 1000.0, 500.0, 500.0).abs() < f32::EPSILON);
        assert!((thumb_scroll(100.0, 900.0, 1000.0, 500.0, 500.0) - 500.0).abs() < f32::EPSILON);
    }

    #[test]
    fn tab_goes_through_usable_controls_then_rows() {
        let ring = focus_ring(&[Ctl::Seek, Ctl::Play], 3);
        assert_eq!(focus_step(&ring, Focus::Ctl(Ctl::Seek), false), Focus::Ctl(Ctl::Play));
        assert_eq!(focus_step(&ring, Focus::Ctl(Ctl::Play), false), Focus::Row(0));
        assert_eq!(focus_step(&ring, Focus::Row(2), false), Focus::Ctl(Ctl::Seek));
        assert_eq!(focus_step(&ring, Focus::Ctl(Ctl::Seek), true), Focus::Row(2));
        // Un control que ya no se puede usar no está en el anillo.
        assert_eq!(focus_step(&ring, Focus::Ctl(Ctl::Next), false), Focus::Ctl(Ctl::Seek));
        // Sin nada sonando, solo las filas.
        let rows = focus_ring(&[], 2);
        assert_eq!(focus_step(&rows, Focus::Row(1), false), Focus::Row(0));
    }

    #[test]
    fn animations_ease_out_and_retarget_from_where_they_are() {
        assert!(ease_out(0.0).abs() < f32::EPSILON && (ease_out(1.0) - 1.0).abs() < f32::EPSILON);
        assert!(ease_out(0.5) > 0.5, "sale rápida y frena al final");
        let mut a = Anim::new(10.0);
        assert!(!a.busy() && (a.value() - 10.0).abs() < f32::EPSILON);
        a.set(20.0, 60.0);
        assert!(a.busy() && a.value() < 11.0);
        // Cambiar de destino a medio camino sigue desde donde iba.
        a.set(0.0, 0.0);
        assert!(!a.busy() && a.value().abs() < f32::EPSILON);
    }

    #[test]
    fn the_veil_only_darkens_bright_backgrounds() {
        assert!(veil(0.0).abs() < f32::EPSILON && veil(0.2).abs() < f32::EPSILON);
        assert!(veil(0.5) < veil(1.0) && veil(1.0) > 0.6 && veil(1.0) < 0.8);
    }

    #[test]
    fn the_cover_springs_past_its_target_and_settles() {
        let mut s = Spring::new(0.0);
        s.to = 1.0;
        let mut top = 0f32;
        for _ in 0..120 {
            s.step(1.0 / 60.0);
            top = top.max(s.x);
        }
        assert!(top > 1.0 && top < 1.12, "rebote corto: {top}");
        assert!(!s.busy() && (s.x - 1.0).abs() < f32::EPSILON);
        // Un tick muy tardío no lo dispara.
        s.to = 0.0;
        s.step(5.0);
        assert!(s.x > -0.2 && s.x < 1.0);
    }

    #[test]
    fn the_ambient_keeps_the_colors_and_softens_the_edges() {
        let px = 64;
        // Mitad izquierda azul, derecha roja (BGRA).
        let art: Vec<u8> =
            (0..px * px).flat_map(|i| if i % px < px / 2 { [200, 0, 0, 255] } else { [0, 0, 200, 255] }).collect();
        let a = ambient(&art, px);
        assert_eq!(a.len(), AMBIENT * AMBIENT * 4);
        assert!(a[0] > 180 && a[2] < 20, "la esquina sigue azul");
        let mid = (AMBIENT / 2) * 4;
        assert!(a[mid] > 40 && a[mid + 2] > 40, "en medio se mezclan");
        assert!(ambient(&art, 4).is_empty() && ambient(&[], px).is_empty());
    }

    /// Abre el mezclador de verdad y espera a que se cierre (Esc o clic fuera).
    #[test]
    #[ignore = "abre una ventana y espera a que se cierre"]
    fn open_and_wait() {
        PINNED.store(true, Ordering::Relaxed);
        // `RG_CYCLE`: un estilo cada 2,5 s, para ver los tres.
        if std::env::var_os("RG_CYCLE").is_some() {
            std::thread::spawn(|| loop {
                for style in WidgetStyle::ALL {
                    style.activate();
                    std::thread::sleep(std::time::Duration::from_millis(2500));
                }
            });
        }
        let hooks = Hooks {
            open_player: Some(Box::new(|| {})),
            open_settings: Box::new(|| {}),
        };
        // SAFETY: este hilo de test hace de hilo `rg-mixer`.
        unsafe { thread_main(hooks, None) };
    }

    #[test]
    fn opens_next_to_the_tray_wherever_the_taskbar_is() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let (w, h, m) = (380, 300, 12);
        // Abajo (lo normal): esquina de abajo a la derecha.
        let work = RECT { bottom: 1032, ..mon };
        assert_eq!(corner(mon, work, w, h, m, None), (1920 - 380 - 12, 1032 - 300 - 12));
        // Arriba.
        let work = RECT { top: 48, ..mon };
        assert_eq!(corner(mon, work, w, h, m, None), (1920 - 380 - 12, 48 + 12));
        // A la izquierda.
        let work = RECT { left: 60, ..mon };
        assert_eq!(corner(mon, work, w, h, m, None), (60 + 12, 1080 - 300 - 12));
        // A la derecha.
        let work = RECT { right: 1860, ..mon };
        assert_eq!(corner(mon, work, w, h, m, None), (1860 - 380 - 12, 1080 - 300 - 12));
        // Desde el widget: encima de él, alineado a su izquierda.
        let work = RECT { bottom: 1032, ..mon };
        let widget = RECT { left: 300, top: 1036, right: 640, bottom: 1076 };
        assert_eq!(corner(mon, work, w, h, m, Some(widget)), (300, 1032 - 300 - 12));
        // Pegado al borde izquierdo: sigue alineado con él.
        let widget = RECT { left: 6, top: 1036, right: 386, bottom: 1076 };
        assert_eq!(corner(mon, work, w, h, m, Some(widget)), (6, 1032 - 300 - 12));
        // Si no cabe, se queda dentro de la pantalla.
        let widget = RECT { left: 1800, top: 1036, right: 1900, bottom: 1076 };
        assert_eq!(corner(mon, work, w, h, m, Some(widget)), (1920 - 380 - 12, 1032 - 300 - 12));
    }
}
