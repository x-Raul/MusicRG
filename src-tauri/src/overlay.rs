//! Ventanas nativas fuera de la app:
//! - Widget "sonando ahora" encima de la barra de tareas (carátula, título,
//!   artista y barras que siguen el audio real). Muestra MusicRG y, si
//!   MusicRG no está sonando, lo que suene en otra app (ver media.rs).
//! - Aviso de Bloq Mayús activado / desactivado.
//!
//! Todo vive en un hilo propio con su bucle de mensajes Win32 y Direct2D por
//! software sobre ventanas *layered*: sin otro WebView, sin GPU y sin
//! temporizadores cuando no hay nada en pantalla. Con la música en pausa este
//! hilo está dormido; solo despierta con un mensaje (canción nueva, tecla).
//!
//! Sobre `unsafe`: las `unsafe fn` de este módulo envuelven Win32, Direct2D y
//! DirectWrite. Su única condición es la misma para todas: llamarlas desde el
//! hilo `rg-overlay` (COM iniciado allí), con los handles y objetos COM que
//! posee `State`, que viven tanto como el bucle de mensajes.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_CAPITAL, VK_CONTROL,
};
use windows::Win32::UI::Input::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::art;
use crate::audio::{Capture, Levels, Source, BANDS};
use crate::lock::lock;
use crate::media;
use crate::settings::{Accent, WidgetStyle};

#[derive(Clone, Default, PartialEq, Debug)]
pub struct NowPlaying {
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub art: String,
    /// Posición en la canción (s) en el momento del aviso.
    pub pos: f64,
    /// Duración (s); 0 si no se sabe (sin barra de progreso).
    pub dur: f64,
}

/// Lo que pide un clic en el widget.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Abrir MusicRG (clic en la carátula o el texto).
    Open,
    Toggle,
    Next,
    /// Ctrl + rueda cambió el estilo del widget: hay que guardarlo y avisar
    /// a la bandeja, a los ajustes y a la página.
    Style(WidgetStyle),
}

enum Cmd {
    Now(NowPlaying),
    External(NowPlaying),
    Others(bool),
    Widget(bool),
    Caps(bool),
    /// Barras del ecualizador apoyadas abajo en vez de centradas.
    Flat(bool),
    Art(String, Vec<u8>, u32),
    Style(WidgetStyle),
    Accent,
    /// Volumen de Windows tras girar la rueda (0-1), para enseñarlo.
    Volume(f32),
    #[cfg(debug_assertions)]
    DemoOsd(bool),
}

struct Shared {
    widget: AtomicIsize,
    inbox: Mutex<Vec<Cmd>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
const WM_RG: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Ctrl + rueda sobre el widget (lo manda el hook de ratón); `wparam`, el giro.
const WM_RG_WHEEL: u32 = WM_APP + 2;
/// Un "clic" de la rueda.
const WHEEL_STEP: i32 = 120;
const T_FRAME: usize = 1;
const T_OSD: usize = 2;
const T_CAPS: usize = 3;
/// Cuánto espera en pausa antes de esconderse (al cambiar de canción Apple
/// pasa por "pausa" un instante; así no parpadea).
const HIDE_DELAY: Duration = Duration::from_millis(900);

/// Mando a distancia del hilo de las ventanas. Se puede usar desde cualquier hilo.
pub struct Overlay;

// Los métodos piden `&self` a propósito: tener un `Overlay` demuestra que el
// hilo se lanzó (`spawn`), aunque el estado viva en `SHARED`.
#[allow(clippy::unused_self)]
impl Overlay {
    pub fn spawn(widget: bool, caps: bool, others: bool, on_click: impl Fn(Action) + Send + 'static) -> Self {
        let _ = SHARED.set(Shared { widget: AtomicIsize::new(0), inbox: Mutex::new(Vec::new()) });
        let _ = std::thread::Builder::new()
            .name("rg-overlay".into())
            // SAFETY: este hilo nuevo es el hilo `rg-overlay`; `thread_main`
            // inicia COM en él y no sale de él.
            .spawn(move || unsafe { thread_main(widget, caps, others, Box::new(on_click)) });
        Overlay
    }
    pub fn now_playing(&self, np: NowPlaying) {
        post(Cmd::Now(np));
    }
    pub fn set_widget(&self, on: bool) {
        post(Cmd::Widget(on));
    }
    pub fn set_caps(&self, on: bool) {
        post(Cmd::Caps(on));
    }
    /// Barras apoyadas en una línea de base (como un ecualizador) en vez de
    /// crecer desde el centro.
    pub fn set_flat(&self, on: bool) {
        post(Cmd::Flat(on));
    }
    /// Cambió el acento (`Accent::activate`): el widget lo relee.
    pub fn accent_changed(&self) {
        post(Cmd::Accent);
    }
    /// Estilo del widget: clásico (acento y barras), dinámico u
    /// Pro (colores de la carátula y progreso animado).
    pub fn set_style(&self, style: WidgetStyle) {
        post(Cmd::Style(style));
    }
    /// Mostrar también lo que suena en otras apps cuando MusicRG está parada.
    pub fn set_others(&self, on: bool) {
        post(Cmd::Others(on));
    }
    /// Solo en desarrollo: muestra el aviso de Bloq Mayús sin tocar la tecla.
    #[cfg(debug_assertions)]
    pub fn demo_osd(&self, on: bool) {
        post(Cmd::DemoOsd(on));
    }
}

/// Lo que suena fuera de MusicRG (lo llama el hilo de media.rs).
pub fn external(np: NowPlaying) {
    post(Cmd::External(np));
}

fn post(cmd: Cmd) {
    let Some(sh) = SHARED.get() else { return };
    lock(&sh.inbox).push(cmd);
    let h = sh.widget.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: `PostMessageW` admite cualquier handle (si la ventana ya no
        // existe, solo falla) y no lleva punteros en los parámetros.
        let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_RG, WPARAM(0), LPARAM(0)) };
    }
}

/// Lo que hace MusicRG con un clic en el widget (abrir, botones).
type OnClick = Box<dyn Fn(Action)>;

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static ON_CLICK: RefCell<Option<OnClick>> = const { RefCell::new(None) };
}

/// # Safety
/// Solo desde el hilo propio que lanza `Overlay::spawn`.
unsafe fn thread_main(widget_on: bool, caps_on: bool, others_on: bool, on_click: Box<dyn Fn(Action) + Send>) {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let Ok(hinst) = GetModuleHandleW(None) else { return };
    let class = w!("MusicRGOverlay");
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        lpszClassName: class,
        hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
        ..Default::default()
    });
    let ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
    let make = |ex, title: PCWSTR| {
        CreateWindowExW(ex, class, title, WS_POPUP, 0, 0, 1, 1, None, None, Some(hinst.into()), None)
    };
    let (Ok(wh), Ok(oh)) =
        (make(ex, w!("RG Tools - now playing")), make(ex | WS_EX_TRANSPARENT, w!("RG Tools - Caps Lock")))
    else {
        return;
    };
    let Some(gfx) = Gfx::new() else { return };
    let (Some(widget), Some(osd)) = (Widget::new(wh, &gfx), Osd::new(oh, &gfx)) else { return };
    ON_CLICK.with(|c| *c.borrow_mut() = Some(on_click));
    let mut st = State {
        widget,
        osd,
        gfx,
        capture: Capture::default(),
        theme: Theme::read(),
        widget_on,
        caps_on: false,
        others_on,
        own: NowPlaying::default(),
        ext: NowPlaying::default(),
        source: Source::MusicRG,
    };
    st.set_caps(caps_on);
    STATE.with(|s| *s.borrow_mut() = Some(st));
    if let Some(sh) = SHARED.get() {
        sh.widget.store(wh.0 as isize, Ordering::Release);
    }
    with_state(|s| {
        s.widget.idle_ok = s.widget_on;
        // Aún no suena nada: el botón de volumen, si el widget está puesto.
        s.refresh();
        s.drain();
        s.widget.pace();
    });

    let mut msg = MSG::default();
    while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
        DispatchMessageW(&raw const msg);
    }
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// (x, y) del ratón en un mensaje de la ventana.
fn mouse_xy(lp: LPARAM) -> (f32, f32) {
    (f32::from((lp.0 & 0xffff) as u16 as i16), f32::from(((lp.0 >> 16) & 0xffff) as u16 as i16))
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        // Pulsar en la línea de tiempo empieza a arrastrarla: se ve dónde
        // quedará y al soltar se manda una sola orden de seek.
        WM_LBUTTONDOWN => {
            let (x, y) = mouse_xy(lp);
            if with_state(|s| s.widget.start_drag(x, y)).unwrap_or(false) {
                SetCapture(h);
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            // Se perdió el ratón a medias (otra ventana lo tomó): no se mueve nada.
            with_state(|s| {
                if s.widget.drag.take().is_some() {
                    s.widget.dirty = true;
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = mouse_xy(lp);
            let dragged = with_state(|s| {
                let secs = s.widget.end_drag(x, y)?;
                Some((secs, s.source == Source::MusicRG))
            })
            .flatten();
            if let Some((secs, own)) = dragged {
                let _ = ReleaseCapture();
                media::seek(secs, own);
                with_state(|s| s.widget.held_until = Some(Instant::now() + Duration::from_secs(6)));
                return LRESULT(0);
            }
            let hit = STATE.with(|s| {
                s.try_borrow().ok().and_then(|g| {
                    g.as_ref().map(|st| (st.widget.hit(x), st.source == Source::MusicRG, st.widget.caps))
                })
            });
            let Some((action, own, caps)) = hit else { return LRESULT(0) };
            // "Siguiente" atenuado: la app no lo deja; no hace nada.
            if action == Action::Next && !caps.next {
                return LRESULT(0);
            }
            let click = |a: Action| {
                ON_CLICK.with(|c| {
                    if let Some(f) = c.borrow().as_ref() {
                        f(a);
                    }
                });
            };
            match action {
                // Abre el mezclador, suene MusicRG u otra app: su tarjeta de
                // arriba controla lo que suena, venga de donde venga.
                Action::Open => {
                    with_state(|s| {
                        if s.widget.idle {
                            s.widget.press = Some(Instant::now());
                            s.widget.dirty = true;
                            s.widget.pace();
                        }
                    });
                    click(Action::Open);
                }
                // Los botones de MusicRG van a su página (el puente de medios,
                // `window.__rg`, con cualquier servicio); los de otra app, a
                // los controles de Windows.
                a if own => click(a),
                a => media::control(a, false),
            }
            if action != Action::Open {
                // Tras pausar desde aquí, el widget se queda unos segundos.
                with_state(|s| s.widget.held_until = Some(Instant::now() + Duration::from_secs(6)));
            }
            return LRESULT(0);
        }
        // Si Windows manda la rueda a la ventana bajo el ratón (lo normal en
        // Windows 10/11), llega aquí; si no, la caza el hook mientras el
        // ratón está encima (`wheel_hook`). Las dos vías acaban igual.
        WM_MOUSEWHEEL | WM_RG_WHEEL => {
            // MK_CONTROL (0x0008) en la palabra baja de `wparam` (el hook lo
            // pone igual). Sin Ctrl, la rueda es el volumen.
            let ctrl = wp.0 & 0x0008 != 0;
            let delta = i32::from((wp.0 >> 16) as u16 as i16);
            if !ctrl {
                with_state(|s| s.wheel_volume(delta));
                return LRESULT(0);
            }
            {
                let changed = with_state(|s| s.wheel(delta)).flatten();
                if let Some(style) = changed {
                    ON_CLICK.with(|c| {
                        if let Some(f) = c.borrow().as_ref() {
                            f(Action::Style(style));
                        }
                    });
                }
                return LRESULT(0);
            }
        }
        WM_RG | WM_TIMER | WM_INPUT | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
            with_state(|s| s.on_msg(h, m, wp, lp));
        }
        _ => {}
    }
    // WM_INPUT también necesita DefWindowProc para liberar el bloque de datos.
    DefWindowProcW(h, m, wp, lp)
}

struct State {
    gfx: Gfx,
    widget: Widget,
    osd: Osd,
    capture: Capture,
    theme: Theme,
    widget_on: bool,
    caps_on: bool,
    others_on: bool,
    /// Lo que cuenta la página de MusicRG.
    own: NowPlaying,
    /// Lo que suena en otras apps (controles multimedia de Windows).
    ext: NowPlaying,
    /// De quién es lo que muestra el widget ahora.
    source: Source,
}

impl State {
    /// Ctrl + rueda: un paso por cada clic de rueda (los touchpads mandan
    /// trocitos; se suman). Hacia abajo, el siguiente estilo; hacia arriba, el
    /// anterior. Devuelve el estilo nuevo si cambió.
    unsafe fn wheel(&mut self, delta: i32) -> Option<WidgetStyle> {
        let w = &mut self.widget;
        w.wheel_acc += delta;
        if w.wheel_acc.abs() < WHEEL_STEP {
            return None;
        }
        let back = w.wheel_acc > 0;
        w.wheel_acc = 0;
        let next = w.style.cycle(back);
        w.set_style(next);
        Some(next)
    }

    /// Rueda sin Ctrl: volumen de Windows, un paso (2 %) por clic de rueda.
    fn wheel_volume(&mut self, delta: i32) {
        let w = &mut self.widget;
        w.vol_acc += delta;
        let steps = w.vol_acc / WHEEL_STEP;
        if steps != 0 {
            w.vol_acc -= steps * WHEEL_STEP;
            volume::step(steps);
        }
    }

    unsafe fn on_msg(&mut self, h: HWND, m: u32, wp: WPARAM, lp: LPARAM) {
        match m {
            WM_RG => self.drain(),
            WM_TIMER => match wp.0 {
                T_FRAME => {
                    if self.widget.tick(&self.gfx, &self.theme, self.capture.levels()) {
                        self.capture.stop();
                    }
                }
                T_OSD => self.osd.tick(),
                T_CAPS => {
                    let _ = KillTimer(Some(h), T_CAPS);
                    let on = GetKeyState(i32::from(VK_CAPITAL.0)) & 1 != 0;
                    self.osd.show(&self.gfx, &self.theme, on);
                }
                _ => {}
            },
            WM_INPUT => {
                if self.caps_on && caps_released(lp) {
                    // El estado del conmutador se actualiza justo después.
                    SetTimer(Some(self.widget.surf.hwnd), T_CAPS, 30, None);
                }
            }
            WM_MOUSEMOVE if h == self.widget.surf.hwnd => {
                let (x, y) = mouse_xy(lp);
                self.widget.move_drag(x, y);
                if self.widget.hit(x) != self.widget.hit(self.widget.mouse_x) {
                    self.widget.dirty = true;
                }
                self.widget.mouse_x = x;
                if !self.widget.hover {
                    self.widget.hover = true;
                    self.widget.dirty = true;
                    hook_wheel(true);
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: h,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&raw mut t);
                }
            }
            WM_MOUSELEAVE if h == self.widget.surf.hwnd => {
                hook_wheel(false);
                self.widget.wheel_acc = 0;
                self.widget.vol_acc = 0;
                self.widget.hover = false;
                self.widget.mouse_x = -1.0;
                self.widget.dirty = true;
            }
            WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
                // Con el acento de Windows, puede haber cambiado ahora.
                let was = crate::settings::accent();
                Accent::active().activate();
                if crate::settings::accent() != was {
                    crate::media::page_accent();
                    crate::panel::refresh();
                }
                self.theme = Theme::read();
                self.widget.relayout = true;
            }
            _ => {}
        }
        self.widget.pace();
    }

    /// Decide qué enseña el widget: MusicRG si está sonando; si no, la otra
    /// app que suene (si está permitido); si no suena nada, queda el botón de volumen.
    unsafe fn refresh(&mut self) {
        let ext_ok = self.others_on && self.ext.playing;
        let (np, source) = if self.own.playing {
            (self.own.clone(), Source::MusicRG)
        } else if ext_ok {
            (self.ext.clone(), Source::Others)
        } else if self.source == Source::Others {
            // Se queda la última canción en pantalla mientras se desvanece.
            (NowPlaying { playing: false, ..self.widget.np.clone() }, Source::Others)
        } else {
            (self.own.clone(), Source::MusicRG)
        };
        self.source = source;
        let show = np.playing && self.widget_on;
        self.widget.caps = media::caps(source == Source::MusicRG);
        self.widget.set_track(np);
        if show {
            self.widget.show(&self.gfx, &self.theme);
            self.capture.start(source);
        } else {
            self.widget.hide_later();
            if self.widget_on {
                self.widget.rest(&self.gfx);
            }
        }
    }

    unsafe fn drain(&mut self) {
        let Some(sh) = SHARED.get() else { return };
        let cmds = std::mem::take(&mut *lock(&sh.inbox));
        for cmd in cmds {
            match cmd {
                Cmd::Now(np) => {
                    self.own = np;
                    self.refresh();
                }
                Cmd::External(np) => {
                    self.ext = np;
                    self.refresh();
                }
                Cmd::Others(on) => {
                    self.others_on = on;
                    self.refresh();
                }
                Cmd::Widget(on) => {
                    self.widget_on = on;
                    self.widget.idle_ok = on;
                    if on && !self.widget.np.playing {
                        self.widget.rest(&self.gfx);
                    } else if on {
                        self.widget.show(&self.gfx, &self.theme);
                        self.capture.start(self.source);
                    } else if !on {
                        // Se desvanece; el audio se para al terminar (tick).
                        self.widget.hide_now();
                    }
                }
                Cmd::Caps(on) => self.set_caps(on),
                Cmd::Flat(on) => {
                    self.widget.flat = on;
                    self.widget.dirty = true;
                }
                Cmd::Art(url, px, size) => {
                    if url == self.widget.art_url {
                        // El tono de la barra, para el acento "Song". Hasta que
                        // llega la carátula sigue el anterior, sin parpadeos.
                        let song = art::palette(&px).map(|(c, _)| art::readable(c, false));
                        if Accent::set_song(song) {
                            self.theme = Theme::read();
                            crate::media::page_accent();
                            crate::panel::refresh();
                        }
                    }
                    self.widget.set_art(&url, &px, size);
                }
                Cmd::Style(style) => self.widget.set_style(style),
                Cmd::Accent => {
                    self.theme = Theme::read();
                    self.widget.dirty = true;
                }
                Cmd::Volume(v) => {
                    self.widget.vol_shown = Some((v, Instant::now()));
                    self.widget.dirty = true;
                }
                #[cfg(debug_assertions)]
                Cmd::DemoOsd(on) => self.osd.show(&self.gfx, &self.theme, on),
            }
        }
    }

    unsafe fn set_caps(&mut self, on: bool) {
        if on == self.caps_on {
            return;
        }
        self.caps_on = on;
        // Raw Input en modo "sink": Windows nos avisa de las teclas aunque la
        // ventana no tenga foco, sin hook global (no añade latencia a nadie).
        let dev = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
            hwndTarget: if on { self.widget.surf.hwnd } else { HWND::default() },
        };
        let _ = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
    }
}

