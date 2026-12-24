//! Miniaturas y vista previa grande del buscador.
//!
//! Lo lento (pedir la miniatura al Shell, decodificar con WIC) va en el hilo
//! `rg-search-thumbs` (STA), nunca en el de la ventana. El hilo nace con la
//! primera petición y termina solo tras un rato sin trabajo: escondido el
//! buscador, no queda nada vivo.
//!
//! La ventana pide con un `seq`: cuando cambia la consulta (o se desplaza la
//! lista) sube el `seq` y lo que aún no se empezó de antes se tira. Lo ya
//! decodificado se entrega igual (sirve para la caché).
//!
//! La caché (`Lru`) vive en la ventana: guarda los mapas de bits ya hechos,
//! por ruta + tamaño en px, con la fecha del archivo para saber si cambió.
//!
//! Sobre `unsafe`: llamadas a WIC, al Shell y a la API de archivos con
//! búferes locales; los objetos COM son de este hilo y mueren con él.

use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::{GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VT_UI2;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use super::index::{IMAGE_EXTS, VIDEO_EXTS};
use crate::lock::lock;

/// Llegó trabajo hecho: la ventana lo recoge con `Worker::take`.
pub const WM_THUMBS: u32 = WM_APP + 3;
/// Tope de la caché de mapas de bits.
pub const CACHE_BYTES: usize = 48 << 20;
/// Sin peticiones este rato, el hilo termina.
const IDLE: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------------
// Qué tiene miniatura

/// Extensión en minúsculas (sin punto) del nombre de una ruta.
pub fn ext_of(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    name.rfind('.').filter(|&d| d > 0).map_or_else(String::new, |d| name[d + 1..].to_ascii_lowercase())
}

/// Imagen o vídeo: se pinta su miniatura en vez del icono.
pub fn has_thumb(path: &str) -> bool {
    let e = ext_of(path);
    IMAGE_EXTS.contains(&e.as_str()) || VIDEO_EXTS.contains(&e.as_str())
}

/// Imagen, vídeo o PDF: se abre el panel de vista previa.
pub fn has_preview(path: &str) -> bool {
    has_thumb(path) || ext_of(path) == "pdf"
}

/// Lo que hay que pedir: lo visible (`first`, `shown` filas o celdas) y
/// `ahead` más, sin pasarse de `len`.
pub fn wanted(first: usize, shown: usize, ahead: usize, len: usize) -> Range<usize> {
    first.min(len)..first.saturating_add(shown).saturating_add(ahead).min(len)
}

// ---------------------------------------------------------------------------
// Caché LRU

/// Caché que se queda con lo usado hace menos hasta un tope de bytes.
/// Pocos miles de entradas como mucho: echar al más viejo recorre el mapa.
pub struct Lru<K, V> {
    map: HashMap<K, (V, usize, u64)>,
    tick: u64,
    bytes: usize,
    cap: usize,
}

impl<K: Eq + Hash + Clone, V> Lru<K, V> {
    pub fn new(cap: usize) -> Self {
        Self { map: HashMap::new(), tick: 0, bytes: 0, cap }
    }

    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }

    /// Lo busca y lo marca como recién usado.
    pub fn get(&mut self, k: &K) -> Option<&mut V> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(k).map(|e| {
            e.2 = tick;
            &mut e.0
        })
    }

    /// Lo mete (o lo sustituye) y echa lo más viejo si se pasa del tope.
    /// Lo recién metido nunca sale, aunque solo él ya se pase.
    pub fn insert(&mut self, k: K, v: V, bytes: usize) {
        self.tick += 1;
        let now = self.tick;
        if let Some(old) = self.map.insert(k, (v, bytes, now)) {
            self.bytes -= old.1;
        }
        self.bytes += bytes;
        while self.bytes > self.cap && self.map.len() > 1 {
            let Some(oldest) = self.map.iter().filter(|(_, e)| e.2 != now).min_by_key(|(_, e)| e.2).map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(e) = self.map.remove(&oldest) {
                self.bytes -= e.1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Peticiones y respuestas

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    /// Miniatura cuadrada (recortada al centro) de `px` × `px`.
    Thumb,
    /// Imagen grande que cabe en `px` × `px` sin deformar, con su orientación EXIF.
    Preview,
}

pub struct Req {
    pub seq: u64,
    pub path: String,
    pub px: u32,
    pub kind: Kind,
    /// Fecha del archivo de lo que ya está en caché: si no cambió, no se decodifica.
    pub known: Option<u64>,
}

/// Píxeles BGRA premultiplicados, `w * 4` bytes por fila.
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

/// Datos del archivo para el panel.
#[derive(Clone, Copy, Default, Debug)]
pub struct Info {
    pub size: u64,
    /// FILETIME (UTC) de la última escritura.
    pub mtime: u64,
    /// Ancho × alto de la imagen original, ya girada (si se supo).
    pub dims: Option<(u32, u32)>,
}

pub enum Got {
    /// El archivo no cambió: lo de la caché sirve.
    Same,
    New(Image),
    /// No hay miniatura (o el archivo ya no está): se queda el icono.
    Fail,
    /// Se tiró sin hacer por viejo (`seq`): si aún hace falta, se vuelve a pedir.
    Skipped,
}

pub struct Done {
    pub path: String,
    pub px: u32,
    pub kind: Kind,
    pub info: Info,
    pub got: Got,
}

/// El lado de la ventana: abre el hilo cuando hace falta y recoge lo hecho.
pub struct Worker {
    /// `None` si el hilo no existe (nunca nació o terminó por no tener trabajo).
    door: Arc<Mutex<Option<Sender<Req>>>>,
    done: Arc<Mutex<Vec<Done>>>,
    latest: Arc<AtomicU64>,
    hwnd: isize,
}

impl Worker {
    pub fn new(hwnd: isize) -> Self {
        Self {
            door: Arc::new(Mutex::new(None)),
            done: Arc::new(Mutex::new(Vec::new())),
            latest: Arc::new(AtomicU64::new(0)),
            hwnd,
        }
    }

    /// A partir de aquí lo pedido con un `seq` menor se tira sin hacer.
    pub fn set_seq(&self, seq: u64) {
        self.latest.store(seq, Ordering::Relaxed);
    }

    pub fn request(&self, reqs: Vec<Req>) {
        if reqs.is_empty() {
            return;
        }
        let mut door = lock(&self.door);
        if door.is_none() {
            let (tx, rx) = channel();
            let (door2, done, latest, hwnd) = (Arc::clone(&self.door), Arc::clone(&self.done), Arc::clone(&self.latest), self.hwnd);
            let spawned = std::thread::Builder::new()
                .name("rg-search-thumbs".into())
                .spawn(move || run(&rx, &door2, &done, &latest, hwnd));
            if spawned.is_err() {
                return;
            }
            *door = Some(tx);
        }
        if let Some(tx) = door.as_ref() {
            for r in reqs {
                let _ = tx.send(r);
            }
        }
    }

    pub fn take(&self) -> Vec<Done> {
        std::mem::take(&mut *lock(&self.done))
    }
}

fn run(rx: &Receiver<Req>, door: &Mutex<Option<Sender<Req>>>, done: &Mutex<Vec<Done>>, latest: &AtomicU64, hwnd: isize) {
    // SAFETY: inicializa COM en este hilo nuevo; se cierra al final de `run`.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    // SAFETY: COM ya está inicializado en este hilo.
    let wic: Option<IWICImagingFactory> = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.ok();
    let mut queue: Vec<Req> = Vec::new();
    loop {
        let first = match rx.recv_timeout(IDLE) {
            Ok(r) => r,
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                // Se cierra la puerta con el cerrojo puesto: lo que llegue
                // después abre un hilo nuevo y no se pierde nada.
                let mut d = lock(door);
                if let Ok(r) = rx.try_recv() {
                    r
                } else {
                    *d = None;
                    break;
                }
            }
        };
        queue.push(first);
        while let Ok(r) = rx.try_recv() {
            queue.push(r);
        }
        // La vista previa de lo seleccionado ahora va primero; las de antes se tiran.
        skip(order_queue(&mut queue), done, hwnd);
        while !queue.is_empty() {
            let r = queue.remove(0);
            let d = if r.seq < latest.load(Ordering::Relaxed) {
                Done { path: r.path, px: r.px, kind: r.kind, info: Info::default(), got: Got::Skipped }
            } else {
                work(wic.as_ref(), r)
            };
            lock(done).push(d);
            // SAFETY: sin punteros; si la ventana ya no existe solo falla.
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_THUMBS, WPARAM(0), LPARAM(0)) };
            // Lo nuevo que llegue mientras tanto se ordena con lo que queda.
            let mut more = false;
            while let Ok(n) = rx.try_recv() {
                queue.push(n);
                more = true;
            }
            if more {
                skip(order_queue(&mut queue), done, hwnd);
            }
        }
    }
    drop(wic);
    if com {
        // SAFETY: cierra el CoInitializeEx de arriba, ya sin objetos COM vivos.
        unsafe { CoUninitialize() };
    }
}

