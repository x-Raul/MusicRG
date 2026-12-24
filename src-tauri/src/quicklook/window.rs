//! Ventana de Quick Look: Win32 + Direct2D por software, con el mismo
//! cristal oscuro y las mismas esquinas que el mezclador.
//!
//! Arriba, una barra fina con el nombre, los datos (`WxH`, tamaño, fecha) y
//! los botones "Open" y "Show in folder"; debajo, el contenido. La ventana
//! crece desde el rectángulo de origen (180 ms) y encoge al cerrarse
//! (120 ms), salvo con "reducir movimiento" de Windows.
//!
//! Sobre `unsafe`: todo lo `unsafe` de este módulo envuelve Win32, Direct2D y
//! DirectWrite, y solo se llama desde el hilo `rg-quicklook`, con los objetos
//! que posee `Ui`, que viven tanto como la ventana.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ADD,
    VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR, VK_RETURN,
    VK_RIGHT, VK_SPACE, VK_SUBTRACT, VK_UP,
};
use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use super::preview::Host;
use super::render::{self, Frame, Inbox, Kind, Loaded, Meta, Sink};
use super::qldbg;
use super::{ease_out, fit_in, lerp_rect, merge_list, step, window_rect, OnMove, Request, CLOSE_REQ, CLOSING, HWND_OPEN};

/// Hay otra petición en `PENDING` (otro `open` con Quick Look abierto).
pub(crate) const WM_QL_REPLACE: u32 = WM_APP + 1;
/// Llegó algo de un hilo de carga (`wparam` = generación).
const WM_QL_LOADED: u32 = WM_APP + 2;
/// El visor del sistema respondió (`wparam` = generación, `lparam` = 1 si va).
const WM_QL_HOST: u32 = WM_APP + 3;
/// Tecla cogida por el gancho mientras el visor tiene el foco (`wparam` = vk).
const WM_QL_KEY: u32 = WM_APP + 4;
/// Llegó la lista completa de ←/→ (`super::update_list`).
pub(crate) const WM_QL_LIST: u32 = WM_APP + 5;
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Animación de entrada/salida (cada ~8 ms mientras dura).
const T_ANIM: usize = 1;
/// Siguiente fotograma de un GIF.
const T_GIF: usize = 2;
/// Si los datos tardan (ruta de red), se enseña igual con un tamaño por defecto.
const T_SHOW: usize = 3;
/// Si Windows no dejó traerla al frente: se cierra cuando pase delante otra.
const T_FG: usize = 4;
/// Al cerrar: espera (poco) a que los visores suelten la ventana.
const T_QUIT: usize = 5;

const ENTER_MS: f32 = 180.0;
const EXIT_MS: f32 = 120.0;

// Paleta: la del mezclador.
const BG: u32 = 0x000b_0b0f;
const GLASS_TINT: u32 = 0x40;
const WHITE: u32 = 0x00ff_ffff;
const LO: u32 = 0x007e_7e8a;
const MID: u32 = 0x00b4_b4bf;
const HI: u32 = 0x00f2_f2f5;

// Medidas en DIP.
const BAR: f32 = 48.0;
const PAD: f32 = 14.0;
const BTN_H: f32 = 28.0;
const BTN_OPEN_W: f32 = 64.0;
const BTN_REVEAL_W: f32 = 116.0;
const BTN_GAP: f32 = 8.0;
const MIN_W: f32 = 480.0;
const MIN_H: f32 = 320.0;
const LINE_H: f32 = 18.0;

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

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

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

#[derive(Clone, Copy)]
enum Glass {
    Backdrop,
    Accent,
    Solid,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Btn {
    Open,
    Reveal,
}

struct Fmts {
    title: IDWriteTextFormat,
    meta: IDWriteTextFormat,
    /// Como `meta`, centrado (avisos bajo la miniatura).
    note: IDWriteTextFormat,
    button: IDWriteTextFormat,
    msg: IDWriteTextFormat,
    mono: IDWriteTextFormat,
}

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

struct Anim {
    from: RECT,
    to: RECT,
    start: Instant,
    ms: f32,
    closing: bool,
}

/// Lo que se enseña del elemento actual.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct Content {
    meta: Option<Meta>,
    /// Imagen (o fotogramas de un GIF), en CPU; `bmp` es el fotograma `frame`.
    frames: Vec<Frame>,
    frame: usize,
    bmp: Option<ID2D1Bitmap>,
    /// Decodificada a tamaño real (no hace falta pedirla otra vez al ampliar).
    full: bool,
    full_asked: bool,
    lines: Vec<Vec<u16>>,
    truncated: bool,
    folder: Option<(usize, bool, u64)>,
    thumb: Option<(ID2D1Bitmap, (u32, u32))>,
    error: Option<String>,
    /// El visor del sistema ya pinta (y tapa el contenido).
    host_ready: bool,
    host_failed: bool,
}

#[allow(clippy::struct_excessive_bools)]
struct Ui {
    hwnd: HWND,
    items: Vec<PathBuf>,
    index: usize,
    on_move: Option<OnMove>,
    origin: Option<RECT>,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    fmts: Fmts,
    surface: Option<Surface>,
    glass: Glass,
    dpi: u32,
    /// Generación del elemento actual: lo que llegue de otra se tira.
    gen: u64,
    current: Arc<AtomicU64>,
    inbox: Inbox,
    c: Content,
    host: Option<Host>,
    /// Visores cerrándose: al salir se espera (poco) a que suelten la ventana.
    stopping: Vec<Arc<AtomicBool>>,
    /// Zoom sobre "encajada" (1 = encajada) y desplazamiento en DIP.
    zoom: f32,
    pan: (f32, f32),
    drag: Option<((f32, f32), (f32, f32))>,
    scroll: f32,
    hover: Option<Btn>,
    pressed: Option<Btn>,
    tracking: bool,
    anim: Option<Anim>,
    shown: bool,
    closing: bool,
    quit_at: Option<Instant>,
    reduce_motion: bool,
    fg_at_open: HWND,
}

