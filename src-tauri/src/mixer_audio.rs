//! Lo que hay detrás del mezclador de volumen: las sesiones de audio de cada
//! app en la salida por defecto (Core Audio) y el volumen del dispositivo.
//!
//! Solo existe mientras la ventana del mezclador está abierta, en su hilo
//! (COM en modo MTA: con STA Windows no avisa de las sesiones nuevas). Los
//! avisos de Windows llegan en hilos suyos y lo único que hacen es dejar un
//! mensaje en la ventana; todo lo demás pasa en el hilo de la ventana.
//!
//! Sobre `unsafe`: todo envuelve Core Audio, y los objetos COM son de este
//! módulo y viven lo que `Mixer`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{GUID, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioMeterInformation,
};
use windows::Win32::Media::Audio::*;
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Cambió la lista de sesiones (una nueva, una que se fue o cambió de estado).
pub const WM_SESSIONS: u32 = WM_APP + 10;
/// Cambió un volumen o un silencio desde fuera (otra app, el teclado...).
pub const WM_VOLUME: u32 = WM_APP + 11;
/// Cambió la salida por defecto: hay que empezar de cero.
pub const WM_DEVICE: u32 = WM_APP + 12;

/// Marca de los cambios hechos desde el mezclador: sus avisos se ignoran.
static OURS: GUID = GUID::from_u128(0x6d75_7369_6372_4d69_7865_7252_47ff_0001);

/// Pico a partir del cual una app cuenta como "ha sonado".
const HEARD: f32 = 0.001;

/// Sin sonar este tiempo, una app sale del mezclador (vuelve al sonar).
pub const IDLE_HIDE: Duration = Duration::from_mins(5);

/// Cada cuánto mira el vigilante quién suena.
const WATCH_EVERY: Duration = Duration::from_secs(1);

/// La última vez que sonó cada app (`App::key`), con o sin mezclador abierto.
static LAST_HEARD: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
/// El vigilante ya arrancó.
static WATCH_FROM: OnceLock<Instant> = OnceLock::new();

/// Apunta que la app `key` suena ahora.
fn mark_heard(key: &str) {
    let mut g = crate::lock::lock(&LAST_HEARD);
    let map = g.get_or_insert_with(HashMap::new);
    match map.get_mut(key) {
        Some(t) => *t = Instant::now(),
        None => {
            map.insert(key.to_owned(), Instant::now());
        }
    }
}

/// Si la app `key` ha sonado en los últimos `IDLE_HIDE`. Una app que no ha
/// sonado nunca desde que arrancó MusicRG no sale (Discord, Steam... abren
/// su sesión de audio al arrancar aunque no suenen); entra en cuanto suena.
fn heard_lately(key: &str) -> bool {
    crate::lock::lock(&LAST_HEARD).as_ref().and_then(|m| m.get(key)).is_some_and(|t| t.elapsed() < IDLE_HIDE)
}

/// Arranca el vigilante: un hilo que cada segundo mira qué apps suenan, para
/// que el mezclador sepa cuáles llevan rato calladas aunque estuviera cerrado.
/// Solo lee los medidores de las sesiones activas; identifica el proceso
/// (lo caro) una vez por PID y solo si suena.
pub fn watch() {
    if WATCH_FROM.get().is_some() {
        return;
    }
    WATCH_FROM.get_or_init(Instant::now);
    let _ = std::thread::Builder::new().name("rg-mixer-watch".into()).spawn(|| {
        // SAFETY: COM (MTA) en este hilo; todo lo de Core Audio vive aquí.
        unsafe { watch_loop() }
    });
}

