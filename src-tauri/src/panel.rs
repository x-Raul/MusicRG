//! Ventana de ajustes: nativa (Win32 + Direct2D por software), como el widget.
//!
//! No existe hasta que se abre: entonces se lanza un hilo `rg-settings` con
//! su ventana y su bucle de mensajes, y al cerrarla se destruye todo y el
//! hilo termina. Cerrada no ocupa memoria ni CPU; abierta, 1-3 MB.
//!
//! Los ajustes van repartidos en pestañas (`Tab`): se ve una a la vez y la
//! ventana mide lo que ocupa esa, así que nunca hay una columna larga.
//!
//! Solo pinta cuando algo cambia. Los interruptores y la aguja del dial se
//! mueven al refresco de la pantalla, y solo mientras se mueven;
//! quietos, el único temporizador es el que lee la resolución cada segundo.
//!
//! El dial es un instrumento de verdad: escala logarítmica en octavas de
//! 16 ms a 0,5 ms (cada marca mayor, la mitad que la anterior) y la aguja
//! marca la resolución que tiene el sistema ahora (`NtQueryTimerResolution`).
//!
//! Sobre `unsafe`: todo lo `unsafe` de este módulo envuelve Win32, Direct2D y
//! DirectWrite, y solo se llama desde el hilo `rg-settings`, con los objetos
//! que posee `Ui`, que viven tanto como la ventana.

use std::cell::RefCell;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{
    DwmFlush, DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::settings::{self, accent, Accent, Player, Settings, TaskbarStyle, TimerMode, WidgetStyle, FREE_OPTIONS, SCREEN_MINUTES, SEARCH_MINUTES};
use crate::timer::{self, Global, Res};

/// Lo que se puede cambiar desde la ventana.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Widget,
    Others,
    Flat,
    Caps,
    KeepAwake,
    Autostart,
    /// Descargar el reproductor cuando no se usa.
    /// Espacio en el Explorador abre Quick Look.
    QuickLook,
    /// Modo global del timer (registro, con UAC). Lo gestiona la ventana.
    Global,
    /// IA local en el buscador.
    Ai,
}

/// Lo que el usuario cambió.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Toggle(Key, bool),
    Timer(TimerMode),
    Player(Player),
    /// Dirección propia ya comprobada (`settings::clean_url`).
    CustomUrl(String),
    /// "Screen care": encendido y minutos sin actividad.
    ScreenCare(bool, u32),
    /// "Free memory when idle" (como en `FREE_OPTIONS`).
    FreeIdle(Option<u32>),
    Taskbar(TaskbarStyle),
    /// Estilo del widget y de la barra del reproductor.
    Style(WidgetStyle),
    /// Color de acento de toda la app.
    Accent(Accent),
    /// Discos que el buscador se salta (bit 0 = `A:`).
    SearchSkip(u32),
    /// Minutos que el buscador sigue listo tras cerrarlo.
    SearchAwake(u32),
}

/// Valores que la ventana enseña (los da quien la abre).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Values {
    pub prefs: Settings,
    pub autostart: bool,
    pub custom_url: String,
    /// Minutos de "Screen care".
    pub screen_minutes: u32,
    /// Minutos que el buscador sigue listo tras cerrarlo.
    pub search_minutes: u32,
    /// "Free memory when idle" (como en `FREE_OPTIONS`).
    pub free_minutes: Option<u32>,
}

/// Cómo habla la ventana con el resto de la app. Se llaman en el hilo de la
/// ventana: no deben esperar al hilo principal.
pub struct Hooks {
    pub read: Box<dyn Fn() -> Values + Send>,
    pub write: Box<dyn Fn(Change) + Send>,
    /// Abre el reproductor con el servicio elegido.
    pub open_music: Box<dyn Fn() + Send>,
}

static HWND_OPEN: AtomicIsize = AtomicIsize::new(0);
const WM_REFRESH: u32 = WM_APP + 1;
/// `wparam` = 1 si el registro se escribió.
const WM_GLOBAL_DONE: u32 = WM_APP + 2;
const T_ANIM: usize = 1;
const T_POLL: usize = 2;

/// Abre la ventana, o la trae al frente si ya está abierta.
pub fn open(hooks: Hooks) {
    let h = HWND_OPEN.load(Ordering::Acquire);
    if h != 0 {
        let hwnd = HWND(h as _);
        // SAFETY: si la ventana ya no existe, estas llamadas solo fallan.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rg-settings".into())
        // SAFETY: este hilo nuevo es el hilo `rg-settings`.
        .spawn(move || unsafe { thread_main(hooks) });
}

/// Algo cambió fuera (menú de la bandeja): la ventana, si está abierta, relee.
pub fn refresh() {
    let h = HWND_OPEN.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: sin punteros; si la ventana ya no existe solo falla.
        let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_REFRESH, WPARAM(0), LPARAM(0)) };
    }
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

// ---------------------------------------------------------------------------
// Paleta: la de MusicRG (theme.css). Jerarquía de tonos: fondo y placas
// bajos, estructura media, texto alto y un solo acento encendido.

const BG: u32 = 0x000b_0b0f;
const CARD: u32 = 0x0013_1318;
const CARD_EDGE: u32 = 0x0022_222a;
const HOVER: u32 = 0x001a_1a21;
const RULE: u32 = 0x0020_2028;
const FACE: u32 = 0x000e_0e12;
const BEZEL: u32 = 0x002c_2c35;
const LO: u32 = 0x007e_7e8a;
const FAINT: u32 = 0x003a_3a44;
const MID: u32 = 0x00b4_b4bf;
const HI: u32 = 0x00f2_f2f5;
/// Avisos de error: rojos siempre, sea cual sea el acento.
const ERROR: u32 = 0x00ff_4d6d;

fn rgb(hex: u32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((hex >> 16) & 0xff) as f32 / 255.0,
        g: ((hex >> 8) & 0xff) as f32 / 255.0,
        b: (hex & 0xff) as f32 / 255.0,
        a: 1.0,
    }
}

/// Color con transparencia `a` (0 = nada, 1 = opaco).
fn rgba(hex: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { a, ..rgb(hex) }
}

fn mix(a: u32, b: u32, k: f32) -> D2D1_COLOR_F {
    lerp(rgb(a), rgb(b), k)
}

fn lerp(a: D2D1_COLOR_F, b: D2D1_COLOR_F, k: f32) -> D2D1_COLOR_F {
    let l = |x: f32, y: f32| x + (y - x) * k;
    D2D1_COLOR_F { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: 1.0 }
}

/// COLORREF de DWM: 0x00BBGGRR.
fn colorref(hex: u32) -> u32 {
    (hex & 0xff) << 16 | (hex & 0xff00) | (hex >> 16) & 0xff
}

// ---------------------------------------------------------------------------
// Iconos: rejilla de 16, líneas rectas de 1 px como los del menú.

#[derive(Clone, Copy)]
enum Sh {
    /// Línea (x1, y1, x2, y2).
    L(f32, f32, f32, f32),
    /// Polilínea abierta.
    P(&'static [(f32, f32)]),
    /// Rectángulo de líneas (izq, arriba, der, abajo).
    R(f32, f32, f32, f32),
    /// Rectángulo relleno (x, y, ancho, alto).
    F(f32, f32, f32, f32),
    /// Círculo de línea (cx, cy, radio).
    C(f32, f32, f32),
}
use Sh::{C, F, L, P, R};

const IC_WIDGET: &[Sh] = &[R(1.5, 2.5, 14.5, 13.5), L(1.5, 10.5, 14.5, 10.5), F(10.0, 11.0, 3.0, 2.0)];
const IC_OTHERS: &[Sh] =
    &[R(1.5, 5.5, 10.5, 14.5), P(&[(5.5, 5.5), (5.5, 1.5), (14.5, 1.5), (14.5, 10.5), (10.5, 10.5)])];
const IC_FLAT: &[Sh] = &[
    L(1.5, 14.5, 14.5, 14.5),
    F(2.0, 9.0, 2.0, 5.0),
    F(5.5, 4.0, 2.0, 10.0),
    F(9.0, 7.0, 2.0, 7.0),
    F(12.5, 10.0, 2.0, 4.0),
];
const IC_CAPS: &[Sh] =
    &[R(3.5, 7.5, 12.5, 14.5), P(&[(5.5, 7.5), (5.5, 2.5), (10.5, 2.5), (10.5, 7.5)]), F(7.5, 10.0, 1.0, 2.5)];
const IC_AWAKE: &[Sh] = &[
    R(2.5, 6.5, 10.5, 14.5),
    P(&[(10.5, 8.5), (13.5, 8.5), (13.5, 11.5), (10.5, 11.5)]),
    L(4.5, 1.5, 4.5, 3.5),
    L(6.5, 2.5, 6.5, 4.5),
    L(8.5, 1.5, 8.5, 3.5),
];
const IC_START: &[Sh] = &[
    P(&[(8.5, 1.5), (14.5, 1.5), (14.5, 14.5), (8.5, 14.5)]),
    L(1.5, 8.0, 10.5, 8.0),
    P(&[(7.5, 5.0), (10.5, 8.0), (7.5, 11.0)]),
];
const IC_TIMER: &[Sh] =
    &[C(8.0, 9.5, 5.5), L(6.0, 1.5, 10.0, 1.5), L(8.0, 1.5, 8.0, 4.0), L(8.0, 9.5, 8.0, 6.5), L(12.0, 4.0, 13.5, 2.5)];
const IC_GAMES: &[Sh] = &[
    R(1.5, 4.5, 14.5, 12.5),
    L(3.5, 8.5, 7.5, 8.5),
    L(5.5, 6.5, 5.5, 10.5),
    F(10.0, 6.5, 1.5, 1.5),
    F(12.0, 9.0, 1.5, 1.5),
];

const IC_MEMORY: &[Sh] = &[
    R(1.5, 4.5, 14.5, 11.5),
    F(3.5, 6.5, 3.0, 3.0),
    F(9.5, 6.5, 3.0, 3.0),
    L(3.5, 11.5, 3.5, 13.5),
    L(6.5, 11.5, 6.5, 13.5),
    L(9.5, 11.5, 9.5, 13.5),
    L(12.5, 11.5, 12.5, 13.5),
];
/// Pantalla con la barra de abajo a trazos: la barra que deja ver el fondo.
const IC_CLEAR_TASKBAR: &[Sh] =
    &[R(1.5, 2.5, 14.5, 13.5), L(3.0, 11.0, 5.0, 11.0), L(7.0, 11.0, 9.0, 11.0), L(11.0, 11.0, 13.0, 11.0)];
/// Monitor con su pie y una media luna: la pantalla que se duerme.
const IC_SCREEN: &[Sh] = &[
    R(1.5, 2.5, 14.5, 11.5),
    L(8.0, 11.5, 8.0, 14.5),
    L(5.0, 14.5, 11.0, 14.5),
    P(&[(9.5, 4.5), (7.5, 5.0), (6.5, 7.0), (7.5, 9.0), (9.5, 9.5)]),
];
/// Destello de cuatro puntas: la IA.
const IC_AI: &[Sh] = &[
    P(&[(8.0, 1.5), (9.5, 6.5), (14.5, 8.0), (9.5, 9.5), (8.0, 14.5), (6.5, 9.5), (1.5, 8.0), (6.5, 6.5), (8.0, 1.5)]),
    L(13.0, 1.5, 13.0, 4.5),
    L(11.5, 3.0, 14.5, 3.0),
];
/// Disco duro: caja, ranura y testigo.
const IC_DRIVE: &[Sh] = &[R(1.5, 4.5, 14.5, 11.5), L(3.5, 8.0, 8.5, 8.0), F(11.0, 7.0, 2.0, 2.0)];
/// Flecha que sale de una caja: abrir en su ventana.
const IC_OPEN: &[Sh] = &[
    P(&[(7.0, 3.5), (2.5, 3.5), (2.5, 13.5), (12.5, 13.5), (12.5, 9.0)]),
    P(&[(9.5, 2.5), (13.5, 2.5), (13.5, 6.5)]),
    L(7.5, 8.5, 13.5, 2.5),
];
const IC_SEARCH: &[Sh] = &[C(6.5, 6.5, 4.5), L(10.0, 10.0, 14.0, 14.0)];
/// Tuerca hexagonal: el sistema.
const IC_NUT: &[Sh] =
    &[P(&[(4.5, 2.0), (11.5, 2.0), (15.0, 8.0), (11.5, 14.0), (4.5, 14.0), (1.0, 8.0), (4.5, 2.0)]), C(8.0, 8.0, 2.75)];
/// Gota de pintura: el color de acento.
const IC_ACCENT: &[Sh] = &[
    P(&[(8.0, 1.5), (4.0, 7.0), (3.5, 10.0), (5.0, 13.0), (8.0, 14.5), (11.0, 13.0), (12.5, 10.0), (12.0, 7.0), (8.0, 1.5)]),
    F(7.0, 9.0, 2.0, 2.0),
];
const IC_MUSIC: &[Sh] = &[
    L(5.5, 2.5, 13.5, 2.5),
    L(5.5, 2.5, 5.5, 11.5),
    L(13.5, 2.5, 13.5, 10.5),
    F(2.5, 10.0, 3.5, 3.0),
    F(10.5, 9.0, 3.5, 3.0),
];

// ---------------------------------------------------------------------------
// Contenido y medidas (en DIP: 1 = 1 px a escala 100 %)

// Dos medidas mandan en todo: `PAD` (20) es el margen de fuera, de la
// ventana a lo primero que se ve (placas y rótulos), igual en los cuatro
// lados; `INSET` (16) el de dentro, del borde de la placa a su contenido
// (iconos, dial, interruptores y selectores), igual a izquierda y derecha.
// Se mide a la tinta: lo que cuenta es dónde empieza el trazo, no la caja.
const W: f32 = 460.0;
const PAD: f32 = 20.0;
const INSET: f32 = 16.0;
/// El selector de pestañas: el raíl por el que corre el carro y, debajo, su
/// regla graduada.
const HEADER: f32 = 12.0;
const RAIL_H: f32 = 34.0;
const TABS_H: f32 = RAIL_H + 11.0;
/// Ancho de cada estación, en el orden de `TABS`: lo que pide su rótulo.
const TAB_W: [f32; 5] = [114.0, 71.0, 78.0, 79.0, 78.0];
/// Lado del icono de cada estación y su hueco hasta el rótulo.
const TAB_ICON: f32 = 13.0;
const TAB_GAP: f32 = 5.0;
/// Del selector a la placa de la página.
const PAGE_GAP: f32 = 12.0;
/// Lo que tarda en entrar una página (s) y desde cuánto se desliza.
const PAGE_S: f32 = 0.18;
const PAGE_DX: f32 = 22.0;
/// Muelle del carro: rigidez (rad/s) y amortiguación. Por debajo de 1 se pasa
/// un pelo y vuelve, como una pieza que cae en su muesca.
const SPRING_W: f32 = 26.0;
const SPRING_Z: f32 = 0.7;
const ROW: f32 = 48.0;
/// Radio del dial y margen de su placa a cada lado (placa = 2 * (r + m)).
const DIAL_R: f32 = 55.0;
const DIAL_M: f32 = 8.0;
/// El dial va en una placa cuadrada con `INSET` a la izquierda, arriba y abajo.
const GAUGE: f32 = 2.0 * (DIAL_R + DIAL_M + INSET);
/// Pie: la ruta de los ajustes y la versión. Su tinta va de `t + 14` a
/// `t + 24`: quedan `PAD` filas libres hasta el borde.
const FOOTER: f32 = 24.0 + PAD;
const ICON: f32 = 20.0;
/// Los iconos llenos (de 1,5 a 14,5 en su rejilla de 16) empiezan a pintar
/// ~1 px dentro de su caja: así su trazo cae en la línea de `INSET`, como el
/// dial, los selectores y las divisorias.
const ICON_X: f32 = PAD + INSET - 1.0;
/// Del icono al texto, lo mismo que del borde de la placa al icono.
const TEXT_X: f32 = PAD + INSET + ICON + 14.0;
/// Borde derecho del contenido de una placa (interruptores, selectores...).
const RIGHT_X: f32 = W - PAD - INSET;
const SW_W: f32 = 44.0;
const SW_H: f32 = 20.0;
/// Fila con selector de varias opciones (texto arriba, segmentos debajo, de
/// lado a lado de la placa). Del canto de la fila al texto y del selector al
/// canto siguiente queda lo mismo (~11 px).
const CHOICE: f32 = 82.0;
const SEG_H: f32 = 26.0;
/// Fila con el campo de la dirección propia.
const FIELD: f32 = 56.0;
const FIELD_H: f32 = 28.0;
/// Las pestañas, en el orden en que se pintan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    /// La principal: con la que se abre la ventana.
    #[default]
    Performance,
    Music,
    Widget,
    Search,
    System,
}

