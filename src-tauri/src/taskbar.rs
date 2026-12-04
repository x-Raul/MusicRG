//! Fondo de la barra de tareas de Windows 11: el de Windows, ninguno
//! ("Clear", se ve lo de detrás tal cual) o vidrio esmerilado ("Blur", lo
//! de detrás desenfocado y sin el tinte gris).
//!
//! Desde Windows 11 22H2 ese fondo lo pinta XAML dentro de Explorer: ni el
//! registro (`TaskbarAcrylicOpacity`) ni `SetWindowCompositionAttribute`
//! llegan ahí. Como `TranslucentTB`, MusicRG carga en Explorer una DLL pequeña
//! (`tap/`, unos 150 KB) con `InitializeXamlDiagnosticsEx`, la interfaz que
//! usa Visual Studio para inspeccionar apps XAML. La DLL toca dos cosas: en
//! Clear pone a 0 la opacidad del rectángulo de fondo; en Blur quita el
//! tinte al pincel acrílico que ya usa Windows (el desenfoque es suyo). No
//! hace nada más: sin hilos ni temporizadores, Windows le avisa cuando la
//! barra se vuelve a crear.
//!
//! Aquí solo hay un hilo dormido con una ventana invisible que espera dos
//! cosas: que cambie la opción y que Explorer se reinicie (mensaje
//! `TaskbarCreated`), para volver a cargar la DLL. No se crea hasta que la
//! opción se enciende por primera vez.
//!
//! Al volver a "Windows", o al salir de MusicRG, la DLL devuelve la barra a
//! como la pinta Windows. La DLL se queda cargada (descargarla de Explorer
//! no es seguro) pero sin hacer nada.

use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::sync::Once;

use crate::settings::TaskbarStyle;

/// Lo pedido, como lo entiende la DLL: 0 Windows, 1 Clear, 2 Blur.
static WANTED: AtomicUsize = AtomicUsize::new(0);
/// Ventana del hilo (0 hasta que existe).
static HWND_THREAD: AtomicIsize = AtomicIsize::new(0);
static START: Once = Once::new();

fn code(style: TaskbarStyle) -> usize {
    match style {
        TaskbarStyle::Off => 0,
        TaskbarStyle::Clear => 1,
        TaskbarStyle::Blur => 2,
    }
}

/// Cambia el fondo. El hilo se crea la primera vez que se pide algo
/// distinto del de Windows.
pub fn set(style: TaskbarStyle) {
    let mode = code(style);
    WANTED.store(mode, Ordering::Relaxed);
    if mode != 0 {
        START.call_once(|| {
            let _ = std::thread::Builder::new().name("taskbar".into()).stack_size(64 * 1024).spawn(imp::run);
        });
        imp::sync_now();
    } else {
        // Directo, sin el hilo: aunque no exista (opción apagada desde el
        // arranque), la DLL puede seguir en Explorer si MusicRG se cerró de
        // golpe la última vez.
        imp::post_state(0);
    }
}