unsafe fn watch_loop() {
    if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
        return;
    }
    let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
        return;
    };
    let me = GetCurrentProcessId();
    // PID -> clave (`None`: no cuenta, como el propio MusicRG o un grabador).
    let mut keys: HashMap<u32, Option<String>> = HashMap::new();
    let mut mgr: Option<IAudioSessionManager2> = None;
    let mut round = 0u32;
    loop {
        std::thread::sleep(WATCH_EVERY);
        // La salida por defecto puede cambiar: se vuelve a pedir de vez en cuando.
        if mgr.is_none() || round.is_multiple_of(15) {
            mgr = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .and_then(|d| d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None))
                .ok();
        }
        round = round.wrapping_add(1);
        let Some(list) = mgr.as_ref().and_then(|m| m.GetSessionEnumerator().ok()) else { continue };
        let mut parents = None;
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(ctl) = list.GetSession(i) else { continue };
            if ctl.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            let Ok(meter) = windows::core::Interface::cast::<IAudioMeterInformation>(&ctl) else { continue };
            if meter.GetPeakValue().unwrap_or(0.0) <= HEARD {
                continue;
            }
            let Ok(ctl2) = windows::core::Interface::cast::<IAudioSessionControl2>(&ctl) else { continue };
            let system = ctl2.IsSystemSoundsSession() == HRESULT(0);
            let pid = ctl2.GetProcessId().unwrap_or(0);
            let key = if system {
                Some("system".to_owned())
            } else {
                keys.entry(pid)
                    .or_insert_with(|| {
                        let who = identify(pid, &ctl, &mut parents)?;
                        let exe = match &who.icon {
                            IconSrc::File(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()),
                            _ => None,
                        };
                        (listener(pid, me, exe.as_deref()) == Listener::No).then_some(who.key)
                    })
                    .clone()
            };
            if let Some(k) = key {
                mark_heard(&k);
            }
        }
        if keys.len() > 256 {
            keys.clear();
        }
    }
}

/// `STILL_ACTIVE`: el código de salida de un proceso que sigue vivo.
const STILL_ACTIVE: u32 = 259;

fn post(hwnd: isize, msg: u32) {
    // SAFETY: sin punteros; si la ventana ya no existe solo falla.
    let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), msg, WPARAM(0), LPARAM(0)) };
}

/// Avisos de Windows. Cada uno solo deja un mensaje en la ventana.
mod callbacks {
    // El código que genera `#[implement]` no es nuestro.
    #![allow(clippy::inline_always, clippy::ref_as_ptr)]

    use windows::core::{implement, Ref, BOOL, GUID, PCWSTR};
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl};
    use windows::Win32::Media::Audio::*;

    use super::{post, OURS, WM_DEVICE, WM_SESSIONS, WM_VOLUME};

    fn foreign(ctx: *const GUID) -> bool {
        // SAFETY: Windows pasa un GUID válido o nulo.
        ctx.is_null() || unsafe { *ctx } != OURS
    }

    #[implement(IAudioSessionNotification)]
    pub struct Created(pub isize);

    impl IAudioSessionNotification_Impl for Created_Impl {
        fn OnSessionCreated(&self, _: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
            post(self.0, WM_SESSIONS);
            Ok(())
        }
    }

    /// Uno para todas las sesiones.
    #[implement(IAudioSessionEvents)]
    pub struct Session(pub isize);

    impl IAudioSessionEvents_Impl for Session_Impl {
        fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, ctx: *const GUID) -> windows::core::Result<()> {
            if foreign(ctx) {
                post(self.0, WM_VOLUME);
            }
            Ok(())
        }
        fn OnChannelVolumeChanged(&self, _: u32, _: *const f32, _: u32, _: *const GUID) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnStateChanged(&self, _: AudioSessionState) -> windows::core::Result<()> {
            post(self.0, WM_SESSIONS);
            Ok(())
        }
        fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> windows::core::Result<()> {
            post(self.0, WM_SESSIONS);
            Ok(())
        }
    }

    #[implement(IAudioEndpointVolumeCallback)]
    pub struct Endpoint(pub isize);

    impl IAudioEndpointVolumeCallback_Impl for Endpoint_Impl {
        fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
            // SAFETY: Windows pasa los datos del aviso, válidos durante la llamada.
            let ours = !data.is_null() && unsafe { (*data).guidEventContext } == OURS;
            if !ours {
                post(self.0, WM_VOLUME);
            }
            Ok(())
        }
    }

    #[implement(IMMNotificationClient)]
    pub struct Devices(pub isize);

    impl IMMNotificationClient_Impl for Devices_Impl {
        fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
            if flow == eRender && role == eConsole {
                post(self.0, WM_DEVICE);
            }
            Ok(())
        }
        fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
            Ok(())
        }
    }
}

/// De dónde sale el icono de una fila.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconSrc {
    /// El altavoz dibujado (sonidos del sistema).
    System,
    /// El icono de MusicRG.
    Own,
    /// El icono del ejecutable.
    File(PathBuf),
    /// Sin icono: la inicial del nombre.
    Letter,
}

struct Session {
    pid: u32,
    ctl: IAudioSessionControl,
    vol: ISimpleAudioVolume,
    meter: Option<IAudioMeterInformation>,
}

/// Una fila: todas las sesiones de una misma app (Chrome abre varias).
pub struct App {
    /// Identifica la app entre una enumeración y la siguiente.
    pub key: String,
    pub name: String,
    pub icon: IconSrc,
    pub volume: f32,
    pub muted: bool,
    /// Alguna de sus sesiones está sonando.
    pub active: bool,
    sessions: Vec<Session>,
}