/// Abre la ventana, atiende sus mensajes hasta que se cierra y lo suelta todo.
///
/// # Safety
/// Solo desde el hilo `rg-quicklook`.
pub(crate) unsafe fn run(req: Request) {
    let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
    CLOSING.store(false, Ordering::Release);
    if let Some(hwnd) = create_window() {
        if let Some(ui) = Ui::new(hwnd, req) {
            UI.with(|u| *u.borrow_mut() = Some(ui));
            HWND_OPEN.store(hwnd.0 as isize, Ordering::Release);
            with_ui(|ui| {
                if CLOSE_REQ.swap(false, Ordering::AcqRel) {
                    ui.close();
                } else {
                    // Otro `open` mientras nacía la ventana.
                    if let Some(r) = super::take_pending() {
                        ui.replace(r);
                    }
                    ui.take_list();
                    ui.load_current();
                    SetTimer(Some(hwnd), T_SHOW, 150, None);
                }
            });
            let mut msg = MSG::default();
            while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        } else {
            let _ = DestroyWindow(hwnd);
        }
    }
    HWND_OPEN.store(0, Ordering::Release);
    CLOSING.store(false, Ordering::Release);
    unhook_keys();
    UI.with(|u| drop(u.borrow_mut().take()));
    if com {
        CoUninitialize();
    }
}

unsafe fn create_window() -> Option<HWND> {
    let hinst = GetModuleHandleW(None).ok()?;
    let class = w!("MusicRGQuickLook");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        ..Default::default()
    };
    // La segunda vez falla y vale la clase de la primera.
    RegisterClassExW(&raw const wc);
    // Escondida en el monitor del ratón: así se mide con su DPI.
    let mut pt = POINT::default();
    let _ = GetCursorPos(&raw mut pt);
    CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        class,
        w!("Quick Look"),
        WS_POPUP | WS_CLIPCHILDREN,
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

/// Pone el cristal detrás de la ventana (como el mezclador) y dice cuál quedó.
unsafe fn apply_glass(hwnd: HWND) -> Glass {
    let attr = |a, v: *const std::ffi::c_void, n: usize| DwmSetWindowAttribute(hwnd, a, v, n as u32).is_ok();
    let on = BOOL(1);
    attr(DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const on).cast(), 4);
    let corner = DWMWCP_ROUND;
    attr(DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const corner).cast(), 4);
    let all = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    if DwmExtendFrameIntoClientArea(hwnd, &raw const all).is_err() {
        return Glass::Solid;
    }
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

/// El desenfoque de la barra de tareas con un tinte ligero (como el mezclador).
unsafe fn accent_acrylic(hwnd: HWND) -> bool {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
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
    // Algo más de tinte que el mezclador: detrás puede haber cualquier cosa y
    // la imagen tiene que leerse bien.
    let tint = (GLASS_TINT * 2) << 24 | (BG & 0xff) << 16 | (BG & 0xff00) | (BG >> 16) & 0xff;
    let mut policy = AccentPolicy { state: ACCENT_ENABLE_ACRYLICBLURBEHIND, flags: 0, color: tint, animation: 0 };
    let mut data = CompositionData {
        attribute: WCA_ACCENT_POLICY,
        data: (&raw mut policy).cast(),
        size: std::mem::size_of::<AccentPolicy>(),
    };
    set(hwnd, &raw mut data).as_bool()
}

/// "Reducir movimiento" de Windows (animaciones de ventanas desactivadas).
unsafe fn reduce_motion() -> bool {
    let mut on = BOOL(1);
    SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
        .is_ok()
        && !on.as_bool()
}

impl Ui {
    unsafe fn new(hwnd: HWND, req: Request) -> Option<Self> {
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            ..Default::default()
        };
        let rt = d2d.CreateDCRenderTarget(&raw const props).ok()?;
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let brush = rt.CreateSolidColorBrush(&rgb(HI), None).ok()?;
        let fmts = fmts(&dw)?;
        let glass = apply_glass(hwnd);
        Some(Self {
            hwnd,
            items: req.items,
            index: req.index,
            on_move: req.on_move,
            origin: req.origin,
            rt,
            brush,
            fmts,
            surface: None,
            glass,
            dpi: GetDpiForWindow(hwnd).max(96),
            gen: 0,
            current: Arc::new(AtomicU64::new(0)),
            inbox: Arc::new(Mutex::new(Vec::new())),
            c: Content::default(),
            host: None,
            stopping: Vec::new(),
            zoom: 1.0,
            pan: (0.0, 0.0),
            drag: None,
            scroll: 0.0,
            hover: None,
            pressed: None,
            tracking: false,
            anim: None,
            shown: false,
            closing: false,
            quit_at: None,
            reduce_motion: reduce_motion(),
            fg_at_open: GetForegroundWindow(),
        })
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn path(&self) -> &Path {
        &self.items[self.index]
    }

    unsafe fn invalidate(&self) {
        let _ = InvalidateRect(Some(self.hwnd), None, false);
    }

    unsafe fn client(&self) -> (f32, f32) {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        let s = self.scale();
        ((cr.right - cr.left) as f32 / s, (cr.bottom - cr.top) as f32 / s)
    }

    /// El área del contenido (DIP): todo menos la barra.
    unsafe fn area(&self) -> (f32, f32, f32, f32) {
        let (w, h) = self.client();
        (0.0, BAR, w, (h - BAR).max(1.0))
    }

    /// Completa la lista de ←/→ si sigue abierta con el elemento de entonces.
    unsafe fn take_list(&mut self) {
        let Some((items, chosen)) = super::take_list() else { return };
        if let Some((items, index)) = merge_list(&self.items, items, &chosen) {
            self.items = items;
            self.index = index;
            self.invalidate();
        }
    }

    /// Otra petición con la ventana ya abierta: cambia la lista.
    fn replace(&mut self, r: Request) {
        self.items = r.items;
        self.index = r.index.min(self.items.len().saturating_sub(1));
        self.on_move = r.on_move;
    }

    /// Empieza a cargar el elemento actual (lo de antes se tira).
    unsafe fn load_current(&mut self) {
        self.gen += 1;
        self.current.store(self.gen, Ordering::Release);
        crate::lock::lock(&self.inbox).clear();
        self.stop_host();
        let _ = KillTimer(Some(self.hwnd), T_GIF);
        self.c = Content::default();
        self.zoom = 1.0;
        self.pan = (0.0, 0.0);
        self.scroll = 0.0;
        render::load(self.path().to_path_buf(), self.max_px(), self.sink());
        self.invalidate();
    }