/// Ordena la cola: la vista previa pedida la última va primero y las demás
/// vistas previas (de selecciones por las que solo se pasó) salen de la cola
/// y se devuelven para avisar de que se tiraron. Las miniaturas, en su orden.
fn order_queue(queue: &mut Vec<Req>) -> Vec<Req> {
    let Some(last) = queue.iter().rposition(|r| r.kind == Kind::Preview) else { return Vec::new() };
    let keep = queue.remove(last);
    let (previews, thumbs): (Vec<Req>, Vec<Req>) = std::mem::take(queue).into_iter().partition(|r| r.kind == Kind::Preview);
    queue.push(keep);
    queue.extend(thumbs);
    previews
}

/// Avisa de lo que se tiró sin hacer (la ventana lo quita de lo pendiente).
fn skip(reqs: Vec<Req>, done: &Mutex<Vec<Done>>, hwnd: isize) {
    if reqs.is_empty() {
        return;
    }
    lock(done).extend(
        reqs.into_iter().map(|r| Done { path: r.path, px: r.px, kind: r.kind, info: Info::default(), got: Got::Skipped }),
    );
    // SAFETY: sin punteros; si la ventana ya no existe solo falla.
    let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_THUMBS, WPARAM(0), LPARAM(0)) };
}

fn work(wic: Option<&IWICImagingFactory>, r: Req) -> Done {
    let info = stat(&r.path);
    let got = match (info, wic) {
        (None, _) | (_, None) => Got::Fail,
        (Some(i), _) if r.known == Some(i.mtime) => Got::Same,
        (Some(_), Some(wic)) => {
            // SAFETY: `wic` es de este hilo; todo lo demás son locales.
            let img = unsafe {
                match r.kind {
                    Kind::Thumb => thumb(wic, &r.path, r.px).map(|i| (i, None)),
                    Kind::Preview => preview(wic, &r.path, r.px),
                }
            };
            match img {
                Some((img, dims)) => {
                    let mut info = info.unwrap_or_default();
                    info.dims = dims;
                    return Done { path: r.path, px: r.px, kind: r.kind, info, got: Got::New(img) };
                }
                None => Got::Fail,
            }
        }
    };
    Done { path: r.path, px: r.px, kind: r.kind, info: info.unwrap_or_default(), got }
}