impl App {
    /// Pico actual (0-1), el mayor de sus sesiones.
    pub fn peak(&self) -> f32 {
        self.sessions
            .iter()
            .filter_map(|s| s.meter.as_ref())
            // SAFETY: el medidor es de una sesión viva de esta app.
            .filter_map(|m| unsafe { m.GetPeakValue() }.ok())
            .fold(0.0, f32::max)
    }

    /// El proceso que suena ahora: `cur` mientras siga sonando; si no, el
    /// más fuerte de la app.
    pub fn sounding(&self, cur: Option<u32>) -> Option<u32> {
        let mut best = None;
        let mut top = HEARD;
        for s in self.sessions.iter().filter(|s| s.pid != 0) {
            // SAFETY: el medidor es de una sesión viva de esta app.
            let p = s.meter.as_ref().and_then(|m| unsafe { m.GetPeakValue() }.ok()).unwrap_or(0.0);
            if p > HEARD && cur == Some(s.pid) {
                return cur;
            }
            if p > top {
                (best, top) = (Some(s.pid), p);
            }
        }
        best
    }

    pub fn set_volume(&mut self, v: f32) {
        let v = v.clamp(0.0, 1.0);
        self.volume = v;
        for s in &self.sessions {
            // SAFETY: sesión viva; el GUID es una constante.
            let _ = unsafe { s.vol.SetMasterVolume(v, &raw const OURS) };
        }
    }

    pub fn set_muted(&mut self, on: bool) {
        self.muted = on;
        for s in &self.sessions {
            // SAFETY: sesión viva; el GUID es una constante.
            let _ = unsafe { s.vol.SetMute(on, &raw const OURS) };
        }
    }

    /// Relee volumen y silencio (tras un cambio de fuera).
    fn reload(&mut self) {
        if let Some(s) = self.sessions.first() {
            // SAFETY: sesión viva.
            unsafe {
                if let Ok(v) = s.vol.GetMasterVolume() {
                    self.volume = v;
                }
            }
        }
        // SAFETY: sesiones vivas.
        self.muted = self.sessions.iter().all(|s| unsafe { s.vol.GetMute() }.is_ok_and(windows::core::BOOL::as_bool));
    }
}

/// La salida por defecto.
pub struct Device {
    pub name: String,
    pub volume: f32,
    pub muted: bool,
    vol: IAudioEndpointVolume,
    meter: Option<IAudioMeterInformation>,
    callback: IAudioEndpointVolumeCallback,
}

impl Device {
    pub fn peak(&self) -> f32 {
        // SAFETY: medidor del dispositivo, vivo mientras `self`.
        self.meter.as_ref().and_then(|m| unsafe { m.GetPeakValue() }.ok()).unwrap_or(0.0)
    }

    pub fn set_volume(&mut self, v: f32) {
        let v = v.clamp(0.0, 1.0);
        self.volume = v;
        // SAFETY: interfaz viva; el GUID es una constante.
        let _ = unsafe { self.vol.SetMasterVolumeLevelScalar(v, &raw const OURS) };
    }

    pub fn set_muted(&mut self, on: bool) {
        self.muted = on;
        // SAFETY: interfaz viva; el GUID es una constante.
        let _ = unsafe { self.vol.SetMute(on, &raw const OURS) };
    }

    fn reload(&mut self) {
        // SAFETY: interfaz viva.
        unsafe {
            if let Ok(v) = self.vol.GetMasterVolumeLevelScalar() {
                self.volume = v;
            }
            if let Ok(m) = self.vol.GetMute() {
                self.muted = m.as_bool();
            }
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: se quita el aviso que se puso al crearlo.
        let _ = unsafe { self.vol.UnregisterControlChangeNotify(&self.callback) };
    }
}

/// Todo el estado de audio del mezclador.
pub struct Mixer {
    hwnd: isize,
    enumerator: IMMDeviceEnumerator,
    devices: IMMNotificationClient,
    manager: Option<IAudioSessionManager2>,
    created: IAudioSessionNotification,
    events: IAudioSessionEvents,
    pub device: Option<Device>,
    pub apps: Vec<App>,
    /// Apps (`App::key`) que han sonado con el mezclador abierto: van arriba.
    pub heard: HashSet<String>,
    /// Apps calladas más de `IDLE_HIDE`: no salen, pero se vigilan por si
    /// vuelven a sonar.
    idle: Vec<App>,
    /// Apps ya enseñadas con el mezclador abierto: no se van mientras siga
    /// abierto (las filas no desaparecen bajo el ratón).
    shown: HashSet<String>,
}

impl Mixer {
    /// # Safety
    /// COM (MTA) iniciado en este hilo; `hwnd` es la ventana que recibe los avisos.
    pub unsafe fn new(hwnd: HWND) -> Option<Self> {
        let h = hwnd.0 as isize;
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let devices: IMMNotificationClient = callbacks::Devices(h).into();
        let _ = enumerator.RegisterEndpointNotificationCallback(&devices);
        let mut m = Self {
            hwnd: h,
            enumerator,
            devices,
            manager: None,
            created: callbacks::Created(h).into(),
            events: callbacks::Session(h).into(),
            device: None,
            apps: Vec::new(),
            heard: HashSet::new(),
            idle: Vec::new(),
            shown: HashSet::new(),
        };
        m.open_device();
        Some(m)
    }

