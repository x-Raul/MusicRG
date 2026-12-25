//! Quick Look: vista previa grande con Espacio (buscador y Explorador).
//!
//! Como el mezclador, no existe hasta que se abre: `open` lanza el hilo
//! `rg-quicklook` con su ventana (Win32 + Direct2D por software, `window`) y su
//! bucle de mensajes; al cerrarse (Espacio, Esc o al perder el foco) suelta
//! todo y el hilo termina. Lo pesado (decodificar, leer texto, el visor del
//! sistema) va en hilos aparte (`render`), así que la ventana nunca se queda
//! colgada. `explorer` pone el gancho de teclado que abre Quick Look desde el
//! Explorador de Windows.

/// TEMPORAL: traza con tiempo para depurar (solo debug).
macro_rules! qldbg {
    ($($t:tt)*) => {
        #[cfg(debug_assertions)]
        {
            // SAFETY: sin argumentos.
            let tick = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
            eprintln!("[ql {tick:>10}] {}", format!($($t)*));
        }
    };
}

pub mod explorer;
mod preview;
mod render;
mod window;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

/// Avisa de que la vista pasó a otro elemento de la lista (←/→).
pub type OnMove = Box<dyn Fn(usize) + Send>;

/// Lo que pidió el último `open`, para el hilo de Quick Look.
pub(crate) struct Request {
    pub items: Vec<PathBuf>,
    pub index: usize,
    pub origin: Option<RECT>,
    pub on_move: Option<OnMove>,
}

/// La ventana abierta (0 si no hay).
static HWND_OPEN: AtomicIsize = AtomicIsize::new(0);
/// El hilo `rg-quicklook` está vivo (de `open` a que termina).
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Se pidió cerrar antes de que la ventana existiera.
static CLOSE_REQ: AtomicBool = AtomicBool::new(false);
/// La ventana está cerrándose (animación de salida, espera a los visores):
/// para quien pregunta, ya está cerrada; un `open` de ahora queda en `PENDING`
/// y lo atiende una ventana nueva en cuanto esta termina.
static CLOSING: AtomicBool = AtomicBool::new(false);
static PENDING: Mutex<Option<Request>> = Mutex::new(None);
/// Lista completa que llega después de abrir con un solo elemento (vecinos de
/// la carpeta del Explorador): (lista, el elemento con el que se abrió).
static LIST: Mutex<Option<(Vec<PathBuf>, PathBuf)>> = Mutex::new(None);