unsafe fn caps_released(lp: LPARAM) -> bool {
    let mut ri = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let n = GetRawInputData(
        HRAWINPUT(lp.0 as _),
        RID_INPUT,
        Some((&raw mut ri).cast()),
        &raw mut size,
        std::mem::size_of::<RAWINPUTHEADER>() as u32,
    );
    if n == u32::MAX || ri.header.dwType != RIM_TYPEKEYBOARD.0 {
        return false;
    }
    let kb = ri.data.keyboard;
    kb.VKey == VK_CAPITAL.0 && u32::from(kb.Flags) & RI_KEY_BREAK != 0
}

/// Hook de ratón de bajo nivel, puesto solo mientras el ratón está sobre el
/// widget: la rueda va a la ventana con foco, y el widget nunca lo tiene. Con
/// el puntero dentro, se queda la rueda (la barra de tareas no la ve) y la
/// pasa al widget: sola, volumen; con Ctrl, estilo. Lo demás sigue su camino.
static WHEEL_HOOK: AtomicIsize = AtomicIsize::new(0);

/// # Safety
/// Desde el hilo `rg-overlay` (el hook llama de vuelta a ese hilo).
unsafe fn hook_wheel(on: bool) {
    let cur = WHEEL_HOOK.load(Ordering::Relaxed);
    if on && cur == 0 {
        let hinst = GetModuleHandleW(None).ok().map(Into::into);
        if let Ok(h) = SetWindowsHookExW(WH_MOUSE_LL, Some(wheel_hook), hinst, 0) {
            WHEEL_HOOK.store(h.0 as isize, Ordering::Relaxed);
        }
    } else if !on && cur != 0 {
        let _ = UnhookWindowsHookEx(HHOOK(cur as _));
        WHEEL_HOOK.store(0, Ordering::Relaxed);
    }
}

unsafe extern "system" fn wheel_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wp.0 as u32 == WM_MOUSEWHEEL {
        // SAFETY: con WH_MOUSE_LL y HC_ACTION, `lp` apunta a un MSLLHOOKSTRUCT.
        let info = &*(lp.0 as *const MSLLHOOKSTRUCT);
        let hwnd = SHARED.get().map_or(0, |sh| sh.widget.load(Ordering::Acquire));
        let mut r = RECT::default();
        if hwnd != 0
            && IsWindowVisible(HWND(hwnd as _)).as_bool()
            && GetWindowRect(HWND(hwnd as _), &raw mut r).is_ok()
            && PtInRect(&raw const r, info.pt).as_bool()
        {
            let delta = (info.mouseData >> 16) as u16;
            let ctrl = if GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 { 0x0008 } else { 0 };
            let _ = PostMessageW(Some(HWND(hwnd as _)), WM_RG_WHEEL, WPARAM(((delta as usize) << 16) | ctrl), LPARAM(0));
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// Volumen de Windows (la salida por defecto) desde la rueda del widget. Un
/// hilo propio con COM: los pasos se hacen en orden y el hilo del widget no
/// espera a Core Audio.
mod volume {
    use std::sync::mpsc::{channel, Sender};
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};

    use super::{post, Cmd};
    use crate::lock::lock;

    static TX: OnceLock<Mutex<Sender<i32>>> = OnceLock::new();

    /// `steps` pasos del 2 % (los de Windows): positivo sube, negativo baja.
    pub fn step(steps: i32) {
        let tx = TX.get_or_init(|| {
            let (tx, rx) = channel::<i32>();
            let _ = std::thread::Builder::new().name("rg-volume".into()).spawn(move || {
                // SAFETY: hilo propio; COM queda iniciado toda su vida.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                while let Ok(n) = rx.recv() {
                    // Se pide la salida cada vez: puede cambiar (auriculares...).
                    // SAFETY: COM iniciado en este hilo; objetos locales.
                    let v = unsafe {
                        (|| -> windows::core::Result<f32> {
                            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                            let vol: IAudioEndpointVolume =
                                en.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
                            for _ in 0..n.unsigned_abs().min(20) {
                                if n > 0 {
                                    vol.VolumeStepUp(std::ptr::null())?;
                                } else {
                                    vol.VolumeStepDown(std::ptr::null())?;
                                }
                            }
                            if n > 0 && vol.GetMute()?.as_bool() {
                                vol.SetMute(false, std::ptr::null())?;
                            }
                            vol.GetMasterVolumeLevelScalar()
                        })()
                    };
                    if let Ok(v) = v {
                        post(Cmd::Volume(v));
                    }
                }
            });
            Mutex::new(tx)
        });
        let _ = lock(tx).send(steps);
    }
}

// ---------------------------------------------------------------------------
// Dibujo

struct Gfx {
    d2d: ID2D1Factory,
    dw: IDWriteFactory,
    ui: HSTRING,
}

impl Gfx {
    unsafe fn new() -> Option<Self> {
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let mut coll = None;
        dw.GetSystemFontCollection(&raw mut coll, false).ok()?;
        let coll = coll?;
        let has = |name: &HSTRING| {
            let (mut i, mut ok) = (0u32, BOOL(0));
            coll.FindFamilyName(name, &raw mut i, &raw mut ok).is_ok() && ok.as_bool()
        };
        let pick = |a: &str, b: &str| {
            let a = HSTRING::from(a);
            if has(&a) {
                a
            } else {
                HSTRING::from(b)
            }
        };
        Some(Self { ui: pick("Segoe UI Variable Text", "Segoe UI"), d2d, dw })
    }

    unsafe fn layout(
        &self,
        text: &str,
        font: &HSTRING,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        max_w: f32,
    ) -> Option<IDWriteTextLayout> {
        let fmt = self
            .dw
            .CreateTextFormat(
                font,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("es-es"),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        if let Ok(sign) = self.dw.CreateEllipsisTrimmingSign(&fmt) {
            let trim =
                DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = fmt.SetTrimming(&raw const trim, &sign);
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        self.dw.CreateTextLayout(&wide, &fmt, max_w, size * 2.0).ok()
    }
}

fn text_width(l: &IDWriteTextLayout) -> f32 {
    let mut m = DWRITE_TEXT_METRICS::default();
    // SAFETY: `l` es un objeto COM vivo y `m` una variable local.
    let _ = unsafe { l.GetMetrics(&raw mut m) };
    m.widthIncludingTrailingWhitespace
}

fn rgba(hex: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((hex >> 16) & 0xff) as f32 / 255.0,
        g: ((hex >> 8) & 0xff) as f32 / 255.0,
        b: (hex & 0xff) as f32 / 255.0,
        a,
    }
}

fn rrect(l: f32, t: f32, r: f32, b: f32, rad: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: l, top: t, right: r, bottom: b }, radiusX: rad, radiusY: rad }
}

/// Ventana layered + mapa de bits en memoria + render target de Direct2D.
struct Surface {
    hwnd: HWND,
    w: i32,
    h: i32,
    dc: HDC,
    bmp: HBITMAP,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
}

impl Surface {
    unsafe fn new(hwnd: HWND, gfx: &Gfx) -> Option<Self> {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let rt = gfx.d2d.CreateDCRenderTarget(&raw const props).ok()?;
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let brush = rt.CreateSolidColorBrush(&rgba(0x00ff_ffff, 1.0), None).ok()?;
        Some(Self { hwnd, w: 0, h: 0, dc: CreateCompatibleDC(None), bmp: HBITMAP::default(), rt, brush })
    }

