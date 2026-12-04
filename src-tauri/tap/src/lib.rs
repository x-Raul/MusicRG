//! Fondo de la barra de tareas de Windows 11: transparente ("Clear") o
//! vidrio esmerilado ("Blur").
//!
//! Desde Windows 11 22H2 el fondo de la barra lo pinta XAML dentro de
//! `explorer.exe` (un `Rectangle` llamado `BackgroundFill` con un
//! `AcrylicBrush`, más una línea arriba, `BackgroundStroke`). Ni el registro
//! ni `SetWindowCompositionAttribute` llegan ahí, así que esta DLL entra en
//! Explorer igual que TranslucentTB: MusicRG llama a
//! `InitializeXamlDiagnosticsEx`, Windows carga la DLL en Explorer y le da
//! acceso al árbol XAML (la misma interfaz que usa Visual Studio para
//! inspeccionar apps).
//!
//! - Clear: opacidad 0 en los dos rectángulos.
//! - Blur: el acrílico de Windows sin tinte (`TintOpacity` y
//!   `TintLuminosityOpacity` a 0). El desenfoque lo sigue haciendo Windows.
//!
//! Gasta lo mínimo: no hay hilos ni temporizadores. Windows avisa cuando
//! aparece un elemento (`OnVisualTreeChange`), se mira su nombre y, si es el
//! fondo, se le aplica el modo. Eso es todo.
//!
//! MusicRG elige el modo con `PostMessage` a una ventana de solo mensajes
//! (`MusicRGTaskbarTap`, una por hilo XAML): `WM_APP` con `wparam` 0
//! (Windows), 1 (Clear) o 2 (Blur). El modo inicial llega en
//! `InitializationData`. Al volver a 0 todo queda como lo pintaba Windows.
//!
//! Nada aquí puede entrar en pánico: un pánico tiraría Explorer.

#![allow(non_snake_case)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::core::{implement, interface, IUnknown, IUnknown_Vtbl, Interface, Ref, BOOL, BSTR, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOTIMPL, HINSTANCE, HWND, LPARAM, LRESULT, S_FALSE,
    S_OK, WPARAM,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WNDCLASSW,
};

/// El mismo que usa MusicRG al llamar a `InitializeXamlDiagnosticsEx`.
pub const CLSID_TAP: GUID = GUID::from_u128(0x7c3b_3d5a_2e4f_4b8e_9a61_3f5d_2c8b_9e14);

/// Nombre de la ventana de solo mensajes que escucha a MusicRG.
const CLASS: PCWSTR = windows::core::w!("MusicRGTaskbarTap");

// ---------------------------------------------------------------------------
// Interfaces de XAML Diagnostics (xamlOM.h). No están en el crate `windows`.

#[repr(C)]
pub struct ParentChildRelation {
    parent: u64,
    child: u64,
    child_index: u32,
}

#[repr(C)]
pub struct SourceInfo {
    file_name: *const u16,
    line: u32,
    column: u32,
    char_position: u32,
    hash: *const u16,
}

/// Los `BSTR` son de quien llama: aquí solo se leen (punteros crudos, sin
/// `Drop`).
#[repr(C)]
pub struct VisualElement {
    handle: u64,
    src: SourceInfo,
    type_name: *const u16,
    name: *const u16,
    num_children: u32,
}

const MUTATION_ADD: i32 = 0;
const MUTATION_REMOVE: i32 = 1;

// En x64 las estructuras grandes "por valor" se pasan como puntero a una
// copia: declararlas como `*const` es la misma ABI.
#[interface("AA7A8931-80E4-4FEC-8F3B-553F87B4966E")]
unsafe trait IVisualTreeServiceCallback: IUnknown {
    fn OnVisualTreeChange(
        &self,
        relation: *const ParentChildRelation,
        element: *const VisualElement,
        mutation: i32,
    ) -> HRESULT;
}