    fn sink(&self) -> Sink {
        Sink {
            hwnd: self.hwnd.0 as isize,
            msg: WM_QL_LOADED,
            gen: self.gen,
            current: self.current.clone(),
            inbox: self.inbox.clone(),
        }
    }

    /// Lo más grande que puede llegar a verse una imagen (px): el 80 % del
    /// área de trabajo de este monitor.
    unsafe fn max_px(&self) -> (u32, u32) {
        let work = self.work();
        (((work.right - work.left) as f32 * 0.8) as u32, ((work.bottom - work.top) as f32 * 0.8) as u32)
    }

    unsafe fn work(&self) -> RECT {
        let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &raw mut mi).as_bool() {
            mi.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1280, bottom: 720 }
        }
    }

    /// Rectángulo final de la ventana para lo que hay que enseñar.
    unsafe fn target(&self) -> RECT {
        let s = self.scale();
        let dip = |w: f32, h: f32| (w * s, h * s);
        let kind = self.c.meta.as_ref().map(|m| m.kind);
        let content = match (kind, &self.c.meta) {
            (Some(Kind::Image), Some(Meta { dims: Some((w, h)), .. })) => (*w as f32, *h as f32),
            (Some(Kind::Text), _) => dip(900.0, 700.0),
            (Some(Kind::Other), Some(Meta { handler: Some(_), .. })) => dip(880.0, 1000.0),
            (Some(Kind::Other | Kind::Image), _) => dip(720.0, 540.0),
            _ => dip(MIN_W, MIN_H - BAR),
        };
        window_rect(content, BAR * s, (MIN_W * s, MIN_H * s), self.work())
    }

    /// Enseña la ventana (la primera vez, creciendo desde el origen).
    unsafe fn show(&mut self) {
        let _ = KillTimer(Some(self.hwnd), T_SHOW);
        let to = self.target();
        if let Some(a) = &mut self.anim {
            // Llegaron los datos mientras crecía: crece hasta el tamaño bueno.
            if !a.closing {
                a.to = to;
            }
            return;
        }
        if self.shown {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                to.left,
                to.top,
                to.right - to.left,
                to.bottom - to.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            self.after_resize();
            return;
        }
        self.shown = true;
        // Solo crece si hay de dónde (la fila del buscador). Sin origen (el
        // Explorador) sale ya con su tamaño: crecer desde el centro parecía
        // que se abría pequeña y luego se agrandaba.
        match self.origin.filter(|_| !self.reduce_motion) {
            Some(from) => {
                self.set_rect(from);
                self.anim = Some(Anim { from, to, start: Instant::now(), ms: ENTER_MS, closing: false });
                SetTimer(Some(self.hwnd), T_ANIM, 8, None);
            }
            None => self.set_rect(to),
        }
        let _ = ShowWindow(self.hwnd, SW_SHOW);
        bring_to_front(self.hwnd);
        qldbg!("window shown, foreground_is_me={}", GetForegroundWindow() == self.hwnd);
        if GetForegroundWindow() != self.hwnd {
            SetTimer(Some(self.hwnd), T_FG, 250, None);
        }
        if self.anim.is_none() {
            self.after_resize();
        }
    }

    unsafe fn set_rect(&self, r: RECT) {
        let _ = SetWindowPos(
            self.hwnd,
            Some(HWND_TOPMOST),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOACTIVATE,
        );
    }

    /// La ventana tiene su tamaño final: el visor del sistema, si toca.
    unsafe fn after_resize(&mut self) {
        let r = self.host_rect();
        if let Some(h) = &self.host {
            h.set_rect(r);
        } else {
            self.start_host();
        }
        self.invalidate();
    }

    unsafe fn host_rect(&self) -> RECT {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        RECT { top: (BAR * self.scale()).round() as i32, ..cr }
    }

    unsafe fn start_host(&mut self) {
        let Some(Meta { kind: Kind::Other, handler: Some(clsid), .. }) = self.c.meta else { return };
        if self.host.is_some() || self.c.host_failed || self.anim.is_some() || !self.shown || self.closing {
            return;
        }
        let r = self.host_rect();
        self.host = Host::start(clsid, self.path().to_path_buf(), self.hwnd, r, WM_QL_HOST, self.gen);
        if self.host.is_some() {
            hook_keys();
        } else {
            self.c.host_failed = true;
        }
    }

    unsafe fn stop_host(&mut self) {
        if let Some(h) = self.host.take() {
            self.stopping.push(h.stop());
        }
        unhook_keys();
    }

    /// Empieza a cerrar (encogiendo, salvo "reducir movimiento").
    unsafe fn close(&mut self) {
        qldbg!("window.close: already_closing={} fg_is_me={}", self.closing, GetForegroundWindow() == self.hwnd);
        if self.closing {
            return;
        }
        self.closing = true;
        CLOSING.store(true, Ordering::Release);
        self.stop_host();
        self.c.host_ready = false;
        let _ = KillTimer(Some(self.hwnd), T_GIF);
        let _ = KillTimer(Some(self.hwnd), T_FG);
        // Como al abrir: solo encoge si vuelve a algún sitio.
        let origin = self.origin.filter(|_| self.shown && !self.reduce_motion);
        let Some(to) = origin else {
            self.finish_close();
            return;
        };
        let mut from = RECT::default();
        let _ = GetWindowRect(self.hwnd, &raw mut from);
        self.anim = Some(Anim { from, to, start: Instant::now(), ms: EXIT_MS, closing: true });
        SetTimer(Some(self.hwnd), T_ANIM, 8, None);
    }

    /// Esconde la ventana y la destruye cuando los visores la sueltan.
    unsafe fn finish_close(&mut self) {
        qldbg!("window.finish_close");
        let _ = ShowWindow(self.hwnd, SW_HIDE);
        self.quit_at = Some(Instant::now());
        SetTimer(Some(self.hwnd), T_QUIT, 10, None);
    }

    unsafe fn tick_anim(&mut self) {
        let Some(a) = &self.anim else {
            let _ = KillTimer(Some(self.hwnd), T_ANIM);
            return;
        };
        let t = a.start.elapsed().as_secs_f32() * 1000.0 / a.ms;
        let closing = a.closing;
        let k = if closing { t.clamp(0.0, 1.0).powi(2) } else { ease_out(t) };
        self.set_rect(lerp_rect(a.from, a.to, k));
        if t < 1.0 {
            return;
        }
        let _ = KillTimer(Some(self.hwnd), T_ANIM);
        self.anim = None;
        if closing {
            self.finish_close();
        } else {
            self.after_resize();
        }
    }

    /// ←/→: otro elemento de la lista.
    unsafe fn go(&mut self, delta: isize) {
        let Some(i) = step(self.index, self.items.len(), delta) else { return };
        self.index = i;
        if let Some(f) = &self.on_move {
            f(i);
        }
        self.load_current();
    }

    /// Lo que llegó de los hilos de carga.
    unsafe fn take_loaded(&mut self) {
        let got: Vec<(u64, Loaded)> = std::mem::take(&mut *crate::lock::lock(&self.inbox));
        for (gen, l) in got {
            if gen != self.gen {
                continue;
            }
            match l {
                Loaded::Meta(m) => {
                    self.c.meta = Some(m);
                    self.show();
                }
                Loaded::Image { frames, full } => {
                    self.c.full = full;
                    self.c.frames = frames;
                    self.c.frame = 0;
                    self.c.bmp = None;
                    self.set_frame(0);
                    if self.c.frames.len() > 1 {
                        SetTimer(Some(self.hwnd), T_GIF, self.c.frames[0].delay_ms.max(20), None);
                    } else if let Some(f) = self.c.frames.first_mut() {
                        // Ya está en el mapa de bits: los píxeles de CPU sobran
                        // (de `Frame` solo se siguen usando `w` y `h`).
                        f.px = Vec::new();
                    }
                }
                Loaded::Text { lines, truncated } => {
                    self.c.lines = lines;
                    self.c.truncated = truncated;
                }
                Loaded::Folder { count, more, bytes } => self.c.folder = Some((count, more, bytes)),
                Loaded::Thumb(f) => self.c.thumb = self.bitmap(&f).map(|b| (b, (f.w, f.h))),
                Loaded::Error(e) => {
                    self.c.error = Some(e);
                    if !self.shown {
                        self.show();
                    }
                }
            }
        }
        self.invalidate();
    }

    /// Pasa al fotograma `i` (copiando sus píxeles al mapa de bits, que se
    /// reutiliza si mide lo mismo).
    unsafe fn set_frame(&mut self, i: usize) {
        let Some(f) = self.c.frames.get(i) else { return };
        self.c.frame = i;
        let same = self.c.bmp.as_ref().is_some_and(|b| {
            let s = b.GetPixelSize();
            s.width == f.w && s.height == f.h
        });
        if same {
            if let Some(b) = &self.c.bmp {
                let _ = b.CopyFromMemory(None, f.px.as_ptr().cast(), f.w * 4);
            }
        } else {
            self.c.bmp = self.bitmap(f);
        }
    }

    unsafe fn bitmap(&self, f: &Frame) -> Option<ID2D1Bitmap> {
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        self.rt
            .CreateBitmap(D2D_SIZE_U { width: f.w, height: f.h }, Some(f.px.as_ptr().cast()), f.w * 4, &raw const props)
            .ok()
    }

    // -- Zoom ---------------------------------------------------------------------

    /// Tamaño de la imagen en DIP a "100 %" (un px de la imagen, un px de pantalla).
    fn image_dip(&self) -> Option<(f32, f32)> {
        let s = self.scale();
        let dims = self.c.meta.as_ref().and_then(|m| m.dims);
        let (w, h) = match (dims, self.c.frames.first()) {
            (Some(d), _) => d,
            (None, Some(f)) => (f.w, f.h),
            _ => return None,
        };
        Some((w as f32 / s, h as f32 / s))
    }

    /// Dónde se pinta la imagen ahora (DIP).
    unsafe fn image_rect(&self) -> Option<D2D_RECT_F> {
        let img = self.image_dip()?;
        let a = self.area();
        let (_, _, fw, fh) = fit_in(img, a, false);
        let (w, h) = (fw * self.zoom, fh * self.zoom);
        let (cx, cy) = (a.0 + a.2 / 2.0 + self.pan.0, a.1 + a.3 / 2.0 + self.pan.1);
        Some(rect(cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0))
    }

    /// Zoom para ver la imagen a 100 % (al menos x2 si ya cabe entera).
    unsafe fn zoom_100(&self) -> f32 {
        let Some(img) = self.image_dip() else { return 1.0 };
        let (_, _, fw, _) = fit_in(img, self.area(), false);
        let z = img.0 / fw.max(1.0);
        if z < 1.05 {
            2.0
        } else {
            z
        }
    }

    /// Cambia el zoom dejando quieto el punto `at` (DIP).
    unsafe fn zoom_to(&mut self, z: f32, at: (f32, f32)) {
        if self.c.bmp.is_none() {
            return;
        }
        let z = z.clamp(1.0, (self.zoom_100() * 4.0).max(4.0));
        let a = self.area();
        let (cx, cy) = (a.0 + a.2 / 2.0, a.1 + a.3 / 2.0);
        let k = z / self.zoom;
        self.pan = (at.0 - cx - (at.0 - cx - self.pan.0) * k, at.1 - cy - (at.1 - cy - self.pan.1) * k);
        self.zoom = z;
        self.clamp_pan();
        self.want_full();
        self.invalidate();
    }

    /// Que la imagen no se salga más de lo que sobra.
    unsafe fn clamp_pan(&mut self) {
        let Some(img) = self.image_dip() else { return };
        let a = self.area();
        let (_, _, fw, fh) = fit_in(img, a, false);
        let (mx, my) = (((fw * self.zoom - a.2) / 2.0).max(0.0), ((fh * self.zoom - a.3) / 2.0).max(0.0));
        self.pan = (self.pan.0.clamp(-mx, mx), self.pan.1.clamp(-my, my));
    }

    /// Ampliada más allá de lo decodificado: se pide a tamaño real.
    unsafe fn want_full(&mut self) {
        if self.c.full || self.c.full_asked || self.c.frames.len() != 1 {
            return;
        }
        let (Some(r), Some(f)) = (self.image_rect(), self.c.frames.first()) else { return };
        if (r.right - r.left) * self.scale() > f.w as f32 * 1.05 {
            self.c.full_asked = true;
            render::load_full(self.path().to_path_buf(), self.sink());
        }
    }

    // -- Acciones -------------------------------------------------------------------

    /// Abre el archivo con su app (en otro hilo: puede tardar) y cierra.
    unsafe fn open_file(&mut self) {
        let p = self.path().to_path_buf();
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = std::thread::Builder::new().name("rg-quicklook-open".into()).spawn(move || {
            // SAFETY: COM y Shell de este hilo, con una ruta propia.
            unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
                ShellExecuteW(None, w!("open"), &HSTRING::from(p.as_path()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                if com {
                    CoUninitialize();
                }
            }
        });
        self.close();
    }

    /// Abre su carpeta en el Explorador, con el archivo seleccionado.
    unsafe fn reveal(&mut self) {
        let p = self.path().to_path_buf();
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = std::thread::Builder::new().name("rg-quicklook-open".into()).spawn(move || {
            // SAFETY: COM y Shell de este hilo; el PIDL se libera aquí.
            unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
                let mut pidl = std::ptr::null_mut();
                if SHParseDisplayName(&HSTRING::from(p.as_path()), None, &raw mut pidl, 0, None).is_ok() {
                    let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
                    CoTaskMemFree(Some(pidl as *const _));
                }
                if com {
                    CoUninitialize();
                }
            }
        });
        self.close();
    }

    unsafe fn key(&mut self, vk: u16) {
        let ctrl = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
        let page = (self.area().3 / LINE_H).floor().max(1.0);
        match vk {
            v if v == VK_SPACE.0 || v == VK_ESCAPE.0 => self.close(),
            v if v == VK_RETURN.0 => self.open_file(),
            v if v == VK_LEFT.0 || v == VK_UP.0 => self.go(-1),
            v if v == VK_RIGHT.0 || v == VK_DOWN.0 => self.go(1),
            v if ctrl && (v == VK_OEM_PLUS.0 || v == VK_ADD.0) => self.zoom_center(1.25),
            v if ctrl && (v == VK_OEM_MINUS.0 || v == VK_SUBTRACT.0) => self.zoom_center(0.8),
            v if ctrl && v == u16::from(b'0') => self.zoom_center(0.0),
            v if v == VK_PRIOR.0 => self.scroll_by(-page),
            v if v == VK_NEXT.0 => self.scroll_by(page),
            v if v == VK_HOME.0 => self.scroll_by(-f32::MAX / 2.0),
            v if v == VK_END.0 => self.scroll_by(f32::MAX / 2.0),
            _ => {}
        }
    }

    unsafe fn zoom_center(&mut self, k: f32) {
        let a = self.area();
        self.zoom_to(self.zoom * k, (a.0 + a.2 / 2.0, a.1 + a.3 / 2.0));
    }

    unsafe fn scroll_by(&mut self, lines: f32) {
        let visible = (self.area().3 - PAD * 2.0) / LINE_H;
        let max = (self.c.lines.len() as f32 + 2.0 - visible).max(0.0);
        self.scroll = (self.scroll + lines).clamp(0.0, max).floor();
        self.invalidate();
    }

    fn dip(&self, lp: LPARAM) -> (f32, f32) {
        let s = self.scale();
        (f32::from(lp.0 as u16 as i16) / s, f32::from((lp.0 >> 16) as u16 as i16) / s)
    }

    /// Botones de la barra (DIP).
    unsafe fn button_rect(&self, b: Btn) -> D2D_RECT_F {
        let (w, _) = self.client();
        let (t, bt) = ((BAR - BTN_H) / 2.0, f32::midpoint(BAR, BTN_H));
        let r_reveal = rect(w - PAD - BTN_REVEAL_W, t, w - PAD, bt);
        match b {
            Btn::Reveal => r_reveal,
            Btn::Open => rect(r_reveal.left - BTN_GAP - BTN_OPEN_W, t, r_reveal.left - BTN_GAP, bt),
        }
    }

    unsafe fn hit(&self, x: f32, y: f32) -> Option<Btn> {
        [Btn::Open, Btn::Reveal].into_iter().find(|&b| {
            let r = self.button_rect(b);
            x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
        })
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
            WM_CLOSE => self.close(),
            WM_ACTIVATE => {
                qldbg!("window WM_ACTIVATE {} other={:?}", wp.0 & 0xffff, lp.0);
                if u32::from(wp.0 as u16) == WA_INACTIVE {
                    // Como en Mac: al pasar a otra ventana, se va.
                    self.close();
                } else {
                    let _ = KillTimer(Some(self.hwnd), T_FG);
                }
            }
            WM_TIMER => match wp.0 {
                T_ANIM => self.tick_anim(),
                T_SHOW => self.show(),
                T_GIF => {
                    let n = self.c.frames.len();
                    if n > 1 {
                        self.set_frame((self.c.frame + 1) % n);
                        let d = self.c.frames[self.c.frame].delay_ms.max(20);
                        SetTimer(Some(self.hwnd), T_GIF, d, None);
                        self.invalidate();
                    }
                }
                T_FG => {
                    // Windows no la dejó pasar al frente: se va cuando pase otra.
                    let fg = GetForegroundWindow();
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(fg, Some(&raw mut pid));
                    if fg != self.fg_at_open && pid != std::process::id() {
                        qldbg!("window T_FG: fg moved elsewhere -> close");
                        self.close();
                    }
                }
                T_QUIT => {
                    self.stopping.retain(|d| !d.load(Ordering::Acquire));
                    let waited = self.quit_at.is_none_or(|t| t.elapsed().as_millis() > 500);
                    if self.stopping.is_empty() || waited {
                        let _ = KillTimer(Some(self.hwnd), T_QUIT);
                        let _ = DestroyWindow(self.hwnd);
                    }
                }
                _ => {}
            },
            WM_QL_REPLACE => {
                // Cerrándose, la petición se queda en `PENDING`: al terminar esta
                // ventana, el hilo abre otra con ella.
                if !self.closing {
                    if let Some(r) = super::take_pending() {
                        self.replace(r);
                        self.load_current();
                    }
                }
            }
            WM_QL_LIST => {
                if !self.closing {
                    self.take_list();
                }
            }
            WM_QL_LOADED => self.take_loaded(),
            WM_QL_HOST => {
                if wp.0 as u64 == self.gen && self.host.is_some() {
                    if lp.0 == 1 {
                        self.c.host_ready = true;
                        // El visor puede haberse quedado el foco: las teclas, a Quick Look.
                        let _ = SetFocus(Some(self.hwnd));
                    } else {
                        self.c.host_failed = true;
                        self.stop_host();
                    }
                    self.invalidate();
                }
            }
            WM_SIZE => {
                if let Some(h) = &self.host {
                    h.set_rect(self.host_rect());
                }
                self.clamp_pan();
                self.invalidate();
            }
            WM_DPICHANGED => {
                self.dpi = u32::from((wp.0 >> 16) as u16).max(96);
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
                // El `WM_SIZE` de ese `SetWindowPos` llega con `UI` ocupado: aquí.
                if let Some(h) = &self.host {
                    h.set_rect(self.host_rect());
                }
                self.clamp_pan();
                self.invalidate();
            }
            WM_NCHITTEST => {
                // La barra mueve la ventana (salvo los botones).
                let mut p = POINT { x: i32::from(lp.0 as u16 as i16), y: i32::from((lp.0 >> 16) as u16 as i16) };
                let _ = ScreenToClient(self.hwnd, &raw mut p);
                let s = self.scale();
                let (x, y) = (p.x as f32 / s, p.y as f32 / s);
                if (0.0..BAR).contains(&y) && self.hit(x, y).is_none() {
                    return Some(LRESULT(HTCAPTION as isize));
                }
                return None;
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_QL_KEY => {
                // La autorrepetición de Espacio/Esc/Enter (tecla aún pulsada
                // de lo que abrió Quick Look) no lo cierra.
                let repeat = (lp.0 >> 30) & 1 == 1;
                let vk = wp.0 as u16;
                qldbg!("window key msg={m:#x} vk={vk:#x} repeat={repeat}");
                if !(repeat && [VK_SPACE.0, VK_ESCAPE.0, VK_RETURN.0].contains(&vk)) {
                    self.key(vk);
                }
            }
            WM_MOUSEMOVE => {
                let (x, y) = self.dip(lp);
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    self.tracking = TrackMouseEvent(&raw mut tme).is_ok();
                }
                if let Some((start, pan)) = self.drag {
                    self.pan = (pan.0 + x - start.0, pan.1 + y - start.1);
                    self.clamp_pan();
                    self.invalidate();
                } else {
                    let h = self.hit(x, y);
                    if h != self.hover {
                        self.hover = h;
                        self.invalidate();
                    }
                }
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.hover = None;
                self.invalidate();
            }
            WM_LBUTTONDOWN => {
                let (x, y) = self.dip(lp);
                if let Some(b) = self.hit(x, y) {
                    self.pressed = Some(b);
                } else if y >= BAR && self.zoom > 1.0 {
                    self.drag = Some(((x, y), self.pan));
                    SetCapture(self.hwnd);
                }
                self.invalidate();
            }
            WM_LBUTTONUP => {
                let (x, y) = self.dip(lp);
                if self.drag.take().is_some() {
                    let _ = ReleaseCapture();
                }
                if let Some(p) = self.pressed.take() {
                    if self.hit(x, y) == Some(p) {
                        match p {
                            Btn::Open => self.open_file(),
                            Btn::Reveal => self.reveal(),
                        }
                    }
                }
                self.invalidate();
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = self.dip(lp);
                if y >= BAR {
                    // Doble clic: encajada <-> 100 %.
                    if self.zoom > 1.0 {
                        self.zoom = 1.0;
                        self.pan = (0.0, 0.0);
                        self.invalidate();
                    } else {
                        self.zoom_to(self.zoom_100(), (x, y));
                    }
                }
            }
            WM_CAPTURECHANGED => self.drag = None,
            WM_MOUSEWHEEL => {
                let notches = f32::from((wp.0 >> 16) as u16 as i16) / 120.0;
                let mut p = POINT { x: i32::from(lp.0 as u16 as i16), y: i32::from((lp.0 >> 16) as u16 as i16) };
                let _ = ScreenToClient(self.hwnd, &raw mut p);
                let s = self.scale();
                if self.c.lines.is_empty() {
                    self.zoom_to(self.zoom * 1.2f32.powf(notches), (p.x as f32 / s, p.y as f32 / s));
                } else {
                    self.scroll_by(-notches * 3.0);
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    // -- Pintado --------------------------------------------------------------------

    unsafe fn paint(&mut self, dc: HDC) {
        let mut cr = RECT::default();
        let _ = GetClientRect(self.hwnd, &raw mut cr);
        let (w, h) = (cr.right - cr.left, cr.bottom - cr.top);
        if w <= 0 || h <= 0 {
            return;
        }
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
        self.rt.SetTransform(&Matrix3x2::identity());
        self.rt.Clear(Some(&match self.glass {
            Glass::Backdrop => rgba(BG, 0.45),
            Glass::Accent => rgba(BG, 0.0),
            Glass::Solid => rgb(BG),
        }));
        self.paint_bar();
        let a = self.area();
        let clip = rect(a.0, a.1, a.0 + a.2, a.1 + a.3);
        self.rt.PushAxisAlignedClip(&raw const clip, D2D1_ANTIALIAS_MODE_ALIASED);
        self.paint_content();
        self.rt.PopAxisAlignedClip();
        let _ = self.rt.EndDraw(None, None);
        let _ = BitBlt(dc, 0, 0, w, h, Some(surf.dc), 0, 0, SRCCOPY);
    }

    unsafe fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        self.brush.SetColor(&raw const c);
        &self.brush
    }

    unsafe fn text(&self, s: &str, fmt: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F) {
        let wide: Vec<u16> = s.encode_utf16().collect();
        self.text_w(&wide, fmt, r, c);
    }

    unsafe fn text_w(&self, s: &[u16], fmt: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F) {
        self.rt.DrawText(s, fmt, &raw const r, self.color(c), D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }

    fn details(&self) -> String {
        let mut parts = Vec::new();
        if let Some(m) = &self.c.meta {
            if let Some((w, h)) = m.dims {
                parts.push(format!("{w} \u{d7} {h}"));
            }
            if m.kind != Kind::Folder {
                parts.push(render::fmt_size(m.bytes));
            }
            if let Some(d) = &m.modified {
                parts.push(d.clone());
            }
        }
        if self.items.len() > 1 {
            parts.push(format!("{} of {}", self.index + 1, self.items.len()));
        }
        parts.join("  \u{b7}  ")
    }

    unsafe fn paint_bar(&self) {
        let (w, _) = self.client();
        let name = self.path().file_name().map_or_else(|| self.path().to_string_lossy(), |n| n.to_string_lossy());
        let right = self.button_rect(Btn::Open).left - PAD;
        self.text(&name, &self.fmts.title, rect(PAD, 7.0, right, 26.0), rgb(HI));
        self.text(&self.details(), &self.fmts.meta, rect(PAD, 27.0, right, 42.0), rgb(LO));
        for (b, label) in [(Btn::Open, "Open"), (Btn::Reveal, "Show in folder")] {
            let r = self.button_rect(b);
            let a = match (self.pressed == Some(b), self.hover == Some(b)) {
                (true, _) => 0.20,
                (_, true) => 0.14,
                _ => 0.08,
            };
            let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: BTN_H / 2.0, radiusY: BTN_H / 2.0 };
            self.rt.FillRoundedRectangle(&raw const rr, self.color(rgba(WHITE, a)));
            self.text(label, &self.fmts.button, r, rgb(HI));
        }
        // Una línea muy suave separa la barra del contenido.
        self.rt.FillRectangle(&rect(0.0, BAR - 1.0, w, BAR), self.color(rgba(WHITE, 0.06)));
    }

    unsafe fn paint_content(&self) {
        let a = self.area();
        let full = rect(a.0, a.1, a.0 + a.2, a.1 + a.3);
        if let Some(e) = &self.c.error {
            self.text(e, &self.fmts.msg, full, rgb(MID));
            return;
        }
        let kind = self.c.meta.as_ref().map(|m| m.kind);
        match kind {
            Some(Kind::Image) if self.c.bmp.is_some() => self.paint_image(),
            Some(Kind::Text) if !self.c.lines.is_empty() => self.paint_text(),
            Some(Kind::Text) => {}
            Some(Kind::Folder) => self.paint_folder(),
            Some(Kind::Other | Kind::Image) => {
                if self.c.host_ready {
                    return;
                }
                self.paint_thumb(full);
                let has_handler = self.c.meta.as_ref().is_some_and(|m| m.handler.is_some());
                let note = if has_handler && !self.c.host_failed {
                    "Loading preview\u{2026}"
                } else {
                    "No preview available"
                };
                if self.c.thumb.is_none() || !has_handler || self.c.host_failed {
                    let r = rect(a.0, a.1 + a.3 - 40.0, a.0 + a.2, a.1 + a.3 - 12.0);
                    self.text(note, &self.fmts.note, r, rgb(LO));
                }
            }
            None => self.text("Loading\u{2026}", &self.fmts.msg, full, rgb(LO)),
        }
    }

    unsafe fn paint_image(&self) {
        let (Some(b), Some(r)) = (&self.c.bmp, self.image_rect()) else { return };
        // Muy ampliada se ven los píxeles, como en cualquier visor.
        let px = b.GetPixelSize().width.max(1) as f32;
        let mode = if (r.right - r.left) * self.scale() / px >= 3.0 {
            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
        };
        self.rt.DrawBitmap(b, Some(&raw const r), 1.0, mode, None);
    }

    /// Miniatura del Shell centrada (sin ampliarla más de su tamaño).
    unsafe fn paint_thumb(&self, bx: D2D_RECT_F) {
        let Some((b, (w, h))) = &self.c.thumb else { return };
        let s = self.scale();
        let m = 24.0;
        let (x, y, dw, dh) = fit_in(
            (*w as f32 / s, *h as f32 / s),
            (bx.left + m, bx.top + m, bx.right - bx.left - 2.0 * m, bx.bottom - bx.top - 2.0 * m - 32.0),
            false,
        );
        let r = rect(x, y, x + dw, y + dh);
        self.rt.DrawBitmap(b, Some(&raw const r), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
    }

    unsafe fn paint_folder(&self) {
        let a = self.area();
        let icon = rect(a.0, a.1, a.0 + a.2, a.1 + a.3 - 48.0);
        self.paint_thumb(icon);
        let line = match self.c.folder {
            Some((n, more, bytes)) => {
                let items = if more {
                    format!("{n}+ items")
                } else if n == 1 {
                    "1 item".to_string()
                } else {
                    format!("{n} items")
                };
                if bytes > 0 {
                    format!("{items}  \u{b7}  {}", render::fmt_size(bytes))
                } else {
                    items
                }
            }
            None => "Counting\u{2026}".to_string(),
        };
        let r = rect(a.0, a.1 + a.3 - 56.0, a.0 + a.2, a.1 + a.3 - 20.0);
        self.text(&line, &self.fmts.msg, r, rgb(MID));
    }

    unsafe fn paint_text(&self) {
        let a = self.area();
        self.rt.FillRectangle(&rect(a.0, a.1, a.0 + a.2, a.1 + a.3), self.color(rgba(BG, 0.55)));
        let first = self.scroll as usize;
        let rows = ((a.3 - PAD * 2.0) / LINE_H).ceil() as usize + 1;
        let mut y = a.1 + PAD;
        for line in self.c.lines.iter().skip(first).take(rows) {
            let r = rect(a.0 + PAD, y, a.0 + a.2 - PAD, y + LINE_H);
            self.text_w(line, &self.fmts.mono, r, rgb(HI));
            y += LINE_H;
        }
        let end = first + rows >= self.c.lines.len();
        if self.c.truncated && end && y + LINE_H <= a.1 + a.3 {
            let r = rect(a.0 + PAD, y + 4.0, a.0 + a.2 - PAD, y + 4.0 + LINE_H);
            self.text("Showing the first 256 KB", &self.fmts.meta, r, rgb(LO));
        }
    }
}

/// La pasa al frente aunque la pida otro proceso (Espacio en el Explorador):
/// enganchada un momento a la entrada de la ventana de delante, Windows deja.
unsafe fn bring_to_front(hwnd: HWND) {
    let fg = GetForegroundWindow();
    let me = GetCurrentThreadId();
    let other = GetWindowThreadProcessId(fg, None);
    let attached = other != 0 && other != me && AttachThreadInput(me, other, true).as_bool();
    let _ = SetForegroundWindow(hwnd);
    let _ = BringWindowToTop(hwnd);
    let _ = SetFocus(Some(hwnd));
    if attached {
        let _ = AttachThreadInput(me, other, false);
    }
}

// -- Teclas con el visor del sistema enfocado ----------------------------------------

/// Gancho de teclado de este hilo mientras hay un visor: si el foco está en
/// él (otra ventana, de otro proceso), Espacio, Esc y ←/→ siguen siendo de
/// Quick Look.
static KEY_HOOK: AtomicIsize = AtomicIsize::new(0);

unsafe fn hook_keys() {
    if KEY_HOOK.load(Ordering::Acquire) != 0 {
        return;
    }
    let hmod = GetModuleHandleW(None).ok().map(Into::into);
    if let Ok(h) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), hmod, 0) {
        KEY_HOOK.store(h.0 as isize, Ordering::Release);
    }
}

