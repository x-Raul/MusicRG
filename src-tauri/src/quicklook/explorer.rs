//! Quick Look desde el Explorador de Windows: Espacio sobre un archivo.
//!
//! Solo mientras el ajuste está activo, un hilo `rg-quicklook-hook` pone un
//! gancho de teclado de bajo nivel (`WH_KEYBOARD_LL`). Por cada Espacio, el
//! gancho decide en microsegundos y sin COM (`should_swallow`) si es para
//! Quick Look; si lo es, se lo traga (y su soltar) y un hilo corto
//! `rg-quicklook-explorer` lee la selección por COM y abre Quick Look. Si no
//! hay selección, reenvía el Espacio con `SendInput`, como si nada.
//!
//! La selección: `IShellWindows` → la ventana cuya vista es la del foco →
//! `IFolderView2` (en el escritorio, `FindWindowSW` con `SWC_DESKTOP`). ←/→
//! recorre la carpeta en el orden de la vista (o la selección, si hay varios).
//!
//! Sobre `unsafe`: user32 y COM, todo con las envolturas del crate `windows`
//! (`IShellWindows::Item`/`FindWindowSW` piden la feature `Win32_System_Ole`).
//! Antes se llamaban por una tabla de métodos hecha a mano y el `VARIANT` por
//! valor no llegaba bien: `Item` fallaba siempre y nunca se abría nada.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::core::Interface;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IDispatch, IServiceProvider, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    LASTINPUTINFO, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SPACE,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    IFolderView, IFolderView2, IShellBrowser, IShellItem, IShellView, IShellWindows, ShellWindows, CSIDL_DESKTOP,
    SID_STopLevelBrowser, SIGDN_FILESYSPATH, SVGIO_ALLVIEW, SWC_DESKTOP, SWFO_NEEDDISPATCH,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::qldbg;

/// Lo que pide el ajuste (lo mira el hilo del gancho al nacer y al terminar).
static WANT: AtomicBool = AtomicBool::new(false);
/// Hay un hilo del gancho vivo (o naciendo).
static STARTED: AtomicBool = AtomicBool::new(false);
/// Hilo del gancho (0 si no hay).
static HOOK_TID: AtomicU32 = AtomicU32::new(0);
/// Hilo que lee la selección por COM (vive con el gancho; 0 si no hay).
static WORKER_TID: AtomicU32 = AtomicU32::new(0);
/// Se tragó un Espacio: sus repeticiones y su soltar también.
static SWALLOWED: AtomicBool = AtomicBool::new(false);
/// Cuándo se tragó (o repitió) por última vez (`GetTickCount`).
static SWALLOW_TICK: AtomicU32 = AtomicU32::new(0);
/// Última vez que Windows llamó al gancho (`GetTickCount`).
static LAST_CALL: AtomicU32 = AtomicU32::new(0);
/// Cada cuánto se repone el gancho (por si Windows lo quitó por tardar).
const REHOOK_MS: u32 = 5 * 60 * 1000;
/// Sin noticias del Espacio tragado en este tiempo (se perdió su soltar,
/// p. ej. porque Windows quitó el gancho): se olvida.
const SWALLOW_STALE_MS: u32 = 1500;
/// Elementos de la carpeta que se cargan a cada lado del seleccionado.
const AROUND: i32 = 300;
/// Al hilo trabajador: Espacio en (`wparam` = ventana de delante,
/// `lparam` = su `SHELLDLL_DefView`).
const WM_QL_SPACE: u32 = WM_APP + 30;