    unsafe fn resize(&mut self, w: i32, h: i32) {
        if (w, h) == (self.w, self.h) || w <= 0 || h <= 0 {
            return;
        }
        let bmi = BITMAPINFO {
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
        let Ok(bmp) = CreateDIBSection(Some(self.dc), &raw const bmi, DIB_RGB_COLORS, &raw mut bits, None, 0) else {
            return;
        };
        SelectObject(self.dc, bmp.into());
        if !self.bmp.is_invalid() {
            let _ = DeleteObject(self.bmp.into());
        }
        self.bmp = bmp;
        (self.w, self.h) = (w, h);
        let _ = self.rt.BindDC(self.dc, &RECT { left: 0, top: 0, right: w, bottom: h });
    }

    unsafe fn fill(&self, r: &D2D1_ROUNDED_RECT, c: D2D1_COLOR_F) {
        self.brush.SetColor(&raw const c);
        self.rt.FillRoundedRectangle(r, &self.brush);
    }

    unsafe fn text(&self, l: &IDWriteTextLayout, x: f32, y: f32, c: D2D1_COLOR_F) {
        self.brush.SetColor(&raw const c);
        self.rt.DrawTextLayout(Vector2 { X: x, Y: y }, l, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
    }

    unsafe fn present(&self, x: i32, y: i32, alpha: f32) {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let r = UpdateLayeredWindow(
            self.hwnd,
            None,
            Some(&POINT { x, y }),
            Some(&SIZE { cx: self.w, cy: self.h }),
            Some(self.dc),
            Some(&POINT { x: 0, y: 0 }),
            COLORREF(0),
            Some(&raw const blend),
            ULW_ALPHA,
        );
        #[cfg(debug_assertions)]
        if let Err(e) = r {
            eprintln!("[musicrg] UpdateLayeredWindow: {e}");
        }
        #[cfg(not(debug_assertions))]
        let _ = r;
    }
}

// ---------------------------------------------------------------------------
// Tema: claro u oscuro según Windows, y el color de acento de la app

struct Theme {
    light: bool,
    accent: D2D1_COLOR_F,
}

pub(crate) const PERSONALIZE: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
const ACCENT: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent");
const ADVANCED: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");

/// El acento de Windows (0xRRGGBB), en el tono que se lee sobre fondo claro
/// (`light`) u oscuro.
pub fn windows_accent(light: bool) -> u32 {
    // AccentPalette: 8 colores RGBA, de más claro a más oscuro.
    let mut pal = [0u8; 32];
    if reg_bin(ACCENT, w!("AccentPalette"), &mut pal) {
        let i = if light { 4 } else { 1 };
        let c = &pal[i * 4..i * 4 + 3];
        u32::from(c[0]) << 16 | u32::from(c[1]) << 8 | u32::from(c[2])
    } else if light {
        0x0000_5fb8
    } else {
        0x007d_d3fc
    }
}

impl Theme {
    fn read() -> Self {
        Self::with(reg_dword(PERSONALIZE, w!("SystemUsesLightTheme")) == Some(1))
    }

    fn with(light: bool) -> Self {
        // El de la app; en una barra clara, su tono oscuro para que se lea.
        let accent = match (light, Accent::active()) {
            (false, _) => crate::settings::accent(),
            (true, Accent::Windows) => windows_accent(true),
            (true, _) => art::readable(crate::settings::accent(), true),
        };
        Self { light, accent: rgba(accent, 1.0) }
    }
    fn fg(&self) -> u32 {
        if self.light {
            0x0000_0000
        } else {
            0x00ff_ffff
        }
    }
}

pub(crate) fn reg_dword(path: PCWSTR, name: PCWSTR) -> Option<u32> {
    let (mut v, mut n) = (0u32, 4u32);
    // SAFETY: `v` y `n` son locales; `n` dice el tamaño real de `v` (4 bytes).
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, path, name, RRF_RT_REG_DWORD, None, Some((&raw mut v).cast()), Some(&raw mut n))
    };
    (r == ERROR_SUCCESS).then_some(v)
}

fn reg_bin(path: PCWSTR, name: PCWSTR, buf: &mut [u8]) -> bool {
    let mut n = buf.len() as u32;
    // SAFETY: `buf` vive toda la llamada y `n` es su tamaño real en bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            path,
            name,
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut n),
        )
    };
    r == ERROR_SUCCESS && n as usize == buf.len()
}

// ---------------------------------------------------------------------------
// Barra de tareas

struct Taskbar {
    hwnd: HWND,
    rect: RECT,
    work: RECT,
    scale: f32,
}

unsafe fn taskbar() -> Option<Taskbar> {
    let hwnd = FindWindowW(w!("Shell_TrayWnd"), None).ok()?;
    let mut rect = RECT::default();
    GetWindowRect(hwnd, &raw mut rect).ok()?;
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !GetMonitorInfoW(mon, &raw mut mi).as_bool() {
        return None;
    }
    let h = rect.bottom - rect.top;
    let w = rect.right - rect.left;
    // Vertical u oculta (auto-ocultar): no hay sitio para el widget.
    let visible = rect.bottom.min(mi.rcMonitor.bottom) - rect.top.max(mi.rcMonitor.top);
    if h <= 0 || w < h * 3 || visible < h / 2 || !IsWindowVisible(hwnd).as_bool() {
        return None;
    }
    let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
    Some(Taskbar { hwnd, rect, work: mi.rcWork, scale })
}

/// Juego, vídeo o presentación a pantalla completa: mejor no pintar encima.
///
/// ¿Hay algo a pantalla completa en el monitor de la barra de tareas?
///
/// No se usa `SHQueryUserNotificationState`: devuelve "D3D a pantalla
/// completa" aunque esa app esté en segundo plano (overlays, juegos
/// minimizados...), y el widget se quedaba escondido sin motivo. Aquí se mira
/// lo que de verdad importa: si la ventana activa tapa todo ese monitor.
unsafe fn fullscreen_busy(taskbar: HWND) -> bool {
    if matches!(SHQueryUserNotificationState(), Ok(QUNS_PRESENTATION_MODE)) {
        return true;
    }
    let fg = GetForegroundWindow();
    if fg.is_invalid() {
        return false;
    }
    let mut buf = [0u16; 64];
    let n = GetClassNameW(fg, &mut buf).max(0) as usize;
    let class = String::from_utf16_lossy(&buf[..n]);
    // Escritorio y barras de tareas también "ocupan" el monitor entero.
    if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
        return false;
    }
    let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
    if mon != MonitorFromWindow(taskbar, MONITOR_DEFAULTTONEAREST) {
        return false;
    }
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let mut r = RECT::default();
    if !GetMonitorInfoW(mon, &raw mut mi).as_bool() || GetWindowRect(fg, &raw mut r).is_err() {
        return false;
    }
    let m = mi.rcMonitor;
    let covers = r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
    // Tapar el monitor no basta: si la barra de tareas sigue por encima (no
    // es un juego "de verdad", o se sacó con Win / el ratón abajo), se ve, y
    // el widget también debe verse.
    covers && !above(taskbar, fg)
}