fn stat(path: &str) -> Option<Info> {
    let w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut d = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `w` acaba en 0; `d` es local y del tipo que pide el nivel.
    unsafe { GetFileAttributesExW(PCWSTR(w.as_ptr()), GetFileExInfoStandard, (&raw mut d).cast()) }.ok()?;
    Some(Info {
        size: (u64::from(d.nFileSizeHigh) << 32) | u64::from(d.nFileSizeLow),
        mtime: (u64::from(d.ftLastWriteTime.dwHighDateTime) << 32) | u64::from(d.ftLastWriteTime.dwLowDateTime),
        dims: None,
    })
}

// ---------------------------------------------------------------------------
// Decodificación

/// Orientación EXIF (1-8) → giro/volteo de WIC, y si cambian ancho y alto.
/// WIC gira primero (en el sentido del reloj) y luego voltea.
pub fn exif_transform(o: u16) -> (i32, bool) {
    let (rot90, rot180, rot270, fh, fv) = (
        WICBitmapTransformRotate90.0,
        WICBitmapTransformRotate180.0,
        WICBitmapTransformRotate270.0,
        WICBitmapTransformFlipHorizontal.0,
        WICBitmapTransformFlipVertical.0,
    );
    match o {
        2 => (fh, false),
        3 => (rot180, false),
        4 => (fv, false),
        5 => (rot90 | fh, true),
        6 => (rot90, true),
        7 => (rot270 | fh, true),
        8 => (rot270, true),
        _ => (0, false),
    }
}