/// Al salir de MusicRG: la barra vuelve a ser la de Windows.
pub fn restore() {
    imp::post_state(0);
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::Ordering;

    use windows::core::{w, GUID, HRESULT, PCWSTR};
    use windows::Win32::Foundation::{FreeLibrary, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowExW, FindWindowW, GetMessageW,
        GetWindowThreadProcessId, KillTimer, PostMessageW, RegisterClassW, RegisterWindowMessageW, SetTimer,
        HWND_MESSAGE, MSG, WM_APP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::{HWND_THREAD, WANTED};

    /// La DLL, compilada por `build.rs` (crate `tap/`).
    const DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/musicrg_tap.dll"));
    /// El mismo CLSID que `tap/src/lib.rs`.
    const CLSID_TAP: GUID = GUID::from_u128(0x7c3b_3d5a_2e4f_4b8e_9a61_3f5d_2c8b_9e14);
    /// Ventana de solo mensajes que crea la DLL dentro de Explorer.
    const TAP_CLASS: PCWSTR = w!("MusicRGTaskbarTap");

    /// "Mira cómo está todo y arréglalo".
    const WM_SYNC: u32 = WM_APP + 1;
    const T_RETRY: usize = 1;
    /// Cada cuánto se reintenta mientras Explorer arranca.
    const RETRY_MS: u32 = 2000;
    /// Reintentos antes de rendirse (1 min); vuelve a probar al reiniciarse
    /// Explorer o al cambiar la opción.
    const MAX_TRIES: u32 = 30;
    /// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`: Explorer aún no tiene XAML.
    const NOT_FOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

    pub fn sync_now() {
        let h = HWND_THREAD.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: si la ventana ya no existe, solo falla.
            let _ = unsafe { PostMessageW(Some(HWND(h as _)), WM_SYNC, WPARAM(0), LPARAM(0)) };
        }
    }

    /// Avisa a la DLL (si ya está en Explorer) de cómo debe quedar la barra.
    /// Hay una ventana por cada hilo XAML de Explorer: se avisa a todas.
    /// Devuelve si encontró alguna.
    pub fn post_state(mode: usize) -> bool {
        let mut found = false;
        let mut after = None;
        // SAFETY: búsquedas de ventanas y mensajes sin punteros.
        unsafe {
            while let Ok(h) = FindWindowExW(Some(HWND_MESSAGE), after, TAP_CLASS, PCWSTR::null()) {
                let _ = PostMessageW(Some(h), WM_APP, WPARAM(mode), LPARAM(0));
                found = true;
                after = Some(h);
            }
        }
        found
    }

    /// Hilo de la opción: no vuelve nunca (vive lo que la app).
    pub fn run() {
        // SAFETY: todo en este hilo; la ventana es suya.
        unsafe {
            let Ok(hinst) = GetModuleHandleW(None) else { return };
            let class = w!("MusicRGTaskbar");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&raw const wc);
            // Ventana normal pero invisible: las de solo mensajes no reciben
            // `TaskbarCreated` (se manda a las ventanas de nivel superior).
            let Ok(hwnd) = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class,
                None,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst.into()),
                None,
            ) else {
                return;
            };
            HWND_THREAD.store(hwnd.0 as isize, Ordering::Release);
            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            let mut tries = 0;
            sync(hwnd, &mut tries);
            let mut msg = MSG::default();
            while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
                match msg.message {
                    WM_SYNC => {
                        tries = 0;
                        sync(hwnd, &mut tries);
                    }
                    // Explorer se ha reiniciado: hay que volver a cargar la DLL.
                    m if m == taskbar_created && m != 0 => {
                        tries = 0;
                        let _ = SetTimer(Some(hwnd), T_RETRY, RETRY_MS, None);
                    }
                    WM_TIMER if msg.wParam.0 == T_RETRY => sync(hwnd, &mut tries),
                    _ => {}
                }
                DispatchMessageW(&raw const msg);
            }
        }
    }

    /// Deja la barra como pide la opción. Si la DLL aún no está en Explorer
    /// (y la opción está encendida) la carga, y reintenta mientras Explorer
    /// arranca.
    unsafe fn sync(hwnd: HWND, tries: &mut u32) {
        let mode = WANTED.load(Ordering::Relaxed);
        if post_state(mode) || mode == 0 || *tries >= MAX_TRIES {
            let _ = KillTimer(Some(hwnd), T_RETRY);
            return;
        }
        *tries += 1;
        // Tras cargarla se vuelve a mirar: así recibe el estado actual aunque
        // la opción haya cambiado mientras tanto.
        let result = inject(mode);
        #[cfg(debug_assertions)]
        debug_log(&format!("try {tries}: {result:?}"));
        #[cfg(not(debug_assertions))]
        let _ = result;
        let _ = SetTimer(Some(hwnd), T_RETRY, RETRY_MS, None);
    }

    /// Solo en desarrollo: una línea por intento en %TEMP%\musicrg-taskbar.log.
    #[cfg(debug_assertions)]
    fn debug_log(line: &str) {
        use std::io::Write;
        let path = std::env::temp_dir().join("musicrg-taskbar.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }

    unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        DefWindowProcW(h, m, wp, lp)
    }

    /// `%LOCALAPPDATA%\MusicRG\musicrg_tap-<huella>.dll`. La huella sale del
    /// contenido: una DLL nueva nunca choca con la que Explorer tenga
    /// cargada (y bloqueada), ni se reutiliza una vieja por error.
    fn dll_path() -> Option<std::path::PathBuf> {
        let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("MusicRG");
        let path = dir.join(format!("musicrg_tap-{:016x}.dll", fnv1a(DLL)));
        if std::fs::metadata(&path).is_ok_and(|m| m.len() == DLL.len() as u64) {
            return Some(path);
        }
        std::fs::create_dir_all(&dir).ok()?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, DLL).ok()?;
        std::fs::rename(&tmp, &path).ok()?;
        Some(path)
    }

    /// FNV-1a de 64 bits: basta para distinguir versiones de la DLL.
    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
    }

    type InitFn = unsafe extern "system" fn(PCWSTR, u32, PCWSTR, PCWSTR, GUID, PCWSTR) -> HRESULT;

    /// Carga la DLL en Explorer. `Windows.UI.Xaml.dll` se carga solo para
    /// esta llamada y se suelta enseguida (pesa varios MB).
    /// `mode` va como `InitializationData`: la DLL arranca ya en ese modo.
    unsafe fn inject(mode: usize) -> windows::core::Result<()> {
        let tray = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())?;
        let mut pid = 0;
        GetWindowThreadProcessId(tray, Some(&raw mut pid));
        let path = dll_path().ok_or_else(windows::core::Error::empty)?;
        let wide: Vec<u16> = path.as_os_str().encode_wide_z();
        let data: Vec<u16> = mode.to_string().encode_utf16().chain([0]).collect();
        let xaml = LoadLibraryW(w!("Windows.UI.Xaml.dll"))?;
        let result = (|| {
            let f = GetProcAddress(xaml, windows::core::s!("InitializeXamlDiagnosticsEx"))
                .ok_or_else(windows::core::Error::empty)?;
            // SAFETY: la firma de xamlOM.h.
            let init: InitFn = std::mem::transmute(f);
            let mut hr = NOT_FOUND;
            // Cada nombre de conexión vale una vez por proceso: si está
            // cogido (o XAML aún no está), se prueba el siguiente.
            for i in 1..=8 {
                let name: Vec<u16> = format!("VisualDiagConnection{i}").encode_utf16().chain([0]).collect();
                hr = init(
                    PCWSTR(name.as_ptr()),
                    pid,
                    PCWSTR::null(),
                    PCWSTR(wide.as_ptr()),
                    CLSID_TAP,
                    PCWSTR(data.as_ptr()),
                );
                if hr != NOT_FOUND {
                    break;
                }
            }
            hr.ok()
        })();
        let _ = FreeLibrary(xaml);
        result
    }

    trait EncodeWideZ {
        fn encode_wide_z(&self) -> Vec<u16>;
    }

    impl EncodeWideZ for std::ffi::OsStr {
        fn encode_wide_z(&self) -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            self.encode_wide().chain([0]).collect()
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn sync_now() {}
    pub fn post_state(_: usize) -> bool {
        false
    }
    pub fn run() {}
}
