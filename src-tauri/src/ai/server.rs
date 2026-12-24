//! `llama-server` como proceso hijo, solo mientras hace falta.
//!
//! - Se arranca en la primera petición, en `127.0.0.1` y un puerto libre,
//!   sin ventana y a prioridad baja.
//! - Se cierra tras `idle` sin peticiones: vuelve toda la RAM/VRAM.
//! - Va dentro de un Job Object con `KILL_ON_JOB_CLOSE`: si MusicRG se
//!   cierra o se cuelga, Windows se lo lleva también (no quedan huérfanos).
//!
//! Sobre `unsafe`: solo la creación del Job Object y la asignación del
//! proceso, con un handle que vive lo que dura MusicRG.

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::*;

use super::http;
use super::provider::AiError;
use crate::lock::lock;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
/// Lo más que se espera a que cargue un modelo (el 9B en CPU es lento).
const START_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Managed {
    name: &'static str,
    exe: PathBuf,
    args: Vec<String>,
    idle: Duration,
    /// Una petición pequeña al arrancar: la primera vez compila los
    /// shaders de Vulkan y así no la paga el usuario.
    warmup: Option<(String, Value)>,
    state: Mutex<State>,
    me: Weak<Self>,
}

struct State {
    child: Option<Child>,
    port: u16,
    last_use: Instant,
    last_start_ms: u32,
    /// Arranques: cada vigilante es de uno solo.
    starts: u32,
}

impl Managed {
    pub fn new(name: &'static str, exe: PathBuf, args: Vec<String>, idle: Duration, warmup: Option<(String, Value)>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            name,
            exe,
            args,
            idle,
            warmup,
            state: Mutex::new(State { child: None, port: 0, last_use: Instant::now(), last_start_ms: 0, starts: 0 }),
            me: Weak::clone(me),
        })
    }

    /// La dirección del servidor, arrancándolo si hace falta (bloquea mientras carga).
    pub fn addr(&self) -> Result<String, AiError> {
        let mut st = lock(&self.state);
        st.last_use = Instant::now();
        let alive = st.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        if !alive {
            st.child = None;
            let t = Instant::now();
            let (child, port) = self.spawn()?;
            st.child = Some(child);
            st.port = port;
            st.last_start_ms = t.elapsed().as_millis() as u32;
            st.starts = st.starts.wrapping_add(1);
            // El vigilante vive lo que el servidor: sin él, ni un hilo.
            let (weak, start) = (Weak::clone(&self.me), st.starts);
            let _ = std::thread::Builder::new().name(format!("rg-ai-{}-idle", self.name)).spawn(move || watchdog(&weak, start));
            #[cfg(debug_assertions)]
            eprintln!("[musicrg] ai: {} ready on :{port} in {} ms", self.name, st.last_start_ms);
        }
        st.last_use = Instant::now();
        Ok(format!("127.0.0.1:{}", st.port))
    }

    /// Para que el vigilante no lo cierre mientras se usa.
    pub fn touch(&self) {
        lock(&self.state).last_use = Instant::now();
    }

    pub fn loaded(&self) -> bool {
        lock(&self.state).child.is_some()
    }

    pub fn stop(&self) {
        if let Some(mut c) = lock(&self.state).child.take() {
            let _ = c.kill();
            let _ = c.wait();
            #[cfg(debug_assertions)]
            eprintln!("[musicrg] ai: {} unloaded", self.name);
        }
    }

    fn spawn(&self) -> Result<(Child, u16), AiError> {
        if !self.exe.is_file() {
            return Err(AiError(format!("{} not found", self.exe.display())));
        }
        let port = free_port()?;
        let mut child = Command::new(&self.exe)
            .args(&self.args)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
            .spawn()
            .map_err(|e| AiError(format!("start {}: {e}", self.name)))?;
        if let Some(job) = job() {
            // SAFETY: `job` es un Job Object válido para siempre y el handle
            // del proceso es de `child`, que sigue vivo.
            let _ = unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())) };
        }
        let addr = format!("127.0.0.1:{port}");
        let t = Instant::now();
        loop {
            if http::get_ok(&addr, "/health") {
                break;
            }
            if !matches!(child.try_wait(), Ok(None)) || t.elapsed() > START_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AiError(format!("{} did not start", self.name)));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if let Some((path, body)) = &self.warmup {
            let _ = http::post_json(&addr, path, body, Duration::from_secs(60));
        }
        Ok((child, port))
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        self.stop();
    }
}

fn watchdog(me: &Weak<Managed>, start: u32) {
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let Some(m) = me.upgrade() else { return };
        let idle = {
            let st = lock(&m.state);
            if st.child.is_none() || st.starts != start {
                return;
            }
            // Los minutos de los ajustes mandan sobre `ai.json`; se miran cada
            // vez, así un cambio vale también para lo ya cargado.
            let idle = crate::settings::search_awake_chosen().map_or(m.idle, |min| Duration::from_secs(u64::from(min) * 60));
            st.last_use.elapsed() > idle
        };
        if idle {
            m.stop();
            return;
        }
    }
}

fn free_port() -> Result<u16, AiError> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| AiError(format!("port: {e}")))?;
    l.local_addr().map(|a| a.port()).map_err(|e| AiError(format!("port: {e}")))
}

/// El Job Object de todos los servidores: muere con MusicRG.
fn job() -> Option<HANDLE> {
    static JOB: OnceLock<Option<isize>> = OnceLock::new();
    let h = JOB.get_or_init(|| {
        // SAFETY: crea un Job Object sin nombre y le pone un límite con una
        // estructura local del tamaño correcto. El handle no se cierra nunca:
        // al cerrarse MusicRG, Windows lo cierra y mata a sus procesos.
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .ok()?;
            Some(job.0 as isize)
        }
    });
    h.map(|h| HANDLE(h as _))
}