#[interface("BAD9EB88-AE77-4397-B948-5FA2DB0A19EA")]
unsafe trait IVisualTreeServiceCallback2: IVisualTreeServiceCallback {
    fn OnElementStateChanged(&self, element: u64, state: i32, context: PCWSTR) -> HRESULT;
}

#[interface("A593B11A-D17F-48BB-8F66-83910731C8A5")]
unsafe trait IVisualTreeService: IUnknown {
    fn AdviseVisualTreeChange(&self, callback: *mut c_void) -> HRESULT;
    fn UnadviseVisualTreeChange(&self, callback: *mut c_void) -> HRESULT;
    fn GetEnums(&self, count: *mut u32, enums: *mut *mut c_void) -> HRESULT;
    fn CreateInstance(&self, type_name: *const u16, value: *const u16, out: *mut u64) -> HRESULT;
    fn GetPropertyValuesChain(
        &self,
        handle: u64,
        source_count: *mut u32,
        sources: *mut *mut c_void,
        property_count: *mut u32,
        values: *mut *mut c_void,
    ) -> HRESULT;
    fn SetProperty(&self, handle: u64, value: u64, index: u32) -> HRESULT;
    fn ClearProperty(&self, handle: u64, index: u32) -> HRESULT;
    fn GetCollectionCount(&self, handle: u64, size: *mut u32) -> HRESULT;
    fn GetCollectionElements(&self, handle: u64, start: u32, count: *mut u32, values: *mut *mut c_void) -> HRESULT;
    fn AddChild(&self, parent: u64, child: u64, index: u32) -> HRESULT;
    fn RemoveChild(&self, parent: u64, index: u32) -> HRESULT;
    fn ClearChildren(&self, parent: u64) -> HRESULT;
}

#[interface("130F5136-EC43-4F61-89C7-9801A36D2E95")]
unsafe trait IVisualTreeService2: IVisualTreeService {
    fn GetPropertyIndex(&self, handle: u64, name: PCWSTR, index: *mut u32) -> HRESULT;
}

/// Solo se usa `GetInitializationData`; lo demás ocupa su sitio en la tabla.
#[interface("18C9E2B6-3F43-4116-9F2B-FF935D7770D2")]
unsafe trait IXamlDiagnostics: IUnknown {
    fn GetDispatcher(&self, out: *mut *mut c_void) -> HRESULT;
    fn GetUiLayer(&self, out: *mut *mut c_void) -> HRESULT;
    fn GetApplication(&self, out: *mut *mut c_void) -> HRESULT;
    fn GetIInspectableFromHandle(&self, handle: u64, out: *mut *mut c_void) -> HRESULT;
    fn GetHandleFromIInspectable(&self, inspectable: *mut c_void, out: *mut u64) -> HRESULT;
    fn HitTest(&self, rect: *const c_void, count: *mut u32, out: *mut *mut u64) -> HRESULT;
    fn RegisterInstance(&self, inspectable: *mut c_void, out: *mut u64) -> HRESULT;
    fn GetInitializationData(&self, out: *mut *mut u16) -> HRESULT;
}

/// Modo con el que MusicRG cargó la DLL (`InitializationData`: "1" o "2").
static INITIAL: AtomicUsize = AtomicUsize::new(1);

// ---------------------------------------------------------------------------
// Estado (todo en el hilo de la interfaz de la barra).

/// Cómo se pinta la barra. `WM_APP` lleva el número en `wparam`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Como la pinta Windows.
    Off,
    /// Sin fondo: se ve lo que hay detrás tal cual.
    Clear,
    /// Vidrio esmerilado: el desenfoque de Windows sin su tinte oscuro.
    Blur,
}

impl Mode {
    fn from_wparam(w: usize) -> Self {
        match w {
            1 => Self::Clear,
            2 => Self::Blur,
            _ => Self::Off,
        }
    }
}

/// Valores del tinte en modo Blur (`TintOpacity`, `TintLuminosityOpacity`).
const BLUR_TINT: [(&str, &str); 2] = [("TintOpacity", BLUR_TINT_OPACITY), ("TintLuminosityOpacity", BLUR_LUMINOSITY)];
const BLUR_TINT_OPACITY: &str = "0";
const BLUR_LUMINOSITY: &str = "0";