/// Abre Quick Look con `items[index]`. ←/→ recorre `items`. Si ya está
/// abierto, cambia lo que enseña (no abre otra ventana).
///
/// `origin` es el rectángulo (en px de pantalla) del que crece la ventana al
/// abrirse, p. ej. la fila del buscador; sin él, crece desde el centro.
///
/// `on_move` se llama **en el hilo de Quick Look** con el índice nuevo cada vez
/// que ←/→ cambia de elemento: tiene que ser barato y no bloquear (lo normal es
/// un `PostMessageW` a la ventana de quien lo abrió).
pub fn open(items: Vec<PathBuf>, index: usize, origin: Option<RECT>, on_move: Option<OnMove>) {
    if items.is_empty() {
        return;
    }
    let index = index.min(items.len() - 1);
    qldbg!("open: running={} closing={}", RUNNING.load(Ordering::Acquire), CLOSING.load(Ordering::Acquire));
    CLOSE_REQ.store(false, Ordering::Release);
    *crate::lock::lock(&PENDING) = Some(Request { items, index, origin, on_move });
    if RUNNING.swap(true, Ordering::AcqRel) {
        // Ya abierto (o abriéndose): que recoja la petición nueva. Si la
        // ventana aún no existe, la recoge al crearse.
        post(window::WM_QL_REPLACE);
        return;
    }
    let spawned = std::thread::Builder::new().name("rg-quicklook".into()).spawn(thread_main);
    if spawned.is_err() {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Cierra Quick Look si está abierto.
pub fn close() {
    qldbg!("close() requested, hwnd={}", HWND_OPEN.load(Ordering::Acquire));
    crate::lock::lock(&PENDING).take();
    CLOSE_REQ.store(true, Ordering::Release);
    post(WM_CLOSE);
}

/// Si Quick Look está abierto (o abriéndose). Cerrándose cuenta como cerrado.
pub fn is_open() -> bool {
    visible(RUNNING.load(Ordering::Acquire), CLOSING.load(Ordering::Acquire))
}

fn visible(running: bool, closing: bool) -> bool {
    running && !closing
}

/// Completa la lista de ←/→ de un Quick Look abierto con solo `chosen` (se
/// abre ya con él y los vecinos llegan después). Si mientras tanto se pasó a
/// otra cosa, no hace nada.
pub(crate) fn update_list(items: Vec<PathBuf>, chosen: PathBuf) {
    *crate::lock::lock(&LIST) = Some((items, chosen));
    post(window::WM_QL_LIST);
}

/// La lista que dejó `update_list`, si hay.
pub(crate) fn take_list() -> Option<(Vec<PathBuf>, PathBuf)> {
    crate::lock::lock(&LIST).take()
}

/// Lista nueva e índice si `current` es justo `[chosen]` y `chosen` está en `new`.
pub(crate) fn merge_list(current: &[PathBuf], new: Vec<PathBuf>, chosen: &Path) -> Option<(Vec<PathBuf>, usize)> {
    if current.len() != 1 || current[0] != chosen {
        return None;
    }
    let i = new.iter().position(|p| p == chosen)?;
    Some((new, i))
}

fn post(msg: u32) {
    let h = HWND_OPEN.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: sin punteros; si la ventana ya no existe solo falla.
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// La petición pendiente, si hay (la toma la ventana).
pub(crate) fn take_pending() -> Option<Request> {
    crate::lock::lock(&PENDING).take()
}

fn thread_main() {
    loop {
        let Some(req) = take_pending() else {
            qldbg!("thread: no pending, exiting");
            RUNNING.store(false, Ordering::Release);
            // Un `open` que llegó justo ahora vio el hilo vivo y no lanzó otro:
            // se atiende aquí.
            if crate::lock::lock(&PENDING).is_some() && !RUNNING.swap(true, Ordering::AcqRel) {
                continue;
            }
            return;
        };
        qldbg!("thread: run window");
        // SAFETY: este es el hilo `rg-quicklook`.
        unsafe { window::run(req) };
        qldbg!("thread: window ended");
    }
}

// ---------------------------------------------------------------------------
// Geometría y navegación (puras, con tests).

/// Parte del área de trabajo que puede ocupar la ventana.
const MAX_FRAC: f32 = 0.8;

/// Rectángulo final de la ventana, en px de pantalla: el contenido (`content`,
/// px físicos) encajado sin deformar en el 80 % del área de trabajo `work`
/// (nunca ampliado), más la barra de arriba (`bar`, px físicos), con un tamaño
/// mínimo `min` (px físicos, barra incluida) y centrado en `work`.
pub(crate) fn window_rect(content: (f32, f32), bar: f32, min: (f32, f32), work: RECT) -> RECT {
    let (ww, wh) = ((work.right - work.left) as f32, (work.bottom - work.top) as f32);
    let (max_w, max_h) = (ww * MAX_FRAC, (wh * MAX_FRAC - bar).max(1.0));
    let (cw, ch) = (content.0.max(1.0), content.1.max(1.0));
    let k = (max_w / cw).min(max_h / ch).min(1.0);
    let w = (cw * k).max(min.0).min(max_w).round();
    let h = (ch * k + bar).max(min.1).min(wh * MAX_FRAC).round();
    let left = work.left + ((ww - w) / 2.0).round() as i32;
    let top = work.top + ((wh - h) / 2.0).round() as i32;
    RECT { left, top, right: left + w as i32, bottom: top + h as i32 }
}

/// Encaja una imagen de `img` (ancho, alto) en la caja `bx` (x, y, ancho,
/// alto) sin deformarla, centrada; solo la amplía si `upscale`. Devuelve
/// (x, y, ancho, alto).
pub(crate) fn fit_in(img: (f32, f32), bx: (f32, f32, f32, f32), upscale: bool) -> (f32, f32, f32, f32) {
    let (iw, ih) = (img.0.max(1.0), img.1.max(1.0));
    let mut k = (bx.2 / iw).min(bx.3 / ih);
    if !upscale {
        k = k.min(1.0);
    }
    let (w, h) = (iw * k, ih * k);
    (bx.0 + (bx.2 - w) / 2.0, bx.1 + (bx.3 - h) / 2.0, w, h)
}

/// El elemento al que lleva ←/→ (`delta` = -1 / +1) desde `index` en una
/// lista de `len`; `None` en los bordes (no da la vuelta, como en Mac).
pub(crate) fn step(index: usize, len: usize, delta: isize) -> Option<usize> {
    let next = index.checked_add_signed(delta)?;
    (next < len).then_some(next)
}

/// Curva suave de salida (cúbica): rápida al principio, frena al final.
pub(crate) fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Rectángulo intermedio entre `a` (t = 0) y `b` (t = 1).
pub(crate) fn lerp_rect(a: RECT, b: RECT, t: f32) -> RECT {
    let l = |x: i32, y: i32| x + ((y - x) as f32 * t).round() as i32;
    RECT { left: l(a.left, b.left), top: l(a.top, b.top), right: l(a.right, b.right), bottom: l(a.bottom, b.bottom) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    fn size(r: RECT) -> (i32, i32) {
        (r.right - r.left, r.bottom - r.top)
    }

    #[test]
    fn big_image_fits_in_80_percent_without_distortion() {
        let bar = 44.0;
        let r = window_rect((4000.0, 3000.0), bar, (480.0, 320.0), WORK);
        let (w, h) = size(r);
        assert!(w as f32 <= 1920.0 * 0.8 + 0.5 && h as f32 <= 1040.0 * 0.8 + 0.5, "{w}x{h}");
        // La parte del contenido conserva la proporción 4:3.
        let ratio = w as f32 / (h as f32 - bar);
        assert!((ratio - 4.0 / 3.0).abs() < 0.01, "proporción {ratio}");
        // Centrada en el área de trabajo.
        assert!((r.left - (1920 - r.right)).abs() <= 1 && (r.top - (1040 - r.bottom)).abs() <= 1);
    }

    #[test]
    fn tall_image_is_limited_by_height() {
        let r = window_rect((1000.0, 5000.0), 40.0, (100.0, 100.0), WORK);
        let (w, h) = size(r);
        assert_eq!(h, (1040.0 * 0.8_f32).round() as i32);
        assert!((w as f32 / (h as f32 - 40.0) - 0.2).abs() < 0.01);
    }

    #[test]
    fn small_image_keeps_its_size_and_the_window_its_minimum() {
        let r = window_rect((200.0, 100.0), 40.0, (480.0, 320.0), WORK);
        assert_eq!(size(r), (480, 320));
        let r = window_rect((800.0, 600.0), 40.0, (480.0, 320.0), WORK);
        assert_eq!(size(r), (800, 640));
    }

    #[test]
    fn work_area_offset_and_high_dpi() {
        // Segundo monitor a 150 %: los px físicos ya vienen escalados.
        let work = RECT { left: 1920, top: 48, right: 1920 + 2560, bottom: 1440 };
        let bar = 44.0 * 1.5;
        let r = window_rect((6000.0, 4000.0), bar, (720.0, 480.0), work);
        assert!(r.left >= work.left && r.right <= work.right && r.top >= work.top && r.bottom <= work.bottom);
        let (w, h) = size(r);
        assert!((w as f32 / (h as f32 - bar) - 1.5).abs() < 0.01);
    }

    #[test]
    fn fit_in_centers_and_only_upscales_when_asked() {
        let (x, y, w, h) = fit_in((100.0, 50.0), (0.0, 0.0, 400.0, 400.0), false);
        assert_eq!((x, y, w, h), (150.0, 175.0, 100.0, 50.0));
        let (x, y, w, h) = fit_in((100.0, 50.0), (10.0, 20.0, 400.0, 400.0), true);
        assert_eq!((x, y, w, h), (10.0, 120.0, 400.0, 200.0));
        let (_, _, w, h) = fit_in((4000.0, 1000.0), (0.0, 0.0, 400.0, 400.0), false);
        assert_eq!((w, h), (400.0, 100.0));
    }

    #[test]
    fn closing_counts_as_closed() {
        assert!(visible(true, false));
        assert!(!visible(true, true), "cerrándose: un Espacio nuevo tiene que abrir, no cerrar");
        assert!(!visible(false, false));
    }

    #[test]
    fn neighbors_complete_the_list_only_if_nothing_changed() {
        let p = |s: &str| PathBuf::from(s);
        let new = vec![p("a"), p("b"), p("c")];
        assert_eq!(merge_list(&[p("b")], new.clone(), Path::new("b")), Some((new.clone(), 1)));
        // Ya se pasó a otro elemento o se abrió otra lista.
        assert_eq!(merge_list(&[p("x")], new.clone(), Path::new("b")), None);
        assert_eq!(merge_list(&[p("b"), p("c")], new.clone(), Path::new("b")), None);
        // El elegido ya no está en la carpeta.
        assert_eq!(merge_list(&[p("z")], new, Path::new("z")), None);
    }

    #[test]
    fn arrows_stop_at_the_edges() {
        assert_eq!(step(0, 3, -1), None);
        assert_eq!(step(0, 3, 1), Some(1));
        assert_eq!(step(1, 3, -1), Some(0));
        assert_eq!(step(2, 3, 1), None);
        assert_eq!(step(0, 1, 1), None);
        assert_eq!(step(0, 0, 1), None);
    }

    #[test]
    fn animation_curve_and_interpolation() {
        assert!(ease_out(0.0).abs() < 1e-6 && (ease_out(1.0) - 1.0).abs() < 1e-6);
        assert!(ease_out(0.5) > 0.5, "frena al final");
        assert!((ease_out(2.0) - 1.0).abs() < 1e-6);
        let a = RECT { left: 0, top: 0, right: 10, bottom: 10 };
        let b = RECT { left: 100, top: 200, right: 300, bottom: 400 };
        assert_eq!(lerp_rect(a, b, 0.0), a);
        assert_eq!(lerp_rect(a, b, 1.0), b);
        assert_eq!(lerp_rect(a, b, 0.5), RECT { left: 50, top: 100, right: 155, bottom: 205 });
    }
}