const TABS: [Tab; 5] = [Tab::Performance, Tab::Music, Tab::Widget, Tab::Search, Tab::System];

impl Tab {
    /// Rótulo, grabado en mayúsculas en el selector.
    fn label(self) -> &'static str {
        match self {
            Self::Performance => "PERFORMANCE",
            Self::Music => "MUSIC",
            Self::Widget => "WIDGET",
            Self::Search => "SEARCH",
            Self::System => "SYSTEM",
        }
    }

    fn icon(self) -> &'static [Sh] {
        match self {
            Self::Performance => IC_TIMER,
            Self::Music => IC_MUSIC,
            Self::Widget => IC_WIDGET,
            Self::Search => IC_SEARCH,
            Self::System => IC_NUT,
        }
    }
}

enum Item {
    /// La fila de pestañas.
    Tabs,
    /// Empieza la página de una pestaña: lo que sigue va en su placa.
    Page(Tab),
    Toggle(Key, &'static str, &'static [Sh]),
    Gauge,
    /// Selector de varias opciones.
    Choice(Pick, &'static str, &'static [Sh]),
    /// Campo de texto para la dirección propia (solo con "Custom").
    UrlField,
    /// Discos del buscador: un segmento por disco fijo, varios a la vez.
    Drives(&'static str, &'static [Sh]),
    /// Dónde se guardan los ajustes y la versión.
    Footer,
}

/// Posición de "Custom" en el selector de servicio.
const CUSTOM: usize = 3;

/// Qué elige cada selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Timer,
    /// Minutos que el buscador sigue listo tras cerrarlo.
    Awake,
    Player,
    /// "Screen care": apagado o minutos.
    Screen,
    /// Fondo de la barra de tareas de Windows.
    Taskbar,
    /// Estilo del widget (clásico, dinámico, Pro).
    Style,
    /// Color de acento: muestras de color en vez de rótulos.
    Accent,
    /// "Free memory when idle": apagado, al cerrar o minutos.
    FreeIdle,
}

const PICKS: [Pick; 8] = [
    Pick::Timer,
    Pick::Awake,
    Pick::Player,
    Pick::Screen,
    Pick::Taskbar,
    Pick::Style,
    Pick::Accent,
    Pick::FreeIdle,
];

impl Pick {
    fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Timer => &["Off", "Always"],
            Self::Player => &["Apple", "Spotify", "YT Music", "Custom", "Off"],
            Self::Screen => &["Off", "5 min", "10 min", "15 min", "30 min", "60 min"],
            Self::Taskbar => &["Windows", "Clear", "Blur"],
            Self::Style => &["Classic", "Dynamic", "Pro"],
            // Los de `SEARCH_MINUTES`.
            Self::Awake => &["Always", "5 min", "10 min", "15 min", "30 min", "60 min"],
            Self::FreeIdle => &["Off", "Instant", "5 min", "10 min", "15 min", "30 min", "60 min"],
            // En el orden de `Accent::ALL`.
            Self::Accent => &["Red", "Orange", "Yellow", "Green", "Blue", "Purple", "Pink", "Windows", "Song"],
        }
    }
}

const ITEMS: &[Item] = &[
    Item::Tabs,
    Item::Page(Tab::Performance),
    Item::Gauge,
    Item::Choice(Pick::Timer, "Timer resolution 0.5 ms", IC_TIMER),
    Item::Toggle(Key::Global, "Apply to games", IC_GAMES),
    Item::Page(Tab::Music),
    Item::Choice(Pick::Player, "Music service", IC_MUSIC),
    Item::UrlField,
    Item::Choice(Pick::FreeIdle, "Free memory when idle", IC_MEMORY),
    Item::Page(Tab::Widget),
    Item::Toggle(Key::Widget, "Taskbar widget", IC_WIDGET),
    Item::Choice(Pick::Style, "Widget style", IC_MUSIC),
    Item::Choice(Pick::Accent, "Accent color", IC_ACCENT),
    Item::Toggle(Key::Others, "Show other apps", IC_OTHERS),
    Item::Toggle(Key::Flat, "Flat audio bars", IC_FLAT),
    Item::Page(Tab::Search),
    Item::Toggle(Key::QuickLook, "Quick Look with Space in Explorer", IC_OTHERS),
    Item::Toggle(Key::Ai, "Local AI search", IC_AI),
    Item::Choice(Pick::Awake, "Keep search ready", IC_TIMER),
    Item::Drives("Drives to search", IC_DRIVE),
    Item::Page(Tab::System),
    Item::Toggle(Key::Autostart, "Start with Windows", IC_START),
    Item::Toggle(Key::Caps, "Caps Lock toast", IC_CAPS),
    Item::Choice(Pick::Taskbar, "Taskbar background", IC_CLEAR_TASKBAR),
    Item::Toggle(Key::KeepAwake, "Keep PC awake", IC_AWAKE),
    Item::Choice(Pick::Screen, "Screen care", IC_SCREEN),
    Item::Footer,
];

/// Cuántos interruptores hay (para las animaciones).
const TOGGLES: usize = 9;

/// Qué se está viendo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct View {
    tab: Tab,
    /// El servicio elegido es "Custom" (se ve el campo de la dirección).
    custom: bool,
}

/// Pestaña a la que pertenece el elemento `idx`; `None` si se ve en todas.
fn tab_of(idx: usize) -> Option<Tab> {
    if matches!(ITEMS[idx], Item::Tabs | Item::Footer) {
        return None;
    }
    ITEMS[..=idx].iter().rev().find_map(|it| if let Item::Page(t) = it { Some(*t) } else { None })
}

/// ¿Se ve el elemento `idx`?
fn visible(idx: usize, view: View) -> bool {
    if matches!(ITEMS[idx], Item::UrlField) && !view.custom {
        return false;
    }
    tab_of(idx).is_none_or(|t| t == view.tab)
}

/// Posición vertical de cada elemento: (arriba, abajo); los ocultos miden 0.
/// Devuelve también el alto total.
fn layout(view: View) -> (Vec<(f32, f32)>, f32) {
    let mut y = HEADER;
    let mut out = Vec::with_capacity(ITEMS.len());
    for (i, it) in ITEMS.iter().enumerate() {
        let h = match it {
            _ if !visible(i, view) => 0.0,
            Item::Tabs => TABS_H,
            Item::Page(_) => PAGE_GAP,
            Item::Toggle(..) => ROW,
            Item::Gauge => GAUGE,
            Item::Choice(..) | Item::Drives(..) => CHOICE,
            Item::UrlField => FIELD,
            Item::Footer => FOOTER,
        };
        out.push((y, y + h));
        y += h;
    }
    (out, y)
}

/// Un paso de `dt` segundos del muelle del carro: (posición, velocidad).
fn spring(x: f32, v: f32, goal: f32, dt: f32) -> (f32, f32) {
    let v = v + (SPRING_W * SPRING_W * (goal - x) - 2.0 * SPRING_Z * SPRING_W * v) * dt;
    (x + v * dt, v)
}

/// Bordes (izq, der) de la estación `i`.
fn tab_span(i: usize) -> (f32, f32) {
    let l = PAD + TAB_W[..i].iter().sum::<f32>();
    (l, l + TAB_W[i])
}

/// Bordes del carro en la posición `pos` (en estaciones): entre dos, a medio
/// camino también de ancho; pasado un extremo, sigue recto.
fn sled_span(pos: f32) -> (f32, f32) {
    let i = (pos.max(0.0) as usize).min(TABS.len() - 2);
    let ((l0, r0), (l1, r1)) = (tab_span(i), tab_span(i + 1));
    let k = pos - i as f32;
    (l0 + (l1 - l0) * k, r0 + (r1 - r0) * k)
}

/// Pestaña bajo `x`.
fn tab_at(x: f32) -> Option<Tab> {
    (0..TABS.len()).find(|&i| (tab_span(i).0..tab_span(i).1).contains(&x)).map(|i| TABS[i])
}

/// ¿Se puede pulsar (pestañas, interruptor o selector)?
fn interactive(idx: usize) -> bool {
    matches!(ITEMS[idx], Item::Tabs | Item::Toggle(..) | Item::Choice(..) | Item::Drives(..))
}

/// ¿Va dentro de la placa de su página?
fn in_plate(it: &Item) -> bool {
    matches!(it, Item::Toggle(..) | Item::Gauge | Item::Choice(..) | Item::UrlField | Item::Drives(..))
}

/// Caja del selector de una fila que empieza en `t`: (izq, arriba, der, abajo).
/// Va de lado a lado de la placa, con `INSET` a cada lado.
fn seg_box(t: f32) -> (f32, f32, f32, f32) {
    (PAD + INSET, t + 45.0, RIGHT_X, t + 45.0 + SEG_H)
}

/// Segmento bajo `x` en un selector de `n` opciones.
fn seg_at(x: f32, n: usize) -> Option<usize> {
    let (l, _, r, _) = seg_box(0.0);
    (l..r).contains(&x).then(|| (((x - l) / ((r - l) / n as f32)) as usize).min(n - 1))
}

/// Caja del campo de texto de una fila que empieza en `t`: justo debajo del
/// selector de servicio y del mismo ancho.
fn field_box(t: f32) -> (f32, f32, f32, f32) {
    (PAD + INSET, t, RIGHT_X, t + FIELD_H)
}

/// Posición del interruptor `idx` entre los interruptores (para `anim`).
fn slot(idx: usize) -> Option<usize> {
    matches!(ITEMS[idx], Item::Toggle(..))
        .then(|| ITEMS[..idx].iter().filter(|it| matches!(it, Item::Toggle(..))).count())
}

