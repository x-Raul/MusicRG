//! La ventana del buscador: una barra flotante al estilo de Spotlight que
//! aparece con Ctrl+Espacio sobre el monitor en el que se trabaja.
//!
//! Nativa (Win32 + Direct2D por software), como los ajustes y el widget:
//! escondida no pinta ni gasta CPU. La caja de texto es propia (no un EDIT)
//! para dibujarla igual que el resto.
//!
//! Teclas: ↑/↓ eligen, Enter abre, Ctrl+Enter muestra en su carpeta,
//! Ctrl+Mayús+Enter abre como administrador, Ctrl+C copia la ruta,
//! Esc borra y, vacío, cierra. Espacio (tras navegar con flechas, rueda o
//! Tab, o con la caja vacía) y Ctrl+Y abren Quick Look de lo seleccionado. Tab, sobre un archivo de texto, pregunta a
//! la IA sobre él (Enter envía, Esc vuelve).
//!
//! Imágenes: las filas de imagen y vídeo llevan su miniatura (`thumbs`, en
//! otro hilo, con fundido). Con una imagen, vídeo o PDF seleccionado la
//! ventana se ensancha y sale a la derecha un panel con la vista previa y
//! sus datos. `img:`/`foto:`/`image:` o `vid:`/`video:` delante (o Ctrl+I, o
//! el chip del pie) filtran por tipo y enseñan los resultados en cuadrícula,
//! con flechas en 2D.
//!
//! IA local (`crate::ai`, si está activada): un rato después de dejar de
//! escribir se lanza en otro hilo y sus resultados ("AI") se intercalan sin
//! mover los tres primeros de la búsqueda clásica, que sigue igual de rápida.
//!
//! Sobre `unsafe`: todo envuelve Win32, Direct2D, DirectWrite, WIC y el
//! Shell, y solo se llama desde el hilo `rg-search`, con objetos que posee
//! `Ui` y que viven tanto como la ventana.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows_numerics::{Matrix3x2, Vector2};

use super::engine::Engine;
use super::index::{media_prefix, Hit, Media};
use super::thumbs::{self, Got, Kind, Lru};
use super::voice;
use crate::settings::accent;
use crate::ai;
use crate::lock::lock;

const WM_RESULTS: u32 = WM_APP + 1;
const WM_AI: u32 = WM_APP + 2;
/// Quick Look pasó a otro resultado (←/→ allí): `wParam` = índice.
const WM_QL_MOVE: u32 = WM_APP + 4;
/// Llegó el texto de la voz (Av Pág). `+ 5` lo usa Quick Look.
const WM_VOICE: u32 = WM_APP + 6;
/// Cambiaron en los ajustes los minutos que sigue listo.
const WM_AWAKE: u32 = WM_APP + 7;
const HOTKEY_ID: i32 = 0x5247; // "RG"
const T_CARET: usize = 1;
const T_STATUS: usize = 2;
const T_AI: usize = 3;
/// Ensanche del panel y fundido de miniaturas (solo mientras se mueve algo).
const T_ANIM: usize = 4;
/// Decide si va el panel, cuando la selección se queda quieta un momento.
const T_PANEL: usize = 5;
/// Suelta la caché de miniaturas tras un rato escondida.
const T_FREE: usize = 6;
/// Mientras Quick Look está abierto: ver cuándo se cierra.
const T_QL: usize = 7;
/// Tope de la grabación de voz (15 s).
const T_VOICE: usize = 8;
/// Duerme el índice y la IA tras un rato escondida.
const T_SLEEP: usize = 9;
const PANEL_DELAY_MS: u32 = 120;
const FREE_AFTER_MS: u32 = 120_000;
const WIDEN_MS: f32 = 160.0;
const FADE_MS: f32 = 120.0;
/// Lo que se espera sin teclear antes de preguntar a la IA.
const AI_DELAY_MS: u32 = 300;
/// Resultados clásicos que la IA nunca mueve de arriba.
const AI_AFTER: usize = 3;
const WM_MOUSELEAVE: u32 = 0x02A3;

// Paleta de MusicRG (theme.css), la misma que los ajustes.
const BG: u32 = 0x0013_1318;
const EDGE: u32 = 0x0026_262f;
const SEL: u32 = 0x0021_2129;
const HOVER: u32 = 0x001a_1a21;
const RULE: u32 = 0x0020_2028;
const LO: u32 = 0x007e_7e8a;
const FAINT: u32 = 0x004a_4a55;
const MID: u32 = 0x00b4_b4bf;
const HI: u32 = 0x00f2_f2f5;

// Medidas en DIP.
const W: f32 = 680.0;
const FIELD_H: f32 = 60.0;
const ROW_H: f32 = 50.0;
const MAX_ROWS: usize = 8;
const LIST_PAD: f32 = 6.0;
const FOOT_H: f32 = 30.0;
const PAD: f32 = 20.0;
const ICON: f32 = 28.0;
const TEXT_X: f32 = PAD + ICON + 14.0;
const RESULTS: usize = 60;
/// Con filtro de tipo se piden más: la cuadrícula enseña más.
const GRID_RESULTS: usize = 200;
/// Miniatura en la fila (en vez del icono de `ICON`).
const THUMB: f32 = 36.0;
/// Ancho con el panel de vista previa, y el del panel.
const W_WIDE: f32 = 1040.0;
const PANEL_W: f32 = W_WIDE - W;
const PANEL_PAD: f32 = 16.0;
/// Alto mínimo de la zona de resultados con el panel abierto.
const PANEL_MIN_H: f32 = 420.0;
/// Lo de debajo de la imagen del panel (nombre y datos).
const INFO_H: f32 = 96.0;
// Cuadrícula.
const GRID_COLS: usize = 5;
const GRID_ROWS: usize = 3;
const CELL_H: f32 = 152.0;
const CELL_THUMB: f32 = 112.0;
const CHIP_W: f32 = 58.0;

/// Una imagen en caché: ruta, tamaño en px y para qué.
type PicKey = (String, u32, Kind);

struct Pic {
    /// `None`: no tiene (se queda el icono) y no se vuelve a pedir en esta apertura.
    bmp: Option<ID2D1Bitmap>,
    w: u32,
    h: u32,
    mtime: u64,
    info: thumbs::Info,
    /// Cuándo llegó (para el fundido); `None` si no hay fundido.
    born: Option<Instant>,
    /// Apertura de la ventana en la que se comprobó la fecha del archivo.
    session: u32,
}

/// Lo que devuelve el hilo de búsqueda: (generación, resultados, ms).
type Slot = Arc<Mutex<Option<(u64, Vec<Hit>, f32)>>>;

enum AiJob {
    Query(String),
    /// Pregunta sobre un archivo (ruta, pregunta).
    Ask(String, String),
}

enum AiMsg {
    Answer(ai::Answer),
    Reply(Result<String, String>, f32),
}

/// Lo que devuelve el hilo de la IA: (generación, mensaje).
type AiSlot = Arc<Mutex<Option<(u64, AiMsg)>>>;

/// Lo que devuelve la transcripción: (generación de la voz, texto o error).
type VoiceSlot = Arc<Mutex<Option<(u64, Result<Option<String>, String>)>>>;

/// Pulsaciones de Av Pág más cortas que esto no cuentan.
const VOICE_MIN: Duration = Duration::from_millis(300);
const VOICE_MAX: Duration = Duration::from_secs(15);
/// Lo que dura un aviso de la voz en el pie.
const VOICE_NOTE: Duration = Duration::from_secs(2);

/// El hilo de la IA y cómo hablarle.
struct AiLink {
    hub: Arc<ai::Hub>,
    tx: Sender<(u64, AiJob)>,
    slot: AiSlot,
    /// La última generación pedida: lo anterior se abandona.
    latest: Arc<AtomicU64>,
}

pub fn spawn(engine: Arc<Engine>) {
    let _ = std::thread::Builder::new()
        .name("rg-search".into())
        // SAFETY: este hilo nuevo es el hilo `rg-search`.
        .spawn(move || unsafe { thread_main(engine) });
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// # Safety
/// Solo desde el hilo `rg-search`.
unsafe fn thread_main(engine: Arc<Engine>) {
    let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
    let Some(hwnd) = create_window() else { return };
    if RegisterHotKey(Some(hwnd), HOTKEY_ID, MOD_CONTROL | MOD_NOREPEAT, u32::from(VK_SPACE.0)).is_err() {
        #[cfg(debug_assertions)]
        eprintln!("[musicrg] search: Ctrl+Space is taken by another app");
        let _ = DestroyWindow(hwnd);
        return;
    }
    let slot: Slot = Arc::new(Mutex::new(None));
    let (tx, rx) = channel();
    {
        let (engine, slot, h) = (Arc::clone(&engine), Arc::clone(&slot), hwnd.0 as isize);
        let _ = std::thread::Builder::new().name("rg-search-query".into()).spawn(move || query_loop(&engine, &rx, &slot, h));
    }
    let ai_link = ai::hub().map(|hub| {
        let (tx, rx) = channel();
        let slot: AiSlot = Arc::new(Mutex::new(None));
        let latest = Arc::new(AtomicU64::new(0));
        let (hub2, engine, slot2, latest2, h) = (Arc::clone(&hub), Arc::clone(&engine), Arc::clone(&slot), Arc::clone(&latest), hwnd.0 as isize);
        let _ = std::thread::Builder::new().name("rg-search-ai".into()).spawn(move || ai_loop(&hub2, &engine, &rx, &slot2, &latest2, h));
        AiLink { hub, tx, slot, latest }
    });
    let Some(ui) = Ui::new(hwnd, engine, tx, slot, ai_link) else {
        let _ = DestroyWindow(hwnd);
        return;
    };
    UI.with(|u| *u.borrow_mut() = Some(ui));
    HWND_SEARCH.store(hwnd.0 as isize, Ordering::Release);
    with_ui(|ui| ui.keep_ready());
    #[cfg(debug_assertions)]
    if std::env::var_os("MUSICRG_SEARCH_DEMO").is_some() {
        with_ui(|ui| {
            ui.show();
            if let Ok(q) = std::env::var("MUSICRG_SEARCH_DEMO_QUERY") {
                ui.insert(&q);
            }
        });
    }
    let mut msg = MSG::default();
    while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&raw const msg);
        DispatchMessageW(&raw const msg);
    }
    UI.with(|u| drop(u.borrow_mut().take()));
    if com {
        CoUninitialize();
    }
}

static HWND_SEARCH: AtomicIsize = AtomicIsize::new(0);

/// Cambiaron los minutos en los ajustes: si la cuenta ya corre, se rehace.
pub fn awake_changed() {
    let h = HWND_SEARCH.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: sin punteros; si la ventana ya no existe, solo falla.
        let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_AWAKE, WPARAM(0), LPARAM(0)) };
    }
}

/// Lo que siguen despiertos el índice y la IA con el buscador cerrado (los
/// minutos de los ajustes; `None`: siempre); en desarrollo, `MUSICRG_SEARCH_SLEEP_SECS` lo acorta.
fn sleep_after_ms() -> Option<u32> {
    #[cfg(debug_assertions)]
    if let Some(s) = std::env::var("MUSICRG_SEARCH_SLEEP_SECS").ok().and_then(|s| s.parse::<u32>().ok()) {
        return Some(s * 1000);
    }
    Some(crate::settings::search_awake_minutes()).filter(|m| *m != crate::settings::SEARCH_ALWAYS).map(|m| m * 60_000)
}

/// Hilo de consultas: siempre atiende la última que se escribió y tira las
/// que se quedaron atrás.
fn query_loop(engine: &Engine, rx: &Receiver<(u64, String)>, slot: &Slot, hwnd: isize) {
    while let Ok(mut job) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        let t = std::time::Instant::now();
        let hits = match media_prefix(&job.1) {
            (Some(m), rest) => engine.search_media(rest, m, GRID_RESULTS),
            (None, _) => engine.search(&job.1, RESULTS),
        };
        let ms = t.elapsed().as_secs_f32() * 1000.0;
        *lock(slot) = Some((job.0, hits, ms));
        // SAFETY: sin punteros; si la ventana ya no existe solo falla.
        let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_RESULTS, WPARAM(0), LPARAM(0)) };
    }
}