/// ¿`a` está por encima de `b` en el orden Z?
unsafe fn above(a: HWND, b: HWND) -> bool {
    let mut cur = b;
    // Tope por si el orden Z cambia mientras se recorre.
    for _ in 0..4096 {
        match GetWindow(cur, GW_HWNDPREV) {
            Ok(prev) if !prev.is_invalid() => {
                if prev == a {
                    return true;
                }
                cur = prev;
            }
            _ => return false,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Widget "sonando ahora"

use crate::bars::{BAR_GAP, BAR_W};
const ART: f32 = 32.0;
const TEXT_W: f32 = 150.0;
/// Ancho del botón de volumen que queda cuando no suena nada.
const IDLE_W: f32 = 44.0;

/// Las banderas (`visible`, `want`, `blocked`, `hover`, `dirty`...) son
/// independientes entre sí: no forman una máquina de estados.
#[allow(clippy::struct_excessive_bools)]
struct Widget {
    surf: Surface,
    np: NowPlaying,
    title: Option<IDWriteTextLayout>,
    artist: Option<IDWriteTextLayout>,
    /// Tarjeta: "Título · Artista" no cabe y corre en bucle desde `marquee_at`.
    marquee: bool,
    marquee_at: Instant,
    art: Option<(ID2D1Bitmap, u32)>,
    art_url: String,
    bars: [f32; BANDS],
    pos: (i32, i32),
    scale: f32,
    owner: HWND,
    alpha: f32,
    visible: bool,
    want: bool,
    /// No suena nada: en vez del widget, un botón que abre el mezclador.
    idle: bool,
    /// Al acabar la música queda ese botón (si no, no queda nada).
    idle_ok: bool,
    /// En reposo y quieto: basta con mirar la barra una vez por segundo.
    slow: bool,
    blocked: bool,
    hide_at: Option<Instant>,
    last_frame: Instant,
    last_check: Instant,
    hover: bool,
    dirty: bool,
    relayout: bool,
    /// Barras apoyadas abajo en vez de centradas.
    flat: bool,
    /// Colores sacados de la carátula (sin ajustar al tema), si tiene color.
    pal: Option<(u32, u32)>,
    /// Colores que se pintan ahora: van hacia los de la carátula (o al acento
    /// de Windows) con un fundido, así el cambio de canción no da un salto.
    col: [D2D1_COLOR_F; 2],
    /// `col` ya tiene un valor (el primer fotograma no se funde desde negro).
    col_set: bool,
    /// Clásico (barras y acento de Windows) o una de las tarjetas One UI:
    /// dinámico (cinco olas) o Pro.
    style: WidgetStyle,
    /// Giro de rueda con Ctrl aún sin llegar a un clic entero.
    wheel_acc: i32,
    /// Lo mismo para el volumen (rueda sin Ctrl).
    vol_acc: i32,
    /// Volumen recién cambiado con la rueda y cuándo: se enseña un momento
    /// en lugar del texto.
    vol_shown: Option<(f32, Instant)>,
    /// Clic en el botón de reposo: cuándo empezó su animación.
    press: Option<Instant>,
    /// Olas de Pro.
    swell: crate::swell::Swell,
    /// Colores de las olas (`art::swatches`); vacío = acento.
    swatch: Vec<u32>,
    /// Las cinco olas de Dynamic.
    waves: crate::waves::Waves,
    gain: crate::bars::Gain,
    /// Alto de las olas: 0 en pausa, 1 sonando (con fundido).
    amp: f32,
    /// Posición en la canción en `t_at` (s).
    t_pos: f64,
    t_at: Instant,
    /// Ratón sobre el widget (x en píxeles), o -1 fuera.
    mouse_x: f32,
    /// Tras pulsar un botón, el widget no se esconde hasta entonces.
    held_until: Option<Instant>,
    /// Qué deja hacer lo que suena (botón "siguiente", línea de tiempo).
    caps: media::Caps,
    /// Arrastrando la línea de tiempo: fracción (0-1) donde quedaría.
    drag: Option<f64>,
    round: Option<ID2D1StrokeStyle>,
}

/// Lo que dura la animación del clic en el botón de reposo, en segundos.
const PRESS: f32 = 0.9;
/// Las barras del logo (`icons/icon.svg`) a tamaño de icono: alto y cuánto
/// baja el centro de cada una.
const LOGO_BARS: [(f32, f32); 4] = [(6.0, 0.4), (13.2, 0.4), (15.6, -0.8), (8.4, 0.4)];

/// Un instante de esa animación: el altavoz se encoge, salen las barras del
/// logo bailando, se paran con la forma del logo y vuelve el altavoz.
struct PressPose {
    /// Opacidad y tamaño del altavoz.
    speaker: f32,
    size: f32,
    /// Opacidad de las barras y alto de cada una (1 = el del logo).
    bars: f32,
    heights: [f32; 4],
}

impl PressPose {
    const REST: Self = Self { speaker: 1.0, size: 1.0, bars: 0.0, heights: [1.0; 4] };

    fn at(t: f32) -> Self {
        if !(0.0..PRESS).contains(&t) {
            return Self::REST;
        }
        // De 0 a 1 entre `a` y `b`, suave en las puntas.
        let ease = |a: f32, b: f32| {
            let x = ((t - a) / (b - a)).clamp(0.0, 1.0);
            x * x * (3.0 - 2.0 * x)
        };
        let (gone, back) = (ease(0.0, 0.14), ease(0.70, 0.84));
        // Al volver se pasa un pelo de grande y se asienta.
        let bounce = 0.08 * (ease(0.70, 0.82) - ease(0.82, PRESS));
        let (grow, calm, leave) = (ease(0.02, 0.15), ease(0.42, 0.60), ease(0.69, 0.83));
        Self {
            speaker: (1.0 - gone).max(back),
            size: 1.0 - 0.45 * (gone - back) + bounce,
            bars: grow * (1.0 - leave),
            heights: std::array::from_fn(|i| {
                let phase = [0.0, 2.3, 4.1, 1.2][i];
                let dance = 0.62 + 0.38 * (t * 24.0 + phase).sin();
                (dance + (1.0 - dance) * calm) * grow * (1.0 - 0.6 * leave)
            }),
        }
    }
}

/// Cuánto se ve el volumen tras girar la rueda.
const VOL_SHOW: Duration = Duration::from_millis(1300);
impl Widget {
    unsafe fn new(hwnd: HWND, gfx: &Gfx) -> Option<Self> {
        Some(Self {
            surf: Surface::new(hwnd, gfx)?,
            np: NowPlaying::default(),
            title: None,
            artist: None,
            marquee: false,
            marquee_at: Instant::now(),
            art: None,
            art_url: String::new(),
            bars: [0.0; BANDS],
            pos: (0, 0),
            scale: 1.0,
            owner: HWND::default(),
            alpha: 0.0,
            visible: false,
            want: false,
            idle: false,
            idle_ok: false,
            slow: false,
            blocked: false,
            hide_at: None,
            last_frame: Instant::now(),
            last_check: Instant::now(),
            hover: false,
            dirty: true,
            relayout: true,
            flat: false,
            pal: None,
            col: [rgba(0, 1.0); 2],
            col_set: false,
            style: WidgetStyle::Dynamic,
            wheel_acc: 0,
            vol_acc: 0,
            vol_shown: None,
            press: None,
            swell: crate::swell::Swell::default(),
            swatch: Vec::new(),
            waves: crate::waves::Waves::default(),
            gain: crate::bars::Gain::default(),
            amp: 0.0,
            t_pos: 0.0,
            t_at: Instant::now(),
            mouse_x: -1.0,
            held_until: None,
            caps: media::Caps::default(),
            drag: None,
            round: gfx
                .d2d
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES {
                        startCap: D2D1_CAP_STYLE_ROUND,
                        endCap: D2D1_CAP_STYLE_ROUND,
                        dashCap: D2D1_CAP_STYLE_ROUND,
                        lineJoin: D2D1_LINE_JOIN_ROUND,
                        miterLimit: 10.0,
                        dashStyle: D2D1_DASH_STYLE_SOLID,
                        dashOffset: 0.0,
                    },
                    None,
                )
                .ok(),
        })
    }

    /// Tarjeta One UI (Dynamic o Pro) en vez del widget clásico.
    fn card(&self) -> bool {
        self.style.colorful()
    }

    unsafe fn set_style(&mut self, style: WidgetStyle) {
        if style == self.style {
            return;
        }
        self.style = style;
        self.title = None;
        self.relayout = true;
        self.dirty = true;
        // El progreso nuevo entra creciendo desde la base.
        self.amp = 0.0;
        if self.visible {
            self.fast();
        }
    }

    /// El ritmo de siempre, para animar.
    unsafe fn fast(&mut self) {
        self.slow = false;
        SetTimer(Some(self.surf.hwnd), T_FRAME, if self.card() || self.idle { 16 } else { 33 }, None);
    }

    /// En reposo, un repaso por segundo; en cuanto algo cambia, a su ritmo.
    unsafe fn pace(&mut self) {
        if !self.idle || !self.visible {
            return;
        }
        let target = if self.want && !self.blocked { 1.0 } else { 0.0 };
        let still = !self.relayout
            && self.vol_shown.is_none()
            && self.press.is_none()
            && (self.alpha - target).abs() < f32::EPSILON
            // Escondido, lo pendiente se pinta al volver.
            && (!self.dirty || target == 0.0);
        if still && !self.slow {
            self.slow = true;
            SetTimer(Some(self.surf.hwnd), T_FRAME, 1000, None);
        } else if !still && self.slow {
            self.fast();
        }
    }

    /// Nada sonando: enseña el botón de volumen. Si aún se está yendo la
    /// última canción, `tick` lo pone al terminar.
    unsafe fn rest(&mut self, gfx: &Gfx) {
        if self.visible {
            self.want |= self.idle;
            return;
        }
        self.idle = true;
        self.want = true;
        self.hide_at = None;
        self.relayout = true;
        self.place(gfx);
        self.visible = true;
        self.last_frame = Instant::now();
        self.fast();
    }

    fn set_track(&mut self, np: NowPlaying) {
        let now = Instant::now();
        let moved = (np.pos - self.np.pos).abs() > 0.01 || (np.dur - self.np.dur).abs() > 0.01;
        if moved || np.title != self.np.title {
            self.t_pos = np.pos;
            self.t_at = now;
        } else if np.playing != self.np.playing {
            // Solo cambió play/pausa: se congela (o arranca) donde iba.
            self.t_pos = self.position();
            self.t_at = now;
        }
        if np.title != self.np.title {
            self.waves.song(&np.title);
        }
        if np.title != self.np.title || np.artist != self.np.artist {
            self.title = None;
            self.artist = None;
            self.relayout = true;
        }
        if np.art != self.art_url {
            self.art_url.clone_from(&np.art);
            self.art = None;
            // Sin carátula, de vuelta al acento; con ella, al llegar `set_art`.
            self.pal = None;
            self.swatch.clear();
            self.fetch_art();
        }
        self.np = np;
        self.dirty = true;
    }

    fn fetch_art(&self) {
        if self.art_url.is_empty() {
            return;
        }
        let url = self.art_url.clone();
        let px = (ART * self.scale).round() as u32;
        let _ = std::thread::Builder::new().name("rg-art".into()).spawn(move || {
            let pixels = if url.starts_with(media::ART_PREFIX) {
                media::thumbnail(&url).and_then(|bytes| art::decode_bytes(&bytes, px))
            } else {
                art::fetch(&url, px)
            };
            #[cfg(debug_assertions)]
            eprintln!("[musicrg] art {url} -> {}", pixels.is_some());
            if let Some(pixels) = pixels {
                post(Cmd::Art(url, pixels, px));
            }
        });
    }

    unsafe fn set_art(&mut self, url: &str, px: &[u8], size: u32) {
        if url != self.art_url {
            return;
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        if let Ok(bmp) = self.surf.rt.CreateBitmap(
            D2D_SIZE_U { width: size, height: size },
            Some(px.as_ptr().cast()),
            size * 4,
            &raw const props,
        ) {
            self.art = Some((bmp, size));
            self.pal = art::palette(px);
            self.swatch = art::swatches(px);
            self.dirty = true;
        }
    }

    unsafe fn show(&mut self, gfx: &Gfx, _theme: &Theme) {
        self.hide_at = None;
        self.want = true;
        if !self.visible || self.idle {
            // Del botón de reposo al widget: entra desde cero.
            self.idle = false;
            self.press = None;
            self.alpha = 0.0;
            self.relayout = true;
            self.place(gfx);
            self.visible = true;
            self.last_frame = Instant::now();
            self.fast();
        }
    }

    fn hide_later(&mut self) {
        if self.want && !self.idle && self.hide_at.is_none() {
            self.hide_at = Some(Instant::now() + HIDE_DELAY);
        }
    }

    unsafe fn hide_now(&mut self) {
        self.want = false;
        self.hide_at = None;
    }

    /// Calcula tamaño y posición encima de la barra de tareas.
    unsafe fn place(&mut self, gfx: &Gfx) -> bool {
        let Some(tb) = taskbar() else {
            self.blocked = true;
            return false;
        };
        self.blocked = fullscreen_busy(tb.hwnd);
        let s = tb.scale;
        if (s - self.scale).abs() > 0.01 {
            self.scale = s;
            self.title = None;
            self.artist = None;
            if self.art.is_some() {
                self.art = None;
                self.fetch_art();
            }
        }
        let mut changed = self.relayout;
        if self.title.is_none() {
            changed = true;
            let t = if self.np.title.is_empty() { "RG" } else { &self.np.title };
            if self.card() {
                // Una sola línea, "Título · Artista", como la Now Bar de One UI.
                // Entera, sin cortar: si no cabe, corre en bucle (`marquee`).
                let col = CARD_COL * s;
                let wide = 4000.0 * s;
                self.title = gfx.layout(t, &gfx.ui, 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, wide);
                self.artist = if self.np.artist.is_empty() {
                    None
                } else {
                    gfx.layout(&format!("\u{b7} {}", self.np.artist), &gfx.ui, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL, wide)
                };
                self.marquee = self.card_text_w() > col;
                self.marquee_at = Instant::now();
            } else {
                self.title = gfx.layout(t, &gfx.ui, 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, TEXT_W * s);
                self.artist = gfx.layout(&self.np.artist, &gfx.ui, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL, TEXT_W * s);
            }
        }
        // Todos los estilos miden lo mismo que el mezclador que se abre encima.
        let w = (if self.idle { IDLE_W } else { crate::mixer::W } * s).round() as i32;
        let h = tb.rect.bottom - tb.rect.top;
        let left_aligned = reg_dword(ADVANCED, w!("TaskbarAl")) == Some(0);
        let x = if left_aligned {
            // Iconos a la izquierda: el widget va junto al área de notificación.
            let tray = FindWindowExW(Some(tb.hwnd), None, w!("TrayNotifyWnd"), None)
                .ok()
                .and_then(|t| {
                    let mut r = RECT::default();
                    GetWindowRect(t, &raw mut r).ok().map(|()| r.left)
                })
                .unwrap_or(tb.rect.right - (320.0 * s) as i32);
            tray - w - (8.0 * s) as i32
        } else {
            // Iconos centrados: hueco libre a la izquierda. Si el botón de
            // Widgets (el tiempo) está activado, se deja su sitio.
            let widgets = reg_dword(ADVANCED, w!("TaskbarDa")) != Some(0);
            let offset = crate::settings::widget_offset().unwrap_or(if widgets { 168.0 } else { 6.0 });
            tb.rect.left + (offset * s) as i32
        };
        changed |= (w, h) != (self.surf.w, self.surf.h) || (x, tb.rect.top) != self.pos;
        self.surf.resize(w, h);
        self.pos = (x, tb.rect.top);
        if self.owner != tb.hwnd {
            // Ventana "propiedad" de la barra de tareas: se queda siempre
            // encima de ella, y si un juego tapa la barra, tapa también esto.
            SetWindowLongPtrW(self.surf.hwnd, GWLP_HWNDPARENT, tb.hwnd.0 as isize);
            self.owner = tb.hwnd;
        }
        if !self.blocked && IsWindowVisible(self.surf.hwnd).as_bool() {
            self.raise(tb.hwnd);
        }
        self.relayout = false;
        // Solo se repinta si algo cambió: con la barra quieta, cero trabajo.
        self.dirty |= changed;
        true
    }

    /// Vuelve a poner el widget encima de la barra de tareas.
    ///
    /// Ser "propiedad" de la barra no basta: al salir de una pantalla
    /// completa, Explorer sube la barra al frente de las ventanas siempre
    /// encima y el widget se queda detrás, invisible, hasta que algo lo vuelve
    /// a subir.
    unsafe fn raise(&self, taskbar: HWND) {
        if !above(self.surf.hwnd, taskbar) {
            let _ = SetWindowPos(
                self.surf.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }

    /// Un fotograma. Devuelve `true` cuando el widget acaba de esconderse del todo.
    #[allow(clippy::too_many_lines)]
    unsafe fn tick(&mut self, gfx: &Gfx, theme: &Theme, levels: &Levels) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;

        if self.hide_at.is_some_and(|t| now >= t) {
            if self.hover || self.held_until.is_some_and(|t| now < t) {
                // Con el ratón encima, o justo tras usar un botón, no se va.
                self.hide_at = Some(now + Duration::from_millis(1500));
            } else {
                self.hide_at = None;
                self.want = false;
            }
        }
        if self.relayout || now.duration_since(self.last_check) >= Duration::from_millis(1000) {
            self.last_check = now;
            let was = self.blocked;
            self.place(gfx);
            if self.blocked != was {
                self.dirty = true;
            }
        }

        let target = if self.want && !self.blocked { 1.0 } else { 0.0 };
        let old_alpha = self.alpha;
        let step = dt / 0.18;
        if target > self.alpha {
            self.alpha = (self.alpha + step).min(1.0);
        } else if target < self.alpha {
            self.alpha = (self.alpha - step).max(0.0);
        }

        if self.alpha == 0.0 && !self.want && self.idle_ok && !self.idle {
            // Se fue la canción: queda el botón, ya sin capturar audio.
            self.idle = true;
            self.want = true;
            self.relayout = true;
            self.bars = [0.0; BANDS];
            return true;
        }
        if self.alpha == 0.0 && !self.want {
            // Fuera del todo: sin temporizador ni captura hasta la próxima canción.
            let _ = KillTimer(Some(self.surf.hwnd), T_FRAME);
            let _ = ShowWindow(self.surf.hwnd, SW_HIDE);
            hook_wheel(false);
            self.visible = false;
            self.idle = false;
            self.bars = [0.0; BANDS];
            return true;
        }

        // Colores: fundido hacia los de la carátula (unos 0,4 s).
        let goal = self.goal_colors(theme);
        if self.col_set {
            let k = 1.0 - (-dt / 0.12).exp();
            for (c, g) in self.col.iter_mut().zip(goal) {
                let d = (c.r - g.r).abs() + (c.g - g.g).abs() + (c.b - g.b).abs();
                if d > 0.003 {
                    *c = mix(*c, g, k);
                    self.dirty = true;
                } else {
                    *c = g;
                }
            }
        } else {
            self.col = goal;
            self.col_set = true;
        }

        // Barras: subida rápida, bajada suave.
        let mut moved = 0f32;
        let heard = std::array::from_fn(|i| if self.np.playing { levels.get(i) } else { 0.0 });
        let heard = self.gain.apply(dt, &heard);
        for (i, t) in heard.into_iter().enumerate() {
            let k = if t > self.bars[i] { 0.6 } else { 0.2 };
            let v = self.bars[i] + (t - self.bars[i]) * k;
            moved += (v - self.bars[i]).abs();
            self.bars[i] = v;
        }
        if let Some((_, at)) = self.vol_shown {
            // Se ve 1,3 s y se funde; mientras, cada fotograma cuenta.
            if now.duration_since(at) > VOL_SHOW {
                self.vol_shown = None;
            }
            self.dirty = true;
        }
        if let Some(at) = self.press {
            if now.duration_since(at).as_secs_f32() >= PRESS {
                self.press = None;
            }
            self.dirty = true;
        }
        if self.card() && !self.idle {
            self.animate_waves(dt);
            // Sonando, la tarjeta se mueve siempre (olas y progreso).
            if self.np.playing || self.amp > 0.01 || self.marquee {
                self.dirty = true;
            }
        }

        if self.alpha == 0.0 {
            if IsWindowVisible(self.surf.hwnd).as_bool() {
                let _ = ShowWindow(self.surf.hwnd, SW_HIDE);
            }
            return false;
        }
        if !(self.dirty || moved > 0.004 || (self.alpha - old_alpha).abs() > f32::EPSILON) {
            return false; // nada cambió: ni un píxel que repintar
        }
        self.dirty = false;
        self.draw(gfx, theme);
        self.surf.present(self.pos.0, self.pos.1, self.alpha);
        if !IsWindowVisible(self.surf.hwnd).as_bool() {
            let _ = ShowWindow(self.surf.hwnd, SW_SHOWNOACTIVATE);
            if !self.owner.is_invalid() {
                self.raise(self.owner);
            }
        }
        false
    }

    /// Colores a los que debe llegar el widget: los de la carátula, ajustados
    /// para leerse sobre la barra; o el acento de la app si no hay.
    fn goal_colors(&self, theme: &Theme) -> [D2D1_COLOR_F; 2] {
        match self.pal.filter(|_| self.card()) {
            Some((a, b)) => [rgba(art::readable(a, theme.light), 1.0), rgba(art::readable(b, theme.light), 1.0)],
            None => [theme.accent, theme.accent],
        }
    }

    #[allow(clippy::too_many_lines)]
    unsafe fn draw(&self, gfx: &Gfx, theme: &Theme) {
        if self.idle {
            self.draw_idle(gfx, theme);
            return;
        }
        if self.card() {
            self.draw_card(gfx, theme);
            return;
        }
        let s = self.scale;
        let (w, h) = (self.surf.w as f32, self.surf.h as f32);
        let fg = theme.fg();
        let rt = &self.surf.rt;
        rt.BeginDraw();
        // Casi transparente pero no del todo: así todo el rectángulo recibe clics.
        rt.Clear(Some(&rgba(0, 1.0 / 255.0)));
        let pad = (h - 40.0 * s).max(0.0) / 2.0;
        let [c0, c1] = self.col;
        if self.hover {
            // Al pasar el ratón, el fondo toma el color de la canción.
            let mut tint = if self.card() { mix(rgba(fg, 1.0), c0, 0.7) } else { rgba(fg, 1.0) };
            tint.a = if self.card() { 0.13 } else { 0.08 };
            self.surf.fill(&rrect(2.0 * s, pad, w - 2.0 * s, h - pad, 6.0 * s), tint);
        }

        // Carátula
        let a = ART * s;
        let (ax, ay) = (8.0 * s, (h - a) / 2.0);
        // Halo del color de la carátula detrás de ella.
        if self.card() && self.art.is_some() {
            let stops = [
                D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { a: 0.5, ..c0 } },
                D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { a: 0.0, ..c0 } },
            ];
            if let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) {
                let center = Vector2 { X: ax + a / 2.0, Y: h / 2.0 };
                let r = a / 2.0 + 7.0 * s;
                let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                    center,
                    gradientOriginOffset: Vector2 { X: 0.0, Y: 0.0 },
                    radiusX: r,
                    radiusY: r,
                };
                if let Ok(brush) = rt.CreateRadialGradientBrush(&raw const props, None, &coll) {
                    let e = D2D1_ELLIPSE { point: center, radiusX: r, radiusY: r };
                    rt.FillEllipse(&raw const e, &brush);
                }
            }
        }
        let art_rect = rrect(ax, ay, ax + a, ay + a, 4.0 * s);
        match &self.art {
            Some((bmp, size)) => {
                if let Ok(brush) = rt.CreateBitmapBrush(bmp, None, None) {
                    let k = a / *size as f32;
                    brush.SetTransform(&Matrix3x2 { M11: k, M12: 0.0, M21: 0.0, M22: k, M31: ax, M32: ay });
                    rt.FillRoundedRectangle(&raw const art_rect, &brush);
                }
            }
            None => self.surf.fill(&art_rect, rgba(fg, 0.12)),
        }

        // Texto
        let tx = ax + a + 10.0 * s;
        let mut text_w = 0f32;
        if let Some(t) = &self.title {
            text_w = text_w.max(text_width(t));
            self.surf.text(t, tx, h / 2.0 - 18.0 * s, rgba(fg, 0.95));
        }
        let vol = self.vol_fade();
        if let Some(t) = &self.artist {
            text_w = text_w.max(text_width(t));
            if vol.1 <= 0.0 {
                self.surf.text(t, tx, h / 2.0 + 0.5 * s, rgba(fg, 0.6));
            }
        }
        if vol.1 > 0.0 {
            let room = text_w.clamp(90.0 * s, TEXT_W * s);
            self.draw_volume(gfx, (tx, tx + room), h / 2.0 + 9.0 * s, fg, vol);
        }

        // Barras: llenan todo lo que queda a la derecha del texto.
        let (bw, gap) = (BAR_W * s, BAR_GAP * s);
        let (left, right) = (tx + text_w.min(TEXT_W * s) + 14.0 * s, w - 12.0 * s);
        let n = ((right - left + gap) / (bw + gap)).max(2.0) as usize;
        let bars = crate::bars::spread(&self.bars, n);
        let bx = right - (n as f32 * (bw + gap) - gap);
        let (min_h, max_h) = (BAR_W * s, crate::bars::MAX_H * s);
        // En silencio las barras se funden en una línea continua (en vez de
        // una fila de puntos); en cuanto suena algo, la línea se va.
        let loud = self.bars.iter().copied().fold(0.0, f32::max);
        let line = 1.0 - smoothstep(0.0, 0.12, loud);
        if line > 0.01 {
            let x1 = right;
            let y = if self.flat { f32::midpoint(h, max_h) - min_h } else { (h - min_h) / 2.0 };
            let stops = [
                D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { a: 0.72 * line, ..c0 } },
                D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { a: 0.72 * line, ..c1 } },
            ];
            if let Ok(coll) = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) {
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: Vector2 { X: bx, Y: y },
                    endPoint: Vector2 { X: x1, Y: y },
                };
                if let Ok(brush) = rt.CreateLinearGradientBrush(&raw const props, None, &coll) {
                    let r = rrect(bx, y, x1, y + min_h, min_h / 2.0);
                    rt.FillRoundedRectangle(&raw const r, &brush);
                }
            }
        }
        for (i, v) in bars.iter().enumerate() {
            let bh = min_h + (max_h - min_h) * v;
            let x = bx + i as f32 * (bw + gap);
            // Centradas, o todas apoyadas en la misma base (la de la barra más alta).
            let y = if self.flat { f32::midpoint(h, max_h) - bh } else { (h - bh) / 2.0 };
            // Degradado de graves a agudos entre los dos colores de la carátula.
            // y, según lo fuerte que suene cada una, más oscuro o más claro.
            let mut c = crate::bars::tone(mix(c0, c1, i as f32 / (n - 1) as f32), bh / s);
            c.a = crate::bars::alpha(bh / s) * (1.0 - line);
            if c.a > 0.005 {
                self.surf.fill(&rrect(x, y, x + bw, y + bh, bw / 2.0), c);
            }
        }
        let _ = rt.EndDraw(None, None);
    }

    /// El botón de reposo: un altavoz o, al girar la rueda, el volumen.
    unsafe fn draw_idle(&self, gfx: &Gfx, theme: &Theme) {
        let s = self.scale;
        let (w, h) = (self.surf.w as f32, self.surf.h as f32);
        let fg = theme.fg();
        let rt = &self.surf.rt;
        rt.BeginDraw();
        // Casi transparente pero no del todo: así todo el botón recibe clics.
        rt.Clear(Some(&rgba(0, 1.0 / 255.0)));
        if self.hover {
            let pad = (h - 40.0 * s).max(0.0) / 2.0;
            self.surf.fill(&rrect(2.0 * s, pad, w - 2.0 * s, h - pad, 6.0 * s), rgba(fg, 0.1));
        }
        let (cx, cy) = (w / 2.0, h / 2.0);
        if let Some((v, _)) = self.vol_shown {
            let pct = format!("{}%", (v * 100.0).round() as u32);
            if let Some(t) = gfx.layout(&pct, &gfx.ui, 12.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, w) {
                self.surf.text(&t, cx - text_width(&t) / 2.0, cy - 8.5 * s, rgba(fg, 0.95));
            }
        } else {
            let pose = self.press.map_or(PressPose::REST, |at| PressPose::at(at.elapsed().as_secs_f32()));
            self.draw_speaker(gfx, theme, (cx, cy), &pose);
            self.draw_logo_bars(theme, (cx, cy), &pose);
        }
        let _ = rt.EndDraw(None, None);
    }

    /// El altavoz: cuerpo redondeado y dos ondas del color de la app.
    unsafe fn draw_speaker(&self, gfx: &Gfx, theme: &Theme, (cx, cy): (f32, f32), pose: &PressPose) {
        if pose.speaker <= 0.0 {
            return;
        }
        let rt = &self.surf.rt;
        let brush = &self.surf.brush;
        let round = self.round.as_ref();
        let s = self.scale * pose.size;
        let p = |x: f32, y: f32| Vector2 { X: cx + (x + 1.0) * s, Y: cy + y * s };
        // Todo opaco dentro de una capa: así los trazos que se pisan no se
        // oscurecen al fundirse.
        let Ok(layer) = rt.CreateLayer(None) else { return };
        let params = D2D1_LAYER_PARAMETERS {
            contentBounds: D2D_RECT_F { left: 0.0, top: 0.0, right: self.surf.w as f32, bottom: self.surf.h as f32 },
            geometricMask: std::mem::ManuallyDrop::new(None),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: pose.speaker * if self.hover { 1.0 } else { 0.9 },
            opacityBrush: std::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS_NONE,
        };
        rt.PushLayer(&raw const params, &layer);
        brush.SetColor(&rgba(theme.fg(), 1.0));
        let horn = [p(-9.0, -2.6), p(-6.2, -2.6), p(-1.6, -6.4), p(-1.6, 6.4), p(-6.2, 2.6), p(-9.0, 2.6)];
        if let Some(g) = poly(gfx, &horn) {
            rt.FillGeometry(&g, brush, None);
            rt.DrawGeometry(&g, brush, 1.5 * s, round);
        }
        brush.SetColor(&raw const theme.accent);
        for rad in [4.0f32, 8.0] {
            let at = |i: i32| {
                let a = (i as f32 / 12.0 - 0.5) * std::f32::consts::FRAC_PI_2;
                p(-1.2 + rad * a.cos(), rad * a.sin())
            };
            for i in 0..12 {
                rt.DrawLine(at(i), at(i + 1), brush, 1.6 * s, round);
            }
        }
        rt.PopLayer();
    }

    /// Las cuatro barras del logo de la app, en pleno baile.
    unsafe fn draw_logo_bars(&self, theme: &Theme, (cx, cy): (f32, f32), pose: &PressPose) {
        if pose.bars <= 0.0 {
            return;
        }
        let s = self.scale;
        let c = D2D1_COLOR_F { a: pose.bars, ..theme.accent };
        for (i, &(h, y)) in LOGO_BARS.iter().enumerate() {
            let x = cx + (i as f32 - 1.5) * 3.9 * s;
            let half = (h * pose.heights[i]).max(2.6) / 2.0 * s;
            let (y, w) = (cy + y * s, 1.3 * s);
            self.surf.fill(&rrect(x - w, y - half, x + w, y + half, w), c);
        }
    }

    /// Volumen que se enseña y su opacidad (0 = nada): entra al momento y
    /// se funde en los últimos 0,3 s.
    fn vol_fade(&self) -> (f32, f32) {
        self.vol_shown.map_or((0.0, 0.0), |(v, at)| {
            let left = VOL_SHOW.saturating_sub(at.elapsed()).as_secs_f32();
            (v, (left / 0.3).clamp(0.0, 1.0))
        })
    }

    /// Altavoz, barra y porcentaje, centrados en `cy`, entre `x0` y `x1`.
    unsafe fn draw_volume(&self, gfx: &Gfx, (x0, x1): (f32, f32), cy: f32, fg: u32, (v, a): (f32, f32)) {
        let s = self.scale;
        let rt = &self.surf.rt;
        let brush = &self.surf.brush;
        let round = self.round.as_ref();
        // Del mismo color que la línea de tiempo: el primero de la paleta de
        // la carátula en las tarjetas; si no, el color de la canción.
        let main = match self.swatch.first() {
            Some(&c) if self.card() => rgba(c, 1.0),
            _ => self.col[0],
        };
        let c = D2D1_COLOR_F { a, ..main };
        // Altavoz: cuerpo y cono.
        brush.SetColor(&rgba(fg, 0.9 * a));
        let body = rrect(x0, cy - 2.5 * s, x0 + 3.0 * s, cy + 2.5 * s, 0.6 * s);
        rt.FillRoundedRectangle(&raw const body, brush);
        let cone = [
            Vector2 { X: x0 + 2.0 * s, Y: cy - 2.5 * s },
            Vector2 { X: x0 + 7.0 * s, Y: cy - 6.0 * s },
            Vector2 { X: x0 + 7.0 * s, Y: cy + 6.0 * s },
            Vector2 { X: x0 + 2.0 * s, Y: cy + 2.5 * s },
        ];
        if let Some(g) = poly(gfx, &cone) {
            rt.FillGeometry(&g, brush, None);
        }
        let pct = gfx.layout(&format!("{}%", (v * 100.0).round() as u32), &gfx.ui, 12.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD, 60.0 * s);
        let pw = pct.as_ref().map_or(0.0, text_width);
        let (bx0, bx1) = (x0 + 13.0 * s, x1 - pw - 8.0 * s);
        brush.SetColor(&rgba(fg, 0.22 * a));
        rt.DrawLine(Vector2 { X: bx0, Y: cy }, Vector2 { X: bx1, Y: cy }, brush, 4.0 * s, round);
        if v > 0.0 {
            brush.SetColor(&raw const c);
            let xe = bx0 + (bx1 - bx0) * v.clamp(0.0, 1.0);
            rt.DrawLine(Vector2 { X: bx0, Y: cy }, Vector2 { X: xe.max(bx0 + 0.5), Y: cy }, brush, 4.0 * s, round);
        }
        if let Some(t) = &pct {
            self.surf.text(t, x1 - pw, cy - 8.5 * s, rgba(fg, 0.95 * a));
        }
    }

    /// Segundos de canción ahora mismo (sonando, avanza solo).
    fn position(&self) -> f64 {
        let run = if self.np.playing { self.t_at.elapsed().as_secs_f64() } else { 0.0 };
        let p = self.t_pos + run;
        if self.np.dur > 0.0 {
            p.clamp(0.0, self.np.dur)
        } else {
            p.max(0.0)
        }
    }

    /// Las olas: sus fases corren despacio y su alto sigue, suavizado, al
    /// audio de su grupo de bandas (de graves a agudos). Nada salta.
    fn animate_waves(&mut self, dt: f32) {
        let playing = self.np.playing;
        self.amp += (if playing { 1.0 } else { 0.0 } - self.amp) * (dt * 3.0).min(1.0);
        let loud = self.bars.iter().copied().fold(0.0, f32::max).min(1.0);
        self.swell.step(dt, if playing { loud } else { 0.0 }, playing);
        self.waves.step(dt, &self.bars, playing);
    }

    /// Qué hay bajo `x`: uno de los botones o, si no, abrir MusicRG.
    fn hit(&self, x: f32) -> Action {
        if self.idle || !self.card() || x < 0.0 {
            return Action::Open;
        }
        let l = card_layout(self.scale);
        for (cx, a) in l.buttons.iter().zip([Action::Toggle, Action::Next]) {
            if (x - cx).abs() <= l.btn_r {
                return a;
            }
        }
        Action::Open
    }

    /// Fracción (0-1) de la línea de tiempo bajo (`x`, `y`), o `None` si
    /// ahí no está o no se puede mover (estilo clásico, sin duración, la app
    /// no deja).
    fn seek_at(&self, x: f32, y: f32) -> Option<f64> {
        if self.idle {
            return None;
        }
        if !self.card() || !self.caps.seek || self.np.dur <= 0.0 {
            return None;
        }
        let s = self.scale;
        let l = card_layout(s);
        let base = f32::midpoint(self.surf.h as f32, CARD_H * s) - 9.0 * s;
        let r = 4.5 * s;
        let zone = SeekZone { x0: l.x0 + r, x1: l.x1 - r, base, reach: 8.0 * s };
        zone.fraction(x, y)
    }

    /// Botón pulsado: si es en la línea de tiempo, empieza a arrastrarla.
    fn start_drag(&mut self, x: f32, y: f32) -> bool {
        self.drag = self.seek_at(x, y);
        self.dirty |= self.drag.is_some();
        self.drag.is_some()
    }

    /// Ratón movido con el botón pulsado: la posición sigue al ratón
    /// (aunque se salga de la barra, como cualquier barra de Windows).
    fn move_drag(&mut self, x: f32, _y: f32) {
        if self.drag.is_none() {
            return;
        }
        let s = self.scale;
        let l = card_layout(s);
        let r = 4.5 * s;
        self.drag = Some(SeekZone::clamp_x(l.x0 + r, l.x1 - r, x));
        self.dirty = true;
    }

    /// Botón soltado: los segundos a los que saltar, si se estaba arrastrando.
    /// La posición prevista se queda ya (sin esperar a que la app avise).
    fn end_drag(&mut self, x: f32, y: f32) -> Option<f64> {
        self.drag?;
        self.move_drag(x, y);
        let f = self.drag.take()?;
        let secs = f * self.np.dur;
        self.t_pos = secs;
        self.t_at = Instant::now();
        self.dirty = true;
        Some(secs)
    }

    /// Posición que se pinta: la del arrastre o la de la canción.
    fn shown_position(&self) -> f64 {
        self.drag.map_or_else(|| self.position(), |f| f * self.np.dur)
    }

    /// Estilo dinámico (One UI 9) sobre fondo transparente: carátula,
    /// "Título · Artista", progreso con cinco olas de colores de la carátula
    /// y botones redondos.
    #[allow(clippy::too_many_lines)]
    unsafe fn draw_card(&self, gfx: &Gfx, theme: &Theme) {
        let fg = theme.fg();
        let s = self.scale;
        let (w, h) = (self.surf.w as f32, self.surf.h as f32);
        let rt = &self.surf.rt;
        let brush = &self.surf.brush;
        let l = card_layout(s);
        rt.BeginDraw();
        rt.Clear(Some(&rgba(0, 1.0 / 255.0)));
        let c0 = self.col[0];

        // Fondo transparente: solo se marca un poco al pasar el ratón.
        let (ct, cb) = ((h - CARD_H * s) / 2.0, f32::midpoint(h, CARD_H * s));
        if self.hover {
            self.surf.fill(&rrect(l.margin, ct, w - l.margin, cb, 8.0 * s), rgba(fg, 0.08));
        }

        // Carátula
        let a = CARD_ART * s;
        let (ax, ay) = (l.art_x, (h - a) / 2.0);
        let art_rect = rrect(ax, ay, ax + a, ay + a, 7.0 * s);
        match &self.art {
            Some((bmp, size)) => {
                if let Ok(b) = rt.CreateBitmapBrush(bmp, None, None) {
                    let k = a / *size as f32;
                    b.SetTransform(&Matrix3x2 { M11: k, M12: 0.0, M21: 0.0, M22: k, M31: ax, M32: ay });
                    rt.FillRoundedRectangle(&raw const art_rect, &b);
                }
            }
            None => self.surf.fill(&art_rect, rgba(fg, 0.12)),
        }

        // "Título · Artista" (o el volumen, recién girada la rueda)
        let ty = ct + 4.0 * s;
        let vol = self.vol_fade();
        if vol.1 > 0.0 {
            self.draw_volume(gfx, (l.x0, l.x1), ty + 9.0 * s, fg, vol);
        } else if self.marquee {
            // No cabe: corre a la izquierda en bucle, con los bordes fundidos.
            let total = self.card_text_w();
            let (off, period) = marquee_offset(self.marquee_at.elapsed().as_secs_f32(), total, s);
            let bounds = D2D_RECT_F { left: l.x0, top: ty - 2.0 * s, right: l.x1, bottom: ty + 20.0 * s };
            let layer = rt.CreateLayer(None).ok();
            let mask = fade_mask(rt, l.x0, l.x1, s);
            if let (Some(layer), Some(mask)) = (&layer, mask) {
                let params = D2D1_LAYER_PARAMETERS {
                    contentBounds: bounds,
                    geometricMask: std::mem::ManuallyDrop::new(None),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Matrix3x2::identity(),
                    opacity: 1.0,
                    opacityBrush: std::mem::ManuallyDrop::new(Some(mask)),
                    layerOptions: D2D1_LAYER_OPTIONS_NONE,
                };
                rt.PushLayer(&raw const params, layer);
                self.draw_card_text(fg, l.x0 - off, ty);
                self.draw_card_text(fg, l.x0 - off + period, ty);
                rt.PopLayer();
                drop(std::mem::ManuallyDrop::into_inner(params.opacityBrush));
            } else {
                rt.PushAxisAlignedClip(&raw const bounds, D2D1_ANTIALIAS_MODE_ALIASED);
                self.draw_card_text(fg, l.x0 - off, ty);
                self.draw_card_text(fg, l.x0 - off + period, ty);
                rt.PopAxisAlignedClip();
            }
        } else {
            self.draw_card_text(fg, l.x0, ty);
        }

        // Progreso
        let base = cb - 9.0 * s;
        let r = 4.5 * s;
        let frac = (self.np.dur > 0.0).then(|| (self.shown_position() / self.np.dur) as f32);
        let xt = frac.map_or(l.x1, |f| l.x0 + r + (l.x1 - l.x0 - 2.0 * r) * f);
        let pal: Vec<D2D1_COLOR_F> = if self.swatch.is_empty() {
            let cream = mix(c0, rgba(0x00ff_ffff, 1.0), 0.75);
            vec![c0, mix(c0, rgba(0x00ff_ffff, 1.0), 0.3), c0, mix(c0, rgba(0, 1.0), 0.2), cream]
        } else {
            self.swatch.iter().map(|&c| rgba(c, 1.0)).collect()
        };
        if self.style == WidgetStyle::V2 {
            let max_h = (base - (ct + 19.0 * s)).max(6.0 * s);
            self.draw_swell(gfx, fg, (l.x0, xt, l.x1), (base, max_h), frac.is_some(), pal[0]);
        } else {
            let round = self.round.as_ref();
            if frac.is_some() {
                brush.SetColor(&rgba(fg, 0.28));
                rt.DrawLine(Vector2 { X: xt + r, Y: base }, Vector2 { X: l.x1, Y: base }, brush, 2.0 * s, round);
            }
            // Las olas: anchas, bajas y translúcidas, superpuestas, la más alta
            // detrás, desde el principio de la barra; cada una se aclara hacia arriba.
            let span = xt - l.x0;
            if self.amp > 0.01 && span > 12.0 * s {
                let max_h = (base - (ct + 19.0 * s)).max(6.0 * s) * 0.9;
                let step = 1.0 * s;
                for i in 0..crate::waves::COUNT {
                    let hh = self.amp * self.waves.crest(i) * max_h;
                    let mut pts = vec![Vector2 { X: l.x0, Y: base }];
                    let mut x = l.x0;
                    loop {
                        let up = self.amp * max_h * self.waves.height(i, (x - l.x0) / s, span / s);
                        pts.push(Vector2 { X: x, Y: base - up });
                        if x >= xt {
                            break;
                        }
                        x = (x + step).min(xt);
                    }
                    if let Some(geo) = poly(gfx, &pts) {
                        let c = pal[i % pal.len()];
                        let stops = [
                            D2D1_GRADIENT_STOP { position: 0.0, color: D2D1_COLOR_F { a: 0.5, ..c } },
                            D2D1_GRADIENT_STOP { position: 1.0, color: D2D1_COLOR_F { a: 0.9, ..c } },
                        ];
                        let grad = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).and_then(|coll| {
                            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                startPoint: Vector2 { X: 0.0, Y: base - hh },
                                endPoint: Vector2 { X: 0.0, Y: base },
                            };
                            rt.CreateLinearGradientBrush(&raw const props, None, &coll)
                        });
                        if let Ok(g) = grad {
                            rt.FillGeometry(&geo, &g, None);
                        } else {
                            brush.SetColor(&D2D1_COLOR_F { a: 0.8, ..c });
                            rt.FillGeometry(&geo, brush, None);
                        }
                    }
                }
            }
            // La base: gruesa desde el principio, del color principal.
            let band = [
                Vector2 { X: l.x0, Y: base - 1.4 * s },
                Vector2 { X: xt, Y: base - 2.2 * s },
                Vector2 { X: xt, Y: base + 2.2 * s },
                Vector2 { X: l.x0, Y: base + 1.4 * s },
            ];
            if let Some(geo) = poly(gfx, &band) {
                brush.SetColor(&raw const pal[0]);
                rt.FillGeometry(&geo, brush, None);
            }
            // El punto: del color principal, sin anillo; solo un filo muy fino
            // para que no se pierda sobre fondos del mismo color.
            if frac.is_some() {
                let e = D2D1_ELLIPSE { point: Vector2 { X: xt, Y: base }, radiusX: 4.5 * s, radiusY: 4.5 * s };
                brush.SetColor(&raw const pal[0]);
                rt.FillEllipse(&raw const e, brush);
                brush.SetColor(&rgba(0x00ff_ffff, 0.35));
                rt.DrawEllipse(&raw const e, brush, 0.6 * s, None);
            }
        }

        // Botones: play/pausa suelto y siguiente en un círculo tenue.
        let hovered = self.hit(self.mouse_x);
        let cy = h / 2.0;
        for (&bx, act) in l.buttons.iter().zip([Action::Toggle, Action::Next]) {
            // "Siguiente" sin permiso de la app: atenuado y sin reacción al ratón.
            let enabled = act != Action::Next || self.caps.next;
            let over = hovered == act && self.hover && enabled;
            let disc = match (act, over) {
                (_, true) => 0.16,
                (Action::Next, false) => 0.09,
                _ => 0.0,
            };
            if disc > 0.0 {
                let e = D2D1_ELLIPSE { point: Vector2 { X: bx, Y: cy }, radiusX: l.btn_r, radiusY: l.btn_r };
                brush.SetColor(&rgba(fg, if enabled { disc } else { disc * 0.5 }));
                rt.FillEllipse(&raw const e, brush);
            }
            let alpha = match (enabled, over) {
                (false, _) => 0.32,
                (true, true) => 1.0,
                (true, false) => 0.85,
            };
            brush.SetColor(&rgba(fg, alpha));
            self.draw_icon(gfx, act, bx, cy, s);
        }
        let _ = rt.EndDraw(None, None);
    }


    /// Ancho de "Título · Artista" en la tarjeta.
    fn card_text_w(&self) -> f32 {
        let t = self.title.as_ref().map_or(0.0, text_width);
        t + self.artist.as_ref().map_or(0.0, |a| 4.0 * self.scale + text_width(a))
    }

    /// "Título · Artista" desde `x`.
    unsafe fn draw_card_text(&self, fg: u32, x: f32, ty: f32) {
        let s = self.scale;
        let mut tx = x;
        if let Some(t) = &self.title {
            self.surf.text(t, tx, ty, rgba(fg, 0.95));
            tx += text_width(t) + 4.0 * s;
        }
        if let Some(t) = &self.artist {
            self.surf.text(t, tx, ty + 0.5 * s, rgba(fg, 0.6));
        }
    }

    /// Progreso del estilo Pro (`swell`): olas rellenas sobre lo escuchado,
    /// el punto como un aro claro relleno del color y, tras un hueco, lo que
    /// falta en una línea igual de gruesa.
    unsafe fn draw_swell(
        &self,
        gfx: &Gfx,
        fg: u32,
        (x0, xt, x1): (f32, f32, f32),
        (base, max_h): (f32, f32),
        thumb: bool,
        main: D2D1_COLOR_F,
    ) {
        let s = self.scale;
        let rt = &self.surf.rt;
        let brush = &self.surf.brush;
        let round = self.round.as_ref();
        let white = rgba(0x00ff_ffff, 1.0);
        // En una barra clara el blanco no se vería: se queda en un tono claro.
        let crest = if fg == 0x00ff_ffff { white } else { mix(main, white, 0.5) };
        let line = 4.0 * s;
        let r = 4.6 * s;
        if thumb {
            let from = xt + r + 1.0 * s + 2.5 * s + line / 2.0;
            if from < x1 - line / 2.0 {
                brush.SetColor(&D2D1_COLOR_F { a: 0.42, ..mix(main, rgba(fg, 1.0), 0.7) });
                rt.DrawLine(Vector2 { X: from, Y: base }, Vector2 { X: x1 - line / 2.0, Y: base }, brush, line, round);
            }
        }
        let span = xt - x0;
        if self.amp > 0.01 && span > 4.0 * s {
            let n = (span / s).ceil() as usize;
            for l in &crate::swell::LAYERS {
                let mut pts: Vec<_> = (0..=n)
                    .map(|i| {
                        let u = i as f32 / n as f32;
                        let h = self.amp * s * self.swell.height(l, u, span / s, max_h / s);
                        Vector2 { X: x0 + span * u, Y: base - line * 0.4 * (u * span / line).min(1.0) - h }
                    })
                    .collect();
                pts.push(Vector2 { X: xt, Y: base });
                pts.push(Vector2 { X: x0, Y: base });
                if let Some(g) = poly(gfx, &pts) {
                    brush.SetColor(&D2D1_COLOR_F { a: l.alpha, ..mix(main, crest, l.white) });
                    rt.FillGeometry(&g, brush, None);
                }
            }
        }
        brush.SetColor(&raw const main);
        rt.DrawLine(Vector2 { X: x0 + line / 2.0, Y: base }, Vector2 { X: xt.max(x0 + line / 2.0), Y: base }, brush, line, round);
        if thumb {
            let e = D2D1_ELLIPSE { point: Vector2 { X: xt, Y: base }, radiusX: r, radiusY: r };
            rt.FillEllipse(&raw const e, brush);
            brush.SetColor(&raw const white);
            rt.DrawEllipse(&raw const e, brush, 1.5 * s, None);
        }
    }

    /// Icono de un botón (play/pausa, anterior, siguiente) centrado en
    /// (`bx`, `cy`), del color que ya tenga el pincel; `u` es la escala.
    unsafe fn draw_icon(&self, gfx: &Gfx, act: Action, bx: f32, cy: f32, u: f32) {
        let rt = &self.surf.rt;
        let brush = &self.surf.brush;
        match act {
            Action::Toggle if self.np.playing => {
                for dx in [-3.2, 1.2] {
                    let b = rrect(bx + dx * u, cy - 5.5 * u, bx + (dx + 2.0) * u, cy + 5.5 * u, 1.0 * u);
                    rt.FillRoundedRectangle(&raw const b, brush);
                }
            }
            Action::Toggle => {
                let tri = [
                    Vector2 { X: bx - 3.5 * u, Y: cy - 6.0 * u },
                    Vector2 { X: bx + 5.5 * u, Y: cy },
                    Vector2 { X: bx - 3.5 * u, Y: cy + 6.0 * u },
                ];
                if let Some(g) = poly(gfx, &tri) {
                    rt.FillGeometry(&g, brush, None);
                }
            }
            _ => {
                // Siguiente; el anterior es el mismo, dado la vuelta.
                let d = if act == Action::Next { 1.0 } else { -1.0 };
                let tri = [
                    Vector2 { X: bx - 3.5 * u * d, Y: cy - 4.0 * u },
                    Vector2 { X: bx + 2.0 * u * d, Y: cy },
                    Vector2 { X: bx - 3.5 * u * d, Y: cy + 4.0 * u },
                ];
                if let Some(g) = poly(gfx, &tri) {
                    rt.FillGeometry(&g, brush, None);
                }
                let (x0, x1) = if d > 0.0 { (bx + 2.4 * u, bx + 3.8 * u) } else { (bx - 3.8 * u, bx - 2.4 * u) };
                let bar = rrect(x0, cy - 4.0 * u, x1, cy + 4.0 * u, 0.7 * u);
                rt.FillRoundedRectangle(&raw const bar, brush);
            }
        }
    }
}