/// Un rectángulo del fondo y lo que tiene aplicado ahora.
struct Rect {
    handle: u64,
    /// `BackgroundFill` (el fondo); si no, `BackgroundStroke` (la línea).
    fill: bool,
    applied: Mode,
    /// Pincel acrílico del fondo mientras está en modo Blur.
    brush: Option<u64>,
}

/// Valor original de una propiedad del pincel, para devolverlo al salir de
/// Blur.
struct Saved {
    brush: u64,
    index: u32,
    value: String,
}

struct State {
    service: IVisualTreeService2,
    rects: Vec<Rect>,
    /// Índice de la propiedad `Opacity`.
    opacity: Option<u32>,
    mode: Mode,
    saved: Vec<Saved>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl State {
    /// Índice de `Opacity`. `GetPropertyIndex` no la encuentra
    /// (E_INVALIDARG), así que se busca en la lista de propiedades del
    /// elemento. Es el mismo para todos: solo se mira una vez.
    fn opacity_index(&mut self, handle: u64) -> Option<u32> {
        if self.opacity.is_none() {
            // SAFETY: `handle` es un elemento vivo, en su hilo.
            self.opacity = unsafe { find_property(&self.service, handle, "Opacity") };
        }
        self.opacity
    }

    /// Un `Double`. Se crea cada vez: Windows suelta el valor cuando nadie
    /// lo usa y el handle deja de valer.
    fn double(&self, value: &str) -> Option<u64> {
        let ty = BSTR::from("Double");
        let val = BSTR::from(value);
        let mut h = 0;
        // SAFETY: los dos BSTR viven toda la llamada.
        let hr = unsafe { self.service.CreateInstance(ty.as_ptr(), val.as_ptr(), &raw mut h) };
        hr.is_ok().then_some(h)
    }

    fn set_double(&self, handle: u64, index: u32, value: &str) {
        if let Some(v) = self.double(value) {
            // SAFETY: elemento y valor vivos, en su hilo.
            let _hr = unsafe { self.service.SetProperty(handle, v, index) };
            #[cfg(feature = "trace")]
            trace(&format!("SetProperty({handle}, {index}, {value}) = {:#x}", _hr.0));
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        for i in 0..self.rects.len() {
            self.sync(i);
        }
    }

    /// Deja el rectángulo `i` como pide el modo actual. La línea de arriba
    /// solo se quita en Clear; en Blur se queda, como el borde de un vidrio.
    fn sync(&mut self, i: usize) {
        let (handle, fill, applied) = (self.rects[i].handle, self.rects[i].fill, self.rects[i].applied);
        let want = match self.mode {
            Mode::Blur if !fill => Mode::Off,
            m => m,
        };
        if applied == want {
            return;
        }
        match applied {
            Mode::Clear => {
                if let Some(index) = self.opacity_index(handle) {
                    // SAFETY: elemento vivo, en su hilo. Explorer no toca la
                    // opacidad del fondo: quitar la nuestra lo deja como estaba.
                    let _ = unsafe { self.service.ClearProperty(handle, index) };
                }
            }
            Mode::Blur => self.untint(i),
            Mode::Off => {}
        }
        match want {
            Mode::Clear => {
                if let Some(index) = self.opacity_index(handle) {
                    self.set_double(handle, index, "0");
                }
            }
            Mode::Blur => self.tint(i),
            Mode::Off => {}
        }
        self.rects[i].applied = want;
    }

    /// Quita el tinte al pincel acrílico del fondo y guarda lo que tenía.
    fn tint(&mut self, i: usize) {
        let handle = self.rects[i].handle;
        // SAFETY: elemento vivo, en su hilo.
        let props = unsafe { properties(&self.service, handle) };
        let Some(fill) = props.iter().find(|p| p.name == "Fill") else { return };
        if fill.bits & 1 == 0 || fill.value_type != "Windows.UI.Xaml.Media.AcrylicBrush" {
            return;
        }
        let Ok(brush) = fill.value.parse::<u64>() else { return };
        self.rects[i].brush = Some(brush);
        // Dos barras (dos monitores) pueden compartir pincel: se toca una vez.
        if self.saved.iter().any(|s| s.brush == brush) {
            return;
        }
        // SAFETY: el pincel lo acaba de dar Windows, en su hilo.
        let brush_props = unsafe { properties(&self.service, brush) };
        for (name, value) in BLUR_TINT {
            // La primera entrada de cada propiedad es el valor efectivo.
            if let Some(p) = brush_props.iter().find(|p| p.name == name && p.value_type == "Windows.Foundation.Double")
            {
                self.saved.push(Saved { brush, index: p.index, value: p.value.clone() });
                self.set_double(brush, p.index, value);
            }
        }
    }

    /// Devuelve el tinte original, si ningún otro rectángulo sigue usando
    /// ese pincel en modo Blur.
    fn untint(&mut self, i: usize) {
        let Some(brush) = self.rects[i].brush.take() else { return };
        if self.rects.iter().any(|r| r.brush == Some(brush)) {
            return;
        }
        let (restore, keep): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.saved).into_iter().partition(|s| s.brush == brush);
        self.saved = keep;
        for s in restore {
            self.set_double(s.brush, s.index, &s.value);
        }
    }
}

#[repr(C)]
struct PropertyChainSource {
    handle: u64,
    target_type: *mut u16,
    name: *mut u16,
    source: i32,
    src: SourceInfo,
}

#[repr(C)]
struct PropertyChainValue {
    index: u32,
    type_name: *mut u16,
    declaring_type: *mut u16,
    value_type: *mut u16,
    item_type: *mut u16,
    value: *mut u16,
    overridden: i32,
    metadata_bits: i64,
    property_name: *mut u16,
    chain_index: u32,
}

/// Una propiedad de un elemento, tal como la cuenta XAML Diagnostics.
#[derive(Debug)]
struct Prop {
    name: String,
    index: u32,
    value_type: String,
    value: String,
    /// `MetadataBit`: 1 = el valor es un handle (`value` es su número).
    bits: i64,
}

/// Todas las propiedades de un elemento. Libera todo lo que devuelve Windows.
unsafe fn properties(service: &IVisualTreeService2, handle: u64) -> Vec<Prop> {
    use windows::Win32::System::Com::CoTaskMemFree;
    // Un `BSTR` que se suelta se libera (`SysFreeString`).
    let free = |p: *mut u16| {
        if !p.is_null() {
            drop(BSTR::from_raw(p));
        }
    };
    let (mut ns, mut nv) = (0u32, 0u32);
    let mut sources: *mut c_void = std::ptr::null_mut();
    let mut values: *mut c_void = std::ptr::null_mut();
    let hr = service.GetPropertyValuesChain(handle, &raw mut ns, &raw mut sources, &raw mut nv, &raw mut values);
    let mut out = Vec::new();
    if hr.is_ok() {
        let sources = sources.cast::<PropertyChainSource>();
        for i in 0..ns as usize {
            let s = &*sources.add(i);
            for p in [s.target_type, s.name, s.src.file_name.cast_mut(), s.src.hash.cast_mut()] {
                free(p);
            }
        }
        let values = values.cast::<PropertyChainValue>();
        for i in 0..nv as usize {
            let v = &*values.add(i);
            out.push(Prop {
                name: bstr(v.property_name),
                index: v.index,
                value_type: bstr(v.value_type),
                value: bstr(v.value),
                bits: v.metadata_bits,
            });
            for p in [v.type_name, v.declaring_type, v.value_type, v.item_type, v.value, v.property_name] {
                free(p);
            }
        }
    }
    CoTaskMemFree(Some(sources.cast_const()));
    CoTaskMemFree(Some(values.cast_const()));
    out
}

/// Índice de la propiedad `name` de un elemento.
unsafe fn find_property(service: &IVisualTreeService2, handle: u64, name: &str) -> Option<u32> {
    let props = properties(service, handle);
    #[cfg(feature = "trace")]
    {
        for p in props.iter().filter(|p| matches!(p.name.as_str(), "Fill" | "Stroke" | "Opacity")) {
            trace(&format!("  {p:?}"));
            if p.bits & 1 != 0 {
                if let Ok(h) = p.value.parse::<u64>() {
                    for q in properties(service, h) {
                        trace(&format!("    {q:?}"));
                    }
                }
            }
        }
    }
    props.iter().find(|p| p.name == name).map(|p| p.index)
}

/// ¿Es el fondo de la barra (o su línea de arriba)?
fn is_background(type_name: &str, name: &str) -> bool {
    matches!(name, "BackgroundFill" | "BackgroundStroke") && type_name == "Windows.UI.Xaml.Shapes.Rectangle"
}

/// Texto de un `BSTR` prestado.
fn bstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: un BSTR guarda su longitud en bytes justo antes del texto.
    let len = unsafe { *(p.cast::<u32>().sub(1)) } as usize / 2;
    // SAFETY: `len` caracteres válidos a partir de `p`.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

#[cfg(feature = "trace")]
fn trace(line: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("musicrg-tap.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

// ---------------------------------------------------------------------------
// Ventana de solo mensajes: MusicRG la usa para encender y apagar.

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == WM_APP {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.set_mode(Mode::from_wparam(wp.0));
            }
        });
        return LRESULT(0);
    }
    DefWindowProcW(h, m, wp, lp)
}