    /// (Re)abre la salida por defecto y sus sesiones.
    pub fn open_device(&mut self) {
        self.close_device();
        // SAFETY: COM iniciado (ver `new`); los avisos se quitan en `close_device`.
        unsafe {
            let Ok(dev) = self.enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else { return };
            if let Ok(vol) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                let callback: IAudioEndpointVolumeCallback = callbacks::Endpoint(self.hwnd).into();
                let _ = vol.RegisterControlChangeNotify(&callback);
                let mut d = Device {
                    name: device_name(&dev).unwrap_or_else(|| "Speakers".into()),
                    volume: 0.0,
                    muted: false,
                    meter: dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok(),
                    vol,
                    callback,
                };
                d.reload();
                self.device = Some(d);
            }
            if let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                // Hay que pedir la lista una vez para que lleguen los avisos.
                let _ = mgr.GetSessionEnumerator();
                let _ = mgr.RegisterSessionNotification(&self.created);
                self.manager = Some(mgr);
            }
        }
        self.refresh();
    }

    fn close_device(&mut self) {
        self.drop_sessions();
        if let Some(mgr) = self.manager.take() {
            // SAFETY: se quita el aviso puesto en `open_device`.
            let _ = unsafe { mgr.UnregisterSessionNotification(&self.created) };
        }
        self.device = None;
    }

    fn drop_sessions(&mut self) {
        let idle = std::mem::take(&mut self.idle);
        for app in self.apps.drain(..).chain(idle) {
            for s in app.sessions {
                // SAFETY: se quita el aviso puesto en `refresh`.
                let _ = unsafe { s.ctl.UnregisterAudioSessionNotification(&self.events) };
            }
        }
    }

    /// Vuelve a leer la lista de sesiones y las agrupa por app.
    pub fn refresh(&mut self) {
        self.drop_sessions();
        let Some(mgr) = &self.manager else { return };
        // SAFETY: COM iniciado; cada sesión guardada lleva su aviso, que se
        // quita en `drop_sessions`.
        unsafe {
            let Ok(list) = mgr.GetSessionEnumerator() else { return };
            let n = list.GetCount().unwrap_or(0);
            let mut parents = None;
            let mut apps: Vec<App> = Vec::new();
            for i in 0..n {
                let Ok(ctl) = list.GetSession(i) else { continue };
                let state = ctl.GetState().unwrap_or(AudioSessionStateExpired);
                if state == AudioSessionStateExpired {
                    continue;
                }
                let Ok(ctl2) = windows::core::Interface::cast::<IAudioSessionControl2>(&ctl) else { continue };
                let Ok(vol) = windows::core::Interface::cast::<ISimpleAudioVolume>(&ctl) else { continue };
                let system = ctl2.IsSystemSoundsSession() == HRESULT(0);
                let pid = ctl2.GetProcessId().unwrap_or(0);
                let who = if system {
                    Who { key: "system".into(), name: "System sounds".into(), icon: IconSrc::System }
                } else {
                    match identify(pid, &ctl, &mut parents) {
                        Some(w) => w,
                        // El proceso ya terminó: la sesión es un resto.
                        None => continue,
                    }
                };
                let exe = match &who.icon {
                    IconSrc::File(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()),
                    _ => None,
                };
                let meter = match listener(pid, GetCurrentProcessId(), exe.as_deref()) {
                    Listener::Own => continue,
                    Listener::Mirror => None,
                    Listener::No => windows::core::Interface::cast::<IAudioMeterInformation>(&ctl).ok(),
                };
                let _ = ctl.RegisterAudioSessionNotification(&self.events);
                let session = Session { pid, ctl, vol, meter };
                let active = state == AudioSessionStateActive;
                if let Some(app) = apps.iter_mut().find(|a| a.key == who.key) {
                    app.active |= active;
                    app.sessions.push(session);
                } else {
                    apps.push(App {
                        key: who.key,
                        name: who.name,
                        icon: who.icon,
                        volume: 1.0,
                        muted: false,
                        active,
                        sessions: vec![session],
                    });
                }
            }
            for app in &mut apps {
                app.reload();
                if app.peak() > HEARD {
                    self.heard.insert(app.key.clone());
                    mark_heard(&app.key);
                }
            }
            // Las que llevan rato calladas se apartan (salvo silenciadas a
            // mano, para poder quitarles el silencio).
            let (mut apps, idle): (Vec<App>, Vec<App>) = apps
                .into_iter()
                .partition(|a| a.muted || self.shown.contains(&a.key) || heard_lately(&a.key));
            self.shown.extend(apps.iter().map(|a| a.key.clone()));
            sort_apps(&mut apps, &self.heard);
            self.apps = apps;
            self.idle = idle;
        }
    }

    /// Apunta las apps que suenan ahora (`peaks`, uno por app, en orden).
    /// Devuelve si alguna sonó por primera vez: hay que reordenar.
    pub fn hear(&mut self, peaks: &[f32]) -> bool {
        let mut new = false;
        for (a, &p) in self.apps.iter().zip(peaks) {
            if p > HEARD && !self.heard.contains(&a.key) {
                self.heard.insert(a.key.clone());
                new = true;
            }
        }
        new
    }

    /// Si alguna app apartada por callada vuelve a sonar: hay que releer la
    /// lista para que entre.
    pub fn idle_woke(&self) -> bool {
        let mut woke = false;
        for a in self.idle.iter().filter(|a| a.peak() > HEARD) {
            mark_heard(&a.key);
            woke = true;
        }
        woke
    }

    /// Vuelve a ordenar las filas (tras `hear`).
    pub fn resort(&mut self) {
        sort_apps(&mut self.apps, &self.heard);
    }

    /// Las salidas activas: (nombre, si es la predeterminada).
    pub fn outputs(&self) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        // SAFETY: COM iniciado (ver `new`); las cadenas de COM se liberan en
        // `take_string`.
        unsafe {
            let def = self
                .enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()
                .and_then(|d| take_string(d.GetId().ok()));
            let Ok(list) = self.enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(dev) = list.Item(i) else { continue };
                let id = take_string(dev.GetId().ok());
                let name = device_name(&dev).unwrap_or_else(|| "Speakers".into());
                out.push((name, id.is_some() && id == def));
            }
        }
        out
    }

    /// Relee volúmenes y silencios.
    pub fn reload_volumes(&mut self) {
        if let Some(d) = &mut self.device {
            d.reload();
        }
        for app in &mut self.apps {
            app.reload();
        }
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        self.close_device();
        // SAFETY: se quita el aviso puesto en `new`.
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.devices) };
    }
}