/// Medidas de la tarjeta del estilo dinámico (en píxeles, ya escaladas).
struct CardLayout {
    margin: f32,
    art_x: f32,
    /// Columna del texto y del progreso.
    x0: f32,
    x1: f32,
    buttons: [f32; 2],
    btn_r: f32,
}

/// Franja de la línea de tiempo de la tarjeta: de `x0` a `x1` (los centros
/// del punto en 0 % y 100 %), a la altura `base`, con `reach` px de margen
/// arriba y abajo para acertar con el dedo/ratón.
#[derive(Clone, Copy, Debug)]
struct SeekZone {
    x0: f32,
    x1: f32,
    base: f32,
    reach: f32,
}

impl SeekZone {
    /// Fracción (0-1) bajo (`x`, `y`), o `None` fuera de la franja.
    fn fraction(self, x: f32, y: f32) -> Option<f64> {
        let inside = (y - self.base).abs() <= self.reach && x >= self.x0 - self.reach && x <= self.x1 + self.reach;
        inside.then(|| Self::clamp_x(self.x0, self.x1, x))
    }

    /// Fracción de `x` entre `x0` y `x1`, limitada a 0-1.
    fn clamp_x(x0: f32, x1: f32, x: f32) -> f64 {
        if x1 <= x0 {
            return 0.0;
        }
        f64::from(((x - x0) / (x1 - x0)).clamp(0.0, 1.0))
    }
}