fn create_window() {
    // SAFETY: clase y ventana de este módulo, en el hilo de la interfaz.
    unsafe {
        let hinst = HINSTANCE(module().cast());
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&raw const wc);
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            None,
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst),
            None,
        );
    }
}

/// Dirección de esta DLL (para registrar la clase de ventana).
fn module() -> *mut c_void {
    use windows::Win32::System::LibraryLoader::{
        GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    let mut h = windows::Win32::Foundation::HMODULE::default();
    // SAFETY: la dirección es una función de esta DLL.
    let _ = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(module as *const u16),
            &raw mut h,
        )
    };
    h.0
}

// ---------------------------------------------------------------------------
// Objetos COM.

#[implement(IVisualTreeServiceCallback2, IVisualTreeServiceCallback)]
struct Watcher {
    service: IVisualTreeService2,
}

impl IVisualTreeServiceCallback_Impl for Watcher_Impl {
    unsafe fn OnVisualTreeChange(
        &self,
        _relation: *const ParentChildRelation,
        element: *const VisualElement,
        mutation: i32,
    ) -> HRESULT {
        let Some(e) = element.as_ref() else { return S_OK };
        // Primera llamada: este es el hilo de la interfaz de la barra.
        STATE.with_borrow_mut(|s| {
            if s.is_none() {
                *s = Some(State {
                    service: self.service.clone(),
                    rects: Vec::new(),
                    opacity: None,
                    mode: Mode::from_wparam(INITIAL.load(Ordering::Relaxed)),
                    saved: Vec::new(),
                });
                create_window();
            }
        });
        let name = bstr(e.name);
        #[cfg(feature = "trace")]
        if let Some(r) = _relation.as_ref() {
            trace(&format!("{mutation} {} parent={} {} #{name}", e.handle, r.parent, bstr(e.type_name)));
        }
        if name.is_empty() {
            return S_OK;
        }
        let type_name = bstr(e.type_name);
        if !is_background(&type_name, &name) {
            return S_OK;
        }
        STATE.with_borrow_mut(|s| {
            let Some(s) = s else { return };
            match mutation {
                MUTATION_ADD => {
                    if !s.rects.iter().any(|r| r.handle == e.handle) {
                        let fill = name == "BackgroundFill";
                        s.rects.push(Rect { handle: e.handle, fill, applied: Mode::Off, brush: None });
                        let i = s.rects.len() - 1;
                        s.sync(i);
                    }
                }
                MUTATION_REMOVE => {
                    if let Some(i) = s.rects.iter().position(|r| r.handle == e.handle) {
                        let r = s.rects.remove(i);
                        // El pincel se va con el rectángulo: lo guardado ya no sirve.
                        if let Some(b) = r.brush {
                            if !s.rects.iter().any(|x| x.brush == Some(b)) {
                                s.saved.retain(|x| x.brush != b);
                            }
                        }
                    }
                }
                _ => {}
            }
        });
        S_OK
    }
}

