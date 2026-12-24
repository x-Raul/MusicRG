//! El visor del sistema (`IPreviewHandler`, el del panel de vista previa del
//! Explorador) alojado dentro de la ventana de Quick Look.
//!
//! Cada visor vive en su propio hilo `rg-quicklook-preview` (STA, con bucle
//! de mensajes): crearlo, abrir el archivo y pintarlo puede tardar (suelen ir
//! fuera de proceso, en `prevhost.exe`), y así la ventana nunca espera. El
//! hilo pinta en la ventana de Quick Look (su ventana queda como hija) y
//! termina al recibir `WM_QUIT`, tras `Unload`.
//!
//! Sobre `unsafe`: envuelve COM y user32 con objetos de este hilo.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use windows::core::{Interface, GUID, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE, STGM_READ, STGM_SHARE_DENY_NONE,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::PropertiesSystem::{IInitializeWithFile, IInitializeWithStream};
use windows::Win32::UI::Shell::{
    IInitializeWithItem, IPreviewHandler, IShellItem, SHCreateItemFromParsingName, SHCreateStreamOnFileEx,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW, TranslateMessage, MSG, PM_NOREMOVE,
    WM_APP, WM_QUIT,
};

/// Al hilo del visor: el rectángulo cambió (está en `Host::rect`).
const WM_HOST_RECT: u32 = WM_APP + 20;

/// Un visor en marcha.
pub(crate) struct Host {
    tid: u32,
    rect: Arc<Mutex<RECT>>,
    done: Arc<AtomicBool>,
}

impl Host {
    /// Arranca el visor `clsid` para `path` dentro de `parent`, en `rect`
    /// (px de cliente). Cuando sabe si va, manda `msg` a `parent` con
    /// `wparam = gen` y `lparam = 1` (va) o `0` (no va).
    pub(crate) fn start(clsid: GUID, path: PathBuf, parent: HWND, rect: RECT, msg: u32, gen: u64) -> Option<Self> {
        let rect = Arc::new(Mutex::new(rect));
        let done = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (r, d, p) = (rect.clone(), done.clone(), parent.0 as isize);
        std::thread::Builder::new()
            .name("rg-quicklook-preview".into())
            // SAFETY: este hilo nuevo es el del visor.
            .spawn(move || unsafe { host_main(clsid, &path, p, &r, &d, msg, gen, &tx) })
            .ok()?;
        // El hilo manda su id nada más nacer (con su cola de mensajes ya hecha),
        // antes de nada que pueda tardar: se espera sin tope, así nunca queda un
        // visor sin dueño. Si el hilo muere antes, `recv` falla y ya está.
        let tid = rx.recv().ok()?;
        Some(Self { tid, rect, done })
    }

    /// Mueve el visor (px de cliente).
    pub(crate) fn set_rect(&self, r: RECT) {
        *crate::lock::lock(&self.rect) = r;
        // SAFETY: sin punteros.
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_HOST_RECT, WPARAM(0), LPARAM(0));
        }
    }

    /// Lo cierra (sin esperar). Devuelve la bandera que se pone al terminar.
    pub(crate) fn stop(self) -> Arc<AtomicBool> {
        // SAFETY: sin punteros.
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        self.done
    }
}

/// # Safety
/// Solo como cuerpo del hilo del visor.
#[allow(clippy::too_many_arguments)]
unsafe fn host_main(
    clsid: GUID,
    path: &std::path::Path,
    parent: isize,
    rect: &Mutex<RECT>,
    done: &AtomicBool,
    msg: u32,
    gen: u64,
    tx: &mpsc::Sender<u32>,
) {
    let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
    // Crea la cola de mensajes antes de dar el id: así `WM_QUIT` nunca se pierde.
    let mut m = MSG::default();
    let _ = PeekMessageW(&raw mut m, None, WM_APP, WM_APP, PM_NOREMOVE);
    let _ = tx.send(GetCurrentThreadId());
    let parent = HWND(parent as _);
    let r = *crate::lock::lock(rect);
    let handler = create(clsid, path, parent, r);
    #[cfg(debug_assertions)]
    if let Err(e) = &handler {
        eprintln!("[musicrg] quicklook: preview handler failed: {e}");
    }
    let _ = PostMessageW(Some(parent), msg, WPARAM(gen as usize), LPARAM(isize::from(handler.is_ok())));
    if let Ok(h) = &handler {
        while GetMessageW(&raw mut m, None, 0, 0).as_bool() {
            if m.hwnd.is_invalid() && m.message == WM_HOST_RECT {
                let r = *crate::lock::lock(rect);
                let _ = h.SetRect(&raw const r);
                continue;
            }
            let _ = TranslateMessage(&raw const m);
            DispatchMessageW(&raw const m);
        }
        let _ = h.Unload();
    }
    drop(handler);
    if com {
        CoUninitialize();
    }
    done.store(true, Ordering::Release);
}

/// Crea el visor fuera de proceso (como el Explorador: si se cuelga o se
/// cae, no se lleva MusicRG), le da el archivo y lo pinta.
unsafe fn create(clsid: GUID, path: &std::path::Path, parent: HWND, r: RECT) -> windows::core::Result<IPreviewHandler> {
    let h: IPreviewHandler = CoCreateInstance(&raw const clsid, None, CLSCTX_LOCAL_SERVER)?;
    let p = HSTRING::from(path);
    let mode = STGM_READ.0;
    // Cada visor admite una forma de recibir el archivo: ruta, flujo o elemento.
    let ok = if let Ok(i) = h.cast::<IInitializeWithFile>() {
        i.Initialize(&p, mode).is_ok()
    } else {
        false
    } || if let Ok(i) = h.cast::<IInitializeWithStream>() {
        SHCreateStreamOnFileEx(&p, mode | STGM_SHARE_DENY_NONE.0, 0, false, None).is_ok_and(|s| i.Initialize(&s, mode).is_ok())
    } else {
        false
    } || if let Ok(i) = h.cast::<IInitializeWithItem>() {
        SHCreateItemFromParsingName::<_, _, IShellItem>(&p, None).is_ok_and(|item| i.Initialize(&item, mode).is_ok())
    } else {
        false
    };
    if !ok {
        return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_NOINTERFACE));
    }
    h.SetWindow(parent, &raw const r)?;
    h.DoPreview()?;
    Ok(h)
}