const CARD_H: f32 = 44.0;
const CARD_ART: f32 = 30.0;
/// Lo que queda para el texto y el progreso: la tarjeta mide lo mismo que el
/// mezclador que se abre encima (`mixer::W`).
const CARD_COL: f32 = crate::mixer::W - (3.0 + 6.0 + CARD_ART + 10.0) - (24.0 + 30.0 + 13.0 + 8.0 + 3.0);

fn card_layout(s: f32) -> CardLayout {
    let margin = 3.0 * s;
    let art_x = margin + 6.0 * s;
    let x0 = art_x + CARD_ART * s + 10.0 * s;
    let x1 = x0 + CARD_COL * s;
    let b0 = x1 + 24.0 * s;
    let buttons = [b0, b0 + 30.0 * s];
    CardLayout { margin, art_x, x0, x1, buttons, btn_r: 13.0 * s }
}

/// Texto que corre: se queda quieto un momento al principio de cada vuelta
/// y luego avanza a velocidad fija. Devuelve el desplazamiento y lo que mide
/// una vuelta (texto + hueco), donde se pinta la segunda copia.
fn marquee_offset(t: f32, total: f32, s: f32) -> (f32, f32) {
    const HOLD: f32 = 1.6;
    const SPEED: f32 = 30.0;
    let period = total + 40.0 * s;
    let cycle = HOLD + period / (SPEED * s);
    let u = t % cycle;
    (if u < HOLD { 0.0 } else { (u - HOLD) * SPEED * s }, period)
}

