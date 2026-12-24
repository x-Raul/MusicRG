//! Construye y mantiene el índice: recorre los discos fijos en paralelo,
//! lo guarda en una caché para arrancar al instante, y vigila los cambios
//! (`ReadDirectoryChangesW`) para que lo nuevo aparezca sin volver a recorrer.
//!
//! Por qué no se lee la MFT como Everything: abrir el volumen (`\\.\C:`)
//! exige administrador y MusicRG corre como usuario normal. Si algún día se
//! ejecuta elevada, `mft` sería el sitio (ver docs/search-ai-plan.md).
//!
//! Sobre `unsafe`: solo llamadas a la API de archivos de Win32 con búferes
//! locales del tamaño que piden.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_BELOW_NORMAL,
};

use super::index::{fold, Extra, Index, Raw, NONE};
use crate::lock::lock;

/// Carpetas que no se recorren, por nombre (en minúsculas): papeleras,
/// sistema, y cachés o paquetes de herramientas, que son cientos de miles de
/// archivos que nadie busca a mano y harían el índice tres veces más grande.
const SKIP: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "winsxs",
    "$windows.~bt",
    "$windows.~ws",
    "$winreagent",
    "node_modules",
    ".git",
    ".pnpm-store",
    "__pycache__",
    "site-packages",
    "cache",
    "caches",
    "localcache",
    "code cache",
    "gpucache",
    "shadercache",
    "deriveddatacache",
    "npm-cache",
];

/// Y por ruta (en minúsculas, terminando en la carpeta que se salta).
const SKIP_UNDER: &[&str] = &[
    "\\appdata\\local\\pnpm",
    "\\appdata\\local\\packages",
    "\\appdata\\local\\temp",
    "\\.cargo\\registry",
    "\\.rustup\\toolchains",
    "\\.nuget\\packages",
    "\\windows\\installer",
    "\\windows\\servicing",
];

fn skip_dir(parent: &str, name: &str) -> bool {
    SKIP.contains(&name)
        || SKIP_UNDER.iter().any(|p| {
            // Barato primero: casi nunca acaba igual.
            p.ends_with(name) && format!("{parent}\\{name}").ends_with(p)
        })
}

/// Lo que se anota a mano desde el vigilante antes de dar el índice por viejo.
const EXTRA_MAX: usize = 50_000;
/// Cada cuánto, como poco, se vuelve a recorrer si hubo cambios.
const RESCAN_EVERY: Duration = Duration::from_mins(30);
/// Lo más que una búsqueda espera a la caché al despertar.
const LOAD_MAX: Duration = Duration::from_secs(5);

/// Discos que el usuario quitó del buscador (bit 0 = `A:`), desde los ajustes.
static SKIP_DRIVES: AtomicU32 = AtomicU32::new(0);
/// Cambiaron los discos: hay que recorrer de nuevo ya.
static RESCAN_NOW: AtomicBool = AtomicBool::new(false);
/// Vigilantes abiertos: disco y handle (como número, para poder cancelarlo
/// desde otro hilo). Un disco quitado no se vigila: tener su raíz abierta
/// despierta los discos mecánicos al arrancar y con cada cambio.
static WATCHES: Mutex<Vec<(String, isize)>> = Mutex::new(Vec::new());

/// Cambia los discos que se saltan. Si cambia algo, se recorre de nuevo en
/// segundo plano; mientras, lo de los discos quitados ya no sale.
pub fn set_skip(mask: u32) {
    if SKIP_DRIVES.swap(mask, Ordering::Relaxed) != mask {
        RESCAN_NOW.store(true, Ordering::Relaxed);
    }
}

fn skipped(path: &str) -> bool {
    let mask = SKIP_DRIVES.load(Ordering::Relaxed);
    mask != 0
        && path
            .bytes()
            .next()
            .filter(u8::is_ascii_alphabetic)
            .is_some_and(|c| mask & (1 << (c.to_ascii_uppercase() - b'A')) != 0)
}