fn unhook_keys() {
    HELD.store(0, Ordering::Release);
    let h = KEY_HOOK.swap(0, Ordering::AcqRel);
    if h != 0 {
        // SAFETY: el gancho lo puso este hilo.
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(h as _));
        }
    }
}

/// Tecla de Quick Look que el gancho está tragando (para no repetirla).
static HELD: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let msg = wp.0 as u32;
    if code >= 0 && (msg == WM_KEYUP || msg == WM_SYSKEYUP) {
        // SAFETY: con `WH_KEYBOARD_LL`, `lp` apunta a un `KBDLLHOOKSTRUCT`.
        let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if HELD.compare_exchange(kb.vkCode, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return LRESULT(1);
        }
    }
    if code >= 0 && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) {
        // SAFETY: con `WH_KEYBOARD_LL`, `lp` apunta a un `KBDLLHOOKSTRUCT`.
        let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode as u16;
        // Repetición de Espacio/Esc ya tragados: nada (no cierra dos veces).
        if HELD.load(Ordering::Acquire) == kb.vkCode && (vk == VK_SPACE.0 || vk == VK_ESCAPE.0) {
            return LRESULT(1);
        }
        let ours = [VK_SPACE.0, VK_ESCAPE.0, VK_LEFT.0, VK_RIGHT.0].contains(&vk);
        let hwnd = HWND(HWND_OPEN.load(Ordering::Acquire) as _);
        if ours && (kb.flags.0 & LLKHF_INJECTED.0) == 0 && !hwnd.is_invalid() && GetForegroundWindow() == hwnd {
            let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            let focus_elsewhere = GetGUIThreadInfo(GetWindowThreadProcessId(hwnd, None), &raw mut gti).is_ok()
                && !gti.hwndFocus.is_invalid()
                && gti.hwndFocus != hwnd;
            if focus_elsewhere {
                HELD.store(kb.vkCode, Ordering::Release);
                let _ = PostMessageW(Some(hwnd), WM_QL_KEY, WPARAM(usize::from(vk)), LPARAM(0));
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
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
            biHeight: -h,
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
    let has = |name: &str| {
        let (mut i, mut ok) = (0u32, BOOL(0));
        coll.as_ref().is_some_and(|c| c.FindFamilyName(&HSTRING::from(name), &raw mut i, &raw mut ok).is_ok() && ok.as_bool())
    };
    let ui = if has("Segoe UI Variable Text") { "Segoe UI Variable Text" } else { "Segoe UI" };
    let mono = if has("Cascadia Mono") { "Cascadia Mono" } else { "Consolas" };
    let f = |family: &str, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT, wrap: bool| {
        let fmt = dw
            .CreateTextFormat(
                &HSTRING::from(family),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(if wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP });
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(if wrap { DWRITE_PARAGRAPH_ALIGNMENT_CENTER } else { DWRITE_PARAGRAPH_ALIGNMENT_NEAR });
        if !wrap {
            if let Ok(sign) = dw.CreateEllipsisTrimmingSign(&fmt) {
                let trim =
                    DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                let _ = fmt.SetTrimming(&raw const trim, &sign);
            }
        }
        Some(fmt)
    };
    let (l, c) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_CENTER);
    let button = f(ui, 12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, c, false)?;
    let _ = button.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    Some(Fmts {
        title: f(ui, 13.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, l, false)?,
        meta: f(ui, 11.0, DWRITE_FONT_WEIGHT_NORMAL, l, false)?,
        note: f(ui, 11.0, DWRITE_FONT_WEIGHT_NORMAL, c, false)?,
        button,
        msg: f(ui, 14.0, DWRITE_FONT_WEIGHT_NORMAL, c, true)?,
        mono: f(mono, 12.5, DWRITE_FONT_WEIGHT_NORMAL, l, false)?,
    })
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

    /// Abre Quick Look de verdad con lo que se pase en `MUSICRG_QL` (rutas
    /// separadas por `;`) y espera a que se cierre.
    #[test]
    #[ignore = "abre una ventana y espera a que se cierre"]
    fn open_and_wait() {
        let items: Vec<PathBuf> =
            std::env::var("MUSICRG_QL").unwrap_or_default().split(';').filter(|s| !s.is_empty()).map(PathBuf::from).collect();
        if items.is_empty() {
            return;
        }
        super::super::open(items, 0, None, Some(Box::new(|i| eprintln!("on_move({i})"))));
        std::thread::sleep(std::time::Duration::from_millis(300));
        while super::super::is_open() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}