/// El Shell encaja la miniatura en el cuadrado pedido: una foto apaisada
/// pedida a `px` llega con el lado corto por debajo de `px` y, recortada,
/// se vería borrosa. Si pasa eso (y el lado largo llegó al tope, o sea que
/// había más), el tamaño con que repetir la petición para que el lado corto
/// llegue a `px` (como mucho 4 veces `px`).
pub fn retry_side(px: u32, w: u32, h: u32) -> Option<u32> {
    let (short, long) = (w.min(h), w.max(h));
    if short == 0 || short >= px || long < px {
        return None;
    }
    let side = (u64::from(px) * u64::from(long)).div_ceil(u64::from(short));
    Some(u32::try_from(side).unwrap_or(u32::MAX).min(px.saturating_mul(4)))
}

/// El tamaño que cabe en un cuadro de `box_px` sin deformar y sin agrandar.
pub fn fit(w: u32, h: u32, box_px: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    if w <= box_px && h <= box_px {
        return (w, h);
    }
    let k = f64::from(box_px) / f64::from(w.max(h));
    (((f64::from(w) * k).round() as u32).max(1), ((f64::from(h) * k).round() as u32).max(1))
}

unsafe fn size_of(src: &IWICBitmapSource) -> Option<(u32, u32)> {
    let (mut w, mut h) = (0u32, 0u32);
    src.GetSize(&raw mut w, &raw mut h).ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// A BGRA premultiplicado y a un búfer propio.
unsafe fn pixels(wic: &IWICImagingFactory, src: &IWICBitmapSource) -> Option<Image> {
    let (w, h) = size_of(src)?;
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)
        .ok()?;
    let stride = w.checked_mul(4)?;
    let mut px = vec![0u8; stride as usize * h as usize];
    conv.CopyPixels(std::ptr::null(), stride, &mut px).ok()?;
    Some(Image { w, h, px })
}

/// Algunos proveedores del Shell dan el alfa a 0 en fotos opacas.
fn fix_alpha(img: &mut Image) {
    if img.px.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
        for p in img.px.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
    }
}