pub struct Engine {
    index: RwLock<Arc<Index>>,
    delta: Mutex<Delta>,
    /// Entradas que va contando el recorrido en curso (para "Indexing…").
    pub scanning: AtomicBool,
    pub counted: AtomicU32,
    /// Hubo cambios que el índice no tiene del todo.
    dirty: AtomicBool,
    /// Último recorrido terminado (segundos desde el arranque).
    last_scan: AtomicU64,
    born: Instant,
    /// Despierto o dormido (ver `wake` y `sleep`).
    life: (Mutex<Life>, Condvar),
}

/// El índice solo existe mientras se busca: `rg-search-index` lo carga al
/// despertar y, al dormir, lo suelta y acaba.
#[derive(Default)]
struct Life {
    /// Se quiere despierto.
    wanted: bool,
    /// El hilo `rg-search-index` está en marcha.
    running: bool,
    /// La caché ya está leída (o no había).
    loaded: bool,
}

#[derive(Default)]
struct Delta {
    added: Vec<Extra>,
    removed: std::collections::HashSet<String>,
}

impl Engine {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            index: RwLock::new(Arc::new(Index::default())),
            delta: Mutex::new(Delta::default()),
            scanning: AtomicBool::new(false),
            counted: AtomicU32::new(0),
            dirty: AtomicBool::new(false),
            last_scan: AtomicU64::new(0),
            born: Instant::now(),
            life: (Mutex::new(Life::default()), Condvar::new()),
        })
    }

    pub fn len(&self) -> usize {
        self.index.read().map_or(0, |i| i.len())
    }

    pub fn search(&self, text: &str, limit: usize) -> Vec<super::index::Hit> {
        let Some(q) = super::index::Query::parse(text) else { return Vec::new() };
        self.run_query(&q, limit)
    }

    /// Como `search`, pero solo imágenes o vídeos (`img:`/`vid:`). Sin
    /// texto, todos los de ese tipo.
    pub fn search_media(&self, text: &str, media: super::index::Media, limit: usize) -> Vec<super::index::Hit> {
        self.run_query(&super::index::Query::media(text, media), limit)
    }

    fn run_query(&self, q: &super::index::Query, limit: usize) -> Vec<super::index::Hit> {
        self.wait_loaded();
        let ix = self.index.read().map_or_default(|i| Arc::clone(&i));
        let d = lock(&self.delta);
        // Con discos quitados, se piden de más: los suyos se descartan.
        let extra = if SKIP_DRIVES.load(Ordering::Relaxed) == 0 { 0 } else { limit };
        let mut hits = ix.search(q, &d.added, now_minutes(), limit + extra + d.removed.len().min(limit));
        if !d.removed.is_empty() {
            hits.retain(|h| !d.removed.contains(&fold(&h.path)));
        }
        if extra > 0 {
            hits.retain(|h| !skipped(&h.path));
        }
        hits.truncate(limit);
        hits
    }

    /// Se abrió el buscador: carga la caché, vigila los discos y los repasa,
    /// todo en segundo plano. Si ya estaba despierto no hace nada.
    pub fn wake(self: &Arc<Self>) {
        let mut l = lock(&self.life.0);
        l.wanted = true;
        if l.running {
            return;
        }
        l.loaded = false;
        let me = Arc::clone(self);
        l.running = std::thread::Builder::new().name("rg-search-index".into()).spawn(move || me.run()).is_ok();
    }

    /// Nadie busca desde hace un rato: se sueltan el índice y los vigilantes.
    /// Un repaso en curso termina antes (así su caché queda guardada).
    pub fn sleep(&self) {
        lock(&self.life.0).wanted = false;
        self.life.1.notify_all();
    }

    /// Al despertar, la primera búsqueda espera a que esté leída la caché
    /// (décimas de segundo) en vez de contestar "nada".
    fn wait_loaded(&self) {
        let t = Instant::now();
        let mut l = lock(&self.life.0);
        while l.running && !l.loaded && t.elapsed() < LOAD_MAX {
            l = self.life.1.wait_timeout(l, LOAD_MAX).map_or_else(|e| e.into_inner().0, |r| r.0);
        }
    }

    /// Espera `max` o a que se pida dormir. `false`: hay que dormir.
    fn stay(&self, max: Duration) -> bool {
        let t = Instant::now();
        let mut l = lock(&self.life.0);
        while l.wanted && t.elapsed() < max {
            l = self.life.1.wait_timeout(l, max.saturating_sub(t.elapsed())).map_or_else(|e| e.into_inner().0, |r| r.0);
        }
        l.wanted
    }

    /// Suelta la memoria y los discos. `false` si se volvió a abrir justo
    /// ahora: sigue despierto como estaba.
    fn doze(&self) -> bool {
        // Con `life` bloqueado: un `wake` a la vez espera y arranca de cero.
        let mut l = lock(&self.life.0);
        if l.wanted {
            return false;
        }
        stop_watches();
        self.swap(Index::default());
        *lock(&self.delta) = Delta::default();
        l.loaded = false;
        l.running = false;
        #[cfg(debug_assertions)]
        eprintln!("[musicrg] search: asleep");
        true
    }

    fn run(self: Arc<Self>) {
        let cached = cache_path().and_then(|p| std::fs::read(p).ok()).and_then(|b| Index::from_bytes(&b));
        let had_cache = cached.is_some();
        if let Some(ix) = cached {
            self.swap(ix);
        }
        lock(&self.life.0).loaded = true;
        self.life.1.notify_all();
        // Dormido no se vigila nada: lo que cambió entretanto lo recoge este
        // repaso. Los vigilantes, antes, para no perder lo que cambie durante él.
        RESCAN_NOW.store(false, Ordering::Relaxed);
        self.sync_watches();
        let mut roots = searched_drives();
        self.rescan(&roots, had_cache);
        loop {
            // De 2 en 2 s, por si cambian los discos en los ajustes.
            while self.stay(Duration::from_secs(2)) {
                if RESCAN_NOW.swap(false, Ordering::Relaxed) {
                    self.sync_watches();
                    roots = searched_drives();
                    self.rescan(&roots, true);
                    continue;
                }
                let age = self.born.elapsed().as_secs().saturating_sub(self.last_scan.load(Ordering::Relaxed));
                if self.dirty.load(Ordering::Relaxed) && age >= RESCAN_EVERY.as_secs() {
                    self.rescan(&roots, true);
                }
            }
            if self.doze() {
                return;
            }
        }
    }

    /// Solo para medir: recorre ya, en primer plano.
    #[cfg(test)]
    pub fn scan_now(&self) {
        self.rescan(&searched_drives(), false);
    }

    fn swap(&self, ix: Index) {
        if let Ok(mut cur) = self.index.write() {
            *cur = Arc::new(ix);
        }
    }

    fn rescan(&self, roots: &[String], background: bool) {
        self.scanning.store(true, Ordering::Relaxed);
        self.counted.store(0, Ordering::Relaxed);
        self.dirty.store(false, Ordering::Relaxed);
        // Lo que el vigilante anote a partir de aquí se queda: puede que el
        // recorrido ya haya pasado por esa carpeta.
        let mark = lock(&self.delta).added.len();
        let t = Instant::now();
        let ix = walk(roots, background, &self.counted);
        #[cfg(debug_assertions)]
        eprintln!("[musicrg] search: indexed {} entries in {:.1?}, {} MB", ix.len(), t.elapsed(), ix.bytes() >> 20);
        let _ = t;
        if let Some(p) = cache_path() {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, ix.to_bytes()).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
        self.swap(ix);
        {
            let mut d = lock(&self.delta);
            let n = mark.min(d.added.len());
            d.added.drain(..n);
            d.removed.clear();
        }
        self.last_scan.store(self.born.elapsed().as_secs(), Ordering::Relaxed);
        self.scanning.store(false, Ordering::Relaxed);
    }

    /// Deja vigilados justo los discos que se buscan: cancela los de los
    /// discos quitados y abre los que faltan.
    fn sync_watches(self: &Arc<Self>) {
        let want = searched_drives();
        let mut w = lock(&WATCHES);
        w.retain(|(d, h)| {
            if want.contains(d) {
                return true;
            }
            // SAFETY: el handle sigue abierto: su vigilante solo lo cierra
            // tras quitarlo de la lista, y la lista está bloqueada aquí.
            let _ = unsafe { windows::Win32::System::IO::CancelIoEx(HANDLE(*h as *mut _), None) };
            false
        });
        for d in want {
            if w.iter().any(|(x, _)| *x == d) {
                continue;
            }
            let wroot = wide(&format!("{d}\\"));
            // SAFETY: `wroot` vive toda la llamada y acaba en 0.
            let Ok(h) = (unsafe {
                CreateFileW(
                    PCWSTR(wroot.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }) else {
                continue;
            };
            let hv = h.0 as isize;
            w.push((d.clone(), hv));
            let me = Arc::clone(self);
            let _ = std::thread::Builder::new().name("rg-search-watch".into()).spawn(move || me.watch(&d, hv));
        }
    }

    /// Vigila un disco entero. Cada creación o renombrado se anota aparte
    /// (busca al momento); cada borrado, en una lista negra. Acaba cuando
    /// `sync_watches` lo cancela (disco quitado) o falla la lectura.
    fn watch(&self, root: &str, hv: isize) {
        let h = HANDLE(hv as *mut _);
        let listed = || lock(&WATCHES).iter().any(|(_, x)| *x == hv);
        // Alineado a 4 bytes, como pide FILE_NOTIFY_INFORMATION.
        let mut buf = vec![0u32; 16 * 1024];
        while listed() {
            let mut got = 0u32;
            // SAFETY: `buf` vive todo el bucle y su tamaño en bytes es el que se pasa.
            let ok = unsafe {
                ReadDirectoryChangesW(
                    h,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 4) as u32,
                    true,
                    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                    Some(&raw mut got),
                    None,
                    None,
                )
            };
            // Cancelado, o quitado de la lista mientras se atendía otro cambio.
            if ok.is_err() || !listed() {
                break;
            }
            self.dirty.store(true, Ordering::Relaxed);
            if got == 0 {
                continue; // se desbordó: lo recogerá el próximo recorrido
            }
            let bytes: &[u8] = bytemuck_u8(&buf[..(got as usize).div_ceil(4)]);
            let mut off = 0usize;
            loop {
                let rd = |o: usize| bytes.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]));
                let next = rd(off) as usize;
                let action = rd(off + 4);
                let n = rd(off + 8) as usize;
                let name: Vec<u16> = bytes
                    .get(off + 12..off + 12 + n)
                    .unwrap_or(&[])
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let rel = String::from_utf16_lossy(&name);
                self.note(root, &rel, FILE_ACTION(action));
                if next == 0 {
                    break;
                }
                off += next;
            }
        }
        // Fuera de la lista antes de cerrar: así `sync_watches` nunca cancela
        // un handle ya cerrado (y quizá reutilizado por otra cosa).
        lock(&WATCHES).retain(|(_, x)| *x != hv);
        // SAFETY: el handle es nuestro y no se usa más.
        let _ = unsafe { CloseHandle(h) };
    }

    fn note(&self, root: &str, rel: &str, action: FILE_ACTION) {
        if skipped(root) {
            return;
        }
        let path = format!("{root}\\{rel}");
        let fpath = fold(&path);
        if fpath.split('\\').any(|seg| SKIP.contains(&seg)) || SKIP_UNDER.iter().any(|p| fpath.contains(p)) {
            return;
        }
        let mut d = lock(&self.delta);
        if action == FILE_ACTION_ADDED || action == FILE_ACTION_RENAMED_NEW_NAME {
            d.removed.remove(&fpath);
            if d.added.len() < EXTRA_MAX {
                let (dir, minutes) = stat(&path).unwrap_or((false, now_minutes()));
                d.added.push(Extra { path, fold: fpath, dir, minutes });
            }
        } else if action == FILE_ACTION_REMOVED || action == FILE_ACTION_RENAMED_OLD_NAME {
            d.added.retain(|x| x.fold != fpath);
            d.removed.insert(fpath);
        }
    }
}