impl IVisualTreeServiceCallback2_Impl for Watcher_Impl {
    unsafe fn OnElementStateChanged(&self, _element: u64, _state: i32, _context: PCWSTR) -> HRESULT {
        S_OK
    }
}

#[implement(IObjectWithSite)]
struct Tap;

impl IObjectWithSite_Impl for Tap_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> windows::core::Result<()> {
        let Some(site) = site.as_ref() else { return Ok(()) };
        let service: IVisualTreeService2 = site.cast()?;
        if let Ok(diag) = site.cast::<IXamlDiagnostics>() {
            let mut data: *mut u16 = std::ptr::null_mut();
            // SAFETY: Windows devuelve un BSTR nuevo; `BSTR` lo libera.
            if unsafe { diag.GetInitializationData(&raw mut data) }.is_ok() && !data.is_null() {
                let data = unsafe { BSTR::from_raw(data) };
                if let Ok(m) = data.to_string().trim().parse::<usize>() {
                    INITIAL.store(m, Ordering::Relaxed);
                }
            }
        }
        let watcher: IVisualTreeServiceCallback2 = Watcher { service: service.clone() }.into();
        // `AdviseVisualTreeChange` espera al hilo de la interfaz, que ahora
        // mismo está ocupado llamando aquí: hay que pedirlo desde otro hilo.
        let raw = Raw(service.into_raw(), watcher.into_raw());
        std::thread::spawn(move || {
            let raw = raw;
            // SAFETY: los dos punteros vienen de `into_raw` y se recuperan
            // una sola vez.
            unsafe {
                let service = IVisualTreeService2::from_raw(raw.0);
                let watcher = IVisualTreeServiceCallback2::from_raw(raw.1);
                let _ = service.AdviseVisualTreeChange(watcher.as_raw());
            }
        });
        Ok(())
    }

    fn GetSite(&self, _riid: *const GUID, _site: *mut *mut c_void) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