/// Primero las apps que han sonado con el mezclador abierto (`heard`) y luego
/// las demás; dentro de cada grupo, MusicRG primero, luego por nombre, y los
/// sonidos del sistema al final. Una app solo sube la primera vez que suena
/// (y nunca baja mientras está abierto): las filas no saltan al parar.
pub fn sort_apps(apps: &mut [App], heard: &HashSet<String>) {
    let rank = |a: &App| match a.icon {
        IconSrc::Own => 0,
        IconSrc::System => 2,
        _ => 1,
    };
    apps.sort_by(|a, b| {
        heard
            .contains(&b.key)
            .cmp(&heard.contains(&a.key))
            .then_with(|| rank(a).cmp(&rank(b)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

struct Who {
    key: String,
    name: String,
    icon: IconSrc,
}

/// Quién es el proceso de una sesión. `None` si ya terminó.
///
/// # Safety
/// COM iniciado; `ctl` es una sesión viva.
unsafe fn identify(pid: u32, ctl: &IAudioSessionControl, parents: &mut Option<Vec<(u32, u32)>>) -> Option<Who> {
    let path = match process_path(pid) {
        Proc::Gone => return None,
        Proc::Hidden => None,
        Proc::Path(p) => Some(p),
    };
    let own = pid == GetCurrentProcessId() || is_musicrg_webview(pid, path.as_deref(), parents);
    if own {
        return Some(Who { key: "musicrg".into(), name: "RG".into(), icon: IconSrc::Own });
    }
    let session_name = take_string(ctl.GetDisplayName().ok()).filter(|s| !s.is_empty() && !s.starts_with('@'));
    let Some(path) = path else {
        let name = session_name.unwrap_or_else(|| format!("App {pid}"));
        return Some(Who { key: format!("pid:{pid}"), name, icon: IconSrc::Letter });
    };
    let name = session_name
        .or_else(|| file_description(&path))
        .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| format!("App {pid}"));
    Some(Who { key: path.to_string_lossy().to_lowercase(), name, icon: IconSrc::File(path) })
}

/// Si una sesión solo escucha (captura de loopback) en vez de sonar.
///
/// Windows lista como sesiones de la salida también a quien la captura en
/// loopback, y su medidor da la mezcla que captura: con una sola app sonando
/// se movían también esas filas (el visualizador de MusicRG, `ShadowPlay`...).
/// Medido con `print_peaks_per_session`: Brave 0,062, MusicRG 0,062 (su
/// process loopback de "todo menos MusicRG"), NVIDIA Container 0,061 (el
/// loopback de la salida) y la salida 0,061. No hay marca en la sesión que
/// lo distinga, así que se decide por proceso.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Listener {
    /// Suena de verdad.
    No,
    /// El propio MusicRG: su proceso no suena (el audio sale de WebView2),
    /// solo captura para el visualizador. La sesión se ignora.
    Own,
    /// Grabadores conocidos: la fila queda (su volumen), sin medidor.
    Mirror,
}

/// Ejecutables que capturan la salida en loopback y casi nunca suenan.
const MIRRORS: [&str; 4] = ["nvcontainer.exe", "nvsphelper64.exe", "obs64.exe", "obs32.exe"];

fn listener(pid: u32, own_pid: u32, exe: Option<&str>) -> Listener {
    // Otro `musicrg.exe` (una compilación de desarrollo, o los tests:
    // `musicrg-<hash>.exe`) tampoco suena.
    let ours = |e: &str| {
        let e = e.to_ascii_lowercase();
        e == "musicrg.exe" || e.starts_with("musicrg-")
    };
    if (pid != 0 && pid == own_pid) || exe.is_some_and(ours) {
        Listener::Own
    } else if exe.is_some_and(|e| MIRRORS.iter().any(|m| m.eq_ignore_ascii_case(e))) {
        Listener::Mirror
    } else {
        Listener::No
    }
}

/// Lo que se sabe del proceso de una sesión.
enum Proc {
    /// Ya terminó: la sesión es un resto.
    Gone,
    /// Vive, pero no deja leer su ruta (de otro usuario, protegido...).
    Hidden,
    Path(PathBuf),
}

unsafe fn process_path(pid: u32) -> Proc {
    if pid == 0 {
        return Proc::Hidden;
    }
    let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return Proc::Hidden };
    let out = read_path(h);
    let _ = CloseHandle(h);
    out
}

unsafe fn read_path(h: HANDLE) -> Proc {
    let mut code = 0u32;
    if GetExitCodeProcess(h, &raw mut code).is_ok() && code != STILL_ACTIVE {
        return Proc::Gone;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &raw mut len).is_err() {
        return Proc::Hidden;
    }
    Proc::Path(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

/// El audio de MusicRG sale de un proceso hijo de WebView2 (el servicio de
/// audio de Chromium), hijo a su vez del navegador que lanzó MusicRG.
unsafe fn is_musicrg_webview(pid: u32, path: Option<&Path>, parents: &mut Option<Vec<(u32, u32)>>) -> bool {
    let browser = crate::audio::BROWSER_PID.load(std::sync::atomic::Ordering::Relaxed);
    if browser == 0 {
        return false;
    }
    if pid == browser {
        return true;
    }
    let webview =
        path.and_then(Path::file_name).is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("msedgewebview2.exe"));
    if !webview {
        return false;
    }
    let table = parents.get_or_insert_with(|| process_parents());
    table.iter().find(|(p, _)| *p == pid).is_some_and(|(_, parent)| *parent == browser)
}

/// (pid, pid del padre) de todos los procesos.
unsafe fn process_parents() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
    let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut ok = Process32FirstW(snap, &raw mut e).is_ok();
    while ok {
        out.push((e.th32ProcessID, e.th32ParentProcessID));
        ok = Process32NextW(snap, &raw mut e).is_ok();
    }
    let _ = CloseHandle(snap);
    out
}

/// Copia y libera una cadena que entrega COM.
unsafe fn take_string(p: Option<PWSTR>) -> Option<String> {
    let p = p.filter(|p| !p.is_null())?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0.cast_const().cast()));
    s
}