/// Deja de vigilar todos los discos (cada vigilante cierra su handle).
fn stop_watches() {
    for (_, h) in lock(&WATCHES).drain(..) {
        // SAFETY: el handle sigue abierto: su vigilante solo lo cierra tras
        // pasar por la lista, que está bloqueada aquí.
        let _ = unsafe { windows::Win32::System::IO::CancelIoEx(HANDLE(h as *mut _), None) };
    }
}

fn bytemuck_u8(v: &[u32]) -> &[u8] {
    // SAFETY: u32 → u8 siempre es válido y el largo es el mismo en bytes.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), v.len() * 4) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn cache_path() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("MusicRG");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("search.idx"))
}

/// Los discos fijos que no se han quitado en los ajustes.
fn searched_drives() -> Vec<String> {
    fixed_drives().into_iter().filter(|d| !skipped(d)).collect()
}

/// Discos fijos (`C:`, `D:`...): ni USB, ni red, ni lectores.
pub fn fixed_drives() -> Vec<String> {
    // SAFETY: sin punteros.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| format!("{}:", char::from(b'A' + i)))
        .filter(|d| {
            let w = wide(&format!("{d}\\"));
            // SAFETY: `w` acaba en 0 y vive la llamada.
            unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) == 3 /* DRIVE_FIXED */ }
        })
        .collect()
}