/// Hilo de la IA: como `query_loop`, atiende solo lo último; lo que se
/// queda atrás mientras se calcula se abandona (`latest`).
fn ai_loop(hub: &ai::Hub, engine: &Engine, rx: &Receiver<(u64, AiJob)>, slot: &AiSlot, latest: &AtomicU64, hwnd: isize) {
    let post = |seq: u64, m: AiMsg| {
        *lock(slot) = Some((seq, m));
        // SAFETY: sin punteros; si la ventana ya no existe solo falla.
        let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_AI, WPARAM(0), LPARAM(0)) };
    };
    while let Ok(mut job) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        let (seq, kind) = job;
        if latest.load(Ordering::Relaxed) != seq {
            continue;
        }
        match kind {
            AiJob::Query(text) => {
                let classic = |t: &str, n: usize| engine.search(t, n).into_iter().map(|h| (h.path, h.dir)).collect();
                let stale = || latest.load(Ordering::Relaxed) != seq;
                hub.ask(&text, &classic, &stale, &mut |a| post(seq, AiMsg::Answer(a)));
            }
            AiJob::Ask(path, question) => {
                let t = std::time::Instant::now();
                let r = hub.ask_file(&path, &question).map_err(|e| e.0);
                post(seq, AiMsg::Reply(r, t.elapsed().as_secs_f32() * 1000.0));
            }
        }
    }
}

unsafe fn create_window() -> Option<HWND> {
    let hinst = GetModuleHandleW(None).ok()?;
    let class = w!("MusicRGSearch");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_DROPSHADOW,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        ..Default::default()
    };
    RegisterClassExW(&raw const wc);
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        class,
        w!("RG Tools Search"),
        WS_POPUP,
        0,
        0,
        1,
        1,
        None,
        None,
        Some(hinst.into()),
        None,
    )
    .ok()?;
    let on = BOOL(1);
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const on).cast(), 4);
    let round = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const round).cast(), 4);
    let edge = colorref(EDGE);
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&raw const edge).cast(), 4);
    Some(hwnd)
}

fn colorref(hex: u32) -> u32 {
    ((hex & 0xff) << 16) | (hex & 0xff00) | ((hex >> 16) & 0xff)
}

fn rgb(hex: u32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((hex >> 16) & 0xff) as f32 / 255.0,
        g: ((hex >> 8) & 0xff) as f32 / 255.0,
        b: (hex & 0xff) as f32 / 255.0,
        a: 1.0,
    }
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

/// 1234567 → "1,234,567".
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

struct Fmts {
    query: IDWriteTextFormat,
    name: IDWriteTextFormat,
    path: IDWriteTextFormat,
    foot: IDWriteTextFormat,
    foot_r: IDWriteTextFormat,
    /// La respuesta de la IA sobre un archivo: en varias líneas.
    answer: IDWriteTextFormat,
    /// Centrados: el nombre bajo cada miniatura de la cuadrícula y el chip.
    cell: IDWriteTextFormat,
    chip: IDWriteTextFormat,
}