struct Raw(*mut c_void, *mut c_void);
// SAFETY: son objetos COM de XAML Diagnostics, que se pueden usar desde
// cualquier hilo; aquí solo se pasan de un hilo a otro.
unsafe impl Send for Raw {}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let tap: IObjectWithSite = Tap.into();
        // SAFETY: punteros que da COM.
        unsafe { tap.query(riid, out) }.ok()
    }

    fn LockServer(&self, _lock: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

/// # Safety
/// La llama COM con punteros válidos.
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || clsid.is_null() {
        return E_FAIL;
    }
    *out = std::ptr::null_mut();
    if *clsid != CLSID_TAP {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let f: IClassFactory = Factory.into();
    f.query(riid, out)
}

/// Explorer no debe descargarla: el árbol XAML sigue llamando a `Watcher`.
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[cfg(test)]
mod tests {
    use super::is_background;

    #[test]
    fn only_the_taskbar_background() {
        assert!(is_background("Windows.UI.Xaml.Shapes.Rectangle", "BackgroundFill"));
        assert!(is_background("Windows.UI.Xaml.Shapes.Rectangle", "BackgroundStroke"));
        assert!(!is_background("Windows.UI.Xaml.Controls.Grid", "BackgroundFill"));
        assert!(!is_background("Windows.UI.Xaml.Shapes.Rectangle", "Other"));
    }
}