/// Nombre del dispositivo ("Altavoces (Realtek...)").
unsafe fn device_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let key = PKEY_Device_FriendlyName;
    let v = store.GetValue(&raw const key).ok()?;
    take_string(PropVariantToStringAlloc(&raw const v).ok())
}

/// "Descripción del archivo" del ejecutable: el nombre que enseña Windows
/// ("Google Chrome", "Spotify"...).
unsafe fn file_description(path: &Path) -> Option<String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide_z();
    let file = PCWSTR(wide.as_ptr());
    let size = GetFileVersionInfoSizeW(file, None);
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    GetFileVersionInfoW(file, None, size, data.as_mut_ptr().cast()).ok()?;
    let block = data.as_ptr().cast();
    // Primer idioma de la tabla de traducciones; si no hay, inglés/Unicode.
    let mut p = std::ptr::null_mut();
    let mut len = 0u32;
    let lang = if VerQueryValueW(block, windows::core::w!("\\VarFileInfo\\Translation"), &raw mut p, &raw mut len)
        .as_bool()
        && len >= 4
    {
        let t = p.cast::<u16>();
        format!("{:04x}{:04x}", *t, *t.add(1))
    } else {
        "040904b0".into()
    };
    let key: Vec<u16> = format!("\\StringFileInfo\\{lang}\\FileDescription\0").encode_utf16().collect();
    if !VerQueryValueW(block, PCWSTR(key.as_ptr()), &raw mut p, &raw mut len).as_bool() || len == 0 {
        return None;
    }
    let s = std::slice::from_raw_parts(p.cast::<u16>(), len as usize);
    let s = String::from_utf16_lossy(s.split(|&c| c == 0).next().unwrap_or(&[]));
    let s = s.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