impl Fmts {
    unsafe fn new(dw: &IDWriteFactory) -> Option<Self> {
        let mut coll = None;
        dw.GetSystemFontCollection(&raw mut coll, false).ok()?;
        let family = {
            let v = HSTRING::from("Segoe UI Variable Text");
            let (mut i, mut ok) = (0u32, BOOL(0));
            if coll.as_ref().is_some_and(|c| c.FindFamilyName(&v, &raw mut i, &raw mut ok).is_ok() && ok.as_bool()) {
                v
            } else {
                HSTRING::from("Segoe UI")
            }
        };
        let f = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| -> Option<IDWriteTextFormat> {
            let fmt = dw
                .CreateTextFormat(
                    &family,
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
        let answer = f(13.5, DWRITE_FONT_WEIGHT_NORMAL, l)?;
        let _ = answer.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
        Some(Self {
            query: f(20.0, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            name: f(14.0, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            path: f(11.5, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            foot: f(11.0, DWRITE_FONT_WEIGHT_NORMAL, l)?,
            foot_r: f(11.0, DWRITE_FONT_WEIGHT_NORMAL, r)?,
            answer,
            cell: f(12.0, DWRITE_FONT_WEIGHT_NORMAL, c)?,
            chip: f(11.0, DWRITE_FONT_WEIGHT_NORMAL, c)?,
        })
    }
}

#[allow(clippy::struct_excessive_bools)] // banderas de estado independientes de la ventana
struct Ui {
    hwnd: HWND,
    engine: Arc<Engine>,
    tx: Sender<(u64, String)>,
    slot: Slot,
    dw: IDWriteFactory,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    /// Para el trozo que coincide dentro de cada nombre.
    mark: ID2D1SolidColorBrush,
    wic: Option<IWICImagingFactory>,
    fmts: Fmts,
    dpi: u32,
    text: String,
    /// Posición del cursor en `text` (bytes, en límite de carácter).
    caret: usize,
    /// Todo el texto seleccionado (al reabrir): escribir lo sustituye.
    all: bool,
    caret_on: bool,
    hits: Vec<Hit>,
    took_ms: f32,
    sel: usize,
    top: usize,
    hover: Option<usize>,
    tracking: bool,
    seq: u64,
    /// La última respuesta que llegó es de lo escrito ahora.
    fresh: bool,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    // -- IA ----------------------------------------------------------------
    ai: Option<AiLink>,
    /// Lo de la búsqueda clásica, tal cual; `hits` es esto con lo de la IA.
    classic: Vec<Hit>,
    ai_hits: Vec<Hit>,
    /// Dónde están los de la IA dentro de `hits`.
    ai_range: std::ops::Range<usize>,
    /// Se espera respuesta de la IA para lo escrito ahora.
    ai_wait: bool,
    ai_ms: f32,
    ai_err: bool,
    /// Modo pregunta: el archivo, y lo que había escrito antes.
    ask: Option<(Hit, String)>,
    answer: Option<String>,
    answer_h: f32,
    /// Filtro de tipo escrito delante (`img:`/`vid:`): resultados en cuadrícula.
    media: Option<Media>,
    // -- Miniaturas y vista previa ------------------------------------------
    thumbs: thumbs::Worker,
    cache: Lru<PicKey, Pic>,
    /// Pedido y aún sin respuesta.
    pending: HashSet<PicKey>,
    tseq: u64,
    /// Sube en cada apertura: lo de la caché se comprueba una vez por apertura.
    session: u32,
    /// Desde cuándo está escondido con el índice aún en memoria.
    hidden_at: Option<Instant>,
    /// Ancho actual (DIP), animado entre `W` y `W_WIDE`.
    cur_w: f32,
    /// Con panel de vista previa (adonde va la animación).
    wide: bool,
    /// Animación del ancho: inicio, desde, hasta, centro de la ventana (px).
    anim: Option<(Instant, f32, f32, i32)>,
    ticking: bool,
    /// En el último dibujo algo estaba a medio fundido.
    fading: bool,
    // -- Quick Look (Espacio) -------------------------------------------------
    /// Lo último fue navegar (flechas, rueda, Tab) y no escribir.
    navigated: bool,
    /// El Espacio de este `WM_KEYDOWN` abrió Quick Look: su `WM_CHAR` no se escribe.
    eat_space: bool,
    /// Generación de los resultados que se pasaron a Quick Look.
    ql_seq: Option<u64>,
    /// Las rutas que se pasaron a Quick Look, en su orden.
    ql_items: Vec<String>,
    /// Había un repaso de discos en marcha (para ver cuándo acaba).
    scanning: bool,
    // -- Voz (Av Pág) -----------------------------------------------------------
    voice: Option<Arc<crate::ai::speech::Voice>>,
    /// Grabando desde este instante.
    rec: Option<(crate::ai::speech::Recording, Instant)>,
    /// Se espera la transcripción.
    voice_wait: bool,
    voice_slot: VoiceSlot,
    /// Sube en cada grabación y al ocultar: lo de antes se tira.
    voice_seq: u64,
    /// Aviso pasajero en el pie ("Didn't catch that"...).
    voice_note: Option<(&'static str, Instant)>,
    /// Se pidió abrir una app: solo se muestran programas.
    apps_only: bool,
    /// (generación de la búsqueda, lo dicho): si encaja una app sin dudas, se abre.
    voice_open: Option<(u64, String)>,
}

/// Lo que da la IA, con la forma de un resultado normal.
fn ai_hit(h: ai::AiHit) -> Hit {
    let name_at = h.path.rfind('\\').map_or(0, |i| i + 1);
    Hit { path: h.path, name_at, mark: (0, 0), dir: h.dir, score: 0 }
}

impl Ui {
    unsafe fn new(hwnd: HWND, engine: Arc<Engine>, tx: Sender<(u64, String)>, slot: Slot, ai: Option<AiLink>) -> Option<Self> {
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            ..Default::default()
        };
        let rt = d2d.CreateDCRenderTarget(&raw const props).ok()?;
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
        let brush = rt.CreateSolidColorBrush(&rgb(HI), None).ok()?;
        let mark = rt.CreateSolidColorBrush(&rgb(HI), None).ok()?;
        let wic = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
        Some(Self {
            hwnd,
            engine,
            tx,
            slot,
            fmts: Fmts::new(&dw)?,
            dw,
            rt,
            brush,
            mark,
            wic,
            dpi: GetDpiForWindow(hwnd).max(96),
            text: String::new(),
            caret: 0,
            all: false,
            caret_on: true,
            hits: Vec::new(),
            took_ms: 0.0,
            sel: 0,
            top: 0,
            hover: None,
            tracking: false,
            seq: 0,
            fresh: true,
            icons: HashMap::new(),
            ai,
            classic: Vec::new(),
            ai_hits: Vec::new(),
            ai_range: 0..0,
            ai_wait: false,
            ai_ms: 0.0,
            ai_err: false,
            ask: None,
            answer: None,
            answer_h: 0.0,
            media: None,
            thumbs: thumbs::Worker::new(hwnd.0 as isize),
            cache: Lru::new(thumbs::CACHE_BYTES),
            pending: HashSet::new(),
            tseq: 0,
            session: 0,
            hidden_at: None,
            cur_w: W,
            wide: false,
            anim: None,
            ticking: false,
            fading: false,
            navigated: false,
            eat_space: false,
            ql_seq: None,
            ql_items: Vec::new(),
            scanning: false,
            voice: crate::ai::speech::voice(),
            rec: None,
            voice_wait: false,
            voice_slot: Arc::new(Mutex::new(None)),
            voice_seq: 0,
            voice_note: None,
            apps_only: false,
            voice_open: None,
        })
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn rows(&self) -> usize {
        self.hits.len().min(MAX_ROWS)
    }

    fn height(&self) -> f32 {
        let mut h = FIELD_H;
        if self.ask.is_some() {
            if self.answer.is_some() {
                h += 1.0 + self.answer_h + 2.0 * PAD * 0.8;
            }
            return h + FOOT_H;
        }
        if !self.hits.is_empty() {
            let rows = if self.grid() { self.hits.len().div_ceil(GRID_COLS).min(GRID_ROWS) as f32 * CELL_H } else { self.rows() as f32 * ROW_H };
            let list = LIST_PAD * 2.0 + rows;
            h += 1.0 + if self.wide { list.max(PANEL_MIN_H) } else { list };
        }
        if !self.text.is_empty() {
            h += FOOT_H;
        }
        h
    }

    fn row_top(&self, i: usize) -> f32 {
        FIELD_H + 1.0 + LIST_PAD + (i - self.top) as f32 * ROW_H
    }

    /// Resultados en cuadrícula (hay filtro de tipo).
    fn grid(&self) -> bool {
        self.media.is_some() && self.ask.is_none()
    }

    /// Cuántos resultados caben a la vista.
    fn page(&self) -> usize {
        if self.grid() { GRID_COLS * GRID_ROWS } else { MAX_ROWS }
    }

    /// Dónde va el resultado `i` (DIP, en la ventana), si está a la vista:
    /// la fila entera o la celda de la cuadrícula.
    fn item_rect(&self, i: usize) -> Option<D2D_RECT_F> {
        if i < self.top || i >= self.top + self.page() || i >= self.hits.len() {
            return None;
        }
        let y0 = FIELD_H + 1.0 + LIST_PAD;
        if self.grid() {
            let k = i - self.top;
            let cw = (W - 2.0 * LIST_PAD) / GRID_COLS as f32;
            let x = LIST_PAD + (k % GRID_COLS) as f32 * cw;
            let y = y0 + (k / GRID_COLS) as f32 * CELL_H;
            Some(rect(x, y, x + cw, y + CELL_H))
        } else {
            let t = self.row_top(i);
            Some(rect(LIST_PAD, t, W - LIST_PAD, t + ROW_H))
        }
    }

    /// El cuadrado de la miniatura dentro de una celda.
    fn cell_thumb(cell: D2D_RECT_F) -> D2D_RECT_F {
        let x = (cell.left + cell.right - CELL_THUMB) / 2.0;
        rect(x, cell.top + 8.0, x + CELL_THUMB, cell.top + 8.0 + CELL_THUMB)
    }

    fn item_at(&self, x: f32, y: f32) -> Option<usize> {
        let end = (self.top + self.page()).min(self.hits.len());
        (self.top..end).find(|&i| self.item_rect(i).is_some_and(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom))
    }

    /// Rectángulo en pantalla (px) de lo seleccionado: la fila, o la
    /// miniatura en la cuadrícula. De ahí crece Quick Look.
    unsafe fn selected_rect(&self) -> Option<RECT> {
        let r = self.item_rect(self.sel)?;
        let r = if self.grid() { Self::cell_thumb(r) } else { r };
        let s = self.scale();
        let mut p = POINT::default();
        let _ = ClientToScreen(self.hwnd, &raw mut p);
        Some(RECT {
            left: p.x + (r.left * s).round() as i32,
            top: p.y + (r.top * s).round() as i32,
            right: p.x + (r.right * s).round() as i32,
            bottom: p.y + (r.bottom * s).round() as i32,
        })
    }

    fn thumb_px(&self) -> u32 {
        ((if self.grid() { CELL_THUMB } else { THUMB }) * self.scale()).round() as u32
    }

    fn preview_px(&self) -> u32 {
        ((PANEL_W - 2.0 * PANEL_PAD) * self.scale()).round() as u32
    }

    /// Lo seleccionado tiene vista previa (imagen, vídeo o PDF).
    fn wants_panel(&self) -> bool {
        self.ask.is_none() && self.selected().is_some_and(|h| !h.dir && thumbs::has_preview(&h.path))
    }

    unsafe fn visible(&self) -> bool {
        IsWindowVisible(self.hwnd).as_bool()
    }

    /// Aparece centrada en el monitor de la ventana activa, a un quinto de
    /// la altura, con lo último escrito seleccionado (como Spotlight).
    unsafe fn show(&mut self) {
        let fg = GetForegroundWindow();
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &raw mut mi);
        let work = mi.rcWork;
        // Primero al monitor (para leer su DPI), luego a su tamaño.
        let _ = SetWindowPos(self.hwnd, None, work.left, work.top, 1, 1, SWP_NOZORDER | SWP_NOACTIVATE);
        self.dpi = GetDpiForWindow(self.hwnd).max(96);
        let s = self.scale();
        let w = (self.cur_w * s).round() as i32;
        let x = work.left + ((work.right - work.left) - w) / 2;
        let y = work.top + (work.bottom - work.top) / 5;
        let h = (self.height() * s).round() as i32;
        let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
        let _ = SetForegroundWindow(self.hwnd);
        self.all = !self.text.is_empty();
        self.caret = self.text.len();
        self.caret_on = true;
        SetTimer(Some(self.hwnd), T_CARET, GetCaretBlinkTime().clamp(200, 1200), None);
        SetTimer(Some(self.hwnd), T_STATUS, 500, None);
        let _ = KillTimer(Some(self.hwnd), T_FREE);
        let _ = KillTimer(Some(self.hwnd), T_SLEEP);
        self.hidden_at = None;
        self.warm_up();
        self.session = self.session.wrapping_add(1);
        self.navigated = false;
        // Puede haber cambiado el disco desde la última vez.
        if !self.text.is_empty() {
            self.requery();
        }
        self.invalidate();
    }

    /// Pone la cuenta para dormir, descontando lo que ya lleva escondido. No
    /// hace nada si está abierto o ya duerme.
    unsafe fn arm_sleep(&self) {
        let Some(after) = sleep_after_ms() else {
            let _ = KillTimer(Some(self.hwnd), T_SLEEP);
            return;
        };
        if let Some(t) = self.hidden_at {
            let gone = u32::try_from(t.elapsed().as_millis()).unwrap_or(u32::MAX);
            SetTimer(Some(self.hwnd), T_SLEEP, after.saturating_sub(gone).max(10), None);
        }
    }

    /// Al arrancar y al cambiar los minutos. Con "Always" carga ya el índice y
    /// la IA, sin esperar a que se abra; si no, rehace la cuenta.
    unsafe fn keep_ready(&mut self) {
        if sleep_after_ms().is_none() && !self.visible() {
            // Cuenta como escondido: al quitar "Always", se dormirá.
            self.hidden_at.get_or_insert_with(Instant::now);
            self.warm_up();
        }
        self.arm_sleep();
    }

    /// Despierta el índice y carga los modelos en segundo plano.
    fn warm_up(&self) {
        self.engine.wake();
        if let Some(a) = &self.ai {
            a.hub.window_opened();
        }
        if let Some(v) = &self.voice {
            v.window_opened();
        }
    }

    unsafe fn hide(&mut self) {
        let _ = KillTimer(Some(self.hwnd), T_CARET);
        let _ = KillTimer(Some(self.hwnd), T_STATUS);
        let _ = KillTimer(Some(self.hwnd), T_AI);
        let _ = KillTimer(Some(self.hwnd), T_PANEL);
        let _ = KillTimer(Some(self.hwnd), T_ANIM);
        let _ = KillTimer(Some(self.hwnd), T_QL);
        // Oculta a media grabación: se cancela y no se transcribe nada.
        let _ = KillTimer(Some(self.hwnd), T_VOICE);
        self.rec = None;
        self.voice_wait = false;
        self.voice_seq += 1;
        self.voice_open = None;
        if self.ql_seq.take().is_some() && crate::quicklook::is_open() {
            crate::quicklook::close();
        }
        self.ticking = false;
        if let Some((_, _, to, _)) = self.anim.take() {
            self.cur_w = to;
        }
        let _ = ShowWindow(self.hwnd, SW_HIDE);
        // Escondida un buen rato, la caché de miniaturas sobra.
        SetTimer(Some(self.hwnd), T_FREE, FREE_AFTER_MS, None);
        self.hidden_at = Some(Instant::now());
        self.arm_sleep();
        self.hover = None;
        if let Some((_, text)) = self.ask.take() {
            self.text = text;
            self.caret = self.text.len();
            self.answer = None;
        }
    }

    /// Ajusta el alto a lo que hay y el ancho a `cur_w`, sin mover el borde
    /// de arriba ni el centro.
    unsafe fn resize(&self) {
        let mut r = RECT::default();
        let _ = GetWindowRect(self.hwnd, &raw mut r);
        let s = self.scale();
        let (w, h) = ((self.cur_w * s).round() as i32, (self.height() * s).round() as i32);
        if r.bottom - r.top != h || r.right - r.left != w {
            let center = self.anim.map_or(i32::midpoint(r.left, r.right), |a| a.3);
            let _ = SetWindowPos(self.hwnd, None, center - w / 2, r.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    /// Con o sin panel: ensancha o estrecha la ventana (animado, salvo con
    /// "reducir movimiento" o escondida).
    unsafe fn set_wide(&mut self, on: bool) {
        if on == self.wide {
            return;
        }
        self.wide = on;
        let to = if on { W_WIDE } else { W };
        if reduced_motion() || !self.visible() {
            self.anim = None;
            self.cur_w = to;
        } else {
            let mut r = RECT::default();
            let _ = GetWindowRect(self.hwnd, &raw mut r);
            self.anim = Some((Instant::now(), self.cur_w, to, i32::midpoint(r.left, r.right)));
            self.tick_on();
        }
        self.resize();
        self.invalidate();
    }

    unsafe fn tick_on(&mut self) {
        if !self.ticking {
            self.ticking = SetTimer(Some(self.hwnd), T_ANIM, 10, None) != 0;
        }
    }

    /// Un paso de la animación del ancho (y de los fundidos).
    unsafe fn tick(&mut self) {
        if let Some((t0, from, to, _)) = self.anim {
            let p = (t0.elapsed().as_secs_f32() * 1000.0 / WIDEN_MS).min(1.0);
            let e = 1.0 - (1.0 - p).powi(3);
            self.cur_w = from + (to - from) * e;
            self.resize();
            if p >= 1.0 {
                self.anim = None;
                self.cur_w = to;
            }
        }
        self.invalidate();
        if self.anim.is_none() && !self.fading {
            let _ = KillTimer(Some(self.hwnd), T_ANIM);
            self.ticking = false;
        }
    }

    // -- Miniaturas ---------------------------------------------------------

    /// Cambió lo que se ve (consulta, desplazamiento o selección): se pide lo
    /// de ahora y se decide si va el panel.
    /// Con `new_results` (cambió la consulta), lo pedido y aún no empezado se
    /// tira; al mover la selección o desplazarse, no (sigue sirviendo).
    unsafe fn after_move(&mut self, new_results: bool) {
        if new_results {
            self.tseq += 1;
            self.thumbs.set_seq(self.tseq);
        }
        self.request_thumbs();
        let _ = KillTimer(Some(self.hwnd), T_PANEL);
        if self.wants_panel() != self.wide {
            SetTimer(Some(self.hwnd), T_PANEL, PANEL_DELAY_MS, None);
        }
        self.invalidate();
    }

    /// Pide las miniaturas de lo visible (y un poco más) y la vista previa
    /// de lo seleccionado, salvo lo que ya está en caché o pedido.
    unsafe fn request_thumbs(&mut self) {
        if self.ask.is_some() || self.hits.is_empty() {
            return;
        }
        let px = self.thumb_px();
        let ahead = if self.grid() { GRID_COLS } else { 4 };
        let range = thumbs::wanted(self.top, self.page(), ahead, self.hits.len());
        let mut want: Vec<PicKey> = Vec::new();
        if let Some(h) = self.selected().filter(|h| !h.dir && thumbs::has_preview(&h.path)) {
            want.push((h.path.clone(), self.preview_px(), Kind::Preview));
        }
        want.extend(self.hits[range].iter().filter(|h| !h.dir && thumbs::has_thumb(&h.path)).map(|h| (h.path.clone(), px, Kind::Thumb)));
        let mut reqs = Vec::new();
        for key in want {
            if self.pending.contains(&key) {
                continue;
            }
            let known = match self.cache.get(&key) {
                Some(p) if p.session == self.session => continue,
                Some(p) => Some(p.mtime),
                None => None,
            };
            reqs.push(thumbs::Req { seq: self.tseq, path: key.0.clone(), px: key.1, kind: key.2, known });
            self.pending.insert(key);
        }
        self.thumbs.request(reqs);
    }

    unsafe fn on_thumbs(&mut self) {
        let mut again = false;
        for d in self.thumbs.take() {
            let key = (d.path, d.px, d.kind);
            self.pending.remove(&key);
            match d.got {
                Got::Skipped => again = true,
                Got::Same => match self.cache.get(&key) {
                    Some(p) => p.session = self.session,
                    None => again = true,
                },
                Got::New(img) => {
                    let pic = Pic {
                        bmp: self.make_bitmap(&img),
                        w: img.w,
                        h: img.h,
                        mtime: d.info.mtime,
                        info: d.info,
                        born: Some(Instant::now()),
                        session: self.session,
                    };
                    self.cache.insert(key, pic, img.px.len());
                }
                Got::Fail => {
                    let pic = Pic { bmp: None, w: 0, h: 0, mtime: d.info.mtime, info: d.info, born: None, session: self.session };
                    self.cache.insert(key, pic, 256);
                }
            }
        }
        if again {
            self.request_thumbs();
        }
        self.invalidate();
    }

    unsafe fn make_bitmap(&self, img: &thumbs::Image) -> Option<ID2D1Bitmap> {
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let size = D2D_SIZE_U { width: img.w, height: img.h };
        self.rt.CreateBitmap(size, Some(img.px.as_ptr().cast()), img.w * 4, &raw const props).ok()
    }

    unsafe fn invalidate(&self) {
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    unsafe fn requery(&mut self) {
        self.seq += 1;
        self.fresh = false;
        // Lo de la IA era de lo escrito antes.
        self.ai_hits.clear();
        self.ai_err = false;
        let _ = KillTimer(Some(self.hwnd), T_AI);
        self.ai_wait = false;
        let (media, rest) = media_prefix(&self.text);
        let ai_len = rest.trim().chars().count();
        if media != self.media {
            // Lista ↔ cuadrícula: lo de antes ya no encaja.
            self.media = media;
            self.top = 0;
            self.sel = 0;
            self.hits.clear();
            self.classic.clear();
            self.ai_range = 0..0;
            self.resize();
        }
        if self.text.trim().is_empty() {
            self.hits.clear();
            self.classic.clear();
            self.ai_range = 0..0;
            self.fresh = true;
            // Sin resultados no hay panel: vuelve a 680 (y así reaparece).
            let _ = KillTimer(Some(self.hwnd), T_PANEL);
            self.set_wide(false);
            self.resize();
        } else {
            let _ = self.tx.send((self.seq, self.text.clone()));
            if self.ai.is_some() && ai_len >= 4 {
                self.ai_wait = true;
                SetTimer(Some(self.hwnd), T_AI, AI_DELAY_MS, None);
            }
        }
        self.invalidate();
    }

    /// `hits` = los clásicos con los de la IA intercalados (sin repetir).
    fn merge(&mut self) {
        let k = self.classic.len().min(AI_AFTER);
        let media = self.media;
        let apps = self.apps_only;
        let ai: Vec<Hit> = self
            .ai_hits
            .iter()
            .filter(|a| !apps || voice::is_app(&a.path))
            .filter(|a| !self.classic.iter().any(|c| c.path == a.path))
            .filter(|a| media.is_none_or(|m| !a.dir && m.exts().contains(&thumbs::ext_of(&a.path).as_str())))
            .cloned()
            .collect();
        self.ai_range = k..k + ai.len();
        let mut hits = Vec::with_capacity(self.classic.len() + ai.len());
        hits.extend_from_slice(&self.classic[..k]);
        hits.extend(ai);
        hits.extend_from_slice(&self.classic[k..]);
        self.hits = hits;
        if !self.hits.is_empty() {
            self.sel = self.sel.min(self.hits.len() - 1);
        }
    }

    /// Le toca a la IA (pasó el rato sin teclear).
    unsafe fn ai_now(&mut self) {
        let _ = KillTimer(Some(self.hwnd), T_AI);
        if let Some(a) = &self.ai {
            a.latest.store(self.seq, Ordering::Relaxed);
            // Con `img:`/`vid:`, el tipo va dicho con palabras: así lo filtra
            // la IA (`ai::nl`, fase 3) sin cambiar nada allí.
            let text = match media_prefix(&self.text) {
                (Some(Media::Images), rest) => format!("fotos {rest}"),
                (Some(Media::Videos), rest) => format!("videos {rest}"),
                (None, _) => self.text.clone(),
            };
            let _ = a.tx.send((self.seq, AiJob::Query(text)));
        }
    }

    unsafe fn on_ai(&mut self) {
        let Some(a) = &self.ai else { return };
        let Some((seq, msg)) = lock(&a.slot).take() else { return };
        if seq != self.seq {
            return;
        }
        match msg {
            AiMsg::Answer(ans) => {
                self.ai_wait = !ans.final_;
                self.ai_ms = ans.ms;
                if ans.error.is_some() {
                    self.ai_err = true;
                    #[cfg(debug_assertions)]
                    eprintln!("[musicrg] ai: {}", ans.error.unwrap_or_default());
                } else {
                    self.ai_hits = ans.hits.into_iter().map(ai_hit).collect();
                }
                self.merge();
                self.after_move(true);
            }
            AiMsg::Reply(r, ms) => {
                self.ai_wait = false;
                self.ai_ms = ms;
                let text = r.unwrap_or_else(|e| format!("Couldn't answer: {e}"));
                self.answer_h = self.measure_answer(&text);
                self.answer = Some(text);
            }
        }
        self.resize();
        self.invalidate();
    }

    unsafe fn measure_answer(&self, text: &str) -> f32 {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut h = 20.0;
        if let Ok(layout) = self.dw.CreateTextLayout(&wide, &self.fmts.answer, W - 2.0 * PAD, 2000.0) {
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&raw mut m).is_ok() {
                h = m.height;
            }
        }
        h.clamp(20.0, 420.0)
    }

    /// Se puede preguntar sobre este resultado (texto y con modelo generativo).
    fn askable(&self, hit: &Hit) -> bool {
        !hit.dir && self.ai.as_ref().is_some_and(|a| a.hub.can_ask(&hit.path))
    }

    unsafe fn enter_ask(&mut self) -> bool {
        let Some(hit) = self.selected().cloned().filter(|h| self.askable(h)) else { return false };
        let before = std::mem::take(&mut self.text);
        self.ask = Some((hit, before));
        self.set_wide(false);
        self.caret = 0;
        self.all = false;
        self.answer = None;
        self.ai_wait = false;
        self.seq += 1;
        let _ = KillTimer(Some(self.hwnd), T_AI);
        self.resize();
        self.invalidate();
        true
    }

    unsafe fn leave_ask(&mut self) {
        self.navigated = false;
        if let Some((_, text)) = self.ask.take() {
            self.text = text;
            self.caret = self.text.len();
            self.answer = None;
            self.requery();
            self.resize();
            self.after_move(true);
        }
    }

    unsafe fn send_ask(&mut self) {
        let (Some((hit, _)), Some(a)) = (&self.ask, &self.ai) else { return };
        if self.text.trim().is_empty() {
            return;
        }
        self.seq += 1;
        a.latest.store(self.seq, Ordering::Relaxed);
        let _ = a.tx.send((self.seq, AiJob::Ask(hit.path.clone(), self.text.clone())));
        self.ai_wait = true;
        self.answer = None;
        self.resize();
        self.invalidate();
    }

    unsafe fn on_results(&mut self) {
        let Some((seq, hits, ms)) = lock(&self.slot).take() else { return };
        if seq != self.seq {
            return;
        }
        self.classic = hits;
        if self.apps_only {
            self.classic.retain(|h| voice::is_app(&h.path));
        }
        self.merge();
        // "abre X": si una app encaja sin dudas, se abre ya.
        if let Some((_, said)) = self.voice_open.take_if(|(s, _)| *s == seq) {
            if let Some(i) = voice::clear_app(&self.classic, &said) {
                let path = self.classic[i].path.clone();
                if let Some(j) = self.hits.iter().position(|h| h.path == path) {
                    self.sel = j;
                    self.open(Open::Default);
                    return;
                }
            }
        }
        self.took_ms = ms;
        self.fresh = true;
        self.sel = 0;
        self.top = 0;
        self.hover = None;
        self.resize();
        self.after_move(true);
    }

    // -- Edición ------------------------------------------------------------

    unsafe fn edited(&mut self) {
        self.apps_only = false;
        self.voice_open = None;
        self.navigated = false;
        self.all = false;
        self.caret_on = true;
        if self.ask.is_some() {
            // En modo pregunta no se busca: se escribe la pregunta.
            self.invalidate();
            return;
        }
        self.requery();
    }

    unsafe fn insert(&mut self, s: &str) {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        if s.is_empty() {
            return;
        }
        if self.all {
            self.text.clear();
            self.caret = 0;
        }
        self.text.insert_str(self.caret, &s);
        self.caret += s.len();
        self.edited();
    }

    fn prev_char(&self) -> usize {
        self.text[..self.caret].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_char(&self) -> usize {
        self.text[self.caret..].chars().next().map_or(self.caret, |c| self.caret + c.len_utf8())
    }

    /// Inicio de la palabra anterior al cursor (Ctrl+Retroceso, Ctrl+←).
    fn prev_word(&self) -> usize {
        let head = &self.text[..self.caret];
        let trimmed = head.trim_end_matches(|c: char| !c.is_alphanumeric());
        trimmed.rfind(|c: char| !c.is_alphanumeric()).map_or(0, |i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8))
    }

    fn next_word(&self) -> usize {
        let tail = &self.text[self.caret..];
        let skip = tail.find(|c: char| c.is_alphanumeric()).unwrap_or(tail.len());
        let rest = &tail[skip..];
        self.caret + skip + rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len())
    }

    unsafe fn backspace(&mut self, word: bool) {
        if self.all {
            self.text.clear();
            self.caret = 0;
        } else {
            let from = if word { self.prev_word() } else { self.prev_char() };
            if from == self.caret {
                return;
            }
            self.text.replace_range(from..self.caret, "");
            self.caret = from;
        }
        self.edited();
    }

    unsafe fn delete(&mut self) {
        if self.all {
            self.text.clear();
            self.caret = 0;
        } else {
            let to = self.next_char();
            if to == self.caret {
                return;
            }
            self.text.replace_range(self.caret..to, "");
        }
        self.edited();
    }

    unsafe fn move_caret(&mut self, to: usize) {
        self.all = false;
        self.caret = to;
        self.caret_on = true;
        self.invalidate();
    }

    // -- Acciones -----------------------------------------------------------

    fn selected(&self) -> Option<&Hit> {
        self.hits.get(self.sel)
    }

    unsafe fn select(&mut self, i: usize) {
        if self.hits.is_empty() {
            return;
        }
        self.sel = i.min(self.hits.len() - 1);
        self.navigated = true;
        if self.grid() {
            // Por filas enteras.
            let (row, top_row) = (self.sel / GRID_COLS, self.top / GRID_COLS);
            if row < top_row {
                self.top = row * GRID_COLS;
            } else if row >= top_row + GRID_ROWS {
                self.top = (row + 1 - GRID_ROWS) * GRID_COLS;
            }
        } else if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + MAX_ROWS {
            self.top = self.sel + 1 - MAX_ROWS;
        }
        self.after_move(false);
    }

    /// Abre Quick Look con lo seleccionado; ←/→ allí recorre estos
    /// resultados y mueve también la selección de aquí.
    unsafe fn quick_look(&mut self) -> bool {
        if self.ask.is_some() || self.selected().is_none() {
            return false;
        }
        self.ql_items = self.hits.iter().map(|h| h.path.clone()).collect();
        let items: Vec<std::path::PathBuf> = self.ql_items.iter().map(std::path::PathBuf::from).collect();
        let origin = self.selected_rect();
        let h = self.hwnd.0 as isize;
        // Se llama en el hilo de Quick Look: solo un aviso a esta ventana.
        let on_move: crate::quicklook::OnMove = Box::new(move |i| {
            // SAFETY: sin punteros; si la ventana ya no existe solo falla.
            let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_QL_MOVE, WPARAM(i), LPARAM(0)) };
        });
        self.ql_seq = Some(self.seq);
        crate::quicklook::open(items, self.sel, origin, Some(on_move));
        SetTimer(Some(self.hwnd), T_QL, 200, None);
        true
    }

    /// ←/→ en Quick Look: se busca por ruta (la IA puede haber reordenado
    /// los resultados desde que se abrió).
    unsafe fn on_ql_move(&mut self, i: usize) {
        if self.ql_seq == Some(self.seq) {
            if let Some(i) = ql_target(&self.ql_items, &self.hits, i) {
                self.select(i);
            }
        }
    }

    /// Quick Look se cerró: si el foco quedó en MusicRG, vuelve aquí; si el
    /// usuario se fue a otra app, el buscador se esconde como siempre.
    unsafe fn after_quick_look(&mut self) {
        let _ = KillTimer(Some(self.hwnd), T_QL);
        self.ql_seq = None;
        self.ql_items.clear();
        if !self.visible() {
            return;
        }
        let fg = GetForegroundWindow();
        let mut pid = 0u32;
        if !fg.is_invalid() {
            GetWindowThreadProcessId(fg, Some(&raw mut pid));
        }
        if fg == self.hwnd {
            return;
        }
        if (fg.is_invalid() || pid == GetCurrentProcessId()) && SetForegroundWindow(self.hwnd).as_bool() {
            return;
        }
        self.hide();
    }

    /// Flechas en la cuadrícula.
    unsafe fn step(&mut self, dx: i32, dy: i32) {
        self.select(grid_step(self.sel, self.hits.len(), GRID_COLS, dx, dy));
    }

    /// Ctrl+I y el chip: pone o quita `img:` delante.
    unsafe fn toggle_media(&mut self) {
        let (m, rest) = media_prefix(&self.text);
        self.text = if m.is_some() { rest.to_string() } else { format!("{} {}", Media::Images.prefix(), self.text.trim_start()) };
        self.caret = self.text.len();
        self.edited();
    }

    unsafe fn open(&mut self, how: Open) {
        let Some(hit) = self.selected().cloned() else { return };
        self.hide();
        let path = HSTRING::from(hit.path.as_str());
        match how {
            Open::Default | Open::Admin => {
                let dir = HSTRING::from(&hit.path[..hit.name_at.saturating_sub(1).max(3).min(hit.path.len())]);
                let verb = if matches!(how, Open::Admin) { w!("runas") } else { PCWSTR::null() };
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                ShellExecuteW(None, verb, &path, PCWSTR::null(), &dir, SW_SHOWNORMAL);
            }
            Open::Reveal => {
                let pidl = ILCreateFromPathW(&path);
                if !pidl.is_null() {
                    let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
                    ILFree(Some(pidl));
                }
            }
        }
    }

    // -- Voz -------------------------------------------------------------------

    /// Av Pág (sin Ctrl): mantener para hablar; las repeticiones no cuentan.
    /// `true` si el mensaje era de la voz.
    unsafe fn voice_key(&mut self, m: u32, wp: WPARAM, lp: LPARAM) -> bool {
        if wp.0 != usize::from(VK_NEXT.0) {
            return false;
        }
        match m {
            WM_KEYDOWN if GetKeyState(i32::from(VK_CONTROL.0)) >= 0 => {
                if voice::first_press(lp.0) {
                    self.voice_down();
                }
                true
            }
            WM_KEYUP => {
                self.voice_up();
                true
            }
            _ => false,
        }
    }

    /// Se pulsó Av Pág: empieza a grabar.
    unsafe fn voice_down(&mut self) {
        if self.rec.is_some() {
            return;
        }
        let rec = self.voice.as_ref().map(|_| crate::ai::speech::record(VOICE_MAX));
        match rec {
            Some(Ok(r)) => {
                self.rec = Some((r, Instant::now()));
                self.voice_note = None;
                SetTimer(Some(self.hwnd), T_VOICE, VOICE_MAX.as_millis() as u32, None);
            }
            _ => self.voice_note = Some(("Voice unavailable", Instant::now())),
        }
        self.invalidate();
    }

    /// Se soltó Av Pág (o pasaron 15 s): a transcribir, en otro hilo.
    unsafe fn voice_up(&mut self) {
        let _ = KillTimer(Some(self.hwnd), T_VOICE);
        let Some((rec, since)) = self.rec.take() else { return };
        self.invalidate();
        let Some(voice) = self.voice.clone() else { return };
        if since.elapsed() < VOICE_MIN {
            return;
        }
        self.voice_seq += 1;
        self.voice_wait = true;
        let (seq, slot, h) = (self.voice_seq, Arc::clone(&self.voice_slot), self.hwnd.0 as isize);
        let _ = std::thread::Builder::new().name("rg-voice".into()).spawn(move || {
            let out = rec.finish().and_then(|pcm| voice.transcribe(&pcm)).map_err(|e| e.0);
            *lock(&slot) = Some((seq, out));
            // SAFETY: `PostMessageW` admite cualquier HWND; si la ventana ya no existe, falla sin más.
            let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_VOICE, WPARAM(0), LPARAM(0)) };
        });
    }

    /// Llegó el texto: abrir una app, buscar o escribir la pregunta.
    unsafe fn on_voice(&mut self) {
        let Some((seq, out)) = lock(&self.voice_slot).take() else { return };
        if seq != self.voice_seq {
            return;
        }
        self.voice_wait = false;
        let text = match out {
            Err(e) => {
                #[cfg(debug_assertions)]
                eprintln!("[musicrg] voice: {e}");
                #[cfg(not(debug_assertions))]
                let _ = e;
                self.voice_note = Some(("Voice error", Instant::now()));
                self.invalidate();
                return;
            }
            Ok(t) => t,
        };
        let intent = match text {
            None => voice::Intent::Nothing,
            // En modo pregunta va tal cual a la pregunta, sin enviarla.
            Some(t) if self.ask.is_some() => voice::Intent::Search(t),
            Some(t) => voice::intent(&t),
        };
        let (text, open) = match intent {
            voice::Intent::Nothing => {
                self.voice_note = Some(("Didn't catch that", Instant::now()));
                self.invalidate();
                return;
            }
            voice::Intent::Search(t) => (t, false),
            voice::Intent::Open(t) => (t, true),
        };
        self.text = text;
        self.caret = self.text.len();
        self.edited();
        if open {
            self.apps_only = true;
            self.voice_open = Some((self.seq, self.text.clone()));
        }
    }

    /// Lo de la voz para el pie.
    fn voice_foot(&self) -> String {
        if self.voice_wait {
            " · Voice…".to_string()
        } else if let Some((note, _)) = self.voice_note {
            format!(" · {note}")
        } else {
            String::new()
        }
    }

    unsafe fn copy_path(&self) {
        let Some(hit) = self.selected() else { return };
        let wide: Vec<u16> = hit.path.encode_utf16().chain(std::iter::once(0)).collect();
        if OpenClipboard(Some(self.hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let p = GlobalLock(mem).cast::<u16>();
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(mem);
                // CF_UNICODETEXT: el portapapeles se queda la memoria.
                let _ = SetClipboardData(13, Some(HANDLE(mem.0)));
            }
        }
        let _ = CloseClipboard();
    }

    unsafe fn paste(&mut self) {
        if OpenClipboard(Some(self.hwnd)).is_err() {
            return;
        }
        let mut s = String::new();
        if let Ok(h) = GetClipboardData(13) {
            let mem = HGLOBAL(h.0);
            let p = GlobalLock(mem).cast::<u16>();
            if !p.is_null() {
                let mut n = 0;
                while n < 4096 && *p.add(n) != 0 {
                    n += 1;
                }
                s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
                let _ = GlobalUnlock(mem);
            }
        }
        let _ = CloseClipboard();
        // Una ruta pegada entre comillas (Copiar como ruta) se busca sin ellas.
        let s = s.lines().next().unwrap_or("").trim().trim_matches('"').to_string();
        self.insert(&s);
    }

    // -- Mensajes -----------------------------------------------------------

    fn dip(&self, lp: LPARAM) -> (f32, f32) {
        let x = f32::from((lp.0 & 0xffff) as u16 as i16);
        let y = f32::from(((lp.0 >> 16) & 0xffff) as u16 as i16);
        (x / self.scale(), y / self.scale())
    }

    unsafe fn on_key(&mut self, vk: VIRTUAL_KEY) -> bool {
        let ctrl = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
        let shift = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
        if self.ask.is_some() {
            match vk {
                VK_ESCAPE if self.text.is_empty() => self.leave_ask(),
                VK_RETURN => self.send_ask(),
                VK_UP | VK_DOWN | VK_NEXT | VK_PRIOR | VK_TAB => {}
                VK_HOME | VK_END if ctrl => {}
                _ => return self.on_edit_key(vk, ctrl),
            }
            return true;
        }
        match vk {
            VK_TAB => {
                if !self.enter_ask() {
                    // Tab cuenta como navegar: el Espacio de después abre Quick Look.
                    self.navigated = true;
                }
            }
            VK_SPACE if !ctrl && space_opens(self.selected().is_some(), self.text.is_empty(), self.navigated) => {
                self.eat_space = self.quick_look();
            }
            _ if ctrl && vk.0 == u16::from(b'Y') => {
                self.quick_look();
            }
            VK_RETURN => self.open(match (ctrl, shift) {
                (true, true) => Open::Admin,
                (true, false) => Open::Reveal,
                _ => Open::Default,
            }),
            VK_DOWN if self.grid() => self.step(0, 1),
            VK_UP if self.grid() => self.step(0, -1),
            // Av Pág sola es la voz; con Ctrl, pasa página.
            VK_NEXT if ctrl && self.grid() => self.step(0, GRID_ROWS as i32),
            VK_PRIOR if self.grid() => self.step(0, -(GRID_ROWS as i32)),
            VK_LEFT if self.grid() && !ctrl && !self.hits.is_empty() => self.step(-1, 0),
            VK_RIGHT if self.grid() && !ctrl && !self.hits.is_empty() => self.step(1, 0),
            VK_DOWN => self.select(self.sel + 1),
            VK_UP => self.select(self.sel.saturating_sub(1)),
            VK_NEXT if ctrl => self.select(self.sel + MAX_ROWS),
            VK_PRIOR => self.select(self.sel.saturating_sub(MAX_ROWS)),
            VK_HOME if ctrl => self.select(0),
            VK_END if ctrl => self.select(self.hits.len().saturating_sub(1)),
            _ if ctrl && vk.0 == u16::from(b'C') => self.copy_path(),
            _ if ctrl && vk.0 == u16::from(b'I') => self.toggle_media(),
            _ => return self.on_edit_key(vk, ctrl),
        }
        true
    }

    /// Las teclas de la caja de texto (también en modo pregunta).
    unsafe fn on_edit_key(&mut self, vk: VIRTUAL_KEY, ctrl: bool) -> bool {
        match vk {
            VK_ESCAPE => {
                if self.text.is_empty() {
                    self.hide();
                } else {
                    self.text.clear();
                    self.caret = 0;
                    self.edited();
                }
            }
            VK_LEFT => {
                let to = if self.all { 0 } else if ctrl { self.prev_word() } else { self.prev_char() };
                self.move_caret(to);
            }
            VK_RIGHT => {
                let to = if self.all { self.text.len() } else if ctrl { self.next_word() } else { self.next_char() };
                self.move_caret(to);
            }
            VK_HOME if !ctrl => self.move_caret(0),
            VK_END if !ctrl => self.move_caret(self.text.len()),
            VK_HOME => self.select(0),
            VK_END => self.select(self.hits.len().saturating_sub(1)),
            VK_BACK => self.backspace(ctrl),
            VK_DELETE => self.delete(),
            _ if ctrl && vk.0 == u16::from(b'A') => {
                self.all = !self.text.is_empty();
                self.invalidate();
            }
            _ if ctrl && vk.0 == u16::from(b'V') => self.paste(),
            _ if ctrl && vk.0 == u16::from(b'C') => self.copy_path(),
            _ => return false,
        }
        true
    }

    unsafe fn on_timer(&mut self, id: usize) {
        match id {
            T_CARET => {
                self.caret_on = !self.caret_on;
                self.invalidate();
            }
            T_STATUS => {
                // "Indexing…" cuenta mientras se recorre.
                let scanning = self.engine.scanning.load(Ordering::Relaxed);
                if scanning || self.text.is_empty() {
                    self.invalidate();
                }
                // Acabó el repaso: puede haber archivos nuevos. Se repite la
                // búsqueda, salvo que ya se esté eligiendo un resultado.
                if std::mem::replace(&mut self.scanning, scanning) && !scanning {
                    let idle = self.fresh && !self.navigated && self.sel == 0 && self.ask.is_none() && self.ql_seq.is_none();
                    if idle && !self.text.trim().is_empty() {
                        let _ = self.tx.send((self.seq, self.text.clone()));
                    }
                }
                if self.voice_note.take_if(|(_, t)| t.elapsed() >= VOICE_NOTE).is_some() {
                    self.invalidate();
                }
            }
            T_AI => self.ai_now(),
            T_VOICE => self.voice_up(),
            T_ANIM => self.tick(),
            T_PANEL => {
                let _ = KillTimer(Some(self.hwnd), T_PANEL);
                self.set_wide(self.wants_panel());
            }
            T_QL => {
                if !crate::quicklook::is_open() {
                    self.after_quick_look();
                }
            }
            T_FREE => {
                let _ = KillTimer(Some(self.hwnd), T_FREE);
                if !self.visible() {
                    self.cache.clear();
                    self.pending.clear();
                }
            }
            T_SLEEP => {
                let _ = KillTimer(Some(self.hwnd), T_SLEEP);
                if !self.visible() {
                    self.hidden_at = None;
                    self.engine.sleep();
                    if let Some(a) = &self.ai {
                        a.hub.window_idle();
                    }
                }
            }
            _ => {}
        }
    }

    /// Rueda: de dos en dos filas en la lista, de fila en fila en la cuadrícula.
    unsafe fn on_wheel(&mut self, d: i16) {
        let len = self.hits.len();
        self.navigated = true;
        if self.grid() {
            let max_top = len.div_ceil(GRID_COLS).saturating_sub(GRID_ROWS) * GRID_COLS;
            self.top = if d < 0 { (self.top + GRID_COLS).min(max_top) } else { self.top.saturating_sub(GRID_COLS) };
        } else {
            let max_top = len.saturating_sub(MAX_ROWS);
            self.top = if d < 0 { (self.top + 2).min(max_top) } else { self.top.saturating_sub(2) };
        }
        if len > 0 {
            self.sel = self.sel.clamp(self.top, (self.top + self.page() - 1).min(len - 1));
        }
        self.after_move(false);
    }

    unsafe fn on_msg(&mut self, m: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if self.voice_key(m, wp, lp) {
            return Some(LRESULT(0));
        }
        match m {
            WM_HOTKEY => {
                if self.visible() && GetForegroundWindow() == self.hwnd {
                    self.hide();
                } else {
                    self.show();
                }
            }
            WM_RESULTS => self.on_results(),
            WM_AI => self.on_ai(),
            WM_VOICE => self.on_voice(),
            WM_AWAKE => self.keep_ready(),
            thumbs::WM_THUMBS => self.on_thumbs(),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(self.hwnd, &raw mut ps);
                self.paint(dc);
                let _ = EndPaint(self.hwnd, &raw const ps);
            }
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_ACTIVATE => {
                // Si el foco se va a Quick Look, el buscador se queda detrás.
                if (wp.0 & 0xffff) as u32 == WA_INACTIVE && !(self.ql_seq.is_some() && crate::quicklook::is_open()) {
                    self.hide();
                }
            }
            WM_QL_MOVE => self.on_ql_move(wp.0),
            // Alt+Espacio es el menú de la ventana, nunca Quick Look.
            WM_SYSKEYDOWN if wp.0 == usize::from(VK_SPACE.0) => return None,
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                self.eat_space = false;
                if !self.on_key(VIRTUAL_KEY(wp.0 as u16)) {
                    return None;
                }
            }
            WM_CHAR => {
                // Los de control (Retroceso, Ctrl+letra...) ya van por WM_KEYDOWN.
                if let Some(c) = char::from_u32(wp.0 as u32).filter(|c| !c.is_control()) {
                    if c == ' ' && std::mem::take(&mut self.eat_space) {
                        return Some(LRESULT(0));
                    }
                    self.insert(c.encode_utf8(&mut [0; 4]));
                }
            }
            WM_TIMER => self.on_timer(wp.0),
            WM_MOUSEMOVE => {
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    self.tracking = TrackMouseEvent(&raw mut tme).is_ok();
                }
                let (x, y) = self.dip(lp);
                let h = self.item_at(x, y);
                if h != self.hover {
                    self.hover = h;
                    self.invalidate();
                }
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.hover = None;
                self.invalidate();
            }
            WM_LBUTTONDOWN => {
                let (x, y) = self.dip(lp);
                if self.ask.is_none() {
                    if self.chip_rect().is_some_and(|c| x >= c.left && x < c.right && y >= c.top && y < c.bottom) {
                        self.toggle_media();
                    } else if let Some(i) = self.item_at(x, y) {
                        self.sel = i;
                        self.open(Open::Default);
                    } else if self.wide && x >= W && y > FIELD_H && y < self.height() - FOOT_H {
                        // Clic en la vista previa: abre lo seleccionado.
                        self.open(Open::Default);
                    }
                }
            }
            WM_MOUSEWHEEL => self.on_wheel(((wp.0 >> 16) & 0xffff) as u16 as i16),
            WM_DPICHANGED => {
                self.dpi = u32::from((wp.0 & 0xffff) as u16).max(96);
                self.resize();
                self.invalidate();
            }
            WM_SETCURSOR => {
                let (x, y) = {
                    let mut p = POINT::default();
                    let _ = GetCursorPos(&raw mut p);
                    let _ = ScreenToClient(self.hwnd, &raw mut p);
                    (p.x as f32 / self.scale(), p.y as f32 / self.scale())
                };
                let cursor = if y < FIELD_H && x > TEXT_X - 8.0 { IDC_IBEAM } else { IDC_ARROW };
                SetCursor(LoadCursorW(None, cursor).ok());
                return Some(LRESULT(1));
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    // -- Dibujo -------------------------------------------------------------

    unsafe fn color(&self, c: u32) -> &ID2D1SolidColorBrush {
        self.brush.SetColor(&rgb(c));
        &self.brush
    }

    unsafe fn text_at(&self, s: &str, fmt: &IDWriteTextFormat, x: f32, y: f32, w: f32, c: u32) {
        let wide: Vec<u16> = s.encode_utf16().collect();
        self.rt.DrawText(
            &wide,
            fmt,
            &rect(x, y, x + w, y + 40.0),
            self.color(c),
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    unsafe fn paint(&mut self, dc: HDC) {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        if self.rt.BindDC(dc, &raw const cr).is_err() {
            return;
        }
        let dpi = self.dpi as f32;
        self.rt.SetDpi(dpi, dpi);
        self.rt.BeginDraw();
        self.rt.Clear(Some(&rgb(BG)));
        self.fading = false;
        self.paint_field();
        if self.ask.is_some() {
            self.paint_answer();
            self.paint_foot();
            let _ = self.rt.EndDraw(None, None);
            return;
        }
        if !self.hits.is_empty() {
            self.rt.FillRectangle(&rect(0.0, FIELD_H, self.cur_w, FIELD_H + 1.0), self.color(RULE));
            let grid = self.grid();
            for i in self.top..(self.top + self.page()).min(self.hits.len()) {
                if grid {
                    self.paint_cell(i);
                } else {
                    self.paint_row(i);
                }
            }
            if self.cur_w > W + 0.5 {
                self.paint_panel();
            }
        }
        if !self.text.is_empty() {
            self.paint_foot();
        }
        let _ = self.rt.EndDraw(None, None);
        // Un fundido a medias: se sigue pintando hasta que acabe.
        if self.fading {
            self.tick_on();
        }
    }

    /// La lupa, lo escrito con su cursor, y a la derecha el tamaño del índice.
    unsafe fn paint_field(&self) {
        let cy = FIELD_H / 2.0;
        let (lx, ly, r) = (PAD + 11.0, cy - 2.0, 7.5);
        let c = if self.text.is_empty() { LO } else { MID };
        self.rt.DrawEllipse(
            &D2D1_ELLIPSE { point: Vector2 { X: lx, Y: ly }, radiusX: r, radiusY: r },
            self.color(c),
            1.8,
            None,
        );
        self.rt.DrawLine(Vector2 { X: lx + 5.4, Y: ly + 5.4 }, Vector2 { X: lx + 11.0, Y: ly + 11.0 }, self.color(c), 2.0, None);

        let room = W - TEXT_X - PAD - 120.0;
        let ty = cy - 14.0;
        if self.rec.is_some() {
            self.text_at("● Listening…", &self.fmts.query, TEXT_X, ty, room, accent());
        } else if self.text.is_empty() {
            let hint = match &self.ask {
                Some((hit, _)) => format!("Ask about {}", &hit.path[hit.name_at..]),
                None => "Search files and apps".to_string(),
            };
            self.text_at(&hint, &self.fmts.query, TEXT_X, ty, room, FAINT);
            if self.caret_on {
                self.rt.FillRectangle(&rect(TEXT_X, cy - 12.0, TEXT_X + 1.5, cy + 12.0), self.color(accent()));
            }
        } else {
            let wide: Vec<u16> = self.text.encode_utf16().collect();
            if let Ok(layout) = self.dw.CreateTextLayout(&wide, &self.fmts.query, 4000.0, 40.0) {
                let pos = |byte: usize| -> f32 {
                    let i = self.text[..byte].encode_utf16().count() as u32;
                    let (mut x, mut y) = (0.0f32, 0.0f32);
                    let mut m = DWRITE_HIT_TEST_METRICS::default();
                    let _ = layout.HitTestTextPosition(i, false, &raw mut x, &raw mut y, &raw mut m);
                    x
                };
                let caret_x = pos(self.caret);
                let end_x = pos(self.text.len());
                // Si no cabe, se desplaza para que el cursor siga a la vista.
                let shift = (caret_x - room + 4.0).max(0.0);
                self.rt.PushAxisAlignedClip(&rect(TEXT_X - 2.0, 0.0, TEXT_X + room, FIELD_H), D2D1_ANTIALIAS_MODE_ALIASED);
                if self.all {
                    let sel = rect(TEXT_X - shift, cy - 13.0, TEXT_X - shift + end_x + 1.0, cy + 13.0);
                    self.brush.SetColor(&D2D1_COLOR_F { a: 0.35, ..rgb(accent()) });
                    let sel_brush = self.brush.clone();
                    self.rt.FillRectangle(&raw const sel, &sel_brush);
                }
                self.rt.DrawTextLayout(
                    Vector2 { X: TEXT_X - shift, Y: ty },
                    &layout,
                    self.color(HI),
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
                if self.caret_on && !self.all {
                    let x = TEXT_X - shift + caret_x;
                    self.rt.FillRectangle(&rect(x, cy - 12.0, x + 1.5, cy + 12.0), self.color(accent()));
                }
                self.rt.PopAxisAlignedClip();
            }
        }
        // Estado del índice, discreto.
        let n = self.engine.len();
        let status = if let Some((hit, _)) = &self.ask {
            let name = &hit.path[hit.name_at..];
            if self.text.is_empty() { String::new() } else { name.to_string() }
        } else if self.engine.scanning.load(std::sync::atomic::Ordering::Relaxed) && n == 0 {
            format!("Indexing… {}", thousands(self.engine.counted.load(std::sync::atomic::Ordering::Relaxed) as usize))
        } else if self.text.is_empty() {
            match self.ai.as_ref().map(|a| a.hub.indexed()).filter(|&k| k > 0) {
                Some(k) => format!("{} items · AI {}", thousands(n), thousands(k)),
                None => format!("{} items", thousands(n)),
            }
        } else {
            String::new()
        };
        self.text_at(&status, &self.fmts.foot_r, self.cur_w - PAD - 160.0, cy - 8.0, 160.0, FAINT);
    }

    unsafe fn paint_row(&mut self, i: usize) {
        let t = self.row_top(i);
        let selected = i == self.sel;
        if selected || self.hover == Some(i) {
            let bg = D2D1_ROUNDED_RECT { rect: rect(LIST_PAD, t, W - LIST_PAD, t + ROW_H), radiusX: 6.0, radiusY: 6.0 };
            self.rt.FillRoundedRectangle(&raw const bg, self.color(if selected { SEL } else { HOVER }));
            if selected {
                let bar = D2D1_ROUNDED_RECT { rect: rect(LIST_PAD, t + 12.0, LIST_PAD + 3.0, t + ROW_H - 12.0), radiusX: 1.5, radiusY: 1.5 };
                self.rt.FillRoundedRectangle(&raw const bar, self.color(accent()));
            }
        }
        let hit = self.hits[i].clone();
        let (cx, cy) = (PAD + ICON / 2.0, t + ROW_H / 2.0);
        let icon = rect(cx - ICON / 2.0, cy - ICON / 2.0, cx + ICON / 2.0, cy + ICON / 2.0);
        let thumb = rect(cx - THUMB / 2.0, cy - THUMB / 2.0, cx + THUMB / 2.0, cy + THUMB / 2.0);
        self.paint_thumb(&hit, icon, thumb, 6.0);

        // Nombre, con lo que coincide resaltado. Los accesos directos, sin `.lnk`.
        let full = &hit.path[hit.name_at..];
        let name = if !hit.dir && full.len() > 4 && full[full.len() - 4..].eq_ignore_ascii_case(".lnk") {
            &full[..full.len() - 4]
        } else {
            full
        };
        let from_ai = self.ai_range.contains(&i);
        let w = W - TEXT_X - PAD - if from_ai { 34.0 } else { 0.0 };
        if from_ai {
            self.text_at("AI", &self.fmts.foot_r, W - PAD - 30.0, t + 9.0, 30.0, accent());
        }
        let wide: Vec<u16> = name.encode_utf16().collect();
        if let Ok(layout) = self.dw.CreateTextLayout(&wide, &self.fmts.name, w, 20.0) {
            let (at, len) = hit.mark;
            if at + len <= name.len() && name.is_char_boundary(at) && name.is_char_boundary(at + len) {
                let range = DWRITE_TEXT_RANGE {
                    startPosition: name[..at].encode_utf16().count() as u32,
                    length: name[at..at + len].encode_utf16().count() as u32,
                };
                self.mark.SetColor(&rgb(HI));
                if let Ok(effect) = self.mark.cast::<windows::core::IUnknown>() {
                    let _ = layout.SetDrawingEffect(&effect, range);
                }
                let _ = layout.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, range);
            }
            let base = if selected { HI } else { MID };
            self.rt.DrawTextLayout(Vector2 { X: TEXT_X, Y: t + 7.0 }, &layout, self.color(base), D2D1_DRAW_TEXT_OPTIONS_CLIP);
        }
        // La carpeta donde está.
        let parent = &hit.path[..hit.name_at.saturating_sub(1)];
        let shown = if hit.name_at == 0 { "" } else if parent.len() == 2 { &hit.path[..3] } else { parent };
        self.text_at(shown, &self.fmts.path, TEXT_X, t + 27.0, w, LO);
    }

    /// La miniatura de `hit` en `thumb` (esquinas de `radius`) entrando con
    /// un fundido sobre su icono (en `icon`); si no tiene, solo el icono.
    unsafe fn paint_thumb(&mut self, hit: &Hit, icon: D2D_RECT_F, thumb: D2D_RECT_F, radius: f32) {
        let pic = if !hit.dir && thumbs::has_thumb(&hit.path) {
            let key = (hit.path.clone(), self.thumb_px(), Kind::Thumb);
            self.cache.get(&key).and_then(|p| p.bmp.clone().map(|b| (b, p.w, p.h, p.born)))
        } else {
            None
        };
        let alpha = pic.as_ref().map_or(0.0, |p| fade(p.3));
        if alpha < 1.0 {
            if let Some(bmp) = self.icon(hit) {
                self.rt.DrawBitmap(&bmp, Some(&raw const icon), 1.0 - alpha, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
            }
        }
        if let Some((bmp, w, h, _)) = pic {
            self.fill_pic(&bmp, w, h, thumb, radius, alpha);
            self.fading |= alpha < 1.0;
        }
    }

    /// Pinta un mapa de bits estirado a `dst`, con esquinas redondeadas.
    unsafe fn fill_pic(&self, bmp: &ID2D1Bitmap, w: u32, h: u32, dst: D2D_RECT_F, radius: f32, alpha: f32) {
        if w == 0 || h == 0 {
            return;
        }
        let props = D2D1_BITMAP_BRUSH_PROPERTIES {
            extendModeX: D2D1_EXTEND_MODE_CLAMP,
            extendModeY: D2D1_EXTEND_MODE_CLAMP,
            interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
        };
        let Ok(brush) = self.rt.CreateBitmapBrush(bmp, Some(&raw const props), None) else { return };
        // El mapa de bits va a 96 ppp: su tamaño en DIP es el de px.
        brush.SetTransform(&Matrix3x2 {
            M11: (dst.right - dst.left) / w as f32,
            M12: 0.0,
            M21: 0.0,
            M22: (dst.bottom - dst.top) / h as f32,
            M31: dst.left,
            M32: dst.top,
        });
        brush.SetOpacity(alpha);
        let rr = D2D1_ROUNDED_RECT { rect: dst, radiusX: radius, radiusY: radius };
        self.rt.FillRoundedRectangle(&raw const rr, &brush);
    }

    /// Una celda de la cuadrícula: miniatura grande y el nombre debajo.
    unsafe fn paint_cell(&mut self, i: usize) {
        let Some(cell) = self.item_rect(i) else { return };
        let selected = i == self.sel;
        if selected || self.hover == Some(i) {
            let bg = D2D1_ROUNDED_RECT { rect: rect(cell.left + 3.0, cell.top + 2.0, cell.right - 3.0, cell.bottom - 2.0), radiusX: 8.0, radiusY: 8.0 };
            self.rt.FillRoundedRectangle(&raw const bg, self.color(if selected { SEL } else { HOVER }));
        }
        let hit = self.hits[i].clone();
        let sq = Self::cell_thumb(cell);
        let (cx, cy) = (f32::midpoint(sq.left, sq.right), f32::midpoint(sq.top, sq.bottom));
        let icon = rect(cx - 16.0, cy - 16.0, cx + 16.0, cy + 16.0);
        self.paint_thumb(&hit, icon, sq, 8.0);
        if selected {
            let ring = D2D1_ROUNDED_RECT { rect: rect(sq.left - 2.0, sq.top - 2.0, sq.right + 2.0, sq.bottom + 2.0), radiusX: 9.5, radiusY: 9.5 };
            self.rt.DrawRoundedRectangle(&raw const ring, self.color(accent()), 2.0, None);
        }
        if self.ai_range.contains(&i) {
            self.text_at("AI", &self.fmts.foot_r, sq.right - 34.0, sq.top + 4.0, 30.0, accent());
        }
        let name = &hit.path[hit.name_at..];
        self.text_at(name, &self.fmts.cell, cell.left + 6.0, sq.bottom + 7.0, cell.right - cell.left - 12.0, if selected { HI } else { MID });
    }

    /// El panel de la derecha: la vista previa grande y los datos del archivo.
    unsafe fn paint_panel(&mut self) {
        let x0 = W;
        let top = FIELD_H + 1.0;
        let bottom = self.height() - if self.text.is_empty() { 0.0 } else { FOOT_H };
        self.rt.FillRectangle(&rect(x0, top, x0 + 1.0, bottom), self.color(RULE));
        let Some(hit) = self.selected().cloned().filter(|h| !h.dir && thumbs::has_preview(&h.path)) else { return };
        let pre = self.cache.get(&(hit.path.clone(), self.preview_px(), Kind::Preview)).map(|p| (p.bmp.clone(), p.w, p.h, p.born, p.info));
        let info = pre.as_ref().map(|p| p.4).or_else(|| self.cache.get(&(hit.path.clone(), self.thumb_px(), Kind::Thumb)).map(|p| p.info));
        let bx = rect(x0 + PANEL_PAD, top + PANEL_PAD, x0 + PANEL_W - PANEL_PAD, bottom - INFO_H);
        let (bw, bh) = (bx.right - bx.left, bx.bottom - bx.top);
        match pre {
            Some((Some(bmp), w, h, born, _)) if bw > 0.0 && bh > 0.0 => {
                // Ajustada al cuadro sin deformar, y sin pasar de su tamaño real.
                let (dw, dh) = (w as f32 / self.scale(), h as f32 / self.scale());
                let k = (bw / dw).min(bh / dh).min(1.0);
                let (iw, ih) = (dw * k, dh * k);
                let (ix, iy) = (bx.left + (bw - iw) / 2.0, bx.top + (bh - ih) / 2.0);
                let alpha = fade(born);
                self.fill_pic(&bmp, w, h, rect(ix, iy, ix + iw, iy + ih), 8.0, alpha);
                self.fading |= alpha < 1.0;
            }
            _ => {
                let (cx, cy) = (f32::midpoint(bx.left, bx.right), f32::midpoint(bx.top, bx.bottom));
                if let Some(bmp) = self.icon(&hit) {
                    let dst = rect(cx - 24.0, cy - 24.0, cx + 24.0, cy + 24.0);
                    self.rt.DrawBitmap(&bmp, Some(&raw const dst), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                }
            }
        }
        // Nombre, medidas y tamaño, fecha, carpeta.
        let (x, w) = (x0 + PANEL_PAD, PANEL_W - 2.0 * PANEL_PAD);
        let mut y = bottom - INFO_H + 10.0;
        self.text_at(&hit.path[hit.name_at..], &self.fmts.name, x, y, w, HI);
        y += 22.0;
        if let Some(i) = info {
            let mut meta = Vec::new();
            if let Some((dw, dh)) = i.dims {
                meta.push(format!("{dw} × {dh}"));
            }
            if i.mtime != 0 {
                meta.push(human_size(i.size));
            }
            self.text_at(&meta.join("  ·  "), &self.fmts.path, x, y, w, MID);
            y += 18.0;
            if i.mtime != 0 {
                self.text_at(&format!("Modified {}", local_date(to_local(i.mtime))), &self.fmts.path, x, y, w, LO);
            }
            y += 18.0;
        } else {
            y += 36.0;
        }
        let parent = &hit.path[..hit.name_at.saturating_sub(1)];
        let shown = if parent.len() == 2 { &hit.path[..3] } else { parent };
        self.text_at(shown, &self.fmts.path, x, y, w, FAINT);
    }

    /// El chip "Images" del pie (filtro por tipo).
    fn chip_rect(&self) -> Option<D2D_RECT_F> {
        if self.ask.is_some() || self.text.is_empty() {
            return None;
        }
        let t = self.height() - FOOT_H;
        Some(rect(PAD - 6.0, t + 7.0, PAD - 6.0 + CHIP_W, t + 24.0))
    }

    /// La respuesta sobre el archivo, en varias líneas bajo la caja.
    unsafe fn paint_answer(&self) {
        let Some(text) = &self.answer else { return };
        self.rt.FillRectangle(&rect(0.0, FIELD_H, W, FIELD_H + 1.0), self.color(RULE));
        let wide: Vec<u16> = text.encode_utf16().collect();
        let top = FIELD_H + 1.0 + PAD * 0.8;
        self.rt.DrawText(
            &wide,
            &self.fmts.answer,
            &rect(PAD, top, W - PAD, top + self.answer_h + 4.0),
            self.color(HI),
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    unsafe fn paint_foot(&self) {
        let t = self.height() - FOOT_H;
        let fw = self.cur_w;
        self.rt.FillRectangle(&rect(0.0, t, fw, t + 1.0), self.color(RULE));
        let y = t + 8.0;
        if self.ask.is_some() {
            let left = if self.ai_wait {
                "Thinking…".to_string()
            } else if self.answer.is_some() {
                format!("AI answer · {:.1} s", self.ai_ms / 1000.0)
            } else {
                "Local AI · nothing leaves this PC".to_string()
            };
            let left = format!("{left}{}", self.voice_foot());
            self.text_at(&left, &self.fmts.foot, PAD, y, 300.0, LO);
            self.text_at("↵ Ask    Esc Back", &self.fmts.foot_r, fw - PAD - 300.0, y, 300.0, FAINT);
            return;
        }
        let scanning = self.engine.scanning.load(Ordering::Relaxed);
        let left = if scanning && self.engine.len() == 0 {
            format!(
                "Indexing… {}",
                thousands(self.engine.counted.load(std::sync::atomic::Ordering::Relaxed) as usize)
            )
        } else if !self.fresh {
            "Searching…".to_string()
        } else if self.hits.is_empty() && scanning {
            "Checking for new files…".to_string()
        } else if self.hits.is_empty() {
            "No results".to_string()
        } else {
            let n = self.hits.len();
            let more = if n >= if self.grid() { GRID_RESULTS } else { RESULTS } { "+" } else { "" };
            format!("{n}{more} results · {:.0} ms", self.took_ms.max(1.0))
        };
        let ai = if self.ai.is_none() {
            String::new()
        } else if self.ai_wait {
            " · AI…".to_string()
        } else if self.ai_err {
            " · AI unavailable".to_string()
        } else if !self.ai_range.is_empty() {
            format!(" · AI {} in {:.0} ms", self.ai_range.len(), self.ai_ms.max(1.0))
        } else {
            String::new()
        };
        // El chip del filtro por tipo, y lo demás a su derecha.
        let mut lx = PAD;
        if let Some(c) = self.chip_rect() {
            let on = self.media.is_some();
            let rr = D2D1_ROUNDED_RECT { rect: c, radiusX: 8.5, radiusY: 8.5 };
            if on {
                self.brush.SetColor(&D2D1_COLOR_F { a: 0.22, ..rgb(accent()) });
                self.rt.FillRoundedRectangle(&raw const rr, &self.brush);
            } else {
                self.rt.DrawRoundedRectangle(&raw const rr, self.color(FAINT), 1.0, None);
            }
            let label = if self.media == Some(Media::Videos) { "Videos" } else { "Images" };
            self.text_at(label, &self.fmts.chip, c.left, c.top + 1.0, CHIP_W, if on { HI } else { LO });
            lx = c.right + 10.0;
        }
        self.text_at(&format!("{left}{ai}{}", self.voice_foot()), &self.fmts.foot, lx, y, 300.0, LO);
        if !self.hits.is_empty() {
            let hint = if self.grid() {
                "↵ Open    Ctrl ↵ Show in folder    Ctrl I All files"
            } else if self.selected().is_some_and(|h| self.askable(h)) {
                "↵ Open    Ctrl ↵ Show in folder    Tab Ask AI"
            } else {
                "↵ Open    Ctrl ↵ Show in folder    Ctrl C Copy path"
            };
            self.text_at(hint, &self.fmts.foot_r, fw - PAD - 340.0, y, 340.0, FAINT);
        }
    }

    // -- Iconos -------------------------------------------------------------

    /// El icono del Shell, en caché: por ruta para programas, accesos e
    /// iconos; por extensión para el resto (todos los .pdf llevan el mismo).
    unsafe fn icon(&mut self, hit: &Hit) -> Option<ID2D1Bitmap> {
        let name = hit.path[hit.name_at..].to_ascii_lowercase();
        let ext = name.rfind('.').map_or("", |i| &name[i..]);
        let key = if hit.dir {
            if hit.path.len() <= 3 { hit.path.clone() } else { "<dir>".to_string() }
        } else if matches!(ext, ".exe" | ".lnk" | ".ico" | ".url" | ".appref-ms" | "") {
            hit.path.clone()
        } else {
            ext.to_string()
        };
        if let Some(b) = self.icons.get(&key) {
            return b.clone();
        }
        let bmp = self.load_icon(&hit.path);
        if self.icons.len() > 600 {
            self.icons.clear();
        }
        self.icons.insert(key, bmp.clone());
        bmp
    }

    unsafe fn load_icon(&self, path: &str) -> Option<ID2D1Bitmap> {
        let wic = self.wic.as_ref()?;
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        let px = (ICON * self.scale()).round() as i32;
        let hbm = item.GetImage(SIZE { cx: px, cy: px }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK).ok()?;
        let wbmp = wic.CreateBitmapFromHBITMAP(hbm, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
        let _ = DeleteObject(hbm.into());
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &wbmp.ok()?,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )
        .ok()?;
        self.rt.CreateBitmapFromWicBitmap(&conv, None).ok()
    }
}

#[derive(Clone, Copy)]
enum Open {
    Default,
    Reveal,
    Admin,
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = with_ui(|ui| if ui.hwnd == h { ui.on_msg(m, wp, lp) } else { None }).flatten() {
        return r;
    }
    DefWindowProcW(h, m, wp, lp)
}

/// Opacidad del fundido de entrada de algo que llegó en `born`.
fn fade(born: Option<Instant>) -> f32 {
    born.map_or(1.0, |t| (t.elapsed().as_secs_f32() * 1000.0 / FADE_MS).min(1.0))
}

/// "Reducir movimiento" (animaciones de Windows apagadas).
fn reduced_motion() -> bool {
    let mut on = BOOL(1);
    // SAFETY: `on` es local y del tamaño que pide la acción.
    let _ = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    !on.as_bool()
}

/// FILETIME en UTC → en hora local.
fn to_local(ft: u64) -> u64 {
    let utc = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let mut loc = FILETIME::default();
    // SAFETY: dos FILETIME locales.
    if unsafe { FileTimeToLocalFileTime(&raw const utc, &raw mut loc) }.is_err() {
        return ft;
    }
    (u64::from(loc.dwHighDateTime) << 32) | u64::from(loc.dwLowDateTime)
}

// ---------------------------------------------------------------------------
// Lógica pura (con pruebas)

/// Mueve la selección en una cuadrícula de `cols` columnas con `len`
/// elementos: `dx` columnas y `dy` filas. Bajando a la última fila (que
/// puede estar a medias) se queda en el último; arriba del todo, no se mueve.
fn grid_step(sel: usize, len: usize, cols: usize, dx: i32, dy: i32) -> usize {
    if len == 0 || cols == 0 {
        return 0;
    }
    let last = len - 1;
    let mut i = sel.min(last);
    if dx < 0 {
        i = i.saturating_sub(dx.unsigned_abs() as usize);
    } else {
        i = (i + dx as usize).min(last);
    }
    let rows = dy.unsigned_abs() as usize;
    if dy < 0 {
        // Más arriba de la primera fila: a la primera, en la misma columna.
        i = i.checked_sub(rows * cols).unwrap_or(i % cols);
    } else if dy > 0 {
        let to = i + rows * cols;
        i = if to <= last {
            to
        } else if last / cols > i / cols {
            last
        } else {
            i
        };
    }
    i
}

/// `2_516_582` → "2.4 MB".
fn human_size(b: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let mut v = b as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// FILETIME ya en hora local (intervalos de 100 ns desde 1601) → "20 Dec 2026, 14:03".
fn local_date(ticks: u64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let secs = ticks / 10_000_000;
    // Días desde el 1-3-0000 (algoritmo `civil_from_days` de H. Hinnant):
    // de 1601-01-01 a 1970-01-01 hay 134 774 días, y de 0000-03-01 a 1970-01-01, 719 468.
    let days = (secs / 86_400) as i64 - 134_774 + 719_468;
    let (hh, mm) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{d} {} {y}, {hh:02}:{mm:02}", MONTHS[(m - 1) as usize])
}

/// ¿Espacio abre Quick Look (y no escribe un espacio)? Solo si hay algo
/// seleccionado y la caja está vacía o lo último fue navegar (flechas,
/// rueda, Tab) y no escribir. (En modo pregunta ni se consulta: allí el
/// espacio siempre es parte de la pregunta.)
fn space_opens(has_sel: bool, text_empty: bool, navigated: bool) -> bool {
    has_sel && (text_empty || navigated)
}

/// Quick Look avisa de que pasó al elemento `i` de la lista que se le dio
/// (`given`): dónde está esa ruta en los resultados de ahora (la IA puede
/// haberlos reordenado o cambiado desde entonces).
fn ql_target(given: &[String], now: &[Hit], i: usize) -> Option<usize> {
    let path = given.get(i)?;
    now.iter().position(|h| &h.path == path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str) -> Hit {
        Hit { path: path.into(), name_at: 0, mark: (0, 0), dir: false, score: 0 }
    }

    #[test]
    fn quick_look_moves_follow_the_path() {
        let given: Vec<String> = ["a", "b", "c"].iter().map(|s| (*s).to_string()).collect();
        // La IA metió "x" delante: "b" ya no está en el índice 1.
        let now = [hit("a"), hit("x"), hit("b"), hit("c")];
        assert_eq!(ql_target(&given, &now, 1), Some(2));
        assert_eq!(ql_target(&given, &now, 0), Some(0));
        // Ya no está, o el índice no existe: nada.
        let now = [hit("a"), hit("c")];
        assert_eq!(ql_target(&given, &now, 1), None);
        assert_eq!(ql_target(&given, &now, 9), None);
    }

    #[test]
    fn space_types_or_opens() {
        // Escribiendo "foto playa": el espacio se escribe.
        assert!(!space_opens(true, false, false));
        // Tras bajar con las flechas (o la rueda, o Tab): abre.
        assert!(space_opens(true, false, true));
        // Caja vacía con algo seleccionado: abre.
        assert!(space_opens(true, true, false));
        // Sin nada seleccionado nunca abre.
        assert!(!space_opens(false, false, true));
        assert!(!space_opens(false, true, false));
    }

    #[test]
    fn grid_moves_in_2d() {
        // 12 elementos en 5 columnas: filas 0-4, 5-9, 10-11.
        assert_eq!(grid_step(0, 12, 5, 1, 0), 1);
        assert_eq!(grid_step(0, 12, 5, -1, 0), 0);
        assert_eq!(grid_step(11, 12, 5, 1, 0), 11);
        assert_eq!(grid_step(2, 12, 5, 0, 1), 7);
        assert_eq!(grid_step(7, 12, 5, 0, 1), 11, "última fila a medias: al último");
        assert_eq!(grid_step(11, 12, 5, 0, 1), 11);
        assert_eq!(grid_step(3, 12, 5, 0, -1), 3, "arriba del todo no se mueve");
        assert_eq!(grid_step(8, 12, 5, 0, -1), 3);
        assert_eq!(grid_step(1, 12, 5, 0, 3), 11, "página abajo");
        assert_eq!(grid_step(11, 12, 5, 0, -3), 1, "página arriba");
        assert_eq!(grid_step(0, 0, 5, 1, 1), 0);
        assert_eq!(grid_step(4, 5, 5, 0, 1), 4, "una sola fila");
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(532), "532 B");
        assert_eq!(human_size(12_595), "12.3 KB");
        assert_eq!(human_size(2_516_582), "2.4 MB");
        assert_eq!(human_size(1_181_116_006), "1.1 GB");
    }

    #[test]
    fn dates() {
        // 2026-12-20 14:03 = 13 410 000 000 s desde 1601 + ...: se calcula aparte.
        let secs_1601_to_1970: u64 = 11_644_473_600;
        let unix = 1_797_775_380u64; // 2026-12-20 14:03:00 UTC
        assert_eq!(local_date((secs_1601_to_1970 + unix) * 10_000_000), "20 Dec 2026, 14:03");
        let y2k = 946_684_800u64; // 2000-01-01 00:00
        assert_eq!(local_date((secs_1601_to_1970 + y2k) * 10_000_000), "1 Jan 2000, 00:00");
        let leap = 951_782_400u64; // 2000-02-29 00:00
        assert_eq!(local_date((secs_1601_to_1970 + leap) * 10_000_000), "29 Feb 2000, 00:00");
    }
}