/// Pincel de opacidad que funde los bordes del texto que corre.
unsafe fn fade_mask(rt: &ID2D1DCRenderTarget, x0: f32, x1: f32, s: f32) -> Option<ID2D1Brush> {
    let edge = (12.0 * s / (x1 - x0)).clamp(0.0, 0.4);
    let c = |a: f32| D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a };
    let stops = [
        D2D1_GRADIENT_STOP { position: 0.0, color: c(0.0) },
        D2D1_GRADIENT_STOP { position: edge, color: c(1.0) },
        D2D1_GRADIENT_STOP { position: 1.0 - edge, color: c(1.0) },
        D2D1_GRADIENT_STOP { position: 1.0, color: c(0.0) },
    ];
    let coll = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
    let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
        startPoint: Vector2 { X: x0, Y: 0.0 },
        endPoint: Vector2 { X: x1, Y: 0.0 },
    };
    let b = rt.CreateLinearGradientBrush(&raw const props, None, &coll).ok()?;
    windows::core::Interface::cast(&b).ok()
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let k = ((x - a) / (b - a)).clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

/// Polígono relleno.
unsafe fn poly(gfx: &Gfx, pts: &[Vector2]) -> Option<ID2D1PathGeometry> {
    let (first, rest) = pts.split_first()?;
    let geo = gfx.d2d.CreatePathGeometry().ok()?;
    let sink = geo.Open().ok()?;
    sink.BeginFigure(*first, D2D1_FIGURE_BEGIN_FILLED);
    sink.AddLines(rest);
    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    sink.Close().ok()?;
    Some(geo)
}

// ---------------------------------------------------------------------------
// Aviso de Bloq Mayús
//
// La tarjeta entra creciendo con un pequeño rebote. El candado va a juego con
// los iconos del menú: solo líneas rectas, cuerpo hueco y grillete cuadrado,
// dibujados con geometría para que el grillete se mueva. Solo sube y baja:
// - activar:    el grillete baja, encaja con un "clic" y el cuerpo toma el acento.
// - desactivar: el grillete sube con un pequeño rebote y el cuerpo lo pierde.
// El texto y el grillete no cambian de color; la pastilla de abajo sí.
// Solo se redibuja mientras algo se mueve; en la pausa el hilo duerme.

const OSD_POP: f32 = 0.20; // entrada de la tarjeta
const OSD_LOCK_DELAY: f32 = 0.05; // el candado empieza cuando la tarjeta ya se ve
const OSD_LOCK: f32 = 0.32; // animación del candado
const OSD_HOLD: f32 = 0.8; // quieto en pantalla
const OSD_OUT: f32 = 0.14; // salida
const OSD_SHOWN: f32 = OSD_LOCK_DELAY + OSD_LOCK + OSD_HOLD;

// Candado en unidades propias (caja de ~16 × 16, origen en el centro).
/// Grosor de todas las líneas del candado.
const LOCK_STROKE: f32 = 1.6;
/// Borde exterior del cuerpo: (izquierda, arriba, derecha, abajo).
const BODY: (f32, f32, f32, f32) = (-6.0, -1.0, 6.0, 7.0);
/// Patas del grillete (eje de cada línea) y alto del arco cuadrado.
const SHACKLE_X: f32 = 3.4;
const SHACKLE_H: f32 = 4.6;
/// Las patas acaban justo en el borde de arriba del cuerpo.
const SHACKLE_FOOT: f32 = BODY.1;
/// Cuánto sube el grillete al abrirse.
const SHACKLE_LIFT: f32 = 2.2;

/// Solo en desarrollo: `MUSICRG_OSD_SLOW=10` reproduce la animación 10 veces
/// más lenta para poder verla fotograma a fotograma.
#[cfg(debug_assertions)]
fn osd_slow() -> f32 {
    static SLOW: OnceLock<f32> = OnceLock::new();
    *SLOW.get_or_init(|| {
        std::env::var("MUSICRG_OSD_SLOW").ok().and_then(|v| v.parse().ok()).filter(|v: &f32| *v > 0.0).unwrap_or(1.0)
    })
}
#[cfg(not(debug_assertions))]
fn osd_slow() -> f32 {
    1.0
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}
fn ease_out(x: f32) -> f32 {
    1.0 - (1.0 - x).powi(3)
}
fn ease_in(x: f32) -> f32 {
    x * x * x
}
/// Se pasa un poco y vuelve: da la sensación de "pop".
fn ease_out_back(x: f32) -> f32 {
    let (c1, c3) = (1.70158, 2.70158);
    1.0 + c3 * (x - 1.0).powi(3) + c1 * (x - 1.0).powi(2)
}
fn mix(a: D2D1_COLOR_F, b: D2D1_COLOR_F, k: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: a.r + (b.r - a.r) * k,
        g: a.g + (b.g - a.g) * k,
        b: a.b + (b.b - a.b) * k,
        a: a.a + (b.a - a.a) * k,
    }
}

/// Postura del candado en un instante.
struct LockPose {
    /// Cuánto ha subido el grillete (0 = cerrado).
    lift: f32,
    /// "Clic" al cerrarse: el candado crece un poco y vuelve.
    bump: f32,
    /// 0 = color normal, 1 = color de acento (cerrado / activado).
    accent: f32,
}

impl LockPose {
    fn at(on: bool, u: f32) -> Self {
        if on {
            // Cerrar: baja acelerando y, al tocar el cuerpo, "clic".
            let drop = ease_in(clamp01(u / 0.4));
            let click = clamp01((u - 0.4) / 0.4);
            Self {
                lift: SHACKLE_LIFT * (1.0 - drop),
                bump: 0.12 * (std::f32::consts::PI * click).sin(),
                accent: ease_out(click),
            }
        } else {
            // Abrir: sube con un pequeño rebote.
            Self {
                lift: SHACKLE_LIFT * ease_out_back(clamp01(u / 0.55)),
                bump: 0.0,
                accent: 1.0 - ease_out(clamp01(u / 0.3)),
            }
        }
    }
}

struct Osd {
    surf: Surface,
    start: Option<Instant>,
    pos: (i32, i32),
    alpha: f32,
    /// Estado nuevo de Bloq Mayús que se está mostrando.
    on: bool,
    /// Si la tarjeta entra creciendo (false = ya estaba en pantalla).
    pop: bool,
    s: f32,
    margin: f32,
    card: (f32, f32),
    text: Option<IDWriteTextLayout>,
    fg: u32,
    bg: D2D1_COLOR_F,
    accent: D2D1_COLOR_F,
    shackle: Option<ID2D1PathGeometry>,
    /// Puntas planas y esquinas en inglete: líneas rectas como los iconos.
    square: Option<ID2D1StrokeStyle>,
}