trait WideZ {
    fn encode_wide_z(&self) -> Vec<u16>;
}

impl WideZ for std::ffi::OsStr {
    fn encode_wide_z(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(std::iter::once(0)).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{listener, sort_apps, App, IconSrc, Listener, Mixer};

    fn app(name: &str, icon: IconSrc) -> App {
        App {
            key: name.to_lowercase(),
            name: name.into(),
            icon,
            volume: 1.0,
            muted: false,
            active: true,
            sessions: Vec::new(),
        }
    }

    /// Cambia volumen y silencio de las apps que suenan (powershell y
    /// python, ver README) y comprueba con una lectura nueva de Windows que
    /// se aplicaron. Deja todo como estaba.
    #[test]
    #[ignore = "necesita audio sonando en powershell.exe y python.exe"]
    fn volume_and_mute_reach_windows() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let pick = |m: &Mixer| -> Vec<usize> {
            m.apps
                .iter()
                .enumerate()
                .filter(|(_, a)| match &a.icon {
                    IconSrc::File(p) => p.file_stem().is_some_and(|s| {
                        let s = s.to_string_lossy().to_lowercase();
                        s == "powershell" || s == "python"
                    }),
                    _ => false,
                })
                .map(|(i, _)| i)
                .collect()
        };
        // SAFETY: COM en este hilo de test; sin ventana, los avisos solo fallan.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Some(mut m) = Mixer::new(HWND::default()) else { panic!("Core Audio") };
            let idx = pick(&m);
            assert_eq!(idx.len(), 2, "hacen falta las dos apps sonando");
            let before: Vec<(f32, bool)> = idx.iter().map(|&i| (m.apps[i].volume, m.apps[i].muted)).collect();
            // Partiendo de las dos al 100 % y con sonido: tocar una no toca la otra.
            for &i in &idx {
                m.apps[i].set_volume(1.0);
                m.apps[i].set_muted(false);
            }
            m.apps[idx[0]].set_volume(0.3);
            m.apps[idx[1]].set_muted(true);
            let Some(check) = Mixer::new(HWND::default()) else { panic!("Core Audio") };
            let got = pick(&check);
            println!(
                "{}: {:.2} muted={} | {}: {:.2} muted={}",
                check.apps[got[0]].name,
                check.apps[got[0]].volume,
                check.apps[got[0]].muted,
                check.apps[got[1]].name,
                check.apps[got[1]].volume,
                check.apps[got[1]].muted
            );
            assert!((check.apps[got[0]].volume - 0.3).abs() < 0.01);
            assert!(!check.apps[got[0]].muted, "silenciar una app silenció otra");
            assert!(check.apps[got[1]].muted);
            assert!((check.apps[got[1]].volume - 1.0).abs() < 0.01, "el volumen de una app movió otra");
            for (&i, &(v, mu)) in idx.iter().zip(&before) {
                m.apps[i].set_volume(v);
                m.apps[i].set_muted(mu);
            }
            let Some(restored) = Mixer::new(HWND::default()) else { panic!("Core Audio") };
            let got = pick(&restored);
            for (&i, &(v, mu)) in got.iter().zip(&before) {
                assert!((restored.apps[i].volume - v).abs() < 0.01 && restored.apps[i].muted == mu);
            }
        }
    }

    /// Diagnóstico del bug "se mueven los medidores de todas las apps":
    /// imprime 2 s el pico de cada sesión (y el del dispositivo) para ver si
    /// Windows da a cada sesión su propio pico o el de la salida. Con una sola
    /// app sonando, solo ella (y el dispositivo) deben marcar algo; las
    /// sesiones sin medidor (capturas de loopback) salen con "-".
    #[test]
    #[ignore = "necesita una sola app sonando; imprime los picos por sesión"]
    fn print_peaks_per_session() {
        use std::fmt::Write;
        use windows::core::Interface;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Media::Audio::IAudioSessionControl2;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // SAFETY: COM en este hilo de test; sin ventana, los avisos solo fallan.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Some(m) = Mixer::new(HWND::default()) else { panic!("Core Audio") };
            for _ in 0..10 {
                let dev = m.device.as_ref().map_or(0.0, super::Device::peak);
                let mut line = format!("dev {dev:.3} |");
                for a in &m.apps {
                    let per: Vec<String> = a
                        .sessions
                        .iter()
                        .map(|s| {
                            let pid = s.ctl.cast::<IAudioSessionControl2>().ok().and_then(|c| c.GetProcessId().ok());
                            let peak = s.meter.as_ref().and_then(|x| x.GetPeakValue().ok());
                            format!("{}:{}", pid.unwrap_or(0), peak.map_or_else(|| "-".into(), |p| format!("{p:.3}")))
                        })
                        .collect();
                    let _ = write!(line, " {}[{}]={:.3}", a.name, per.join(","), a.peak());
                }
                println!("{line}");
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }

    /// Las sesiones que solo escuchan (capturas de loopback) no tienen
    /// medidor propio: el suyo es la mezcla que capturan.
    #[test]
    fn loopback_capturers_have_no_meter_of_their_own() {
        // El propio proceso de MusicRG solo captura (el visualizador): fuera.
        assert_eq!(listener(42, 42, Some("musicrg.exe")), Listener::Own);
        assert_eq!(listener(42, 42, None), Listener::Own);
        assert_eq!(listener(7, 42, Some("MusicRG.exe")), Listener::Own);
        assert_eq!(listener(7, 42, Some("musicrg-1b90bf15daa87e2f.exe")), Listener::Own);
        assert_eq!(listener(7, 42, Some("musicrg-1b90bf15daa87e2f.exe")), Listener::Own);
        // Capturas conocidas (NVIDIA `ShadowPlay`, OBS): fila, sin medidor.
        assert_eq!(listener(7, 42, Some("NVContainer.exe")), Listener::Mirror);
        assert_eq!(listener(7, 42, Some("obs64.exe")), Listener::Mirror);
        // Las demás, su medidor.
        assert_eq!(listener(7, 42, Some("brave.exe")), Listener::No);
        assert_eq!(listener(7, 42, Some("msedgewebview2.exe")), Listener::No);
        assert_eq!(listener(7, 42, None), Listener::No);
    }

    #[test]
    fn musicrg_first_system_sounds_last_rest_by_name() {
        let mut apps = vec![
            app("System sounds", IconSrc::System),
            app("spotify", IconSrc::Letter),
            app("Brave", IconSrc::Letter),
            app("RG", IconSrc::Own),
        ];
        let all: HashSet<String> = apps.iter().map(|a| a.key.clone()).collect();
        sort_apps(&mut apps, &all);
        let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["RG", "Brave", "spotify", "System sounds"]);
    }

    /// Las que han sonado con el mezclador abierto, arriba; las demás, al
    /// final, cada grupo con el orden fijo de siempre.
    #[test]
    fn apps_heard_this_session_go_first() {
        let mut apps = vec![
            app("System sounds", IconSrc::System),
            app("spotify", IconSrc::Letter),
            app("Brave", IconSrc::Letter),
            app("Zoom", IconSrc::Letter),
            app("RG", IconSrc::Own),
        ];
        let heard: HashSet<String> = ["zoom", "system sounds"].into_iter().map(String::from).collect();
        sort_apps(&mut apps, &heard);
        let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Zoom", "System sounds", "RG", "Brave", "spotify"]);
    }
}