/// FILETIME → minutos desde el 1-1-2000.
fn minutes(ft: FILETIME) -> u32 {
    const Y2000: u64 = 125_911_584_000_000_000;
    let t = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    (t.saturating_sub(Y2000) / 600_000_000).min(u64::from(u32::MAX >> 1)) as u32
}

pub fn now_minutes() -> u32 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_sub(946_684_800);
    (secs / 60) as u32
}

fn stat(path: &str) -> Option<(bool, u32)> {
    let w = wide(path);
    let mut d = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `w` acaba en 0; `d` es local y del tipo que pide el nivel.
    unsafe { GetFileAttributesExW(PCWSTR(w.as_ptr()), GetFileExInfoStandard, (&raw mut d).cast()) }.ok()?;
    Some((d.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0, minutes(d.ftLastWriteTime)))
}

// ---------------------------------------------------------------------------
// Recorrido en paralelo

struct Job {
    path: String,
    id: u32,
}

struct Walk {
    queue: Mutex<(Vec<Job>, usize)>,
    cv: Condvar,
    index: Mutex<Raw>,
}

/// Recorre los discos con varios hilos (la E/S de un SSD rinde con varias
/// peticiones en vuelo). Cada carpeta terminada entra al índice de golpe.
fn walk(roots: &[String], background: bool, counted: &AtomicU32) -> Index {
    let mut ix = Raw::new();
    let mut jobs = Vec::new();
    for r in roots {
        let id = ix.push(r, NONE, true, 0);
        jobs.push(Job { path: r.clone(), id });
    }
    let shared = Walk { queue: Mutex::new((jobs, 0)), cv: Condvar::new(), index: Mutex::new(ix) };
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get).clamp(4, 12);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                // SAFETY: cambia la prioridad del hilo actual.
                unsafe {
                    let _ = SetThreadPriority(
                        GetCurrentThread(),
                        if background { THREAD_MODE_BACKGROUND_BEGIN } else { THREAD_PRIORITY_BELOW_NORMAL },
                    );
                }
                worker(&shared, counted);
            });
        }
    });
    let raw = shared.index.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    raw.finish()
}