fn subtitle(key: Key, ui: &Ui) -> String {
    match key {
        Key::Widget => "What's playing, or a volume button when it's quiet".into(),
        Key::Others => "Browser, Spotify\u{2026} when RG is idle".into(),
        Key::Flat => "Bars rest on a baseline".into(),
        Key::Caps => "Shows when Caps Lock turns on or off".into(),
        // Screen care sigue apagando la pantalla aunque esto esté activo.
        Key::KeepAwake if ui.vals.prefs.screen_care => "No sleep; Screen care still turns the screen off".into(),
        Key::KeepAwake => "No sleep, the screen stays on".into(),
        Key::Autostart => "Only the widget and tray at sign-in".into(),
        Key::QuickLook => "Space previews the selected file, like on a Mac".into(),
        Key::Ai => "Search by meaning with your local model (ai.json)".into(),
        Key::Global => {
            if ui.global_busy {
                "Waiting for administrator approval\u{2026}".into()
            } else if ui.global_failed {
                "Not changed: administrator approval needed".into()
            } else {
                match ui.global {
                    Global::Off => "Off: only RG gets it (admin)".into(),
                    Global::On => "On: every app and game shares it".into(),
                    Global::OnAfterRestart => "On after you restart Windows".into(),
                    Global::OffAfterRestart => "Off after you restart Windows".into(),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------

struct Fmts {
    title: IDWriteTextFormat,
    sub: IDWriteTextFormat,
    /// Rótulos grabados en mayúsculas del instrumento (9 px).
    cap: IDWriteTextFormat,
    unit: IDWriteTextFormat,
    small_r: IDWriteTextFormat,
    tiny: IDWriteTextFormat,
    /// Texto de los segmentos, centrado.
    seg: IDWriteTextFormat,
}

#[allow(clippy::struct_excessive_bools)]
struct Ui {
    hwnd: HWND,
    hooks: Hooks,
    dw: IDWriteFactory,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    square: ID2D1StrokeStyle,
    /// Puntas y esquinas redondas: arcos del dial y segmentos de la pantalla.
    round: ID2D1StrokeStyle,
    fmts: Fmts,
    dpi: u32,
    rows: Vec<(f32, f32)>,
    view: View,
    vals: Values,
    global: Global,
    global_busy: bool,
    global_failed: bool,
    res: Option<Res>,
    /// La pantalla revolviendo cifras (ver `Scramble`).
    scramble: Option<Scramble>,
    /// 0 = apagado, 1 = encendido, por interruptor (orden de `ITEMS`).
    anim: [f32; TOGGLES],
    /// Ángulo actual de la aguja (radianes).
    needle: f32,
    /// Posición del carro de las pestañas, en pestañas, y su velocidad.
    tab_pos: f32,
    tab_vel: f32,
    /// Solo queda el carro por llegar: basta con repintar su franja.
    rail_only: bool,
    /// Entrada de la página: 0 = acaba de cambiar, 1 = en su sitio.
    page: f32,
    /// De qué lado entra la página: 1 = derecha, -1 = izquierda.
    page_dir: f32,
    /// Alto de la ventana (px) mientras va hacia el de la página nueva.
    win_h: Option<f32>,
    /// Por interruptor: 0 = en reposo, 1 = ratón encima.
    sw_hover: [f32; TOGGLES],
    /// Por selector (`Pick as usize`): posición del carro, en segmentos.
    seg_pos: [f32; PICKS.len()],
    /// Por selector: 0 = en "Off", 1 = encendido (testigo del carro).
    seg_lit: [f32; PICKS.len()],
    /// Índices de `ITEMS`.
    hover: Option<usize>,
    pressed: Option<usize>,
    focus: usize,
    /// El foco se dibuja solo si se usa el teclado.
    keyboard: bool,
    still: bool,
    animating: bool,
    /// Cuándo se dio el último paso de animación: los pasos miden el tiempo
    /// real, sea cual sea el refresco de la pantalla.
    last_step: std::time::Instant,
    tracking: bool,
    /// Desplazamiento vertical del contenido (DIP).
    scroll: f32,
    /// Última x del ratón (DIP), para el segmento bajo el cursor.
    mouse_x: f32,
    /// ¿Está el ratón sobre el icono o el título de "Music service"?
    on_music: bool,
    /// Campo de texto nativo (EDIT) para la dirección propia.
    edit: HWND,
    edit_font: HFONT,
    edit_brush: HBRUSH,
    /// La dirección escrita no vale (no es `https://`).
    url_error: bool,
    /// Discos fijos (letras), para elegir en cuáles busca el buscador.
    drives: Vec<char>,
    /// Disco con el foco de teclado en esa fila (flechas y espacio).
    drive_cur: usize,
}

/// # Safety
/// Solo desde el hilo `rg-settings`.
unsafe fn thread_main(hooks: Hooks) {
    let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
    if let Some(hwnd) = create_window() {
        if let Some(ui) = Ui::new(hwnd, hooks) {
            UI.with(|u| *u.borrow_mut() = Some(ui));
            HWND_OPEN.store(hwnd.0 as isize, Ordering::Release);
            with_ui(|ui| ui.place());
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            SetTimer(Some(hwnd), T_POLL, 1000, None);
            let mut msg = MSG::default();
            loop {
                // Animando, un fotograma por refresco de la pantalla: el
                // temporizador de Windows solo llega cada ~31 ms y se ve a
                // saltos. Quieta, el hilo duerme hasta el siguiente mensaje.
                if with_ui(|ui| ui.animating).unwrap_or(false) {
                    // Un WM_PAINT pendiente se pinta con el fotograma: por su
                    // cuenta sería pintar todo dos veces en el mismo refresco.
                    if !PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool()
                        || (msg.message == WM_PAINT && msg.hwnd == hwnd)
                    {
                        with_ui(|ui| ui.tick());
                        let _ = UpdateWindow(hwnd);
                        if DwmFlush().is_err() {
                            std::thread::sleep(std::time::Duration::from_millis(8));
                        }
                        continue;
                    }
                    if msg.message == WM_QUIT {
                        break;
                    }
                } else if !GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
                    break;
                }
                // Enter en el campo de la dirección: se aplica (el EDIT de una
                // línea no avisa de Enter por sí solo).
                if msg.message == WM_KEYDOWN && msg.wParam.0 == usize::from(VK_RETURN.0) {
                    let applied = with_ui(|ui| {
                        (msg.hwnd == ui.edit).then(|| {
                            ui.apply_url();
                        })
                    });
                    if applied.flatten().is_some() {
                        continue;
                    }
                }
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        } else {
            crate::log::line("settings: Direct2D/DirectWrite setup failed");
            let _ = DestroyWindow(hwnd);
        }
    } else {
        crate::log::line("settings: window creation failed");
    }
    HWND_OPEN.store(0, Ordering::Release);
    // Suelta Direct2D/DirectWrite antes de cerrar COM.
    UI.with(|u| drop(u.borrow_mut().take()));
    if com {
        CoUninitialize();
    }
}

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);

unsafe fn create_window() -> Option<HWND> {
    let hinst = GetModuleHandleW(None).ok()?;
    let class = w!("MusicRGSettings");
    // El icono de la app (recurso 32512, el que pone tauri-build).
    let icon = LoadIconW(Some(hinst.into()), PCWSTR(32512 as _)).unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hIcon: icon,
        hIconSm: icon,
        ..Default::default()
    };
    RegisterClassExW(&raw const wc); // la segunda vez falla y vale la primera
                                     // Se crea escondida en el monitor del ratón (el de la bandeja) y `place`
                                     // la mide y la centra con el DPI de ese monitor.
    let mut pt = POINT::default();
    let _ = GetCursorPos(&raw mut pt);
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        class,
        w!("RG Tools"),
        STYLE,
        pt.x,
        pt.y,
        1,
        1,
        None,
        None,
        Some(hinst.into()),
        None,
    )
    .ok()?;
    let on = BOOL(1);
    let attr = |a, v: *const std::ffi::c_void, n: usize| {
        let _ = DwmSetWindowAttribute(hwnd, a, v, n as u32);
    };
    attr(DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const on).cast(), 4);
    // Barra de título del color de la ventana (Windows 11).
    for (a, c) in [(DWMWA_CAPTION_COLOR, BG), (DWMWA_BORDER_COLOR, CARD_EDGE), (DWMWA_TEXT_COLOR, MID)] {
        let c = colorref(c);
        attr(a, (&raw const c).cast(), 4);
    }
    Some(hwnd)
}

fn reduced_motion() -> bool {
    let mut on = BOOL(1);
    // SAFETY: `on` es local y del tamaño que pide la acción.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    !on.as_bool()
}

impl Ui {
    unsafe fn new(hwnd: HWND, hooks: Hooks) -> Option<Self> {
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            // Por software: ni GPU ni los DLL de Direct3D en memoria.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            ..Default::default()
        };
        let rt = d2d.CreateDCRenderTarget(&raw const props).ok()?;
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
        let brush = rt.CreateSolidColorBrush(&rgb(HI), None).ok()?;
        let stroke = |cap, join| {
            let props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: cap,
                endCap: cap,
                dashCap: D2D1_CAP_STYLE_FLAT,
                lineJoin: join,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            };
            d2d.CreateStrokeStyle(&raw const props, None).ok()
        };
        let square = stroke(D2D1_CAP_STYLE_SQUARE, D2D1_LINE_JOIN_MITER)?;
        let round = stroke(D2D1_CAP_STYLE_ROUND, D2D1_LINE_JOIN_ROUND)?;
        let fmts = Fmts::new(&dw)?;
        let vals = (hooks.read)();
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("EDIT"),
            &HSTRING::from(vals.custom_url.as_str()),
            WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
            0,
            0,
            1,
            1,
            Some(hwnd),
            None,
            GetModuleHandleW(None).ok().map(Into::into),
            None,
        )
        .ok()?;
        let _ = SendMessageW(edit, 0x00C5 /* EM_LIMITTEXT */, Some(WPARAM(2000)), None);
        let edit_brush = CreateSolidBrush(COLORREF(colorref(FACE)));
        let view = View { custom: vals.prefs.player == Player::Custom, ..View::default() };
        let mut ui = Self {
            hwnd,
            hooks,
            dw,
            rt,
            brush,
            square,
            round,
            fmts,
            dpi: GetDpiForWindow(hwnd).max(96),
            rows: layout(view).0,
            view,
            vals,
            global: timer::global(),
            global_busy: false,
            global_failed: false,
            res: timer::query(),
            scramble: None,
            anim: [0.0; TOGGLES],
            needle: 0.0,
            tab_pos: 0.0,
            tab_vel: 0.0,
            rail_only: false,
            page: 1.0,
            page_dir: 1.0,
            win_h: None,
            sw_hover: [0.0; TOGGLES],
            seg_pos: [0.0; PICKS.len()],
            seg_lit: [0.0; PICKS.len()],
            hover: None,
            pressed: None,
            focus: (0..ITEMS.len()).find(|&i| interactive(i)).unwrap_or(0),
            keyboard: false,
            still: reduced_motion(),
            animating: false,
            last_step: std::time::Instant::now(),
            tracking: false,
            mouse_x: 0.0,
            on_music: false,
            scroll: 0.0,
            edit,
            edit_font: HFONT::default(),
            edit_brush,
            url_error: false,
            drives: crate::search::drive_letters(),
            drive_cur: 0,
        };
        // Arranca ya en su sitio: sin animación al abrir.
        for (i, k) in toggle_keys().enumerate() {
            ui.anim[i] = f32::from(u8::from(ui.value(k)));
        }
        ui.needle = ui.needle_target();
        ui.snap();
        ui.set_edit_font();
        Some(ui)
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// Tamaño y posición: centrada en la zona de trabajo de su monitor.
    unsafe fn place(&mut self) {
        let (w, h) = self.outer_size();
        let work = self.work_area();
        let x = work.left + ((work.right - work.left) - w).max(0) / 2;
        let y = work.top + ((work.bottom - work.top) - h).max(0) / 2;
        let _ = SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }

    /// Tamaño exterior (con la barra de título) para la pestaña que se ve.
    /// Si no cabe en la pantalla, se queda en el alto de la pantalla y el
    /// contenido se desplaza con la rueda.
    unsafe fn outer_size(&self) -> (i32, i32) {
        let (_, h) = layout(self.view);
        let s = self.scale();
        let mut r = RECT { left: 0, top: 0, right: (W * s).round() as i32, bottom: (h * s).round() as i32 };
        let _ = AdjustWindowRectExForDpi(&raw mut r, STYLE, false, WINDOW_EX_STYLE::default(), self.dpi);
        let work = self.work_area();
        let max_h = work.bottom - work.top;
        let h = if max_h > 0 { (r.bottom - r.top).min(max_h) } else { r.bottom - r.top };
        (r.right - r.left, h)
    }

    /// Cuánto se puede desplazar el contenido (DIP): lo que no cabe.
    unsafe fn max_scroll(&self) -> f32 {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        let visible_h = (cr.bottom - cr.top) as f32 / self.scale();
        (layout(self.view).1 - visible_h).max(0.0)
    }

    unsafe fn scroll_by(&mut self, dy: f32) {
        let s = (self.scroll + dy).clamp(0.0, self.max_scroll());
        if (s - self.scroll).abs() > 0.01 {
            self.scroll = s;
            self.place_edit();
            self.invalidate();
        }
    }

    unsafe fn work_area(&self) -> RECT {
        let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &raw mut mi).as_bool() {
            mi.rcWork
        } else {
            RECT::default()
        }
    }

    /// Cambia de pestaña: el carro corre hasta ella, la página entra desde ese
    /// lado y la ventana va al alto de la nueva.
    unsafe fn set_tab(&mut self, tab: Tab) {
        if tab == self.view.tab {
            return;
        }
        self.page_dir = if tab as usize > self.view.tab as usize { 1.0 } else { -1.0 };
        self.view.tab = tab;
        self.scroll = 0.0;
        // El foco no se queda en una fila que ya no se ve.
        if !visible(self.focus, self.view) {
            self.focus = 0;
        }
        if self.still {
            self.relayout();
        } else {
            let mut r = RECT::default();
            let _ = GetWindowRect(self.hwnd, &raw mut r);
            self.rows = layout(self.view).0;
            self.page = 0.0;
            self.win_h = Some((r.bottom - r.top) as f32);
            self.place_edit();
        }
        self.animate();
    }

    /// Un paso de `dt` segundos de la página y del alto de la ventana.
    /// Devuelve `true` si ya están en su sitio.
    unsafe fn step_page(&mut self, dt: f32) -> bool {
        if self.page >= 1.0 && self.win_h.is_none() {
            return true;
        }
        self.page = (self.page + dt / PAGE_S).min(1.0);
        if let Some(h) = self.win_h {
            let target = self.outer_size().1 as f32;
            let h = h + (target - h) * (1.0 - (-dt / 0.045).exp());
            if (target - h).abs() < 1.0 {
                self.win_h = None;
                self.relayout();
            } else {
                self.win_h = Some(h);
                self.resize(self.outer_size().0, h.round() as i32);
            }
        }
        if self.page >= 1.0 {
            self.place_edit();
        }
        self.page >= 1.0 && self.win_h.is_none()
    }

    /// La pestaña siguiente (o la anterior), en círculo.
    unsafe fn cycle_tab(&mut self, back: bool) {
        let n = TABS.len();
        let step = if back { n - 1 } else { 1 };
        self.set_tab(TABS[(self.view.tab as usize + step) % n]);
    }

    /// Recalcula las filas y ajusta el tamaño de la ventana (crece hacia
    /// abajo; si se saldría de la pantalla, se mueve lo justo).
    unsafe fn relayout(&mut self) {
        self.rows = layout(self.view).0;
        let (w, h) = self.outer_size();
        self.win_h = None;
        self.resize(w, h);
        self.scroll = self.scroll.min(self.max_scroll());
        self.place_edit();
        self.invalidate();
    }

    /// Tamaño exterior nuevo sin mover la ventana, salvo que se saliera de la
    /// pantalla: entonces, lo justo.
    unsafe fn resize(&self, w: i32, h: i32) {
        let mut r = RECT::default();
        let _ = GetWindowRect(self.hwnd, &raw mut r);
        let work = self.work_area();
        let top = r.top.min(work.bottom - h).max(work.top);
        let left = r.left.min(work.right - w).max(work.left);
        let _ = SetWindowPos(self.hwnd, None, left, top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }

    fn value(&self, k: Key) -> bool {
        let p = self.vals.prefs;
        match k {
            Key::Widget => p.widget,
            Key::Others => p.others,
            Key::Flat => p.flat,
            Key::Caps => p.caps,
            Key::KeepAwake => p.keep_awake,
            Key::Autostart => self.vals.autostart,
            Key::QuickLook => p.quicklook_explorer,
            Key::Ai => p.ai,
            Key::Global => self.global.wanted(),
        }
    }

    fn set_value(&mut self, k: Key, on: bool) {
        let p = &mut self.vals.prefs;
        match k {
            Key::Widget => p.widget = on,
            Key::Others => p.others = on,
            Key::Flat => p.flat = on,
            Key::Caps => p.caps = on,
            Key::KeepAwake => p.keep_awake = on,
            Key::Autostart => self.vals.autostart = on,
            Key::QuickLook => p.quicklook_explorer = on,
            Key::Ai => p.ai = on,
            Key::Global => {}
        }
    }

    /// Ángulo de la aguja para la resolución actual.
    fn needle_target(&self) -> f32 {
        let cur = self.res.map_or(156_250, |r| r.cur);
        dial_angle(timer::ms(cur))
    }

    /// Nueva lectura de la resolución. Si baja (más fina), la pantalla se
    /// vuelve loca un instante con cifras al azar antes de enseñarla.
    fn set_res(&mut self, res: Option<Res>) {
        let now = std::time::Instant::now();
        match &mut self.scramble {
            // Ya revolviendo desde el clic: llegó la lectura nueva, a pararse.
            Some(sc) if sc.settle.is_none() && res != self.res => sc.settle = Some(now),
            Some(_) => {}
            None => {
                if let (Some(old), Some(new)) = (self.res, res) {
                    if new.cur < old.cur && !self.still {
                        self.scramble = Some(Scramble { start: now, settle: Some(now) });
                    }
                }
            }
        }
        self.res = res;
    }

    /// Pulsar el elemento `idx` de `ITEMS`. `x` (en DIP) dice qué segmento
    /// de un selector; sin él, el selector pasa a la opción siguiente.
    unsafe fn activate(&mut self, idx: usize, x: Option<f32>) {
        let k = match ITEMS[idx] {
            Item::Toggle(k, ..) => k,
            Item::Tabs => {
                match x {
                    Some(x) => {
                        if let Some(t) = tab_at(x) {
                            self.set_tab(t);
                        }
                    }
                    None => self.cycle_tab(false),
                }
                return;
            }
            Item::Drives(..) => {
                let n = self.drives.len();
                let i = match x {
                    Some(x) if n > 0 => match seg_at(x, n) {
                        Some(i) => i,
                        None => return,
                    },
                    _ => self.drive_cur,
                };
                return self.toggle_drive(i);
            }
            Item::Choice(pick, ..) => {
                let n = pick.labels().len();
                let i = match x {
                    Some(x) => match seg_at(x, n) {
                        Some(i) => i,
                        None => return,
                    },
                    None => (self.choice(pick) + 1) % n,
                };
                return self.choose(pick, i);
            }
            _ => return,
        };
        if k == Key::Global {
            self.toggle_global();
            return;
        }
        let on = !self.value(k);
        self.set_value(k, on);
        (self.hooks.write)(Change::Toggle(k, on));
        self.animate();
    }

    /// Bit de un disco en `search_skip`.
    fn drive_bit(&self, i: usize) -> Option<u32> {
        let c = *self.drives.get(i)?;
        c.is_ascii_uppercase().then(|| 1 << (c as u8 - b'A'))
    }

    /// ¿Busca el buscador en el disco `i`?
    fn drive_on(&self, i: usize) -> bool {
        self.drive_bit(i).is_some_and(|b| self.vals.prefs.search_skip & b == 0)
    }

    /// Quita o vuelve a poner el disco `i`. Siempre queda al menos uno.
    unsafe fn toggle_drive(&mut self, i: usize) {
        let Some(bit) = self.drive_bit(i) else { return };
        self.drive_cur = i;
        let on = (0..self.drives.len()).filter(|&j| self.drive_on(j)).count();
        if self.drive_on(i) && on <= 1 {
            return;
        }
        let mask = self.vals.prefs.search_skip ^ bit;
        self.vals.prefs.search_skip = mask;
        (self.hooks.write)(Change::SearchSkip(mask));
        self.animate();
    }

    /// Opción marcada en un selector.
    fn choice(&self, pick: Pick) -> usize {
        match pick {
            Pick::Timer => TimerMode::ALL.iter().position(|m| *m == self.vals.prefs.timer).unwrap_or(0),
            // "Custom" se marca en cuanto se elige, aunque falte la dirección.
            Pick::Player if self.view.custom => CUSTOM,
            Pick::Player => Player::ALL.iter().position(|p| *p == self.vals.prefs.player).unwrap_or(0),
            Pick::Screen if !self.vals.prefs.screen_care => 0,
            // Minutos puestos a mano en el JSON: se marca el más cercano.
            Pick::Screen => settings::nearest_screen_minutes(self.vals.screen_minutes) + 1,
            Pick::Taskbar => TaskbarStyle::ALL.iter().position(|t| *t == self.vals.prefs.taskbar).unwrap_or(0),
            Pick::Awake => settings::nearest_search_minutes(self.vals.search_minutes),
            Pick::FreeIdle => settings::nearest_free_option(self.vals.free_minutes),
            Pick::Style => WidgetStyle::ALL.iter().position(|w| *w == self.vals.prefs.style).unwrap_or(0),
            Pick::Accent => Accent::ALL.iter().position(|a| *a == self.vals.prefs.accent).unwrap_or(0),
        }
    }

    unsafe fn choose(&mut self, pick: Pick, i: usize) {
        if i == self.choice(pick) {
            return;
        }
        match pick {
            Pick::Timer => {
                let mode = TimerMode::ALL[i];
                self.vals.prefs.timer = mode;
                // Desde el clic la pantalla revuelve cifras hasta que llegue
                // la resolución nueva (`step` la vigila en cada fotograma).
                if !self.still {
                    self.scramble = Some(Scramble { start: std::time::Instant::now(), settle: None });
                }
                (self.hooks.write)(Change::Timer(mode));
                self.set_res(timer::query());
            }
            Pick::Player => {
                let p = Player::ALL[i];
                self.view.custom = p == Player::Custom;
                self.url_error = false;
                // "Custom" sin dirección aún: solo se enseña el campo; se
                // aplica al escribirla.
                if p != Player::Custom || !self.vals.custom_url.is_empty() {
                    self.vals.prefs.player = p;
                    (self.hooks.write)(Change::Player(p));
                }
                self.relayout();
                if p == Player::Custom {
                    let _ = SetFocus(Some(self.edit));
                }
            }
            Pick::Screen => {
                let on = i > 0;
                if on {
                    self.vals.screen_minutes = SCREEN_MINUTES[i - 1];
                }
                self.vals.prefs.screen_care = on;
                (self.hooks.write)(Change::ScreenCare(on, self.vals.screen_minutes));
            }
            Pick::Taskbar => {
                let style = TaskbarStyle::ALL[i];
                self.vals.prefs.taskbar = style;
                (self.hooks.write)(Change::Taskbar(style));
            }
            Pick::Style => {
                let style = WidgetStyle::ALL[i];
                self.vals.prefs.style = style;
                (self.hooks.write)(Change::Style(style));
            }
            Pick::Awake => {
                self.vals.search_minutes = SEARCH_MINUTES[i];
                (self.hooks.write)(Change::SearchAwake(SEARCH_MINUTES[i]));
            }
            Pick::FreeIdle => {
                self.vals.free_minutes = FREE_OPTIONS[i];
                (self.hooks.write)(Change::FreeIdle(FREE_OPTIONS[i]));
            }
            Pick::Accent => {
                let accent = Accent::ALL[i];
                self.vals.prefs.accent = accent;
                (self.hooks.write)(Change::Accent(accent));
            }
        }
        self.animate();
    }

    /// Lee el campo de la dirección y, si vale y cambió, la aplica.
    unsafe fn apply_url(&mut self) {
        let mut buf = [0u16; 2048];
        let n = GetWindowTextW(self.edit, &mut buf).max(0) as usize;
        let text = String::from_utf16_lossy(&buf[..n]);
        if text.trim().is_empty() {
            return;
        }
        match settings::clean_url(&text) {
            Some(url) => {
                self.url_error = false;
                let _ = SetWindowTextW(self.edit, &HSTRING::from(url.as_str()));
                if url != self.vals.custom_url || self.vals.prefs.player != Player::Custom {
                    self.vals.custom_url.clone_from(&url);
                    self.vals.prefs.player = Player::Custom;
                    (self.hooks.write)(Change::CustomUrl(url));
                }
            }
            None => self.url_error = true,
        }
        self.invalidate();
    }

    /// Fuente del campo de texto al DPI actual (la del resto de la ventana).
    unsafe fn set_edit_font(&mut self) {
        let px = -((13.0 * self.scale()).round() as i32);
        let font = CreateFontW(
            px,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let _ = SendMessageW(self.edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        if !self.edit_font.is_invalid() {
            let _ = DeleteObject(self.edit_font.into());
        }
        self.edit_font = font;
    }

    /// Coloca (o esconde) el campo de texto nativo sobre su fila.
    unsafe fn place_edit(&self) {
        let Some(idx) = ITEMS.iter().position(|it| matches!(it, Item::UrlField)) else { return };
        // Mientras la página entra, escondido: no puede deslizarse con ella.
        if !visible(idx, self.view) || self.page < 1.0 {
            let _ = ShowWindow(self.edit, SW_HIDE);
            return;
        }
        let s = self.scale();
        let (l, t, r, b) = field_box(self.rows[idx].0 - self.scroll);
        // El texto va dentro del marco que se dibuja, con su margen.
        let (x, y) = (((l + 8.0) * s).round() as i32, ((t + 6.0) * s).round() as i32);
        let (w, h) = (((r - l - 16.0) * s).round() as i32, ((b - t - 10.0) * s).round() as i32);
        let _ = SetWindowPos(self.edit, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = ShowWindow(self.edit, SW_SHOW);
    }

    /// El modo global pide UAC: se hace en otro hilo para no congelar la
    /// ventana, que se entera al terminar con `WM_GLOBAL_DONE`.
    unsafe fn toggle_global(&mut self) {
        if self.global_busy {
            return;
        }
        let want = !self.global.wanted();
        self.global_busy = true;
        self.global_failed = false;
        let hwnd = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            let ok = timer::set_global(want);
            // SAFETY: sin punteros; si la ventana ya se cerró solo falla.
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_GLOBAL_DONE, WPARAM(usize::from(ok)), LPARAM(0)) };
        });
        self.invalidate();
    }

    unsafe fn invalidate(&self) {
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    /// Pone en marcha el temporizador de animación si hace falta.
    unsafe fn animate(&mut self) {
        if self.still {
            self.snap();
        } else if !self.animating {
            self.animating = true;
            self.last_step = std::time::Instant::now();
            SetTimer(Some(self.hwnd), T_ANIM, 16, None);
        }
        self.invalidate();
    }

    /// Alto (px) de la franja del selector de pestañas.
    fn rail_px(&self) -> i32 {
        (self.rows[0].1 * self.scale()).ceil() as i32
    }

    /// Un fotograma de la animación, según el tiempo real que ha pasado.
    unsafe fn tick(&mut self) {
        if !self.animating {
            return;
        }
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last_step).as_secs_f32().min(0.05);
        self.last_step = now;
        let page = self.step_page(dt);
        let (rest, sled) = self.step(dt);
        let still = rest && page;
        if still && sled {
            let _ = KillTimer(Some(self.hwnd), T_ANIM);
            self.animating = false;
        }
        // El fotograma en que lo demás llega a su sitio aún se pinta entero.
        if self.rail_only && still && self.scroll <= 0.0 {
            let r = RECT { left: 0, top: 0, right: i32::from(i16::MAX), bottom: self.rail_px() };
            let _ = InvalidateRect(Some(self.hwnd), Some(&raw const r), false);
        } else {
            self.invalidate();
        }
        self.rail_only = still;
    }

    fn snap(&mut self) {
        for (i, k) in toggle_keys().enumerate() {
            self.anim[i] = f32::from(u8::from(self.value(k)));
        }
        self.needle = self.needle_target();
        self.tab_pos = self.view.tab as usize as f32;
        self.tab_vel = 0.0;
        self.page = 1.0;
        for (i, idx) in toggle_idxs().enumerate() {
            self.sw_hover[i] = self.lit(idx);
        }
        for pick in PICKS {
            self.seg_pos[pick as usize] = self.choice(pick) as f32;
            self.seg_lit[pick as usize] = self.choice_lit(pick);
        }
    }

    /// ¿Está el selector en algo distinto de "Off"? (1 o 0)
    fn choice_lit(&self, pick: Pick) -> f32 {
        let cur = self.choice(pick);
        let on = match pick {
            Pick::Timer | Pick::Screen | Pick::Taskbar | Pick::Style | Pick::FreeIdle => cur != 0,
            Pick::Player => cur != Player::ALL.len() - 1,
            // No tiene "Off": siempre hay un acento.
            Pick::Accent | Pick::Awake => true,
        };
        f32::from(u8::from(on))
    }

    /// ¿Tiene el elemento `idx` el ratón o el foco de teclado encima?
    fn lit(&self, idx: usize) -> f32 {
        let on = self.hover == Some(idx) || (self.keyboard && self.focus == idx && self.is_active());
        f32::from(u8::from(on))
    }

    /// Un paso de `dt` segundos hacia el destino. Devuelve si ya llegó todo
    /// menos el carro, y si llegó el carro.
    fn step(&mut self, dt: f32) -> (bool, bool) {
        // Seguimiento exponencial: ~90 % del camino en 120 ms.
        let k = 1.0 - (-dt / 0.052).exp();
        let mut done = true;
        if let Some(sc) = self.scramble {
            match sc.settle {
                None => {
                    // Esperando la resolución nueva: se mira en cada fotograma
                    // y, si no cambia (otra app ya pedía esa), se para igual.
                    let res = timer::query();
                    if res != self.res || sc.start.elapsed().as_secs_f32() > SCRAMBLE_WAIT {
                        self.res = res;
                        self.scramble = Some(Scramble { settle: Some(std::time::Instant::now()), ..sc });
                    }
                    done = false;
                }
                Some(t) if t.elapsed().as_secs_f32() < SCRAMBLE_S => done = false,
                Some(_) => self.scramble = None,
            }
        }
        let keys: Vec<Key> = toggle_keys().collect();
        for (i, key) in keys.into_iter().enumerate() {
            let t = f32::from(u8::from(self.value(key)));
            let d = t - self.anim[i];
            if d.abs() < 0.002 {
                self.anim[i] = t;
            } else {
                self.anim[i] += d * k;
                done = false;
            }
        }
        let t = self.needle_target();
        let d = t - self.needle;
        if d.abs() < 0.001 {
            self.needle = t;
        } else {
            self.needle += d * k * 0.7;
            done = false;
        }
        // El carro, con su muelle, a pasos cortos para que sea estable.
        let goal = self.view.tab as usize as f32;
        let n = (dt / 0.004).ceil().max(1.0);
        for _ in 0..n as usize {
            (self.tab_pos, self.tab_vel) = spring(self.tab_pos, self.tab_vel, goal, dt / n);
        }
        let sled = (goal - self.tab_pos).abs() < 0.002 && self.tab_vel.abs() < 0.02;
        if sled {
            (self.tab_pos, self.tab_vel) = (goal, 0.0);
        }
        let mut goals: Vec<(f32, f32)> = Vec::new();
        for idx in toggle_idxs() {
            goals.push((self.lit(idx), 0.9));
        }
        for pick in PICKS {
            goals.push((self.choice(pick) as f32, 1.3));
            goals.push((self.choice_lit(pick), 0.6));
        }
        // En el mismo orden que `goals`: los interruptores y, por selector,
        // posición y brillo.
        let picks = self.seg_pos.iter_mut().zip(self.seg_lit.iter_mut()).flat_map(|(p, l)| [p, l]);
        let vals = self.sw_hover.iter_mut().chain(picks);
        for (v, (t, rate)) in vals.zip(goals) {
            let d = t - *v;
            if d.abs() < 0.002 {
                *v = t;
            } else {
                *v += d * k * rate;
                done = false;
            }
        }
        (done, sled)
    }

    /// Elemento pulsable (índice de `ITEMS`) bajo un punto en DIP.
    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        if !(PAD..=W - PAD).contains(&x) {
            return None;
        }
        (0..ITEMS.len()).find(|&i| {
            let (t, b) = self.rows[i];
            interactive(i) && visible(i, self.view) && (t..b).contains(&y)
        })
    }

    /// Siguiente (o anterior) elemento pulsable visible, en círculo.
    fn next_focus(&self, back: bool) -> usize {
        let n = ITEMS.len();
        let mut i = self.focus;
        for _ in 0..n {
            i = if back { (i + n - 1) % n } else { (i + 1) % n };
            if interactive(i) && visible(i, self.view) {
                return i;
            }
        }
        self.focus
    }

    /// ¿Cae `y` en el icono y el título de "Music service" (encima del
    /// selector)? Pulsar ahí abre la música.
    fn music_title(&self, idx: usize, y: f32) -> bool {
        matches!(ITEMS[idx], Item::Choice(Pick::Player, ..)) && y < seg_box(self.rows[idx].0).1
    }

    fn has_player(&self) -> bool {
        self.vals.prefs.player != Player::Off
    }

    fn dip(&self, lp: LPARAM) -> (f32, f32) {
        let x = f32::from((lp.0 & 0xffff) as u16 as i16);
        let y = f32::from(((lp.0 >> 16) & 0xffff) as u16 as i16);
        (x / self.scale(), y / self.scale() + self.scroll)
    }

    #[allow(clippy::too_many_lines)]
    unsafe fn on_msg(&mut self, m: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match m {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(self.hwnd, &raw mut ps);
                self.paint(dc, ps.rcPaint.bottom);
                let _ = EndPaint(self.hwnd, &raw const ps);
            }
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_TIMER => match wp.0 {
                // De respaldo: mientras se arrastra la ventana, Windows lleva
                // su propio bucle de mensajes y el nuestro no corre.
                // Si el nuestro va al día, sobra: repintaría todo otra vez.
                T_ANIM if self.last_step.elapsed().as_millis() >= 25 => self.tick(),
                T_POLL => {
                    let res = timer::query();
                    if res != self.res {
                        self.set_res(res);
                        self.animate();
                    }
                }
                _ => {}
            },
            WM_REFRESH => {
                self.vals = (self.hooks.read)();
                self.set_res(timer::query());
                self.animate();
            }
            WM_COMMAND => {
                // El campo de la dirección perdió el foco: se aplica.
                const EN_SETFOCUS: u32 = 0x0100;
                const EN_KILLFOCUS: u32 = 0x0200;
                if lp.0 == self.edit.0 as isize {
                    match (wp.0 >> 16) as u32 {
                        EN_KILLFOCUS => self.apply_url(),
                        EN_SETFOCUS => self.invalidate(),
                        _ => {}
                    }
                }
            }
            WM_CTLCOLOREDIT => {
                let dc = HDC(wp.0 as _);
                SetTextColor(dc, COLORREF(colorref(HI)));
                SetBkColor(dc, COLORREF(colorref(FACE)));
                return Some(LRESULT(self.edit_brush.0 as isize));
            }
            WM_GLOBAL_DONE => {
                self.global_busy = false;
                self.global_failed = wp.0 == 0;
                self.global = timer::global();
                self.animate();
            }
            WM_MOUSEMOVE => {
                let (x, y) = self.dip(lp);
                let hover = self.hit(x, y);
                let on_choice =
                    hover.is_some_and(|i| matches!(ITEMS[i], Item::Tabs | Item::Choice(..) | Item::Drives(..)));
                if hover != self.hover || (on_choice && (x - self.mouse_x).abs() > 0.5) {
                    self.hover = hover;
                    self.animate();
                }
                self.mouse_x = x;
                let on_music = hover.is_some_and(|i| self.music_title(i, y));
                if on_music != self.on_music {
                    self.on_music = on_music;
                    self.invalidate();
                }
                if !self.tracking {
                    self.tracking = true;
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&raw mut t);
                }
            }
            0x02A3 /* WM_MOUSELEAVE */ => {
                self.tracking = false;
                self.on_music = false;
                if self.hover.take().is_some() {
                    self.animate();
                }
            }
            WM_LBUTTONDOWN => {
                let (x, y) = self.dip(lp);
                self.pressed = self.hit(x, y);
                self.keyboard = false;
                // Clic fuera del campo de texto: le quita el foco (y se aplica).
                let _ = SetFocus(Some(self.hwnd));
                SetCapture(self.hwnd);
                self.invalidate();
            }
            WM_LBUTTONUP => {
                let _ = ReleaseCapture();
                let (x, y) = self.dip(lp);
                if let Some(i) = self.pressed.take() {
                    if self.hit(x, y) == Some(i) {
                        self.focus = i;
                        if !self.music_title(i, y) {
                            self.activate(i, Some(x));
                        } else if self.has_player() {
                            (self.hooks.open_music)();
                        }
                    }
                }
                self.invalidate();
            }
            WM_KEYDOWN => {
                let vk = wp.0 as u16;
                let back = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
                match vk {
                    v if v == VK_ESCAPE.0 => {
                        let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                    // Ctrl+Tab y Ctrl+Mayús+Tab, desde cualquier fila.
                    v if v == VK_TAB.0 && GetKeyState(i32::from(VK_CONTROL.0)) < 0 => self.cycle_tab(back),
                    v if (v == VK_LEFT.0 || v == VK_RIGHT.0) && matches!(ITEMS[self.focus], Item::Tabs) => {
                        self.keyboard = true;
                        self.cycle_tab(v == VK_LEFT.0);
                    }
                    v if v == VK_SPACE.0 || v == VK_RETURN.0 => {
                        self.keyboard = true;
                        self.activate(self.focus, None);
                    }
                    v if (v == VK_LEFT.0 || v == VK_RIGHT.0) && matches!(ITEMS[self.focus], Item::Drives(..)) => {
                        self.keyboard = true;
                        let n = self.drives.len().max(1);
                        self.drive_cur =
                            if v == VK_LEFT.0 { self.drive_cur.saturating_sub(1) } else { (self.drive_cur + 1).min(n - 1) };
                        self.animate();
                    }
                    v if v == VK_LEFT.0 || v == VK_RIGHT.0 => {
                        if let Item::Choice(pick, ..) = ITEMS[self.focus] {
                            self.keyboard = true;
                            let n = pick.labels().len();
                            let cur = self.choice(pick);
                            let i = if v == VK_LEFT.0 { cur.saturating_sub(1) } else { (cur + 1).min(n - 1) };
                            self.choose(pick, i);
                        }
                    }
                    v if v == VK_UP.0 || (v == VK_TAB.0 && back) => {
                        self.keyboard = true;
                        self.focus = self.next_focus(true);
                        self.animate();
                    }
                    v if v == VK_DOWN.0 || v == VK_TAB.0 => {
                        self.keyboard = true;
                        self.focus = self.next_focus(false);
                        self.animate();
                    }
                    _ => {}
                }
            }
            WM_DPICHANGED => {
                self.dpi = u32::from((wp.0 & 0xffff) as u16).max(96);
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                self.set_edit_font();
                self.place_edit();
                self.invalidate();
            }
            WM_SETTINGCHANGE => {
                self.still = reduced_motion();
            }
            WM_ACTIVATE => self.animate(),
            WM_MOUSEWHEEL if self.win_h.is_some() => {}
            WM_MOUSEWHEEL => {
                let delta = f32::from(((wp.0 >> 16) & 0xffff) as u16 as i16);
                self.scroll_by(-delta / 120.0 * 56.0);
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        // SAFETY: la fuente y la brocha son de esta ventana, que ya no las usa.
        unsafe {
            if !self.edit_font.is_invalid() {
                let _ = DeleteObject(self.edit_font.into());
            }
            let _ = DeleteObject(self.edit_brush.into());
        }
    }
}