/// La miniatura del Shell (la de la caché del Explorador), como fuente WIC.
unsafe fn shell_image(wic: &IWICImagingFactory, path: &str, px: u32) -> Option<IWICBitmapSource> {
    let f: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
    let side = i32::try_from(px).ok()?;
    let hbm = f.GetImage(SIZE { cx: side, cy: side }, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK).ok()?;
    let bmp = wic.CreateBitmapFromHBITMAP(hbm, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
    let _ = DeleteObject(hbm.into());
    bmp.ok()?.cast().ok()
}

unsafe fn scaled(wic: &IWICImagingFactory, src: &IWICBitmapSource, w: u32, h: u32) -> Option<IWICBitmapSource> {
    if size_of(src)? == (w, h) {
        return Some(src.clone());
    }
    let s = wic.CreateBitmapScaler().ok()?;
    s.Initialize(src, w, h, WICBitmapInterpolationModeFant).ok()?;
    s.cast().ok()
}

/// Miniatura cuadrada: recortada al centro y a `px` como mucho.
unsafe fn thumb(wic: &IWICImagingFactory, path: &str, px: u32) -> Option<Image> {
    let mut src = shell_image(wic, path, px)?;
    let (mut w, mut h) = size_of(&src)?;
    // Apaisada o vertical: se pide más grande para que el recorte no se vea borroso.
    if let Some(bigger) = retry_side(px, w, h) {
        if let Some(b) = shell_image(wic, path, bigger) {
            if let Some((bw, bh)) = size_of(&b) {
                (src, w, h) = (b, bw, bh);
            }
        }
    }
    let side = w.min(h);
    let clip = wic.CreateBitmapClipper().ok()?;
    let rc = WICRect {
        X: i32::try_from((w - side) / 2).ok()?,
        Y: i32::try_from((h - side) / 2).ok()?,
        Width: i32::try_from(side).ok()?,
        Height: i32::try_from(side).ok()?,
    };
    clip.Initialize(&src, &raw const rc).ok()?;
    let clip: IWICBitmapSource = clip.cast().ok()?;
    let out = side.min(px);
    let mut img = pixels(wic, &scaled(wic, &clip, out, out)?)?;
    fix_alpha(&mut img);
    Some(img)
}

/// Imagen grande para el panel: con WIC si es una imagen que WIC sabe
/// leer (y así con su orientación EXIF y su tamaño real); si no (vídeo,
/// PDF, formatos sin códec), la miniatura grande del Shell.
unsafe fn preview(wic: &IWICImagingFactory, path: &str, px: u32) -> Option<(Image, Option<(u32, u32)>)> {
    if IMAGE_EXTS.contains(&ext_of(path).as_str()) {
        if let Some(r) = decode(wic, path, px) {
            return Some(r);
        }
    }
    let src = shell_image(wic, path, px)?;
    let (w, h) = size_of(&src)?;
    let (tw, th) = fit(w, h, px);
    let mut img = pixels(wic, &scaled(wic, &src, tw, th)?)?;
    fix_alpha(&mut img);
    Some((img, None))
}

unsafe fn decode(wic: &IWICImagingFactory, path: &str, px: u32) -> Option<(Image, Option<(u32, u32)>)> {
    let dec = wic
        .CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let src: IWICBitmapSource = frame.cast().ok()?;
    let (w, h) = size_of(&src)?;
    let (transform, swap) = exif_transform(orientation(&frame).unwrap_or(1));
    // Tamaño final ya girado, y el de antes de girar para el escalador.
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    let (tw, th) = fit(ow, oh, px);
    let (sw, sh) = if swap { (th, tw) } else { (tw, th) };
    let mut cur = scaled(wic, &src, sw, sh)?;
    if transform != 0 {
        let r = wic.CreateBitmapFlipRotator().ok()?;
        r.Initialize(&cur, WICBitmapTransformOptions(transform)).ok()?;
        cur = r.cast().ok()?;
    }
    Some((pixels(wic, &cur)?, Some((ow, oh))))
}

unsafe fn orientation(frame: &IWICBitmapFrameDecode) -> Option<u16> {
    let q = frame.GetMetadataQueryReader().ok()?;
    for name in ["System.Photo.Orientation", "/app1/ifd/{ushort=274}", "/ifd/{ushort=274}"] {
        let mut v = PROPVARIANT::default();
        if q.GetMetadataByName(&HSTRING::from(name), &raw mut v).is_ok() {
            let inner = &v.Anonymous.Anonymous;
            if inner.vt == VT_UI2 {
                let o = inner.Anonymous.uiVal;
                if (1..=8).contains(&o) {
                    return Some(o);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_least_recent() {
        let mut c: Lru<&str, u8> = Lru::new(100);
        c.insert("a", 1, 40);
        c.insert("b", 2, 40);
        assert!(c.get(&"a").is_some()); // "a" pasa a ser lo más reciente
        c.insert("c", 3, 40); // 120 > 100: sale "b"
        assert!(c.get(&"b").is_none());
        assert!(c.get(&"a").is_some());
        assert!(c.get(&"c").is_some());
        assert_eq!(c.bytes(), 80);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn lru_replace_and_oversize() {
        let mut c: Lru<u32, u8> = Lru::new(100);
        c.insert(1, 1, 30);
        c.insert(1, 2, 50); // sustituye: cuenta solo lo nuevo
        assert_eq!(c.bytes(), 50);
        assert_eq!(c.get(&1).map(|v| *v), Some(2));
        c.insert(2, 9, 500); // solo él ya se pasa: echa lo demás, pero se queda
        assert_eq!(c.len(), 1);
        assert!(c.get(&2).is_some());
        c.clear();
        assert_eq!((c.len(), c.bytes()), (0, 0));
    }

    #[test]
    fn wanted_rows() {
        assert_eq!(wanted(0, 8, 4, 60), 0..12);
        assert_eq!(wanted(55, 8, 4, 60), 55..60);
        assert_eq!(wanted(0, 8, 4, 3), 0..3);
        assert_eq!(wanted(9, 8, 4, 3), 3..3);
    }

    #[test]
    fn which_files() {
        assert!(has_thumb(r"C:\Fotos\Playa.JPG"));
        assert!(has_thumb(r"C:\v\clip.mkv"));
        assert!(!has_thumb(r"C:\docs\informe.pdf"));
        assert!(has_preview(r"C:\docs\informe.pdf"));
        assert!(!has_preview(r"C:\docs\notas.txt"));
        assert!(!has_thumb(r"C:\fotos.d\sin extension"));
        assert!(!has_thumb(r"C:\x\.png"));
        assert_eq!(ext_of(r"C:\a.b\c.Tar.GZ"), "gz");
    }

    fn req(path: &str, kind: Kind) -> Req {
        Req { seq: 1, path: path.into(), px: 10, kind, known: None }
    }

    #[test]
    fn only_the_latest_preview_is_kept_and_goes_first() {
        let mut q = vec![
            req("t1", Kind::Thumb),
            req("p1", Kind::Preview),
            req("t2", Kind::Thumb),
            req("p2", Kind::Preview),
            req("p3", Kind::Preview),
        ];
        let dropped = order_queue(&mut q);
        let names: Vec<&str> = q.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(names, ["p3", "t1", "t2"]);
        let gone: Vec<&str> = dropped.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(gone, ["p1", "p2"]);
        // Sin vistas previas no cambia nada.
        let mut q = vec![req("t1", Kind::Thumb), req("t2", Kind::Thumb)];
        assert!(order_queue(&mut q).is_empty());
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn landscape_thumbs_are_asked_bigger() {
        // 4:3 pedida a 112: llega 112×84 → se pide a 150 (84 → 112).
        assert_eq!(retry_side(112, 112, 84), Some(150));
        assert_eq!(retry_side(112, 84, 112), Some(150));
        // Cuadrada o con el lado corto ya suficiente: nada.
        assert_eq!(retry_side(112, 112, 112), None);
        assert_eq!(retry_side(112, 256, 192), None);
        // La imagen original es pequeña (no llegó al tope): no hay más.
        assert_eq!(retry_side(112, 80, 60), None);
        // Panorámica extrema: con tope de 4×.
        assert_eq!(retry_side(100, 100, 5), Some(400));
    }

    #[test]
    fn exif_orientation() {
        assert_eq!(exif_transform(1), (0, false));
        assert_eq!(exif_transform(0), (0, false));
        assert_eq!(exif_transform(6), (WICBitmapTransformRotate90.0, true));
        assert_eq!(exif_transform(8), (WICBitmapTransformRotate270.0, true));
        assert_eq!(exif_transform(3), (WICBitmapTransformRotate180.0, false));
        assert!(exif_transform(5).1 && exif_transform(7).1);
    }

    #[test]
    fn fit_keeps_aspect_and_never_grows() {
        assert_eq!(fit(4000, 3000, 400), (400, 300));
        assert_eq!(fit(3000, 4000, 400), (300, 400));
        assert_eq!(fit(200, 100, 400), (200, 100));
        assert_eq!(fit(10_000, 10, 400), (400, 1));
        assert_eq!(fit(0, 10, 400), (0, 0));
    }
}