impl Osd {
    unsafe fn new(hwnd: HWND, gfx: &Gfx) -> Option<Self> {
        Some(Self {
            surf: Surface::new(hwnd, gfx)?,
            start: None,
            pos: (0, 0),
            alpha: 0.0,
            on: false,
            pop: true,
            s: 1.0,
            margin: 0.0,
            card: (0.0, 0.0),
            text: None,
            fg: 0x00ff_ffff,
            bg: rgba(0x0020_2020, 0.96),
            accent: rgba(0x00ff_ffff, 1.0),
            shackle: shackle_geometry(gfx),
            square: gfx
                .d2d
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES {
                        startCap: D2D1_CAP_STYLE_FLAT,
                        endCap: D2D1_CAP_STYLE_FLAT,
                        dashCap: D2D1_CAP_STYLE_FLAT,
                        lineJoin: D2D1_LINE_JOIN_MITER,
                        miterLimit: 10.0,
                        dashStyle: D2D1_DASH_STYLE_SOLID,
                        dashOffset: 0.0,
                    },
                    None,
                )
                .ok(),
        })
    }

    unsafe fn show(&mut self, gfx: &Gfx, theme: &Theme, on: bool) {
        let (s, work) = if let Some(tb) = taskbar() {
            (tb.scale, tb.work)
        } else {
            let mut r = RECT::default();
            let _ = SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&raw mut r).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS::default(),
            );
            (1.0, r)
        };
        let label = if on { "Caps Lock on" } else { "Caps Lock off" };
        let Some(text) = gfx.layout(label, &gfx.ui, 13.0 * s, DWRITE_FONT_WEIGHT_NORMAL, 400.0 * s) else {
            return;
        };
        let card_w = (14.0 + 16.0 + 9.0 + 14.0) * s + text_width(&text);
        let card_h = 44.0 * s;
        // Margen transparente para que el rebote (crece más del 100 %) no se corte.
        let margin = (10.0 * s).ceil();
        let w = (card_w + 2.0 * margin).ceil() as i32;
        let h = (card_h + 2.0 * margin).ceil() as i32;
        self.surf.resize(w, h);

        self.s = s;
        self.margin = margin;
        self.card = (card_w.ceil(), card_h);
        self.text = Some(text);
        self.fg = theme.fg();
        self.bg = if theme.light { rgba(0x00f3_f3f3, 0.97) } else { rgba(0x0020_2020, 0.96) };
        self.accent = theme.accent;
        self.on = on;
        // Si ya estaba en pantalla no vuelve a entrar: solo da un pequeño salto.
        self.pop = !(self.start.is_some() && self.alpha > 0.5);
        self.pos = (i32::midpoint(work.left, work.right) - w / 2, work.bottom - h + margin as i32 - (16.0 * s) as i32);
        self.start = Some(Instant::now());
        self.alpha = -1.0; // fuerza el primer present
        let _ = SetWindowPos(self.surf.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        self.tick();
        let _ = ShowWindow(self.surf.hwnd, SW_SHOWNOACTIVATE);
    }

    unsafe fn tick(&mut self) {
        let Some(start) = self.start else { return };
        let t = start.elapsed().as_secs_f32() / osd_slow();
        if t >= OSD_SHOWN + OSD_OUT {
            self.start = None;
            self.alpha = 0.0;
            let _ = KillTimer(Some(self.surf.hwnd), T_OSD);
            let _ = ShowWindow(self.surf.hwnd, SW_HIDE);
            return;
        }

        // Tarjeta: escala, desplazamiento vertical y opacidad.
        let (mut scale, mut alpha, mut rise) = if self.pop {
            let k = clamp01(t / OSD_POP);
            (0.72 + 0.28 * ease_out_back(k), ease_out(clamp01(k * 1.8)), 8.0 * self.s * (1.0 - ease_out(k)))
        } else {
            (1.0 + 0.04 * (std::f32::consts::PI * clamp01(t / 0.2)).sin(), 1.0, 0.0)
        };
        if t > OSD_SHOWN {
            let k = clamp01((t - OSD_SHOWN) / OSD_OUT);
            scale *= 1.0 - 0.08 * ease_in(k);
            alpha *= 1.0 - k;
            rise += 4.0 * self.s * ease_in(k);
        }
        let u = clamp01((t - OSD_LOCK_DELAY) / OSD_LOCK);
        self.draw(scale, rise, &LockPose::at(self.on, u));
        self.alpha = alpha;
        self.surf.present(self.pos.0, self.pos.1, alpha);

        // Entre el final de la animación y la salida no cambia nada: a dormir.
        let still_from = OSD_LOCK_DELAY + OSD_LOCK;
        let next =
            if t >= still_from && t < OSD_SHOWN { (((OSD_SHOWN - t) * osd_slow() * 1000.0) as u32).max(1) } else { 16 };
        SetTimer(Some(self.surf.hwnd), T_OSD, next, None);
    }

    unsafe fn draw(&self, scale: f32, rise: f32, pose: &LockPose) {
        let Some(text) = &self.text else { return };
        let (s, m) = (self.s, self.margin);
        let (cw, ch) = self.card;
        let rt = &self.surf.rt;
        let brush = &self.surf.brush;
        let fg = self.fg;

        rt.BeginDraw();
        rt.SetTransform(&Matrix3x2::identity());
        rt.Clear(Some(&rgba(0, 0.0)));
        let center = Vector2 { X: m + cw / 2.0, Y: m + ch / 2.0 };
        let card_tf = Matrix3x2::scale_around(scale, scale, center) * Matrix3x2::translation(0.0, rise);
        rt.SetTransform(&raw const card_tf);

        let card = rrect(m + 0.5, m + 0.5, m + cw - 0.5, m + ch - 0.5, 8.0 * s);
        self.surf.fill(&card, self.bg);
        brush.SetColor(&rgba(fg, 0.09));
        rt.DrawRoundedRectangle(&raw const card, brush, 1.0, None);

        let pad = 14.0 * s;
        let cy = m + ch / 2.0 - 3.0 * s;
        self.surf.text(text, m + pad + 16.0 * s + 9.0 * s, cy - 9.5 * s, rgba(fg, 0.95));

        // Pastilla de estado: se alarga y toma el color de acento al activar.
        let pill_w = (18.0 + 22.0 * pose.accent) * s;
        let px = m + (cw - pill_w) / 2.0;
        let pill = rrect(px, m + ch - 9.0 * s, px + pill_w, m + ch - 6.0 * s, 1.5 * s);
        self.surf.fill(&pill, mix(rgba(fg, 0.3), self.accent, pose.accent));

        // Candado en unidades propias (caja de ~16 x 16), escalado a la pantalla.
        let k = s * 0.92 * (1.0 + pose.bump);
        let lock_tf = Matrix3x2::scale(k, k) * Matrix3x2::translation(m + pad + 8.0 * s, cy) * card_tf;
        // Grillete y bocallave siempre en blanco (o negro con tema claro); solo
        // el cuerpo toma el acento: es lo que dice "activado".
        let plain = rgba(fg, 0.9);
        let body_color = mix(plain, self.accent, pose.accent);
        brush.SetColor(&raw const plain);
        let Some(square) = &self.square else {
            let _ = rt.EndDraw(None, None);
            return;
        };

        // Grillete: solo se desplaza en vertical.
        if let Some(shackle) = &self.shackle {
            rt.SetTransform(&(Matrix3x2::translation(0.0, -pose.lift) * lock_tf));
            rt.DrawGeometry(shackle, brush, LOCK_STROKE, square);
        }
        // Cuerpo hueco: el trazo va por dentro del borde exterior.
        rt.SetTransform(&raw const lock_tf);
        let h = LOCK_STROKE / 2.0;
        let body = D2D_RECT_F { left: BODY.0 + h, top: BODY.1 + h, right: BODY.2 - h, bottom: BODY.3 - h };
        brush.SetColor(&raw const body_color);
        rt.DrawRectangle(&raw const body, brush, LOCK_STROKE, square);
        // Bocallave: una raya vertical en el centro.
        brush.SetColor(&raw const plain);
        rt.DrawLine(Vector2 { X: 0.0, Y: 1.8 }, Vector2 { X: 0.0, Y: 4.2 }, brush, LOCK_STROKE, square);

        rt.SetTransform(&Matrix3x2::identity());
        let _ = rt.EndDraw(None, None);
    }
}

/// Grillete cuadrado: dos patas rectas unidas arriba en ángulo recto.
unsafe fn shackle_geometry(gfx: &Gfx) -> Option<ID2D1PathGeometry> {
    let geo = gfx.d2d.CreatePathGeometry().ok()?;
    let sink = geo.Open().ok()?;
    let top = SHACKLE_FOOT - SHACKLE_H;
    sink.BeginFigure(Vector2 { X: -SHACKLE_X, Y: SHACKLE_FOOT }, D2D1_FIGURE_BEGIN_HOLLOW);
    sink.AddLine(Vector2 { X: -SHACKLE_X, Y: top });
    sink.AddLine(Vector2 { X: SHACKLE_X, Y: top });
    sink.AddLine(Vector2 { X: SHACKLE_X, Y: SHACKLE_FOOT });
    sink.EndFigure(D2D1_FIGURE_END_OPEN);
    sink.Close().ok()?;
    Some(geo)
}

#[cfg(test)]
mod lock_tests {
    use super::{LockPose, BODY, SHACKLE_FOOT, SHACKLE_LIFT};

    #[test]
    fn shackle_legs_meet_the_hollow_body_top() {
        // El cuerpo es solo contorno: si las patas bajaran más, se verían dentro.
        assert!((SHACKLE_FOOT - BODY.1).abs() < f32::EPSILON);
    }

    #[test]
    fn closes_seated_and_lit() {
        let p = LockPose::at(true, 1.0);
        assert!(p.lift.abs() < 1e-4 && (p.accent - 1.0).abs() < 1e-4 && p.bump.abs() < 1e-4);
    }

    #[test]
    fn opens_lifted_and_plain() {
        let p = LockPose::at(false, 1.0);
        assert!((p.lift - SHACKLE_LIFT).abs() < 1e-4 && p.accent.abs() < 1e-4);
    }

    #[test]
    fn starts_where_the_previous_state_ended() {
        assert!((LockPose::at(true, 0.0).lift - SHACKLE_LIFT).abs() < 1e-4);
        assert!(LockPose::at(false, 0.0).lift.abs() < 1e-4);
    }

    #[test]
    fn shackle_never_sinks_into_the_body() {
        for on in [true, false] {
            for i in 0..=200 {
                let lift = LockPose::at(on, i as f32 / 200.0).lift;
                assert!((0.0..=SHACKLE_LIFT * 1.25).contains(&lift), "on={on} u={i}/200 lift={lift}");
            }
        }
    }
}

#[cfg(test)]
mod seek_tests {
    use super::SeekZone;

    const ZONE: SeekZone = SeekZone { x0: 100.0, x1: 300.0, base: 30.0, reach: 8.0 };

    #[test]
    fn press_on_the_bar_gives_the_fraction() {
        assert_eq!(ZONE.fraction(100.0, 30.0), Some(0.0));
        assert_eq!(ZONE.fraction(200.0, 30.0), Some(0.5));
        assert_eq!(ZONE.fraction(300.0, 36.0), Some(1.0));
        // Un poco fuera por los lados: se queda en los extremos.
        assert_eq!(ZONE.fraction(95.0, 30.0), Some(0.0));
        assert_eq!(ZONE.fraction(305.0, 24.0), Some(1.0));
    }

    #[test]
    fn press_away_from_the_bar_is_not_a_seek() {
        // Encima (el título) o debajo, o más allá del margen.
        assert_eq!(ZONE.fraction(200.0, 10.0), None);
        assert_eq!(ZONE.fraction(200.0, 39.0), None);
        assert_eq!(ZONE.fraction(80.0, 30.0), None);
        assert_eq!(ZONE.fraction(320.0, 30.0), None);
    }

    #[test]
    fn dragging_clamps_to_the_ends() {
        assert!((SeekZone::clamp_x(100.0, 300.0, 150.0) - 0.25).abs() < 1e-9);
        assert!(SeekZone::clamp_x(100.0, 300.0, -50.0).abs() < 1e-9);
        assert!((SeekZone::clamp_x(100.0, 300.0, 900.0) - 1.0).abs() < 1e-9);
        assert!(SeekZone::clamp_x(100.0, 100.0, 150.0).abs() < 1e-9);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod shots {
    use super::*;

    #[test]
    fn press_starts_and_ends_at_rest_and_passes_through_the_logo() {
        for t in [0.0, PRESS - 0.001, PRESS, 5.0, -1.0] {
            let p = PressPose::at(t);
            assert!((p.speaker - 1.0).abs() < 0.01 && (p.size - 1.0).abs() < 0.01 && p.bars < 0.01, "{t}");
        }
        // A mitad: solo barras; antes de irse, quietas con la forma del logo.
        assert!(PressPose::at(0.4).speaker < 0.01);
        assert!(PressPose::at(0.63).heights.iter().all(|h| (h - 1.0).abs() < 0.01));
        // Sin saltos entre fotogramas ni valores fuera de sitio.
        let mut was = PressPose::at(0.0);
        for i in 1..=900 {
            let p = PressPose::at(i as f32 / 1000.0);
            assert!((0.0..=1.0).contains(&p.speaker) && (0.0..=1.0).contains(&p.bars));
            assert!(p.speaker + p.bars > 0.25, "hueco vacío en {i} ms");
            assert!((p.speaker - was.speaker).abs() < 0.03 && (p.size - was.size).abs() < 0.03);
            was = p;
        }
    }

    /// Pinta el widget en cada estilo, sin ponerlo en pantalla, y guarda un
    /// BMP por estilo en la carpeta de `RG_SHOTS`.
    #[test]
    #[ignore = "guarda imágenes para mirarlas"]
    fn widget_in_every_style() {
        let Some(dir) = std::env::var_os("RG_SHOTS") else { return };
        // SAFETY: todo se crea, se usa y se suelta en este hilo; el búfer de
        // `GetDIBits` mide lo que dice la cabecera.
        unsafe {
            let gfx = Gfx::new().unwrap();
            let theme = Theme::with(false);
            for (style, idle) in WidgetStyle::ALL.map(|s| (s, false)).into_iter().chain([(WidgetStyle::Dynamic, true)]) {
              for ms in if idle { (0..=900).step_by(60).collect() } else { vec![0u64] } {
                let mut w = Widget::new(HWND::default(), &gfx).unwrap();
                w.style = style;
                w.idle = idle;
                w.press = if ms > 0 { Instant::now().checked_sub(Duration::from_millis(ms)) } else { None };
                w.np = NowPlaying {
                    playing: true,
                    title: "Song title".into(),
                    artist: "Artist".into(),
                    pos: 140.0,
                    dur: 200.0,
                    ..Default::default()
                };
                w.waves.song("Song title");
                w.t_pos = 140.0;
                w.t_at = Instant::now();
                // Una carátula inventada: morado, rosa y azul.
                let px: Vec<u8> = (0..32 * 32u32)
                    .flat_map(|i| match i % 32 {
                        0..14 => [200, 60, 90, 255],
                        14..24 => [150, 50, 220, 255],
                        _ => [230, 140, 40, 255],
                    })
                    .collect();
                if w.card() {
                    w.set_art("", &px, 32);
                }
                w.col = w.goal_colors(&theme);
                w.title = gfx.layout("Song title", &gfx.ui, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, TEXT_W);
                w.artist = gfx.layout("Artist", &gfx.ui, 12.0, DWRITE_FONT_WEIGHT_NORMAL, TEXT_W);
                w.surf.resize(if idle { IDLE_W } else { crate::mixer::W } as i32, 48);
                for i in 0..120 {
                    w.bars = std::array::from_fn(|b| 0.5 + 0.45 * (i as f32 * 0.07 + b as f32 * 1.3).sin());
                    w.animate_waves(1.0 / 60.0);
                }
                w.draw(&gfx, &theme);
                let (pw, ph) = (w.surf.w, w.surf.h);
                let mut bmi = BITMAPINFO::default();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                (bmi.bmiHeader.biWidth, bmi.bmiHeader.biHeight) = (pw, -ph);
                (bmi.bmiHeader.biPlanes, bmi.bmiHeader.biBitCount) = (1, 32);
                let mut buf = vec![0u8; (pw * ph * 4) as usize];
                let _ = GdiFlush();
                GetDIBits(w.surf.dc, w.surf.bmp, 0, ph as u32, Some(buf.as_mut_ptr().cast()), &raw mut bmi, DIB_RGB_COLORS);
                assert!(buf.iter().any(|&b| b > 100), "{style:?} no pinta nada");
                std::fs::write(std::path::Path::new(&dir).join(format!("widget-{}-{pw}x{ph}.bgra", if idle { format!("idle{ms:03}") } else { style.key().to_string() })), &buf).unwrap();
              }
            }
        }
    }
}