/// Índices de `ITEMS` de los interruptores, en orden.
fn toggle_idxs() -> impl Iterator<Item = usize> {
    (0..ITEMS.len()).filter(|&i| matches!(ITEMS[i], Item::Toggle(..)))
}

fn toggle_keys() -> impl Iterator<Item = Key> {
    ITEMS.iter().filter_map(|it| if let Item::Toggle(k, ..) = it { Some(*k) } else { None })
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

// ---------------------------------------------------------------------------
// El dial: escala logarítmica de 16 ms a 0,5 ms (cinco octavas) en 240°.

const DIAL_FROM: f32 = 16.0;
const OCTAVES: f32 = 5.0;
const SWEEP: f32 = 240.0 * PI / 180.0;
/// Empieza abajo a la izquierda (210° en sentido horario desde las 3).
const START: f32 = 150.0 * PI / 180.0;

/// Segmentos de cada cifra en la pantalla de siete segmentos: bit 0 = a
/// (arriba), luego b, c, d, e y f en el sentido del reloj, y bit 6 = g (en
/// medio).
const SEVEN: [u8; 10] = [0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f, 0x6f];
const SEVEN_DASH: u8 = 0x40;
/// Revuelta de la pantalla al bajar la resolución: todas las cifras dan
/// vueltas `SCRAMBLE_HOLD` s y luego se paran una cada `SCRAMBLE_STEP` s; cambian
/// cada `SCRAMBLE_FRAME` s.
const SCRAMBLE_HOLD: f32 = 0.1;
const SCRAMBLE_STEP: f32 = 0.035;
const SCRAMBLE_FRAME: f32 = 0.025;
const SCRAMBLE_S: f32 = SCRAMBLE_HOLD + SCRAMBLE_STEP * 5.0;
/// Lo más que espera revolviendo a que cambie la resolución tras un clic.
const SCRAMBLE_WAIT: f32 = 1.5;

/// Cifras al azar en la pantalla: desde `start` cambian cada fotograma; desde
/// `settle` (cuando ya se sabe la lectura nueva) se van parando.
#[derive(Clone, Copy)]
struct Scramble {
    start: std::time::Instant,
    settle: Option<std::time::Instant>,
}

/// Número pseudoaleatorio a partir de dos enteros (sin estado).
fn noise(a: u32, b: u32) -> u32 {
    let mut x = a.wrapping_mul(0x9e37_79b9) ^ b.wrapping_mul(0x85eb_ca6b) ^ 0x2545_f491;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2c1b_3c6d);
    x ^= x >> 12;
    x
}