/// Pone o quita el gancho del Espacio en el Explorador (ajuste "Quick Look
/// with Space in Explorer"). Se puede llamar las veces que haga falta, en
/// cualquier orden: el hilo mira `WANT` después de dar su id.
pub fn set_enabled(on: bool) {
    WANT.store(on, Ordering::Release);
    if on {
        if !STARTED.swap(true, Ordering::AcqRel) {
            // SAFETY: este hilo nuevo es el del gancho.
            let spawned = std::thread::Builder::new().name("rg-quicklook-hook".into()).spawn(|| unsafe { hook_main() });
            if spawned.is_err() {
                STARTED.store(false, Ordering::Release);
            }
        }
    } else {
        let tid = HOOK_TID.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: sin punteros.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// # Safety
/// Solo como cuerpo del hilo del gancho.
unsafe fn hook_main() {
    loop {
        // La cola de mensajes, antes de dar el id (para que `WM_QUIT` llegue).
        let mut m = MSG::default();
        let _ = PeekMessageW(&raw mut m, None, WM_USER, WM_USER, PM_NOREMOVE);
        HOOK_TID.store(GetCurrentThreadId(), Ordering::Release);
        // Un `set_enabled(false)` de antes de tener id no pudo avisar: se mira aquí.
        if WANT.load(Ordering::Acquire) {
            hook_loop();
        }
        HOOK_TID.store(0, Ordering::Release);
        SWALLOWED.store(false, Ordering::Release);
        STARTED.store(false, Ordering::Release);
        // Se volvió a activar mientras se apagaba: sigue este mismo hilo.
        if WANT.load(Ordering::Acquire) && !STARTED.swap(true, Ordering::AcqRel) {
            continue;
        }
        return;
    }
}

unsafe fn hook_loop() {
    let (tx, rx) = std::sync::mpsc::channel();
    // SAFETY: este hilo nuevo es el trabajador.
    let worker = std::thread::Builder::new().name("rg-quicklook-explorer".into()).spawn(move || unsafe { worker_main(&tx) });
    if worker.is_err() {
        return;
    }
    let Ok(wtid) = rx.recv() else { return };
    WORKER_TID.store(wtid, Ordering::Release);
    let mut hook = install();
    let timer = SetTimer(None, 0, REHOOK_MS, None);
    let mut m = MSG::default();
    while GetMessageW(&raw mut m, None, 0, 0).as_bool() {
        if m.message == WM_TIMER && m.hwnd.is_invalid() {
            // Windows quita en silencio un gancho que tarda (`LowLevelHooksTimeout`).
            // No hay aviso: se repone de vez en cuando (primero el nuevo, sin hueco).
            #[cfg(debug_assertions)]
            {
                let mut lii = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
                // Ojo: también cuenta el ratón, así que es solo una pista.
                if GetLastInputInfo(&raw mut lii).as_bool()
                    && lii.dwTime.wrapping_sub(LAST_CALL.load(Ordering::Relaxed)) > REHOOK_MS
                {
                    eprintln!("[musicrg] quicklook: no keys for a while (hook may have been removed), reinstalling");
                }
            }
            SWALLOWED.store(false, Ordering::Release);
            let fresh = install();
            if let Some(h) = hook {
                let _ = UnhookWindowsHookEx(h);
            }
            hook = fresh;
            continue;
        }
        let _ = TranslateMessage(&raw const m);
        DispatchMessageW(&raw const m);
    }
    if timer != 0 {
        let _ = KillTimer(None, timer);
    }
    if let Some(h) = hook {
        let _ = UnhookWindowsHookEx(h);
    }
    let w = WORKER_TID.swap(0, Ordering::AcqRel);
    if w != 0 {
        let _ = PostThreadMessageW(w, WM_QUIT, WPARAM(0), LPARAM(0));
    }
}

/// # Safety
/// Solo como cuerpo del hilo trabajador (STA, con su bucle de mensajes).
unsafe fn worker_main(tx: &std::sync::mpsc::Sender<u32>) {
    let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
    let mut m = MSG::default();
    let _ = PeekMessageW(&raw mut m, None, WM_USER, WM_USER, PM_NOREMOVE);
    let _ = tx.send(GetCurrentThreadId());
    while GetMessageW(&raw mut m, None, 0, 0).as_bool() {
        if m.hwnd.is_invalid() && m.message == WM_QL_SPACE {
            on_space(HWND(m.wParam.0 as _), HWND(m.lParam.0 as _));
            continue;
        }
        let _ = TranslateMessage(&raw const m);
        DispatchMessageW(&raw const m);
    }
    if com {
        CoUninitialize();
    }
}

unsafe fn install() -> Option<HHOOK> {
    let hmod = GetModuleHandleW(None).ok().map(Into::into);
    let h = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hmod, 0).ok();
    LAST_CALL.store(GetTickCount(), Ordering::Relaxed);
    h
}

unsafe extern "system" fn hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let now = GetTickCount();
    LAST_CALL.store(now, Ordering::Relaxed);
    if code == HC_ACTION as i32 {
        // SAFETY: con `WH_KEYBOARD_LL`, `lp` apunta a un `KBDLLHOOKSTRUCT`.
        let kb = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
        if kb.vkCode == u32::from(VK_SPACE.0) && !injected {
            let msg = wp.0 as u32;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if SWALLOWED.load(Ordering::Acquire) {
                let stale = now.wrapping_sub(SWALLOW_TICK.load(Ordering::Acquire)) > SWALLOW_STALE_MS;
                if up {
                    qldbg!("hook: swallowed Space up");
                    SWALLOWED.store(false, Ordering::Release);
                    return LRESULT(1);
                }
                if !stale {
                    // Repetición del Espacio tragado.
                    SWALLOW_TICK.store(now, Ordering::Release);
                    return LRESULT(1);
                }
                // Se perdió su soltar: este Espacio es uno nuevo.
                SWALLOWED.store(false, Ordering::Release);
            }
            if !up {
                let worker = WORKER_TID.load(Ordering::Acquire);
                if worker != 0 {
                    let (fg, defview, ok) = look();
                    qldbg!("hook: Space down ok={ok}");
                    // Solo un mensaje al trabajador: nada de COM ni hilos aquí.
                    if ok && PostThreadMessageW(worker, WM_QL_SPACE, WPARAM(fg.0 as usize), LPARAM(defview.0 as isize)).is_ok() {
                        SWALLOWED.store(true, Ordering::Release);
                        SWALLOW_TICK.store(now, Ordering::Release);
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// Clase de una ventana, en la pila (el gancho no reserva memoria).
struct Class {
    buf: [u8; 64],
    len: usize,
}

impl Class {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

unsafe fn class_of(h: HWND) -> Class {
    let mut w = [0u16; 64];
    let len = usize::try_from(GetClassNameW(h, &mut w)).unwrap_or(0).min(w.len());
    let mut c = Class { buf: [0; 64], len };
    // Las clases que se comparan son ASCII: lo demás da igual cómo salga.
    for (b, &u) in c.buf.iter_mut().zip(&w[..len]) {
        *b = if u < 0x80 { u as u8 } else { b'?' };
    }
    c
}

/// Lo que ve el gancho ahora: la ventana de delante, la vista con el foco y
/// si el Espacio es para Quick Look.
unsafe fn look() -> (HWND, HWND, bool) {
    let fg = GetForegroundWindow();
    if fg.is_invalid() {
        return (fg, HWND::default(), false);
    }
    let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    if GetGUIThreadInfo(GetWindowThreadProcessId(fg, None), &raw mut gti).is_err() {
        return (fg, HWND::default(), false);
    }
    let focus = gti.hwndFocus;
    let parent = GetAncestor(focus, GA_PARENT);
    let none = Class { buf: [0; 64], len: 0 };
    let (c_fg, c_focus) = (class_of(fg), if focus.is_invalid() { none } else { class_of(focus) });
    let c_parent = if parent.is_invalid() { Class { buf: [0; 64], len: 0 } } else { class_of(parent) };
    let down = |vk: u16| GetAsyncKeyState(i32::from(vk)) < 0;
    let menu_flags = GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0 | GUI_INMOVESIZE.0;
    let ctx = KeyCtx {
        fg_class: c_fg.as_str(),
        focus_class: c_focus.as_str(),
        focus_parent_class: c_parent.as_str(),
        ctrl: down(VK_CONTROL.0),
        alt: down(VK_MENU.0),
        win: down(VK_LWIN.0) || down(VK_RWIN.0),
        injected: false,
        menu: (gti.flags.0 & menu_flags) != 0,
    };
    qldbg!("hook ctx: {:?} focus={:?}", ctx, focus);
    (fg, parent, should_swallow(&ctx))
}

/// En el hilo trabajador: lee la selección y abre Quick Look ya con el
/// elegido; los vecinos de la carpeta llegan después (`update_list`). Sin
/// selección, devuelve el Espacio.
unsafe fn on_space(fg: HWND, defview: HWND) {
    qldbg!("on_space: is_open={}", super::is_open());
    if super::is_open() {
        // Como en Mac: Espacio con Quick Look abierto lo cierra.
        super::close();
        return;
    }
    let Some(pick) = selection(fg, defview) else {
        qldbg!("on_space: NO selection -> forward Space");
        forward_space();
        return;
    };
    match pick {
        Pick::Many(items, index) => super::open(items, index, None, None),
        Pick::One(chosen, view, at) => {
            super::open(vec![chosen.clone()], 0, None, None);
            // Ya se ve: ahora, sin prisa, el resto de la carpeta para ←/→.
            let items = neighbors(&view, at);
            if items.len() > 1 {
                super::update_list(items, chosen);
            }
        }
    }
}

/// Devuelve el Espacio tragado (pulsar y soltar), marcado como inventado
/// para que el gancho lo deje pasar.
unsafe fn forward_space() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VK_SPACE, wScan: 0x39, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS::default()), key(KEYEVENTF_KEYUP)];
    SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
}

// -- Selección del Explorador (COM) --------------------------------------------------

/// La ventana del escritorio (`FindWindowSW` con `SWC_DESKTOP`).
unsafe fn desktop_window(sw: &IShellWindows) -> Option<IDispatch> {
    let (loc, root) = (VARIANT::from(CSIDL_DESKTOP as i32), VARIANT::default());
    let mut hwnd = 0i32;
    sw.FindWindowSW(&raw const loc, &raw const root, SWC_DESKTOP, &raw mut hwnd, SWFO_NEEDDISPATCH).ok()
}

/// La vista de carpeta de una ventana del Shell.
unsafe fn folder_view(disp: &IDispatch) -> Option<IFolderView2> {
    let sp: IServiceProvider = disp.cast().ok()?;
    // La vista activa, como servicio (`SID_SFolderView` = `IID_IFolderView`).
    if let Ok(v) = sp.QueryService::<IFolderView2>(&IFolderView::IID) {
        return Some(v);
    }
    // Si no, por el navegador: `IShellBrowser::QueryActiveShellView`.
    let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser).ok()?;
    browser.QueryActiveShellView().ok()?.cast().ok()
}

/// La ventana (`SHELLDLL_DefView`) de una vista. Ojo: la vista del Explorador
/// (otro proceso) no da `IOleWindow`, pero sí `IShellView`.
unsafe fn view_hwnd(v: &IFolderView2) -> Option<HWND> {
    v.cast::<IShellView>().ok()?.GetWindow().ok()
}

/// La vista con el foco: la de la ventana `fg` del Explorador cuya ventana es
/// `defview` (con pestañas, cada una tiene la suya), o la del escritorio.
unsafe fn active_view(fg: HWND, defview: HWND) -> Option<IFolderView2> {
    let sw: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
    if class_of(fg).as_str() != "CabinetWClass" {
        return folder_view(&desktop_window(&sw)?);
    }
    let n = sw.Count().unwrap_or(0);
    for i in 0..n {
        let Ok(w) = sw.Item(&VARIANT::from(i)) else { continue };
        if let Some(v) = folder_view(&w) {
            if view_hwnd(&v) == Some(defview) {
                return Some(v);
            }
        }
    }
    None
}

unsafe fn fs_path(item: &IShellItem) -> Option<PathBuf> {
    let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const c_void));
    s.map(PathBuf::from)
}

/// Lo que hay que enseñar: varios seleccionados (se recorre la selección) o
/// uno (se recorre la carpeta, con la vista para leerla después).
enum Pick {
    Many(Vec<PathBuf>, usize),
    One(PathBuf, IFolderView2, i32),
}

/// La selección de la vista con el foco. Solo archivos de verdad (con ruta).
unsafe fn selection(fg: HWND, defview: HWND) -> Option<Pick> {
    let view = active_view(fg, defview)?;
    let sel = view.GetSelection(false).ok()?;
    let n = sel.GetCount().ok()?;
    if n == 0 {
        return None;
    }
    if n > 1 {
        let focused =
            view.GetFocusedItem().ok().and_then(|i| view.GetItem::<IShellItem>(i).ok()).and_then(|it| fs_path(&it));
        let items: Vec<PathBuf> = (0..n).filter_map(|i| sel.GetItemAt(i).ok()).filter_map(|it| fs_path(&it)).collect();
        let index = focused.and_then(|f| items.iter().position(|p| *p == f)).unwrap_or(0);
        return (!items.is_empty()).then_some(Pick::Many(items, index));
    }
    let chosen = fs_path(&sel.GetItemAt(0).ok()?)?;
    let at = view.GetSelectedItem(-1).unwrap_or(0);
    Some(Pick::One(chosen, view, at))
}

/// La carpeta en el orden de la vista, hasta `AROUND` a cada lado de `at`.
/// Son llamadas al Explorador (otro proceso): por eso va después de abrir.
unsafe fn neighbors(view: &IFolderView2, at: i32) -> Vec<PathBuf> {
    let total = view.ItemCount(SVGIO_ALLVIEW).unwrap_or(0);
    ((at - AROUND).max(0)..(at + AROUND).min(total))
        .filter_map(|i| view.GetItem::<IShellItem>(i).ok())
        .filter_map(|it| fs_path(&it))
        .collect()
}

/// Lo que mira el gancho de teclado al pulsar Espacio.
// Son las entradas de la decisión, una por bandera: más claro que un enum.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct KeyCtx<'a> {
    /// Clase de la ventana en primer plano.
    pub fg_class: &'a str,
    /// Clase de la ventana con el foco (de `GetGUIThreadInfo`).
    pub focus_class: &'a str,
    /// Clase del padre de la ventana con el foco.
    pub focus_parent_class: &'a str,
    pub ctrl: bool,
    pub alt: bool,
    pub win: bool,
    /// Pulsación inventada (`SendInput`, también la nuestra al reenviar).
    pub injected: bool,
    /// Hay un menú abierto o se está moviendo una ventana.
    pub menu: bool,
}