fn worker(w: &Walk, counted: &AtomicU32) {
    let mut kids: Vec<(String, bool, u32)> = Vec::with_capacity(256);
    loop {
        let job = {
            let mut q = lock(&w.queue);
            loop {
                if let Some(j) = q.0.pop() {
                    q.1 += 1;
                    break Some(j);
                }
                if q.1 == 0 {
                    break None;
                }
                q = w.cv.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let Some(job) = job else {
            w.cv.notify_all();
            return;
        };
        kids.clear();
        // Disco quitado a mitad del recorrido: no se sigue leyendo (el
        // siguiente recorrido ya no lo incluye).
        if !skipped(&job.path) {
            list(&job.path, &mut kids);
        }
        // Las carpetas que no se recorren tampoco salen.
        let fdir = fold(&job.path);
        kids.retain(|(name, dir, _)| !*dir || !skip_dir(&fdir, &fold(name)));
        let mut sub = Vec::new();
        {
            let mut ix = lock(&w.index);
            for (name, dir, m) in kids.drain(..) {
                let id = ix.push(&name, job.id, dir, m & !(1 << 31));
                if dir && (m >> 31) == 0 {
                    sub.push(Job { path: format!("{}\\{name}", job.path), id });
                }
            }
            counted.store(ix.len() as u32, Ordering::Relaxed);
        }
        let mut q = lock(&w.queue);
        q.0.extend(sub);
        q.1 -= 1;
        drop(q);
        w.cv.notify_all();
    }
}

/// Lo que hay en una carpeta: (nombre, es carpeta, minutos). El bit alto de
/// los minutos marca un punto de reanálisis (enlace o unión): se lista pero
/// no se entra, para no dar vueltas.
fn list(dir: &str, out: &mut Vec<(String, bool, u32)>) {
    let pat = wide(&format!("{dir}\\*"));
    let mut d = WIN32_FIND_DATAW::default();
    // SAFETY: `pat` acaba en 0; `d` es local y del tipo que pide FindExInfoBasic.
    let Ok(h) = (unsafe {
        FindFirstFileExW(
            PCWSTR(pat.as_ptr()),
            FindExInfoBasic,
            (&raw mut d).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    }) else {
        return;
    };
    let hidden_system = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
    loop {
        let len = d.cFileName.iter().position(|&c| c == 0).unwrap_or(d.cFileName.len());
        let name = &d.cFileName[..len];
        let dots = name == [u16::from(b'.')] || name == [u16::from(b'.'), u16::from(b'.')];
        if !dots && d.dwFileAttributes & hidden_system != hidden_system {
            let dir = d.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let reparse = d.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
            let m = minutes(d.ftLastWriteTime) | if reparse { 1 << 31 } else { 0 };
            out.push((String::from_utf16_lossy(name), dir, m));
        }
        // SAFETY: `h` es la búsqueda abierta arriba; `d`, local.
        if unsafe { FindNextFileW(h, &raw mut d) }.is_err() {
            break;
        }
    }
    // SAFETY: `h` es nuestra y no se usa más.
    let _ = unsafe { FindClose(h) };
}

#[cfg(test)]
mod life_tests {
    use super::*;

    fn loaded() -> Arc<Engine> {
        let e = Engine::new();
        let mut raw = Raw::new();
        let root = raw.push("C:", NONE, true, 0);
        raw.push("factura luz.pdf", root, false, 1);
        e.swap(raw.finish());
        *lock(&e.life.0) = Life { wanted: true, running: true, loaded: true };
        e
    }

    #[test]
    fn dozing_frees_the_index() {
        let e = loaded();
        assert_eq!(e.search("factura", 5).len(), 1);
        e.sleep();
        assert!(!e.stay(Duration::from_secs(5)), "asked to sleep: returns at once");
        assert!(e.doze());
        assert_eq!(e.len(), 0);
        assert!(!lock(&e.life.0).running);
        assert!(e.search("factura", 5).is_empty(), "asleep, a search does not hang");
    }

    #[test]
    fn reopening_before_dozing_keeps_the_index() {
        let e = loaded();
        e.sleep();
        e.wake();
        assert!(!e.doze());
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn first_search_waits_for_the_cache() {
        let e = loaded();
        lock(&e.life.0).loaded = false;
        let other = Arc::clone(&e);
        let t = std::thread::spawn(move || other.search("factura", 5).len());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!t.is_finished());
        lock(&e.life.0).loaded = true;
        e.life.1.notify_all();
        assert_eq!(t.join().unwrap_or(0), 1);
    }
}