/// Ángulo (en coordenadas de pantalla: y hacia abajo) para `ms` milisegundos.
fn dial_angle(ms: f32) -> f32 {
    let t = ((DIAL_FROM / ms.max(0.01)).log2() / OCTAVES).clamp(0.0, 1.0);
    START + SWEEP * t
}

// ---------------------------------------------------------------------------
// Dibujo

impl Fmts {
    unsafe fn new(dw: &IDWriteFactory) -> Option<Self> {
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
        let f = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| -> Option<IDWriteTextFormat> {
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
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
            if let Ok(sign) = dw.CreateEllipsisTrimmingSign(&fmt) {
                let trim = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = fmt.SetTrimming(&raw const trim, &sign);
            }
            Some(fmt)
        };
        let (l, r, c) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_ALIGNMENT_CENTER);
        Some(Self {
            title: f(14.0, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            sub: f(12.0, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            cap: f(9.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, l)?,
            unit: f(13.0, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            small_r: f(12.0, DWRITE_FONT_WEIGHT_NORMAL, r)?,
            tiny: f(8.5, DWRITE_FONT_WEIGHT_NORMAL, c)?,
            seg: f(12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, c)?,
        })
    }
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

fn circle(x: f32, y: f32, r: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE { point: pt(x, y), radiusX: r, radiusY: r }
}

impl Ui {
    unsafe fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        self.brush.SetColor(&raw const c);
        &self.brush
    }

    unsafe fn stops(&self, stops: &[(f32, D2D1_COLOR_F)]) -> Option<ID2D1GradientStopCollection> {
        let s: Vec<D2D1_GRADIENT_STOP> =
            stops.iter().map(|&(position, color)| D2D1_GRADIENT_STOP { position, color }).collect();
        self.rt.CreateGradientStopCollection(&s, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()
    }

    /// Degradado lineal de `a` a `b`.
    unsafe fn linear(&self, a: Vector2, b: Vector2, stops: &[(f32, D2D1_COLOR_F)]) -> Option<ID2D1LinearGradientBrush> {
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: a, endPoint: b };
        self.rt.CreateLinearGradientBrush(&raw const props, None, &self.stops(stops)?).ok()
    }

    /// Degradado radial de centro `c` y radio `r`.
    unsafe fn radial(&self, c: Vector2, r: f32, stops: &[(f32, D2D1_COLOR_F)]) -> Option<ID2D1RadialGradientBrush> {
        let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
            center: c,
            gradientOriginOffset: pt(0.0, 0.0),
            radiusX: r,
            radiusY: r,
        };
        self.rt.CreateRadialGradientBrush(&raw const props, None, &self.stops(stops)?).ok()
    }

    /// Figura a medida: `f` la traza en el `sink`.
    unsafe fn path(&self, f: impl FnOnce(&ID2D1GeometrySink)) -> Option<ID2D1PathGeometry> {
        let geo = self.rt.GetFactory().ok()?.CreatePathGeometry().ok()?;
        let sink = geo.Open().ok()?;
        f(&sink);
        sink.Close().ok()?;
        Some(geo)
    }

    /// Polígono cerrado y relleno.
    unsafe fn fill_poly(&self, pts: &[Vector2], c: D2D1_COLOR_F) {
        let Some((first, rest)) = pts.split_first() else { return };
        if let Some(geo) = self.path(|s| {
            s.BeginFigure(*first, D2D1_FIGURE_BEGIN_FILLED);
            s.AddLines(rest);
            s.EndFigure(D2D1_FIGURE_END_CLOSED);
        }) {
            self.rt.FillGeometry(&geo, self.color(c), None);
        }
    }

    /// Arco de circunferencia (de `a0` a `a1` en sentido horario) con
    /// puntas redondas.
    #[allow(clippy::too_many_arguments)]
    unsafe fn arc(&self, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, w: f32, c: D2D1_COLOR_F) {
        if a1 - a0 < 0.002 {
            return;
        }
        let at = |a: f32| pt(cx + a.cos() * r, cy + a.sin() * r);
        let seg = D2D1_ARC_SEGMENT {
            point: at(a1),
            size: D2D_SIZE_F { width: r, height: r },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: if a1 - a0 > PI { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
        };
        if let Some(geo) = self.path(|s| {
            s.BeginFigure(at(a0), D2D1_FIGURE_BEGIN_HOLLOW);
            s.AddArc(&raw const seg);
            s.EndFigure(D2D1_FIGURE_END_OPEN);
        }) {
            self.rt.DrawGeometry(&geo, self.color(c), w, &self.round);
        }
    }

    unsafe fn text(&self, s: &str, fmt: &IDWriteTextFormat, x: f32, y: f32, w: f32, c: u32) {
        let wide: Vec<u16> = s.encode_utf16().collect();
        let b = self.color(rgb(c));
        self.rt.DrawText(
            &wide,
            fmt,
            &rect(x, y, x + w, y + 60.0),
            b,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    unsafe fn text_width(&self, s: &str, fmt: &IDWriteTextFormat) -> f32 {
        let wide: Vec<u16> = s.encode_utf16().collect();
        let Ok(l) = self.dw.CreateTextLayout(&wide, fmt, 1000.0, 100.0) else { return 0.0 };
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = l.GetMetrics(&raw mut m);
        m.widthIncludingTrailingWhitespace
    }

    unsafe fn line(&self, a: Vector2, b: Vector2, w: f32, c: D2D1_COLOR_F) {
        let br = self.color(c);
        self.rt.DrawLine(a, b, br, w, None);
    }

    unsafe fn icon(&self, shapes: &[Sh], x: f32, y: f32, c: u32) {
        self.icon_at(shapes, x, y, ICON, rgb(c));
    }

    /// Icono de lado `size`.
    unsafe fn icon_at(&self, shapes: &[Sh], x: f32, y: f32, size: f32, c: D2D1_COLOR_F) {
        let k = size / 16.0;
        let p = |a: f32, b: f32| pt(x + a * k, y + b * k);
        let sw = 1.15;
        let b = self.color(c);
        for sh in shapes {
            match *sh {
                L(x1, y1, x2, y2) => self.rt.DrawLine(p(x1, y1), p(x2, y2), b, sw, &self.square),
                P(pts) => {
                    for w in pts.windows(2) {
                        self.rt.DrawLine(p(w[0].0, w[0].1), p(w[1].0, w[1].1), b, sw, &self.square);
                    }
                }
                R(l, t, r, bt) => {
                    let (a, z) = (p(l, t), p(r, bt));
                    self.rt.DrawRectangle(&rect(a.X, a.Y, z.X, z.Y), b, sw, &self.square);
                }
                F(fx, fy, fw, fh) => {
                    let (a, z) = (p(fx, fy), p(fx + fw, fy + fh));
                    self.rt.FillRectangle(&rect(a.X, a.Y, z.X, z.Y), b);
                }
                C(cx, cy, r) => {
                    let c = p(cx, cy);
                    self.rt.DrawEllipse(&circle(c.X, c.Y, r * k), b, sw, None);
                }
            }
        }
    }

    /// Pinta la ventana; si lo pendiente acaba (`dirty_b`) dentro de la
    /// franja de las pestañas, solo esa franja.
    unsafe fn paint(&mut self, dc: HDC, dirty_b: i32) {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        let rail = self.scroll <= 0.0 && dirty_b <= self.rail_px();
        if rail {
            cr.bottom = cr.bottom.min(self.rail_px());
        }
        if self.rt.BindDC(dc, &raw const cr).is_err() {
            return;
        }
        let dpi = self.dpi as f32;
        self.rt.SetDpi(dpi, dpi);
        self.rt.BeginDraw();
        self.rt.Clear(Some(&rgb(BG)));
        if rail {
            let (t, b) = self.rows[0];
            self.rt.SetTransform(&Matrix3x2::identity());
            self.paint_tabs(0, t, b);
        } else {
            self.paint_items();
            self.rt.SetTransform(&Matrix3x2::identity());
            self.paint_scrollbar(&cr);
        }
        let _ = self.rt.EndDraw(None, None);
    }

    /// Indicador fino a la derecha, solo si hay algo que desplazar.
    unsafe fn paint_scrollbar(&self, cr: &RECT) {
        let max = self.max_scroll();
        if max <= 0.0 || self.win_h.is_some() {
            return;
        }
        let view = (cr.bottom - cr.top) as f32 / self.scale();
        let total = view + max;
        let h = (view * view / total).max(24.0);
        let y = (view - h) * self.scroll / max;
        let right = (cr.right - cr.left) as f32 / self.scale();
        let bar = rrect(right - 6.0, y + 2.0, right - 3.0, y + h - 2.0, 1.5);
        self.rt.FillRoundedRectangle(&raw const bar, self.color(rgb(FAINT)));
    }

    unsafe fn paint_items(&self) {
        // La página entra deslizándose desde el lado de su pestaña.
        let e = 1.0 - (1.0 - self.page).powi(3);
        let dx = self.page_dir * PAGE_DX * (1.0 - e);
        self.rt.SetTransform(&Matrix3x2::translation(dx, -self.scroll));
        // Primero la placa de la página, de su primera a su última fila.
        for (i, it) in ITEMS.iter().enumerate() {
            if !matches!(it, Item::Page(_)) || !visible(i, self.view) {
                continue;
            }
            let rows = i + 1..ITEMS.len();
            let last = rows.take_while(|&j| in_plate(&ITEMS[j])).last().unwrap_or(i);
            let (t, b) = (self.rows[i + 1].0, self.rows[last].1);
            self.plate(t, b);
        }
        for (idx, it) in ITEMS.iter().enumerate() {
            if !visible(idx, self.view) {
                continue;
            }
            let (t, b) = self.rows[idx];
            match it {
                // Van encima de la página, después.
                Item::Tabs | Item::Page(_) | Item::Footer => {}
                Item::Toggle(key, title, icon) => {
                    // Divisoria con la fila de encima de la misma placa: va
                    // del texto al borde de la placa.
                    self.divider(idx, t);
                    self.paint_toggle(idx, *key, title, icon, t, b);
                }
                Item::Choice(pick, title, icon) => {
                    self.divider(idx, t);
                    self.paint_choice(idx, *pick, title, icon, t, b);
                }
                Item::Drives(title, icon) => {
                    self.divider(idx, t);
                    self.paint_drives(idx, title, icon, t, b);
                }
                Item::UrlField => self.paint_field(t),
                Item::Gauge => self.paint_gauge(t, b),
            }
        }
        self.rt.SetTransform(&Matrix3x2::translation(0.0, -self.scroll));
        let (t, b) = self.rows[0];
        let mut foot = self.rows[ITEMS.len() - 1].0;
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        let bottom = (cr.bottom - cr.top) as f32 / self.scale();
        // Y se enciende: un velo del color del fondo que se va.
        if e < 1.0 {
            self.rt.FillRectangle(&rect(0.0, b, W, bottom), self.color(rgba(BG, 1.0 - e)));
        }
        // Con la ventana creciendo o encogiendo, el pie va pegado a su borde.
        if self.win_h.is_some() {
            foot = bottom - FOOTER;
            self.rt.FillRectangle(&rect(0.0, foot, W, bottom), self.color(rgb(BG)));
        }
        self.paint_tabs(0, t, b);
        self.paint_footer(foot);
    }

    /// Divisoria con la fila de encima de la misma placa: con `INSET` a cada
    /// lado, como el contenido.
    unsafe fn divider(&self, idx: usize, t: f32) {
        if idx > 0 && in_plate(&ITEMS[idx - 1]) && !(self.view.custom && matches!(ITEMS[idx - 1], Item::UrlField)) {
            self.line(pt(PAD + INSET, t + 0.5), pt(RIGHT_X, t + 0.5), 1.0, rgb(RULE));
        }
    }

    /// Selector: título y explicación arriba, segmentos debajo. El elegido,
    /// en el acento; el que tiene el ratón encima, con la tinta más alta.
    unsafe fn paint_choice(&self, idx: usize, pick: Pick, title: &str, icon: &[Sh], t: f32, b: f32) {
        let hovered = self.row_state(idx, t, b, 4.0);
        let cur = self.choice(pick);
        let lit = self.seg_lit[pick as usize];
        // El icono, a la misma altura que en las filas con interruptor.
        self.icon(icon, ICON_X, (t + ROW / 2.0 - ICON / 2.0).round(), if lit > 0.5 { HI } else { MID });
        let tw = RIGHT_X - TEXT_X;
        self.text(title, &self.fmts.title, TEXT_X, t + 6.0, tw, HI);
        self.text(&self.choice_note(pick, cur), &self.fmts.sub, TEXT_X, t + 25.0, tw, LO);
        if pick == Pick::Player && self.has_player() {
            // Flecha: pulsar el título abre la música.
            let c = if self.on_music { accent() } else { LO };
            self.icon_at(IC_OPEN, RIGHT_X - 15.0, (t + ROW / 2.0 - 8.0).round(), 16.0, rgb(c));
        }
        let labels = pick.labels();
        let n = labels.len();
        let (l, st, r, sb) = seg_box(t);
        let h = if hovered { 1.0 } else { 0.0 };
        self.slot(l, st, r, sb, mix(BEZEL, MID, 0.35 * h));
        let sw = (r - l) / n as f32;
        // Marcas de regla en cada límite entre segmentos, colgando del borde
        // de abajo de la ranura (las tapa el carro al pasar).
        for i in 1..n {
            let x = (l + sw * i as f32).round() + 0.5;
            self.line(pt(x, sb - 3.0), pt(x, sb - 7.0), 1.0, rgb(BEZEL));
            self.line(pt(x, st + 3.0), pt(x, st + 5.0), 1.0, rgb(BEZEL));
        }
        // Carro: se desliza de segmento en segmento.
        let pos = self.seg_pos[pick as usize];
        let pressed = hovered && self.pressed == Some(idx);
        let (cl, cr) = (l + sw * pos + 2.0, l + sw * (pos + 1.0) - 2.0);
        let ct = st + 2.0 + if pressed { 0.5 } else { 0.0 };
        self.carriage(cl, ct, cr, sb - 2.0 + if pressed { 0.5 } else { 0.0 }, 0.0, 3.5);
        // Testigo: una raya de acento al pie del carro, encendida salvo en "Off".
        let ly = (sb - 5.0).round() + 0.5;
        self.line(pt(cl + 8.0, ly), pt(cr - 8.0, ly), 1.25, mix(BEZEL, accent(), lit));
        let over = if hovered && !(pick == Pick::Player && self.on_music) { seg_at(self.mouse_x, n) } else { None };
        for (i, label) in labels.iter().enumerate() {
            let x = l + sw * i as f32;
            // Bajo el carro, la tinta alta; fuera, media (alta con el ratón).
            let under = (1.0 - (pos - i as f32).abs()).clamp(0.0, 1.0);
            let base = if over == Some(i) { rgb(HI) } else { mix(LO, MID, 0.7) };
            let c = lerp(base, rgb(HI), under);
            if pick == Pick::Accent {
                self.swatch(Accent::ALL[i], x + sw / 2.0, st + 11.0, under.max(if over == Some(i) { 0.6 } else { 0.0 }));
                continue;
            }
            let wide: Vec<u16> = label.encode_utf16().collect();
            self.rt.DrawText(
                &wide,
                &self.fmts.seg,
                &rect(x, st + 4.0, x + sw, sb),
                self.color(c),
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Muestra de un acento centrada en (`cx`, `cy`): un círculo de su color;
    /// el de Windows, sus cuatro cuadros; el de la canción, una nota. `k`: 0 = en reposo, 1 = elegido.
    unsafe fn swatch(&self, a: Accent, cx: f32, cy: f32, k: f32) {
        let c = rgba(a.rgb(), 0.75 + 0.25 * k);
        let r = 4.5 + k;
        if a == Accent::Windows {
            for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let (x, y) = (cx + dx * (r / 2.0 + 0.4), cy + dy * (r / 2.0 + 0.4));
                let h = r / 2.0;
                self.rt.FillRectangle(&rect(x - h, y - h, x + h, y + h), self.color(c));
            }
        } else if a == Accent::Song {
            let side = 2.0 * r + 3.0;
            self.icon_at(IC_MUSIC, cx - side / 2.0, cy - side / 2.0, side, c);
        } else {
            self.rt.FillEllipse(&circle(cx, cy, r), self.color(c));
        }
    }

    /// Discos del buscador: un segmento por disco; cada uno encendido lleva
    /// su carro (varios a la vez, no uno solo como en los selectores).
    unsafe fn paint_drives(&self, idx: usize, title: &str, icon: &[Sh], t: f32, b: f32) {
        let hovered = self.row_state(idx, t, b, 4.0);
        let n = self.drives.len();
        let on: Vec<bool> = (0..n).map(|i| self.drive_on(i)).collect();
        let off: Vec<String> = (0..n).filter(|&i| !on[i]).map(|i| format!("{}:", self.drives[i])).collect();
        let lit = !off.is_empty();
        self.icon(icon, ICON_X, (t + ROW / 2.0 - ICON / 2.0).round(), if lit { HI } else { MID });
        let tw = RIGHT_X - TEXT_X;
        self.text(title, &self.fmts.title, TEXT_X, t + 6.0, tw, HI);
        let note = if n == 0 {
            "No fixed drives found".to_owned()
        } else if off.is_empty() {
            "Every fixed drive; click one to leave it out".to_owned()
        } else {
            format!("Leaving out {} (click to add it back)", off.join(", "))
        };
        self.text(&note, &self.fmts.sub, TEXT_X, t + 25.0, tw, LO);
        let (l, st, r, sb) = seg_box(t);
        self.slot(l, st, r, sb, mix(BEZEL, MID, if hovered { 0.35 } else { 0.0 }));
        if n == 0 {
            return;
        }
        let sw = (r - l) / n as f32;
        for i in 1..n {
            let x = (l + sw * i as f32).round() + 0.5;
            self.line(pt(x, sb - 3.0), pt(x, sb - 7.0), 1.0, rgb(BEZEL));
            self.line(pt(x, st + 3.0), pt(x, st + 5.0), 1.0, rgb(BEZEL));
        }
        let over = if hovered { seg_at(self.mouse_x, n) } else { None };
        let pressed = hovered && self.pressed == Some(idx);
        let focused = self.keyboard && self.focus == idx && self.is_active();
        for (i, letter) in self.drives.iter().enumerate() {
            let (cl, cr) = (l + sw * i as f32 + 2.0, l + sw * (i as f32 + 1.0) - 2.0);
            if on[i] {
                let down = if pressed && over == Some(i) { 0.5 } else { 0.0 };
                self.carriage(cl, st + 2.0 + down, cr, sb - 2.0 + down, if over == Some(i) { 1.0 } else { 0.0 }, 3.5);
                let ly = (sb - 5.0).round() + 0.5;
                self.line(pt(cl + 8.0, ly), pt(cr - 8.0, ly), 1.25, rgb(accent()));
            }
            if focused && i == self.drive_cur {
                let fr = rrect(cl - 1.0, st + 1.0, cr + 1.0, sb - 1.0, 4.0);
                self.rt.DrawRoundedRectangle(&raw const fr, self.color(rgb(HI)), 1.5, None);
            }
            let c = if on[i] {
                rgb(HI)
            } else if over == Some(i) {
                rgb(MID)
            } else {
                mix(LO, FAINT, 0.4)
            };
            let wide: Vec<u16> = format!("{letter}:").encode_utf16().collect();
            self.rt.DrawText(
                &wide,
                &self.fmts.seg,
                &rect(l + sw * i as f32, st + 4.0, l + sw * (i as f32 + 1.0), sb),
                self.color(c),
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Ranura fresada: cara hundida, sombra arriba, luz abajo y su canto.
    unsafe fn slot(&self, l: f32, t: f32, r: f32, b: f32, edge_c: D2D1_COLOR_F) {
        let face = rrect(l, t, r, b, 4.0);
        self.rt.FillRoundedRectangle(&raw const face, self.color(rgb(FACE)));
        self.line(pt(l + 3.0, t + 1.5), pt(r - 3.0, t + 1.5), 1.0, rgb(BG));
        self.line(pt(l + 3.0, b - 1.5), pt(r - 3.0, b - 1.5), 1.0, mix(FACE, CARD_EDGE, 0.7));
        let edge = rrect(l + 0.5, t + 0.5, r - 0.5, b - 0.5, 3.5);
        self.rt.DrawRoundedRectangle(&raw const edge, self.color(edge_c), 1.0, None);
    }

    /// Carro de máquina: sombra de contacto, canto inferior oscuro, cara
    /// superior más clara, borde y bisel de luz. `h` = ratón encima.
    unsafe fn carriage(&self, l: f32, t: f32, r: f32, b: f32, h: f32, rad: f32) {
        let shadow = rrect(l - 0.5, t + 0.5, r + 0.5, b + 1.0, rad);
        self.rt.FillRoundedRectangle(&raw const shadow, self.color(rgb(BG)));
        let body = rrect(l, t, r, b, rad);
        self.rt.FillRoundedRectangle(&raw const body, self.color(mix(FACE, BEZEL, 0.9)));
        let top = rrect(l, t, r, b - 2.5, rad);
        self.rt.FillRoundedRectangle(&raw const top, self.color(mix(BEZEL, LO, 0.35 + 0.25 * h)));
        let rim = rrect(l + 0.5, t + 0.5, r - 0.5, b - 0.5, rad - 0.5);
        self.rt.DrawRoundedRectangle(&raw const rim, self.color(mix(FAINT, MID, 0.4 * h)), 1.0, None);
        self.line(pt(l + rad, t + 1.5), pt(r - rad, t + 1.5), 1.0, mix(LO, MID, 0.5 + 0.5 * h));
    }

    fn choice_note(&self, pick: Pick, cur: usize) -> String {
        match (pick, cur) {
            (Pick::Timer, 0) => "Windows decides (up to 15.6 ms)".into(),
            (Pick::Timer, _) => "0.5 ms all the time, even with this window closed".into(),
            (Pick::Player, CUSTOM) => "Any https:// music site; type it below".into(),
            (Pick::Player, 4) => "No player: no browser processes at all".into(),
            (Pick::Player, _) => "Click here to open it; it reloads when you change it".into(),
            (Pick::Screen, 0) => "Turn the screen off when you step away".into(),
            (Pick::Screen, _) => {
                format!("Screen off after {} min idle; music keeps playing", self.vals.screen_minutes)
            }
            (Pick::Taskbar, 0) => "As Windows paints it".into(),
            (Pick::Taskbar, 1) => "No background behind the icons; no CPU used".into(),
            (Pick::Taskbar, _) => "Frosted glass: what's behind, blurred; no CPU used".into(),
            (Pick::Awake, 0) => "Always in memory, ready from the moment RG starts".into(),
            (Pick::Awake, _) => format!("Stays in memory {} min after you close it", self.vals.search_minutes),
            (Pick::FreeIdle, 0) => "The player stays in memory when you close it".into(),
            (Pick::FreeIdle, 1) => "Closing the player stops the music and frees it".into(),
            (Pick::FreeIdle, _) => {
                format!("Unload the player after {} min closed and silent", self.vals.free_minutes.unwrap_or(0))
            }
            (Pick::Style, 0) => "Audio bars in the accent color".into(),
            (Pick::Style, 1) => "Cover colors and five waves; Ctrl + wheel on the widget".into(),
            (Pick::Accent, i) if Accent::ALL.get(i) == Some(&Accent::Windows) => {
                "Follows Windows, across the whole app".into()
            }
            (Pick::Accent, i) if Accent::ALL.get(i) == Some(&Accent::Song) => {
                "Follows the song's cover, across the whole app".into()
            }
            (Pick::Accent, i) => format!("{}, across the whole app", pick.labels()[i]),
            (Pick::Style, _) => "One UI 9 layered waves; Ctrl + wheel on the widget".into(),
        }
    }

    /// Marco del campo de la dirección (el texto lo pinta el EDIT nativo).
    unsafe fn paint_field(&self, t: f32) {
        let (l, ft, r, fb) = field_box(t);
        let focused = GetFocus() == self.edit;
        let edge_c = if self.url_error {
            ERROR
        } else if focused {
            MID
        } else {
            CARD_EDGE
        };
        let edge_c = if edge_c == CARD_EDGE { BEZEL } else { edge_c };
        self.slot(l, ft, r, fb, rgb(edge_c));
        let (note, c) = if self.url_error {
            ("Use an https:// address, e.g. https://tidal.com", ERROR)
        } else if self.vals.custom_url.is_empty() {
            ("Press Enter to open it", LO)
        } else {
            ("Press Enter to apply changes", LO)
        };
        self.text(note, &self.fmts.sub, l + 2.0, fb + 4.0, r - l, c);
        if self.vals.custom_url.is_empty() && !focused && GetWindowTextLengthW(self.edit) == 0 {
            self.text("https://", &self.fmts.sub, l + 9.0, ft + 6.0, r - l - 16.0, FAINT);
        }
    }

    unsafe fn plate(&self, t: f32, b: f32) {
        let card = rrect(PAD, t, W - PAD, b, 8.0);
        self.rt.FillRoundedRectangle(&raw const card, self.color(rgb(CARD)));
        let edge = rrect(PAD + 0.5, t + 0.5, W - PAD - 0.5, b - 0.5, 7.5);
        self.rt.DrawRoundedRectangle(&raw const edge, self.color(rgb(CARD_EDGE)), 1.0, None);
        // Luz en el canto de arriba y un tornillo en cada esquina.
        self.line(pt(PAD + 8.0, t + 1.5), pt(W - PAD - 8.0, t + 1.5), 1.0, mix(CARD, CARD_EDGE, 0.6));
        for (x, y) in [(PAD + 6.0, t + 6.0), (W - PAD - 6.0, t + 6.0), (PAD + 6.0, b - 6.0), (W - PAD - 6.0, b - 6.0)] {
            self.rt.FillEllipse(&circle(x, y, 1.3), self.color(rgb(CARD_EDGE)));
            self.rt.FillEllipse(&circle(x, y, 0.5), self.color(rgb(BEZEL)));
        }
    }

    /// Fondo de fila al pasar el ratón o pulsar, y el anillo de foco.
    unsafe fn row_state(&self, idx: usize, t: f32, b: f32, inset: f32) -> bool {
        let hovered = self.hover == Some(idx);
        if hovered {
            let pressed = self.pressed == Some(idx);
            let r = rrect(PAD + inset, t + inset, W - PAD - inset, b - inset, 6.0);
            let c = if pressed { mix(HOVER, CARD_EDGE, 0.6) } else { rgb(HOVER) };
            self.rt.FillRoundedRectangle(&raw const r, self.color(c));
        }
        if self.keyboard && self.focus == idx && self.is_active() {
            let r = rrect(PAD + inset - 1.0, t + inset - 1.0, W - PAD - inset + 1.0, b - inset + 1.0, 6.0);
            self.rt.DrawRoundedRectangle(&raw const r, self.color(rgb(HI)), 1.5, None);
        }
        hovered
    }

    /// Selector de pestañas: un raíl fresado con una estación por página, un
    /// carro de metal que corre de una a otra y, debajo, la regla graduada
    /// con su índice, del acento, como la escala y la aguja del dial.
    unsafe fn paint_tabs(&self, idx: usize, t: f32, b: f32) {
        let (l, r) = (PAD, W - PAD);
        let rb = t + RAIL_H;
        // Marco de metal y, dentro, la ranura hundida.
        let frame = rrect(l, t, r, rb, 7.0);
        let metal = [(0.0, mix(BEZEL, MID, 0.22)), (0.12, rgb(BEZEL)), (1.0, mix(BEZEL, BG, 0.55))];
        self.fill_metal(&frame, t, rb, &metal);
        let (il, it, ir, ib) = (l + 3.0, t + 3.0, r - 3.0, rb - 3.0);
        let bed = rrect(il, it, ir, ib, 4.5);
        self.fill_metal(&bed, it, ib, &[(0.0, rgb(0x0005_0507)), (0.25, mix(FACE, BG, 0.5)), (1.0, rgb(FACE))]);
        self.rt.DrawRoundedRectangle(&raw const bed, self.color(rgba(0, 0.7)), 1.0, None);
        let over = if self.hover == Some(idx) { tab_at(self.mouse_x) } else { None };
        for (i, tab) in TABS.iter().enumerate() {
            let (x, xr) = tab_span(i);
            // Junta entre estaciones: un surco oscuro con su filo de luz.
            if i > 0 {
                let gx = x.round() + 0.5;
                self.line(pt(gx, it + 6.0), pt(gx, ib - 6.0), 1.0, rgba(0, 0.8));
                self.line(pt(gx + 1.0, it + 6.0), pt(gx + 1.0, ib - 6.0), 1.0, rgb(CARD_EDGE));
            }
            if over == Some(*tab) && self.view.tab != *tab {
                let down = self.pressed == Some(idx);
                let glow = rrect(x + 4.0, it + 2.0, xr - 3.0, ib - 2.0, 4.0);
                self.rt.FillRoundedRectangle(&raw const glow, self.color(rgba(HI, if down { 0.03 } else { 0.06 })));
            }
        }
        let (sl, sr) = sled_span(self.tab_pos);
        self.paint_sled(sl + 4.5, it + 1.5, sr - 3.5, ib - 1.5);
        // Icono y rótulo de cada estación: se encienden al pasar el carro.
        for (i, tab) in TABS.iter().enumerate() {
            let (x, xr) = tab_span(i);
            let near = (1.0 - (self.tab_pos - i as f32).abs()).clamp(0.0, 1.0);
            let base = if over == Some(*tab) { rgb(HI) } else { mix(LO, MID, 0.25) };
            let ink = lerp(base, rgb(HI), near);
            let tw = self.text_width(tab.label(), &self.fmts.cap);
            let ix = f32::midpoint(x, xr) + 0.5 - (TAB_ICON + TAB_GAP + tw) / 2.0;
            self.icon_at(tab.icon(), ix.round(), it + 6.5, TAB_ICON, ink);
            let tx = ix + TAB_ICON + TAB_GAP;
            let wide: Vec<u16> = tab.label().encode_utf16().collect();
            self.rt.DrawText(
                &wide,
                &self.fmts.cap,
                &rect(tx, it + 7.0, tx + tw + 2.0, ib),
                self.color(ink),
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
        self.paint_scale(l, r, rb + 4.0, f32::midpoint(sl, sr) + 0.5);
        if self.keyboard && self.focus == idx && self.is_active() {
            let ring = rrect(l - 2.5, t - 2.5, r + 2.5, rb + 2.5, 9.0);
            self.rt.DrawRoundedRectangle(&raw const ring, self.color(rgb(HI)), 1.5, None);
        }
        let _ = b;
    }

    /// Rellena `shape` con un degradado vertical de `t` a `b`.
    unsafe fn fill_metal(&self, shape: &D2D1_ROUNDED_RECT, t: f32, b: f32, stops: &[(f32, D2D1_COLOR_F)]) {
        match self.linear(pt(0.0, t), pt(0.0, b), stops) {
            Some(g) => self.rt.FillRoundedRectangle(shape, &g),
            None => self.rt.FillRoundedRectangle(shape, self.color(rgb(BEZEL))),
        }
    }

    /// El carro: bloque de metal con bisel, surcos de agarre en los cantos y
    /// el testigo de acento al pie.
    unsafe fn paint_sled(&self, l: f32, t: f32, r: f32, b: f32) {
        // Sombra de contacto y resplandor del testigo sobre la ranura.
        for (g, a) in [(3.0, 0.25), (1.5, 0.45)] {
            let sh = rrect(l - g, t - g + 1.5, r + g, b + g, 5.0 + g);
            self.rt.FillRoundedRectangle(&raw const sh, self.color(rgba(0, a)));
        }
        let body = rrect(l, t, r, b, 5.0);
        let steel = [
            (0.0, mix(BEZEL, LO, 0.62)),
            (0.45, mix(BEZEL, LO, 0.25)),
            (0.5, mix(BEZEL, LO, 0.14)),
            (1.0, mix(BEZEL, BG, 0.3)),
        ];
        self.fill_metal(&body, t, b, &steel);
        let rim = rrect(l + 0.5, t + 0.5, r - 0.5, b - 0.5, 4.5);
        self.rt.DrawRoundedRectangle(&raw const rim, self.color(mix(FAINT, LO, 0.35)), 1.0, None);
        self.line(pt(l + 5.0, t + 1.5), pt(r - 5.0, t + 1.5), 1.0, mix(LO, MID, 0.7));
        // Agarre: dos surcos en cada canto, con su filo de luz.
        for d in [2.5, 5.0] {
            for x in [l + d, r - d - 1.0] {
                self.line(pt(x, t + 6.0), pt(x, b - 7.0), 1.0, rgba(0, 0.5));
                self.line(pt(x + 1.0, t + 6.0), pt(x + 1.0, b - 7.0), 1.0, rgba(HI, 0.12));
            }
        }
        // Testigo.
        let y = b - 2.5;
        for (w, a) in [(5.0, 0.12), (3.0, 0.2)] {
            self.line(pt(l + 12.0, y), pt(r - 12.0, y), w, rgba(accent(), a));
        }
        self.line(pt(l + 12.0, y), pt(r - 12.0, y), 1.5, rgb(accent()));
    }

    /// Regla bajo el raíl: una marca cada 6 px, mayor cada cinco. Las que
    /// tiene cerca el índice (en `at`) se encienden.
    unsafe fn paint_scale(&self, l: f32, r: f32, y: f32, at: f32) {
        let n = ((r - l) / 6.0).round() as usize;
        for k in 0..=n {
            let x = l + (r - l) * k as f32 / n as f32;
            let len = if k % 5 == 0 { 5.0 } else { 3.0 };
            let near = (1.0 - (x - at).abs() / 44.0).clamp(0.0, 1.0);
            let x = x.round().clamp(l + 1.0, r) - 0.5;
            self.line(pt(x, y), pt(x, y + len), 1.0, mix(FAINT, accent(), near));
        }
        self.fill_poly(&[pt(at - 3.5, y - 3.5), pt(at + 3.5, y - 3.5), pt(at, y + 2.0)], rgb(accent()));
    }

    /// Pie: dónde se guardan los ajustes y, a la derecha, la versión.
    unsafe fn paint_footer(&self, t: f32) {
        self.text(r"%APPDATA%\MusicRG\settings.json", &self.fmts.sub, PAD, t + 10.0, 300.0, LO);
        let v = concat!("v", env!("CARGO_PKG_VERSION"));
        self.text(v, &self.fmts.small_r, W - PAD - 100.0, t + 10.0, 100.0, LO);
    }

    unsafe fn paint_toggle(&self, idx: usize, key: Key, title: &str, icon: &[Sh], t: f32, b: f32) {
        let busy = key == Key::Global && self.global_busy;
        let hovered = self.row_state(idx, t, b, 4.0);
        let p = slot(idx).map_or(0.0, |i| self.anim[i]);
        let mid = f32::midpoint(t, b);
        // El icono se enciende con su interruptor (tinta media -> alta).
        self.icon(icon, ICON_X, (mid - ICON / 2.0).round(), if p > 0.5 { HI } else { MID });
        // Del texto al interruptor, el mismo hueco que del icono al texto.
        let tw = RIGHT_X - SW_W - 14.0 - TEXT_X;
        self.text(title, &self.fmts.title, TEXT_X, t + 6.0, tw, HI);
        let sub = subtitle(key, self);
        let sub_c = if key == Key::Global && self.global_failed { ERROR } else { LO };
        self.text(&sub, &self.fmts.sub, TEXT_X, t + 25.0, tw, sub_c);
        let h = slot(idx).map_or(0.0, |i| self.sw_hover[i]);
        let pressed = hovered && self.pressed == Some(idx);
        self.paint_switch(RIGHT_X - SW_W, mid - SW_H / 2.0, p, h, pressed, busy);
    }

    /// Interruptor dibujado como una pieza de máquina: una ranura fresada
    /// con su regla de marcas y dos tornillos en los extremos, y un carro
    /// moleteado que se desliza por ella. Lo único encendido es el testigo
    /// del carro y la línea de la ranura que deja atrás (el acento). Con el
    /// ratón encima (`h`) se aclaran el moleteado y los cantos; al pulsar,
    /// el carro se hunde medio píxel en la ranura.
    unsafe fn paint_switch(&self, x: f32, y: f32, p: f32, h: f32, pressed: bool, busy: bool) {
        let (r, b) = (x + SW_W, y + SW_H);
        let cy = y + SW_H / 2.0;
        // Ranura: cara hundida con sombra arriba y luz abajo.
        self.slot(x, y, r, b, mix(BEZEL, MID, 0.35 * h));
        // Regla: una marca cada 4 px, mayores en los extremos y en medio.
        let (t0, t1) = (x + 6.0, r - 6.0);
        let n = ((t1 - t0) / 4.0).round() as usize;
        for k in 0..=n {
            let tx = (t0 + (t1 - t0) * k as f32 / n as f32).round() + 0.5;
            let major = k == 0 || k == n || k == n / 2;
            let len = if major { 4.0 } else { 2.0 };
            self.line(pt(tx, b - 4.0 - len), pt(tx, b - 4.0), 1.0, rgb(if major { FAINT } else { BEZEL }));
        }
        // Tornillos de los extremos.
        for sx in [x + 3.0, r - 3.0] {
            self.rt.FillEllipse(&circle(sx, y + 4.0, 0.9), self.color(rgb(BEZEL)));
        }
        // Carro: 18 x 16, con cara superior, canto inferior y moleteado.
        let (cw, ch) = (18.0, SW_H - 4.0);
        let travel = SW_W - 4.0 - cw;
        let e = p * p * (3.0 - 2.0 * p);
        let cl = x + 2.0 + travel * p;
        let ct = y + 2.0 + if pressed { 0.5 } else { 0.0 };
        // Línea encendida: de la izquierda de la ranura hasta el carro.
        if e > 0.01 {
            let ly = cy.round() + 0.5;
            self.line(pt(x + 4.0, ly), pt(cl, ly), 1.25, mix(FACE, accent(), e));
        }
        // Halo del carro sobre la ranura (sombra de contacto).
        let shadow = rrect(cl - 0.5, ct + 0.5, cl + cw + 0.5, ct + ch + 1.0, 3.0);
        self.rt.FillRoundedRectangle(&raw const shadow, self.color(rgb(BG)));
        let body_c = if busy { rgb(BEZEL) } else { mix(BEZEL, LO, 0.35 + 0.25 * h) };
        let body = rrect(cl, ct, cl + cw, ct + ch, 3.0);
        self.rt.FillRoundedRectangle(&raw const body, self.color(mix(FACE, BEZEL, 0.9)));
        // Cara superior (más clara) sobre el canto inferior (más oscuro).
        let top = rrect(cl, ct, cl + cw, ct + ch - 2.5, 3.0);
        self.rt.FillRoundedRectangle(&raw const top, self.color(body_c));
        let rim = rrect(cl + 0.5, ct + 0.5, cl + cw - 0.5, ct + ch - 0.5, 2.5);
        self.rt.DrawRoundedRectangle(&raw const rim, self.color(mix(FAINT, MID, 0.4 * h)), 1.0, None);
        // Bisel: luz en el canto de arriba.
        self.line(pt(cl + 3.0, ct + 1.5), pt(cl + cw - 3.0, ct + 1.5), 1.0, mix(LO, MID, 0.5 + 0.5 * h));
        // Moleteado: cinco rayas que mueren en el bisel y en el canto.
        let kc = mix(BEZEL, FACE, 0.5);
        for k in 0..5 {
            let kx = (cl + 5.0 + 2.0 * k as f32).round() + 0.5;
            self.line(pt(kx, ct + 4.0), pt(kx, ct + ch - 5.0), 1.0, kc);
        }
        // Testigo: apagado, un punto gris; encendido, el acento.
        let lx = cl + cw - 3.5;
        let lamp = circle(lx, ct + ch / 2.0 - 1.0, 1.6);
        self.rt.FillEllipse(&raw const lamp, self.color(mix(FACE, accent(), e)));
        self.rt.DrawEllipse(&raw const lamp, self.color(mix(BEZEL, accent(), e)), 0.75, None);
    }

    fn is_active(&self) -> bool {
        // SAFETY: consulta sin efectos.
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    /// El instrumento: a la izquierda, el dial (escala de octavas y aguja,
    /// en su placa con un tornillo en cada esquina); a la derecha, el piloto,
    /// la pantalla de siete segmentos con la resolución actual y una tira con
    /// los datos del sistema.
    unsafe fn paint_gauge(&self, t: f32, b: f32) {
        // Placa cuadrada con `INSET` a la izquierda, arriba y abajo (su borde
        // izquierdo cae en la columna de los iconos) y el dial centrado en ella.
        let half = DIAL_R + DIAL_M;
        let (cx, cy) = (PAD + INSET + half, f32::midpoint(t, b));
        self.paint_dial(cx, cy);
        self.paint_readouts(cx + half + 18.0, cy - half);
    }

    unsafe fn paint_dial(&self, cx: f32, cy: f32) {
        let r = DIAL_R;
        let half = r + DIAL_M;
        let plate = rrect(cx - half, cy - half, cx + half, cy + half, 6.0);
        self.rt.FillRoundedRectangle(&raw const plate, self.color(mix(CARD, BG, 0.45)));
        for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            let (x, y) = (cx + sx * (half - 5.0), cy + sy * (half - 5.0));
            self.rt.FillEllipse(&circle(x, y, 1.6), self.color(rgb(BEZEL)));
            self.rt.FillEllipse(&circle(x, y, 0.6), self.color(rgb(FAINT)));
        }

        // Sombra de contacto y bisel de metal: luz arriba, sombra abajo.
        self.rt.FillEllipse(&circle(cx, cy + 1.0, r + 1.0), self.color(rgb(BG)));
        let bezel = circle(cx, cy, r);
        let metal = [(0.0, mix(BEZEL, MID, 0.3)), (0.5, rgb(BEZEL)), (1.0, mix(BEZEL, BG, 0.6))];
        match self.linear(pt(cx, cy - r), pt(cx, cy + r), &metal) {
            Some(g) => self.rt.FillEllipse(&raw const bezel, &g),
            None => self.rt.FillEllipse(&raw const bezel, self.color(rgb(BEZEL))),
        }
        // Esfera abombada: más clara arriba, donde le da la luz.
        let face_r = r - 3.0;
        let face = circle(cx, cy, face_r);
        let dome = [(0.0, mix(FACE, BEZEL, 0.5)), (1.0, mix(FACE, BG, 0.5))];
        match self.radial(pt(cx, cy - r * 0.45), r * 1.3, &dome) {
            Some(g) => self.rt.FillEllipse(&raw const face, &g),
            None => self.rt.FillEllipse(&raw const face, self.color(rgb(FACE))),
        }
        self.rt.DrawEllipse(&circle(cx, cy, face_r - 0.25), self.color(rgba(0, 0.6)), 0.75, None);

        // Escala: un canal hundido y, encima, el tramo encendido de 16 ms a
        // la lectura, con su halo. Las cifras van por fuera del canal, más
        // allá de la punta de la aguja, que así nunca las tapa.
        let track = r - 15.0;
        self.arc(cx, cy, track, START, START + SWEEP, 3.0, rgba(0, 0.55));
        self.arc(cx, cy, track, START, self.needle, 7.0, rgba(accent(), 0.12));
        self.arc(cx, cy, track, START, self.needle, 2.5, rgb(accent()));
        // Marcas por dentro del canal: cada octava (mayor) partida en cuartos.
        // La cifra más cerca de la aguja se enciende.
        let labels = ["16", "8", "4", "2", "1", ".5"];
        let steps = (OCTAVES as usize) * 4;
        let near = ((self.needle - START) / SWEEP * OCTAVES).round().clamp(0.0, OCTAVES) as usize;
        for s in 0..=steps {
            let a = START + SWEEP * s as f32 / steps as f32;
            let (ca, sa) = (a.cos(), a.sin());
            let major = s % 4 == 0;
            let r0 = track - 3.5;
            let (r1, w, c) = if major { (track - 9.5, 1.4, rgb(MID)) } else { (track - 6.5, 1.0, rgb(LO)) };
            self.line(pt(cx + ca * r0, cy + sa * r0), pt(cx + ca * r1, cy + sa * r1), w, c);
            if major {
                let lr = face_r - 5.0;
                let (lx, ly) = (cx + ca * lr, cy + sa * lr);
                let c = if s / 4 == near { HI } else { LO };
                self.text(labels[s / 4], &self.fmts.tiny, lx - 9.0, ly - 6.0, 18.0, c);
            }
        }
        self.text("ms", &self.fmts.tiny, cx - 9.0, cy + 15.0, 18.0, LO);

        // Aguja afilada con contrapeso, su sombra y un filo de luz. La punta
        // cruza el canal.
        let (ca, sa) = (self.needle.cos(), self.needle.sin());
        let at = |u: f32, v: f32, d: f32| pt(cx + u * ca - v * sa + d * 0.5, cy + u * sa + v * ca + d);
        let len = track + 1.5;
        let needle = |d: f32| {
            [
                at(len, -0.5, d),
                at(len, 0.5, d),
                at(0.0, 2.2, d),
                at(-13.0, 1.4, d),
                at(-13.0, -1.4, d),
                at(0.0, -2.2, d),
            ]
        };
        self.fill_poly(&needle(2.0), rgba(0, 0.5));
        self.fill_poly(&needle(0.0), rgb(accent()));
        self.line(at(2.0, 0.0, 0.0), at(len - 6.0, 0.0, 0.0), 0.6, rgba(HI, 0.35));
        let weight = at(-10.5, 0.0, 0.0);
        self.rt.FillEllipse(&circle(weight.X, weight.Y, 3.2), self.color(mix(accent(), BG, 0.35)));
        // Eje: tapa de metal y un tornillo cuya ranura gira con la aguja.
        self.rt.FillEllipse(&circle(cx + 0.5, cy + 1.5, 6.5), self.color(rgba(0, 0.45)));
        let cap = circle(cx, cy, 6.5);
        let shine = [(0.0, mix(BEZEL, MID, 0.45)), (1.0, mix(BEZEL, BG, 0.4))];
        match self.linear(pt(cx, cy - 6.5), pt(cx, cy + 6.5), &shine) {
            Some(g) => self.rt.FillEllipse(&raw const cap, &g),
            None => self.rt.FillEllipse(&raw const cap, self.color(rgb(BEZEL))),
        }
        self.rt.DrawEllipse(&circle(cx, cy, 6.0), self.color(rgba(HI, 0.08)), 1.0, None);
        self.rt.FillEllipse(&circle(cx, cy, 2.4), self.color(rgb(FACE)));
        let (sx, sy) = (-sa * 2.0, ca * 2.0);
        self.line(pt(cx - sx, cy - sy), pt(cx + sx, cy + sy), 0.9, mix(FACE, LO, 0.6));
    }

    /// Lecturas, de `x` al borde del contenido. `top` es el de la placa del
    /// dial: el piloto empieza a la altura del canto de arriba de la esfera
    /// y la tira de datos acaba en el de abajo.
    unsafe fn paint_readouts(&self, x: f32, top: f32) {
        let right = RIGHT_X;
        let on = timer::active();
        // Piloto: un LED con su aro; encendido, con halo y un punto de brillo.
        let (lx, ly) = (x + 4.5, top + 12.0);
        if on {
            self.rt.FillEllipse(&circle(lx, ly, 8.0), self.color(rgba(accent(), 0.12)));
        }
        self.rt.FillEllipse(&circle(lx, ly, 4.5), self.color(mix(BEZEL, BG, 0.3)));
        self.rt.FillEllipse(&circle(lx, ly, 3.0), self.color(if on { rgb(accent()) } else { mix(FACE, FAINT, 0.7) }));
        if on {
            self.rt.FillEllipse(&circle(lx - 1.0, ly - 1.0, 1.0), self.color(rgba(HI, 0.6)));
        }
        let lamp = if on { "RG Request On" } else { "RG Request Off" };
        self.text(lamp, &self.fmts.sub, x + 15.0, top + 4.0, right - x - 15.0, LO);

        // Pantalla: una ventana hundida con la resolución actual en siete
        // segmentos (rojos si la pide MusicRG), su leyenda y la unidad.
        let (dt, db) = (top + 24.0, top + 76.0);
        self.slot(x, dt, right, db, rgb(BEZEL));
        self.text("CURRENT", &self.fmts.cap, x + 12.0, dt + 14.0, 80.0, LO);
        self.text("RESOLUTION", &self.fmts.cap, x + 12.0, dt + 26.0, 80.0, FAINT);
        let unit_w = self.text_width("ms", &self.fmts.unit);
        let h = 30.0;
        let d_top = f32::midpoint(dt, db) - h / 2.0;
        self.text("ms", &self.fmts.unit, right - 12.0 - unit_w, d_top + h - 14.0, unit_w + 2.0, LO);
        let value = self.res.map_or_else(|| "-.---".to_owned(), |r| fmt_ms(r.cur));
        let lit = if on { accent() } else { MID };
        let scramble = self.scramble.map(|sc| {
            let frame = (sc.start.elapsed().as_secs_f32() / SCRAMBLE_FRAME) as u32;
            (frame, sc.settle.map(|t| t.elapsed().as_secs_f32()))
        });
        self.seven_seg(&value, 5, right - 12.0 - unit_w - 6.0, d_top, h, lit, on, scramble);

        // Datos del sistema: tres columnas grabadas, separadas por rayas.
        let (min, max, hz) = self.res.map_or_else(
            || ("\u{2014}".to_owned(), "\u{2014}".to_owned(), "\u{2014}".to_owned()),
            |r| {
                let hz = 1000.0 / timer::ms(r.cur).max(0.001);
                (format!("{} ms", fmt_ms(r.min)), format!("{} ms", fmt_ms(r.max)), format!("{hz:.0} Hz"))
            },
        );
        let cols = [("DEFAULT", min, MID), ("FINEST", max, MID), ("TICK RATE", hz, HI)];
        let cw = (right - x) / 3.0;
        let (lt, vt) = (top + 89.0, top + 104.0);
        let bottom = top + DIAL_M + 2.0 * DIAL_R;
        for (i, (name, v, c)) in cols.iter().enumerate() {
            let l = x + cw * i as f32;
            if i > 0 {
                let sx = l.round() + 0.5;
                self.line(pt(sx, lt + 1.0), pt(sx, bottom), 1.0, rgb(RULE));
            }
            self.text(name, &self.fmts.cap, l + 12.0, lt, cw - 14.0, LO);
            self.text(v, &self.fmts.sub, l + 12.0, vt, cw - 14.0, *c);
        }
    }

    /// Pantalla de siete segmentos de `cells` cifras, alineada a la derecha
    /// en `right`, con cifras de `h` de alto desde `top`. Se ven todos los
    /// segmentos, apagados; los de `s` (cifras, '-' y '.') se encienden en
    /// `lit`, con halo si `glow`. `scramble`: fotograma de cifras al azar y
    /// segundos desde que empezaron a pararse (`None`: aún todas revueltas).
    #[allow(clippy::too_many_arguments)]
    unsafe fn seven_seg(
        &self,
        s: &str,
        cells: usize,
        right: f32,
        top: f32,
        h: f32,
        lit: u32,
        glow: bool,
        scramble: Option<(u32, Option<f32>)>,
    ) {
        let mut shown: Vec<(u8, bool)> = Vec::new();
        for ch in s.chars() {
            if let Some(d) = ch.to_digit(10) {
                shown.push((SEVEN[d as usize], false));
            } else if ch == '-' {
                shown.push((SEVEN_DASH, false));
            } else if let (Some(last), '.') = (shown.last_mut(), ch) {
                last.1 = true;
            }
        }
        // Las cifras que sobran, a la izquierda y apagadas.
        let pad = cells.saturating_sub(shown.len());
        let mut all: Vec<(u8, bool)> = std::iter::repeat_n((0, false), pad).chain(shown).collect();
        // Revuelta: cada cifra pasa por números al azar y se queda en la suya,
        // una tras otra de izquierda a derecha, como un marcador de estación.
        if let Some((frame, settle)) = scramble {
            let t = settle.unwrap_or(f32::NEG_INFINITY);
            for (i, cell) in all.iter_mut().enumerate() {
                if t < SCRAMBLE_HOLD + SCRAMBLE_STEP * i as f32 {
                    cell.0 = SEVEN[(noise(frame, i as u32) % 10) as usize];
                }
            }
        }
        let w = h * 0.52;
        let sw = h * 0.11;
        let pitch = w + h * 0.25;
        // Cursiva de 7°, como en las pantallas de verdad.
        let slant = 0.12;
        let e = sw / 2.0 + h * 0.04;
        let (xl, xr, yt, ym, yb) = (sw / 2.0, w - sw / 2.0, sw / 2.0, h / 2.0, h - sw / 2.0);
        let segs = [
            ((xl + e, yt), (xr - e, yt)),
            ((xr, yt + e), (xr, ym - e)),
            ((xr, ym + e), (xr, yb - e)),
            ((xl + e, yb), (xr - e, yb)),
            ((xl, ym + e), (xl, yb - e)),
            ((xl, yt + e), (xl, ym - e)),
            ((xl + e, ym), (xr - e, ym)),
        ];
        let left = right - pitch * all.len() as f32;
        let off = mix(FACE, lit, 0.09);
        // Tres pasadas: los apagados, el halo de los encendidos y estos.
        for pass in 0..3 {
            for (i, &(mask, dp)) in all.iter().enumerate() {
                let x0 = left + pitch * i as f32;
                let p = |(x, y): (f32, f32)| pt(x0 + x + (h - y) * slant, top + y);
                for k in 0..8 {
                    let is_on = if k < 7 { mask & (1 << k) != 0 } else { dp };
                    let (c, width) = match (pass, is_on) {
                        (0, false) => (off, sw),
                        (1, true) if glow => (rgba(lit, 0.16), sw * 2.6),
                        (2, true) => (rgb(lit), sw),
                        _ => continue,
                    };
                    if let Some(&(a, b)) = segs.get(k) {
                        self.rt.DrawLine(p(a), p(b), self.color(c), width, &self.round);
                    } else {
                        // El punto, en el hueco tras la cifra, al pie.
                        let d = p((w + (pitch - w) / 2.0, yb));
                        self.rt.FillEllipse(&circle(d.X, d.Y, width * 0.62), self.color(c));
                    }
                }
            }
        }
    }
}

fn fmt_ms(units: u32) -> String {
    format!("{:.3}", timer::ms(units))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        dial_angle, layout, slot, tab_at, tab_of, toggle_keys, visible, Item, Key, Tab, View, ITEMS, OCTAVES, PAD,
        START, SWEEP, TABS, TOGGLES, W,
    };

    #[test]
    fn dial_is_logarithmic_in_octaves() {
        let a = |ms| dial_angle(ms);
        assert!((a(16.0) - START).abs() < 1e-5);
        assert!((a(0.5) - (START + SWEEP)).abs() < 1e-5);
        // Cada mitad del intervalo avanza lo mismo.
        let step = SWEEP / OCTAVES;
        assert!((a(1.0) - a(2.0) - step).abs() < 1e-4);
        assert!((a(4.0) - a(8.0) - step).abs() < 1e-4);
        // 15,625 ms cae justo después de la primera marca, nunca fuera.
        assert!(a(15.625) > START && a(15.625) < START + step / 4.0);
        assert!((a(0.1) - (START + SWEEP)).abs() < 1e-5);
    }

    #[test]
    fn every_toggle_has_a_slot() {
        assert_eq!(toggle_keys().count(), TOGGLES);
        assert_eq!(toggle_keys().filter(|k| *k == Key::Global).count(), 1);
        for (i, it) in ITEMS.iter().enumerate() {
            assert_eq!(slot(i).is_some(), matches!(it, Item::Toggle(..)));
        }
        assert_eq!((0..ITEMS.len()).filter_map(slot).max(), Some(TOGGLES - 1));
    }

    /// Cada pestaña enseña lo suyo (y las pestañas y el pie, siempre), sin
    /// filas que se pisen, y cabe entera en una pantalla de 768 px.
    #[test]
    fn each_tab_shows_only_its_page_and_fits() {
        for tab in TABS {
            for custom in [false, true] {
                let view = View { tab, custom };
                let (rows, h) = layout(view);
                assert_eq!(rows.len(), ITEMS.len());
                assert!(rows.windows(2).all(|w| w[0].1 <= w[1].0));
                for (i, (t, b)) in rows.iter().enumerate() {
                    let mine = tab_of(i).is_none_or(|x| x == tab);
                    let field = matches!(ITEMS[i], Item::UrlField);
                    assert_eq!(visible(i, view), mine && (custom || !field), "elemento {i}");
                    assert_eq!(b - t > 0.5, visible(i, view), "elemento {i}");
                }
                assert!(h < 480.0, "{tab:?}: alto {h}");
            }
        }
        assert!(tab_of(0).is_none() && tab_of(ITEMS.len() - 1).is_none());
    }

    /// Todos los ajustes están en alguna pestaña, y ninguna está vacía.
    #[test]
    fn every_setting_lives_in_one_tab() {
        for tab in TABS {
            assert!((0..ITEMS.len()).any(|i| tab_of(i) == Some(tab) && super::interactive(i)), "{tab:?} vacía");
        }
        for pick in super::PICKS {
            assert_eq!(ITEMS.iter().filter(|it| matches!(it, Item::Choice(p, ..) if *p == pick)).count(), 1);
        }
    }

    /// Las estaciones llenan el raíl y el carro encaja justo en cada una.
    #[test]
    fn stations_fill_the_rail_and_fit_the_sled() {
        assert!((super::TAB_W.iter().sum::<f32>() - (W - 2.0 * PAD)).abs() < 0.01);
        for (i, tab) in TABS.into_iter().enumerate() {
            assert_eq!(tab as usize, i, "el orden de `TABS` es el de `Tab`");
            let (l, r) = super::tab_span(i);
            assert_eq!(tab_at(f32::midpoint(l, r)), Some(tab));
            let (sl, sr) = super::sled_span(i as f32);
            assert!((sl - l).abs() < 0.01 && (sr - r).abs() < 0.01);
        }
        assert_eq!(tab_at(PAD - 1.0), None);
        assert_eq!(tab_at(W - PAD + 1.0), None);
        assert_eq!(tab_at(PAD), Some(Tab::Performance));
        assert_eq!(View::default().tab, TABS[0], "se abre en la principal");
    }

    /// El carro llega a su muesca pasándose solo un poco, aun a 30 Hz.
    #[test]
    fn the_sled_settles_with_a_small_overshoot() {
        let (mut x, mut v, mut top) = (0.0f32, 0.0, 0.0f32);
        for _ in 0..100 {
            (x, v) = super::spring(x, v, 4.0, 0.005);
            top = top.max(x);
        }
        assert!((x - 4.0).abs() < 0.01 && v.abs() < 0.1, "x {x}, v {v}");
        assert!(top > 4.0 && top < 4.3, "se pasa hasta {top}");
    }

    /// `cargo test --release tab_switch_frames -- --ignored --nocapture`:
    /// abre la ventana de verdad y mide los fotogramas al cambiar de pestaña.
    #[test]
    #[ignore = "abre una ventana y mide"]
    fn tab_switch_frames() {
        use super::*;
        use std::time::Instant;
        // SAFETY: todo en este hilo, que es el dueño de la ventana.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let hwnd = create_window().expect("ventana");
            let hooks = Hooks { read: Box::new(Values::default), write: Box::new(|_| {}), open_music: Box::new(|| {}) };
            UI.with(|u| *u.borrow_mut() = Ui::new(hwnd, hooks));
            with_ui(|ui| ui.place());
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let ms = |t: Instant| t.elapsed().as_secs_f32() * 1000.0;
            let t = Instant::now();
            for _ in 0..60 {
                let _ = DwmFlush();
            }
            println!("dpi {}, refresco {:.2} ms", GetDpiForWindow(hwnd), ms(t) / 60.0);
            for (from, to) in [(0, 4), (4, 0), (0, 4), (4, 0), (0, 1), (1, 2), (2, 3), (3, 4)] {
                with_ui(|ui| {
                    ui.view.tab = TABS[from];
                    ui.snap();
                    ui.relayout();
                });
                let _ = UpdateWindow(hwnd);
                for _ in 0..5 {
                    let _ = DwmFlush();
                }
                with_ui(|ui| ui.set_tab(TABS[to]));
                let (mut tick, mut paint, mut frame, mut other) = (vec![], vec![], vec![], 0.0f32);
                let mut last = Instant::now();
                let mut msg = MSG::default();
                while with_ui(|ui| ui.animating).unwrap_or(false) {
                    // Como en `thread_main`.
                    if PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() && msg.message != WM_PAINT {
                        let t = Instant::now();
                        DispatchMessageW(&raw const msg);
                        other += ms(t);
                        continue;
                    }
                    let t = Instant::now();
                    with_ui(|ui| ui.tick());
                    tick.push(ms(t));
                    let t = Instant::now();
                    let _ = UpdateWindow(hwnd);
                    paint.push(ms(t));
                    let _ = DwmFlush();
                    frame.push(ms(last));
                    last = Instant::now();
                }
                let st = |v: &[f32]| (v.iter().sum::<f32>() / v.len() as f32, v.iter().copied().fold(0.0, f32::max));
                println!(
                    "{from}->{to}: {} fotogramas, {} tardíos (>7 ms); mover {:.1?}, pintar {:.1?}, fotograma {:.1?} (media, max); mensajes {other:.0} ms",
                    frame.len(),
                    frame.iter().filter(|f| **f > 7.0).count(),
                    st(&tick),
                    st(&paint),
                    st(&frame)
                );
            }
            UI.with(|u| drop(u.borrow_mut().take()));
            let _ = DestroyWindow(hwnd);
        }
    }
}