/// Si el gancho se traga el Espacio y abre Quick Look.
/// Sin COM y en microsegundos (lo llama el gancho): la ventana de delante es
/// el Explorador o el escritorio, el foco está en la vista de elementos (cuyo
/// padre es `SHELLDLL_DefView`, que no lo es de la búsqueda ni de la barra de
/// direcciones), sin Ctrl/Alt/Win y sin renombrar (el foco estaría en un
/// `Edit`). Lo inventado (`SendInput`) pasa siempre.
pub(crate) fn should_swallow(c: &KeyCtx) -> bool {
    !c.ctrl
        && !c.alt
        && !c.win
        && !c.injected
        && !c.menu
        && matches!(c.fg_class, "CabinetWClass" | "Progman" | "WorkerW")
        && matches!(c.focus_class, "DirectUIHWND" | "SysListView32")
        && c.focus_parent_class == "SHELLDLL_DefView"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(fg: &'a str, focus: &'a str, parent: &'a str) -> KeyCtx<'a> {
        KeyCtx { fg_class: fg, focus_class: focus, focus_parent_class: parent, ..KeyCtx::default() }
    }

    #[test]
    fn swallows_space_in_the_item_view_of_explorer_and_desktop() {
        assert!(should_swallow(&ctx("CabinetWClass", "DirectUIHWND", "SHELLDLL_DefView")));
        // Vista clásica (lista) y escritorio.
        assert!(should_swallow(&ctx("CabinetWClass", "SysListView32", "SHELLDLL_DefView")));
        assert!(should_swallow(&ctx("Progman", "SysListView32", "SHELLDLL_DefView")));
        assert!(should_swallow(&ctx("WorkerW", "SysListView32", "SHELLDLL_DefView")));
    }

    #[test]
    fn lets_space_through_when_renaming_or_typing_elsewhere() {
        // Renombrando: el foco está en un `Edit`.
        assert!(!should_swallow(&ctx("CabinetWClass", "Edit", "DirectUIHWND")));
        // Barra de direcciones y búsqueda (clásicas y XAML de Windows 11).
        assert!(!should_swallow(&ctx("CabinetWClass", "Edit", "ComboBox")));
        assert!(!should_swallow(&ctx("CabinetWClass", "DirectUIHWND", "UniversalSearchBand")));
        assert!(!should_swallow(&ctx(
            "CabinetWClass",
            "Windows.UI.Input.InputSite.WindowClass",
            "Microsoft.UI.Content.DesktopChildSiteBridge"
        )));
        // Panel de navegación (árbol).
        assert!(!should_swallow(&ctx("CabinetWClass", "SysTreeView32", "NamespaceTreeControl")));
        // Otras apps (diálogos de abrir/guardar incluidos).
        assert!(!should_swallow(&ctx("Notepad", "RichEditD2DPT", "Notepad")));
        assert!(!should_swallow(&ctx("#32770", "DirectUIHWND", "SHELLDLL_DefView")));
    }

    #[test]
    fn lets_space_through_with_modifiers_or_when_injected() {
        let base = ctx("CabinetWClass", "DirectUIHWND", "SHELLDLL_DefView");
        assert!(!should_swallow(&KeyCtx { ctrl: true, ..base }));
        assert!(!should_swallow(&KeyCtx { alt: true, ..base }));
        assert!(!should_swallow(&KeyCtx { win: true, ..base }));
        // Nuestro propio Espacio reenviado (sin selección) no vuelve a entrar.
        assert!(!should_swallow(&KeyCtx { injected: true, ..base }));
        // Con un menú abierto (clic derecho, menú "Ver"...).
        assert!(!should_swallow(&KeyCtx { menu: true, ..base }));
    }

}
