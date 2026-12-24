//! Lo que enseña Quick Look según el tipo de archivo, y el hilo que lo carga.
//!
//! Cada elemento se carga en un hilo `rg-quicklook-load` (STA, con COM) que
//! deja lo leído, ya en píxeles de CPU, en el buzón de la ventana y la avisa
//! con `WM_QL_LOADED`: la ventana solo convierte a Direct2D, que es inmediato.
//! Si mientras tanto se pasa a otro elemento, la generación cambia y el hilo
//! viejo lo deja en cuanto lo ve.
//!
//! Sobre `unsafe`: envuelve WIC, el Shell y COM, siempre con objetos de este
//! hilo y búferes propios.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{GUID, HSTRING, PWSTR};
use windows::Win32::Foundation::{FILETIME, GENERIC_READ, HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToUInt16, PROPVARIANT};
use windows::Win32::System::Com::{
    CLSIDFromString, CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    AssocQueryStringW, IShellItemImageFactory, SHCreateItemFromParsingName, ASSOCF_INIT_DEFAULTTOSTAR,
    ASSOCSTR_SHELLEXTENSION, SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Cómo se enseña un archivo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Image,
    Text,
    Folder,
    /// PDF, Office, vídeo y lo demás: visor del sistema o miniatura del Shell.
    Other,
}

/// Imágenes que WIC sabe abrir (con los códecs de Windows o de la Store).
const IMAGE: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "webp", "bmp", "dib", "tif", "tiff", "heic", "heif", "avif", "ico",
    "jxr", "wdp", "dds", "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2",
];
/// Texto y código: se enseña tal cual, en monoespaciada.
const TEXT: &[&str] = &[
    "txt", "text", "md", "markdown", "log", "json", "jsonc", "json5", "toml", "yaml", "yml", "rs", "js", "mjs", "cjs",
    "ts", "tsx", "jsx", "py", "pyw", "c", "cpp", "cc", "cxx", "h", "hpp", "hh", "cs", "css", "scss", "less", "html",
    "htm", "xml", "xaml", "csv", "tsv", "ini", "cfg", "conf", "sh", "bash", "zsh", "ps1", "psm1", "psd1", "bat", "cmd",
    "sql", "go", "java", "kt", "kts", "swift", "rb", "php", "lua", "r", "pl", "vue", "svelte", "gradle", "cmake",
    "gitignore", "gitattributes", "editorconfig", "env", "properties", "lock", "srt", "vtt", "nfo", "reg", "diff",
    "patch", "manifest", "webmanifest", "svg",
];
/// Nombres sin extensión que son texto.
const TEXT_NAMES: &[&str] = &["license", "readme", "makefile", "dockerfile", "changelog", "authors", "copying"];

pub(crate) fn kind_of(path: &Path, is_dir: bool) -> Kind {
    if is_dir {
        return Kind::Folder;
    }
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().to_lowercase());
    // `.gitignore` no tiene extensión para `Path`: la "extensión" es el nombre.
    let ext = match name.rsplit_once('.') {
        Some((_, e)) => e.to_string(),
        None if TEXT_NAMES.contains(&name.as_str()) => return Kind::Text,
        None => return Kind::Other,
    };
    if IMAGE.contains(&ext.as_str()) {
        Kind::Image
    } else if TEXT.contains(&ext.as_str()) {
        Kind::Text
    } else {
        Kind::Other
    }
}

/// Texto de los primeros bytes de un archivo: UTF-8 o UTF-16 (con o sin BOM).
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        return utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        return utf16(rest, true);
    }
    // Sin BOM: UTF-16 si casi todos los bytes de un lado de cada par son 0
    // (texto latino) y casi ninguno del otro.
    let pairs = bytes.len() / 2;
    if pairs >= 2 {
        let sample = &bytes[..bytes.len().min(4096) & !1];
        let zeros = |odd: bool| sample.as_chunks::<2>().0.iter().filter(|p| p[usize::from(odd)] == 0).count();
        let (n, hi, lo) = (sample.len() / 2, zeros(true), zeros(false));
        if hi * 10 >= n * 7 && lo * 10 <= n {
            return utf16(bytes, false);
        }
        if lo * 10 >= n * 7 && hi * 10 <= n {
            return utf16(bytes, true);
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn utf16(bytes: &[u8], big_endian: bool) -> String {
    let units = bytes.as_chunks::<2>().0.iter().map(|p| {
        if big_endian {
            u16::from_be_bytes([p[0], p[1]])
        } else {
            u16::from_le_bytes([p[0], p[1]])
        }
    });
    let mut s: String = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    // Un byte suelto al final: el corte de los 256 KB cayó a mitad.
    if bytes.len() % 2 == 1 {
        s.push(char::REPLACEMENT_CHARACTER);
    }
    s
}

/// Tamaño legible ("12.3 KB", "3.4 MB"), en unidades de 1000 como en Mac.
pub(crate) fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    match bytes {
        1 => "1 byte".into(),
        0..1000 => format!("{bytes} bytes"),
        _ => {
            let mut v = bytes as f64 / 1000.0;
            let mut unit = 0;
            while v >= 999.95 && unit < UNITS.len() - 1 {
                v /= 1000.0;
                unit += 1;
            }
            format!("{v:.1} {}", UNITS[unit])
        }
    }
}

/// Fecha legible de un `FILETIME` ya en hora local (unidades de 100 ns desde 1601).
pub(crate) fn fmt_filetime(ft: u64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let unix = (ft / 10_000_000) as i64 - 11_644_473_600;
    let (days, secs) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    // Días desde 1970 a fecha civil (algoritmo de Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{d} {} {y}, {:02}:{:02}", MONTHS[(m - 1) as usize], secs / 3600, secs % 3600 / 60)
}

/// Lo que pide la orientación EXIF (1-8): cuartos de vuelta en sentido horario
/// y si después se refleja en horizontal.
pub(crate) fn exif_turns(orientation: u16) -> (u8, bool) {
    match orientation {
        2 => (0, true),
        3 => (2, false),
        4 => (2, true),
        5 => (1, true),
        6 => (1, false),
        7 => (3, true),
        8 => (3, false),
        _ => (0, false),
    }
}

// ---------------------------------------------------------------------------
// Carga en segundo plano.

/// Cuánto texto se lee como mucho.
pub(crate) const TEXT_MAX: usize = 256 * 1024;
/// Entradas de una carpeta que se cuentan como mucho.
const FOLDER_MAX: usize = 2000;
/// Tope de un GIF animado: fotogramas y memoria (a la resolución de pantalla).
const GIF_FRAMES: usize = 400;
const GIF_BYTES: usize = 256 * 1024 * 1024;
/// Tope del lienzo de un GIF animado (`/logscrdesc` puede decir 65535 x 65535
/// en un archivo de pocos bytes): 16 MP. Si se pasa, solo el primer fotograma,
/// reducido como cualquier imagen.
const GIF_CANVAS_BYTES: usize = 16_000_000 * 4;
/// Tope de cualquier búfer de píxeles sin reducir: 8192² (67 MP, el zoom a tamaño real).
const MAX_PX_BYTES: usize = (FULL_MAX as usize) * (FULL_MAX as usize) * 4;
/// Lado mayor de la decodificación "a tamaño real" (zoom).
pub(crate) const FULL_MAX: u32 = 8192;
/// IID de `IPreviewHandler`: con él se busca el visor de cada extensión.
const PREVIEW_HANDLER: &str = "{8895b1c6-b41f-4c1c-a562-0d564250836f}";

/// Datos de la barra de arriba, y lo que hace falta para medir la ventana.
pub(crate) struct Meta {
    pub kind: Kind,
    pub bytes: u64,
    pub modified: Option<String>,
    /// Ancho y alto en px (imágenes; ya con la orientación EXIF).
    pub dims: Option<(u32, u32)>,
    /// Visor del sistema (`IPreviewHandler`) para este tipo, si hay.
    pub handler: Option<GUID>,
}

/// Píxeles BGRA premultiplicados, de arriba abajo, sin relleno.
pub(crate) struct Frame {
    pub px: Vec<u8>,
    pub w: u32,
    pub h: u32,
    /// Lo que dura en pantalla (GIF animado).
    pub delay_ms: u32,
}

pub(crate) enum Loaded {
    Meta(Meta),
    /// `full`: decodificada a su tamaño real (o a `FULL_MAX`).
    Image { frames: Vec<Frame>, full: bool },
    Text { lines: Vec<Vec<u16>>, truncated: bool },
    Folder { count: usize, more: bool, bytes: u64 },
    /// Miniatura grande del Shell (o el icono, si no tiene).
    Thumb(Frame),
    Error(String),
}

/// Lo que dejan los hilos de carga para la ventana, con su generación.
pub(crate) type Inbox = Arc<Mutex<Vec<(u64, Loaded)>>>;

/// Para avisar a la ventana (y saber si lo que se carga sigue haciendo falta).
#[derive(Clone)]
pub(crate) struct Sink {
    pub hwnd: isize,
    pub msg: u32,
    pub gen: u64,
    pub current: Arc<AtomicU64>,
    pub inbox: Inbox,
}

impl Sink {
    fn stale(&self) -> bool {
        self.current.load(Ordering::Acquire) != self.gen
    }

    fn send(&self, l: Loaded) {
        if self.stale() {
            return;
        }
        crate::lock::lock(&self.inbox).push((self.gen, l));
        // SAFETY: sin punteros; si la ventana ya no existe solo falla.
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), self.msg, WPARAM(self.gen as usize), LPARAM(0));
        }
    }
}

/// Carga `path` en un hilo aparte. `max` es lo más grande que puede salir
/// en pantalla (px), a lo que se decodifican las imágenes.
pub(crate) fn load(path: PathBuf, max: (u32, u32), sink: Sink) {
    let _ = std::thread::Builder::new().name("rg-quicklook-load".into()).spawn(move || with_com(|| load_now(&path, max, &sink)));
}

/// Vuelve a decodificar una imagen a su tamaño real (al ampliar con el zoom).
pub(crate) fn load_full(path: PathBuf, sink: Sink) {
    let _ = std::thread::Builder::new().name("rg-quicklook-load".into()).spawn(move || {
        with_com(|| {
            if sink.stale() {
                return;
            }
            // SAFETY: este hilo tiene COM.
            if let Ok((frames, full)) = unsafe { decode_image(&path, (FULL_MAX, FULL_MAX), &sink) } {
                sink.send(Loaded::Image { frames, full });
            }
        });
    });
}

fn with_com(f: impl FnOnce()) {
    // SAFETY: COM de este hilo, que se cierra al terminar.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    f();
    if com {
        // SAFETY: emparejado con el `CoInitializeEx` de arriba.
        unsafe { CoUninitialize() };
    }
}

fn load_now(path: &Path, max: (u32, u32), sink: &Sink) {
    // Puede tardar (ruta de red lenta): por eso va en este hilo.
    let Ok(md) = std::fs::metadata(path) else {
        sink.send(Loaded::Error("This item is no longer available.".into()));
        return;
    };
    if sink.stale() {
        return;
    }
    let kind = kind_of(path, md.is_dir());
    // SAFETY: este hilo tiene COM.
    let dims = if kind == Kind::Image { unsafe { image_size(path) } } else { None };
    let handler = if kind == Kind::Other { preview_handler(path) } else { None };
    sink.send(Loaded::Meta(Meta {
        kind,
        bytes: if md.is_dir() { 0 } else { md.len() },
        modified: md.modified().ok().and_then(local_date),
        dims,
        handler,
    }));
    match kind {
        Kind::Image => {
            // SAFETY: este hilo tiene COM.
            match unsafe { decode_image(path, max, sink) } {
                Ok((frames, full)) => sink.send(Loaded::Image { frames, full }),
                // Sin códec (HEIC sin la extensión de la Store, RAW...) o rota:
                // la miniatura del Shell, si la hay.
                Err(()) if sink.stale() => {}
                // SAFETY: este hilo tiene COM.
                Err(()) => match unsafe { shell_thumb(path, 1024, true) } {
                    Some(t) => sink.send(Loaded::Thumb(t)),
                    None => sink.send(Loaded::Error("This image can't be opened. It may be damaged.".into())),
                },
            }
        }
        Kind::Text => match read_text(path) {
            Ok((lines, truncated)) => sink.send(Loaded::Text { lines, truncated }),
            Err(_) => sink.send(Loaded::Error("This file can't be read.".into())),
        },
        Kind::Folder => {
            // SAFETY: este hilo tiene COM.
            if let Some(t) = unsafe { shell_thumb(path, 256, false) } {
                sink.send(Loaded::Thumb(t));
            }
            let (count, more, bytes) = folder_info(path, sink);
            sink.send(Loaded::Folder { count, more, bytes });
        }
        Kind::Other => {
            // Mientras arranca el visor (o si no hay), la miniatura.
            // SAFETY: este hilo tiene COM.
            match unsafe { shell_thumb(path, 1024, false) } {
                Some(t) => sink.send(Loaded::Thumb(t)),
                None if handler.is_none() => sink.send(Loaded::Error("No preview available.".into())),
                None => {}
            }
        }
    }
}

/// La fecha de modificación en hora local, ya escrita.
fn local_date(t: std::time::SystemTime) -> Option<String> {
    let since = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ft = (since.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(since.subsec_nanos() / 100);
    let utc = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let mut local = FILETIME::default();
    // SAFETY: punteros a locales.
    unsafe { FileTimeToLocalFileTime(&raw const utc, &raw mut local) }.ok()?;
    Some(fmt_filetime(u64::from(local.dwHighDateTime) << 32 | u64::from(local.dwLowDateTime)))
}

/// Primeros `TEXT_MAX` bytes como líneas UTF-16 (tabuladores a 4 espacios).
fn read_text(path: &Path) -> std::io::Result<(Vec<Vec<u16>>, bool)> {
    let mut buf = Vec::with_capacity(16 * 1024);
    let f = std::fs::File::open(path)?;
    let total = f.metadata().map_or(0, |m| m.len());
    f.take(TEXT_MAX as u64).read_to_end(&mut buf)?;
    let text = decode_text(&buf);
    let lines = text
        .split('\n')
        .map(|l| {
            let l = l.strip_suffix('\r').unwrap_or(l);
            let mut w: Vec<u16> = Vec::with_capacity(l.len());
            for c in l.chars().take(2000) {
                if c == '\t' {
                    w.extend_from_slice(&[0x20; 4]);
                } else {
                    let mut b = [0u16; 2];
                    w.extend_from_slice(c.encode_utf16(&mut b));
                }
            }
            w
        })
        .collect();
    Ok((lines, total > TEXT_MAX as u64))
}

/// Elementos de una carpeta (sin entrar en las de dentro) y lo que ocupan
/// sus archivos; para en `FOLDER_MAX`.
fn folder_info(path: &Path, sink: &Sink) -> (usize, bool, u64) {
    let Ok(rd) = std::fs::read_dir(path) else { return (0, false, 0) };
    let (mut count, mut bytes) = (0usize, 0u64);
    for e in rd.flatten() {
        if count >= FOLDER_MAX || sink.stale() {
            return (count, true, bytes);
        }
        count += 1;
        if let Ok(m) = e.metadata() {
            if m.is_file() {
                bytes += m.len();
            }
        }
    }
    (count, false, bytes)
}

/// El visor del sistema registrado para la extensión, como lo busca el panel
/// de vista previa del Explorador.
fn preview_handler(path: &Path) -> Option<GUID> {
    let ext = format!(".{}", path.extension()?.to_string_lossy());
    let mut buf = [0u16; 64];
    let mut len = buf.len() as u32;
    // SAFETY: búfer local con su longitud.
    unsafe {
        AssocQueryStringW(
            ASSOCF_INIT_DEFAULTTOSTAR,
            ASSOCSTR_SHELLEXTENSION,
            &HSTRING::from(ext),
            &HSTRING::from(PREVIEW_HANDLER),
            Some(PWSTR(buf.as_mut_ptr())),
            &raw mut len,
        )
        .ok()
        .ok()?;
        CLSIDFromString(PWSTR(buf.as_mut_ptr())).ok()
    }
}

fn wic() -> Option<IWICImagingFactory> {
    // SAFETY: COM está iniciado en este hilo.
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok() }
}

/// Lee un número del metadato `name` (p. ej. la orientación EXIF).
unsafe fn meta_u16(q: &IWICMetadataQueryReader, name: &str) -> Option<u16> {
    let mut pv = PROPVARIANT::default();
    q.GetMetadataByName(&HSTRING::from(name), &raw mut pv).ok()?;
    let v = PropVariantToUInt16(&raw const pv).ok();
    let _ = PropVariantClear(&raw mut pv);
    v
}

unsafe fn orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    let Ok(q) = frame.GetMetadataQueryReader() else { return 1 };
    // JPEG (APP1) y TIFF/HEIF.
    meta_u16(&q, "/app1/ifd/{ushort=274}").or_else(|| meta_u16(&q, "/ifd/{ushort=274}")).unwrap_or(1)
}

/// Tamaño de la imagen tal como se ve (con la orientación EXIF), sin decodificarla.
unsafe fn image_size(path: &Path) -> Option<(u32, u32)> {
    let dec = wic()?
        .CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .ok()?;
    let f = dec.GetFrame(0).ok()?;
    let (mut w, mut h) = (0, 0);
    f.GetSize(&raw mut w, &raw mut h).ok()?;
    let (turns, _) = exif_turns(orientation(&f));
    Some(if turns % 2 == 1 { (h, w) } else { (w, h) })
}

/// Bytes de un búfer BGRA de `w` x `h`, si cabe en `cap` (sin desbordar).
fn px_len(w: u32, h: u32, cap: usize) -> Option<usize> {
    (w as usize).checked_mul(h as usize)?.checked_mul(4).filter(|&n| n > 0 && n <= cap)
}

/// Un búfer a cero de `len` bytes, o `None` si no hay memoria (en vez de
/// abortar: en release, `panic = "abort"` cerraría MusicRG).
fn zeroed(len: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, 0);
    Some(v)
}

unsafe fn pixels(src: &IWICBitmapSource) -> Option<(Vec<u8>, u32, u32)> {
    let (mut w, mut h) = (0, 0);
    src.GetSize(&raw mut w, &raw mut h).ok()?;
    let mut px = zeroed(px_len(w, h, MAX_PX_BYTES)?)?;
    src.CopyPixels(std::ptr::null(), w * 4, &mut px).ok()?;
    Some((px, w, h))
}

unsafe fn to_pbgra(f: &IWICImagingFactory, src: &IWICBitmapSource) -> Option<IWICBitmapSource> {
    let conv = f.CreateFormatConverter().ok()?;
    let fmt = GUID_WICPixelFormat32bppPBGRA;
    conv.Initialize(src, &raw const fmt, WICBitmapDitherTypeNone, None::<&IWICPalette>, 0.0, WICBitmapPaletteTypeMedianCut)
        .ok()?;
    windows::core::Interface::cast(&conv).ok()
}

/// Reduce `src` (si hace falta) para que quepa en `max`, sin deformar.
unsafe fn scaled(f: &IWICImagingFactory, src: &IWICBitmapSource, max: (u32, u32)) -> Option<IWICBitmapSource> {
    let (mut w, mut h) = (0, 0);
    src.GetSize(&raw mut w, &raw mut h).ok()?;
    let k = (max.0 as f32 / w.max(1) as f32).min(max.1 as f32 / h.max(1) as f32);
    if k >= 1.0 {
        return Some(src.clone());
    }
    let sc = f.CreateBitmapScaler().ok()?;
    let (sw, sh) = (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1));
    sc.Initialize(src, sw, sh, WICBitmapInterpolationModeFant).ok()?;
    windows::core::Interface::cast(&sc).ok()
}

/// Decodifica una imagen a lo más `max` px (orientación EXIF aplicada). Los
/// GIF animados salen con todos sus fotogramas ya compuestos.
unsafe fn decode_image(path: &Path, max: (u32, u32), sink: &Sink) -> Result<(Vec<Frame>, bool), ()> {
    let f = wic().ok_or(())?;
    let dec = f
        .CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .map_err(|_| ())?;
    let n = dec.GetFrameCount().unwrap_or(1);
    if n > 1 && dec.GetContainerFormat().is_ok_and(|g| g == GUID_ContainerFormatGif) {
        if let Some(r) = gif(&f, &dec, n, max, sink) {
            return Ok(r);
        }
        // Lienzo demasiado grande o sin memoria: el primer fotograma, quieto.
        if sink.stale() {
            return Err(());
        }
    }
    let frame = dec.GetFrame(0).map_err(|_| ())?;
    let (mut ow, mut oh) = (0, 0);
    frame.GetSize(&raw mut ow, &raw mut oh).map_err(|_| ())?;
    let (turns, flip) = exif_turns(orientation(&frame));
    // La caja, en el sentido del archivo (antes de girar).
    let bx = if turns % 2 == 1 { (max.1, max.0) } else { max };
    let src: IWICBitmapSource = windows::core::Interface::cast(&frame).map_err(|_| ())?;
    let src = to_pbgra(&f, &src).ok_or(())?;
    let src = scaled(&f, &src, bx).ok_or(())?;
    let src = if turns == 0 && !flip {
        src
    } else {
        let rot = f.CreateBitmapFlipRotator().map_err(|_| ())?;
        let mut opt = WICBitmapTransformOptions(i32::from(turns));
        if flip {
            opt = WICBitmapTransformOptions(opt.0 | WICBitmapTransformFlipHorizontal.0);
        }
        rot.Initialize(&src, opt).map_err(|_| ())?;
        windows::core::Interface::cast(&rot).map_err(|_| ())?
    };
    let (px, w, h) = pixels(&src).ok_or(())?;
    let full = ow <= bx.0 && oh <= bx.1;
    Ok((vec![Frame { px, w, h, delay_ms: 0 }], full))
}

/// Compone los fotogramas de un GIF animado (posición, transparencia y
/// cómo se borra cada uno) y los reduce a `max`.
unsafe fn gif(
    f: &IWICImagingFactory,
    dec: &IWICBitmapDecoder,
    n: u32,
    max: (u32, u32),
    sink: &Sink,
) -> Option<(Vec<Frame>, bool)> {
    let q = dec.GetMetadataQueryReader().ok();
    let first = dec.GetFrame(0).ok()?;
    let (mut fw, mut fh) = (0, 0);
    first.GetSize(&raw mut fw, &raw mut fh).ok()?;
    let cw = q.as_ref().and_then(|q| meta_u16(q, "/logscrdesc/Width")).map_or(fw, u32::from).max(1);
    let ch = q.as_ref().and_then(|q| meta_u16(q, "/logscrdesc/Height")).map_or(fh, u32::from).max(1);
    let mut canvas = zeroed(px_len(cw, ch, GIF_CANVAS_BYTES)?)?;
    let mut frames = Vec::new();
    let mut used = 0usize;
    for i in 0..n.min(GIF_FRAMES as u32) {
        if sink.stale() {
            return None;
        }
        let Ok(fr) = dec.GetFrame(i) else { break };
        let src: IWICBitmapSource = windows::core::Interface::cast(&fr).ok()?;
        let Some((px, w, h)) = to_pbgra(f, &src).and_then(|s| pixels(&s)) else { break };
        let md = fr.GetMetadataQueryReader().ok();
        let get = |name: &str| md.as_ref().and_then(|m| meta_u16(m, name)).map_or(0, u32::from);
        let (left, top) = (get("/imgdesc/Left"), get("/imgdesc/Top"));
        // En centésimas; 0 o casi 0 se ve a 10 fps, como en los navegadores.
        let delay = match get("/grctlext/Delay") {
            0 | 1 => 100,
            d => d * 10,
        };
        let disposal = get("/grctlext/Disposal");
        let saved = if disposal == 3 {
            let mut s = zeroed(canvas.len())?;
            s.copy_from_slice(&canvas);
            Some(s)
        } else {
            None
        };
        blend(&mut canvas, cw, ch, &px, w, h, left, top);
        let out = f.CreateBitmapFromMemory(cw, ch, &GUID_WICPixelFormat32bppPBGRA, cw * 4, &canvas).ok()?;
        let out: IWICBitmapSource = windows::core::Interface::cast(&out).ok()?;
        let (opx, ow, oh) = scaled(f, &out, max).and_then(|s| pixels(&s))?;
        used += opx.len();
        frames.push(Frame { px: opx, w: ow, h: oh, delay_ms: delay });
        match disposal {
            // Fondo: se borra su rectángulo.
            2 => clear(&mut canvas, cw, ch, left, top, w, h),
            // Lo anterior: se deja como estaba.
            3 => {
                if let Some(s) = saved {
                    canvas = s;
                }
            }
            _ => {}
        }
        if used > GIF_BYTES {
            break;
        }
    }
    (!frames.is_empty()).then_some((frames, false))
}

/// Pega `px` (w x h, premultiplicado) sobre el lienzo en (x, y), con su alfa.
#[allow(clippy::too_many_arguments)]
fn blend(canvas: &mut [u8], cw: u32, ch: u32, px: &[u8], w: u32, h: u32, x: u32, y: u32) {
    let (cw, ch, w, h, x, y) = (cw as usize, ch as usize, w as usize, h as usize, x as usize, y as usize);
    for row in 0..h.min(ch.saturating_sub(y)) {
        for col in 0..w.min(cw.saturating_sub(x)) {
            let s = (row * w + col) * 4;
            let d = ((y + row) * cw + x + col) * 4;
            if s + 4 > px.len() || d + 4 > canvas.len() {
                return;
            }
            let a = u32::from(px[s + 3]);
            if a == 255 {
                canvas[d..d + 4].copy_from_slice(&px[s..s + 4]);
            } else if a > 0 {
                for k in 0..4 {
                    let v = u32::from(px[s + k]) + u32::from(canvas[d + k]) * (255 - a) / 255;
                    canvas[d + k] = v.min(255) as u8;
                }
            }
        }
    }
}

fn clear(canvas: &mut [u8], cw: u32, ch: u32, x: u32, y: u32, w: u32, h: u32) {
    let (cw, ch, x, y, w, h) = (cw as usize, ch as usize, x as usize, y as usize, w as usize, h as usize);
    for row in y..(y + h).min(ch) {
        let (a, b) = ((row * cw + x.min(cw)) * 4, (row * cw + (x + w).min(cw)) * 4);
        if let Some(s) = canvas.get_mut(a..b) {
            s.fill(0);
        }
    }
}

/// Miniatura grande del Shell (la del Explorador), o su icono si no tiene.
/// Con `only_thumb`, solo una miniatura de verdad (sin el icono de reserva).
unsafe fn shell_thumb(path: &Path, px: i32, only_thumb: bool) -> Option<Frame> {
    let item: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
    let flags = if only_thumb { SIIGBF(SIIGBF_BIGGERSIZEOK.0 | SIIGBF_THUMBNAILONLY.0) } else { SIIGBF_BIGGERSIZEOK };
    let hbmp = item.GetImage(SIZE { cx: px, cy: px }, flags).ok()?;
    let f = wic();
    let out = f.as_ref().and_then(|f| {
        let b = f.CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUsePremultipliedAlpha).ok()?;
        let src: IWICBitmapSource = windows::core::Interface::cast(&b).ok()?;
        to_pbgra(f, &src).and_then(|s| pixels(&s))
    });
    let _ = DeleteObject(hbmp.into());
    let (px, w, h) = out?;
    Some(Frame { px, w, h, delay_ms: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_by_extension() {
        assert_eq!(kind_of(Path::new(r"C:\a\Foto.JPG"), false), Kind::Image);
        assert_eq!(kind_of(Path::new(r"C:\a\b.heic"), false), Kind::Image);
        assert_eq!(kind_of(Path::new(r"C:\a\main.rs"), false), Kind::Text);
        assert_eq!(kind_of(Path::new(r"C:\a\notes.md"), false), Kind::Text);
        assert_eq!(kind_of(Path::new(r"C:\a\.gitignore"), false), Kind::Text);
        assert_eq!(kind_of(Path::new(r"C:\a\doc.pdf"), false), Kind::Other);
        assert_eq!(kind_of(Path::new(r"C:\a\clip.mp4"), false), Kind::Other);
        assert_eq!(kind_of(Path::new(r"C:\a\sin_extension"), false), Kind::Other);
        assert_eq!(kind_of(Path::new(r"C:\a\carpeta.jpg"), true), Kind::Folder);
    }

    #[test]
    fn text_detects_utf8_and_utf16() {
        assert_eq!(decode_text(b"hola \xc3\xb1"), "hola ñ");
        // BOM de UTF-8.
        assert_eq!(decode_text(b"\xef\xbb\xbfabc"), "abc");
        // UTF-16 LE y BE con BOM.
        assert_eq!(decode_text(&[0xff, 0xfe, b'h', 0, b'i', 0]), "hi");
        assert_eq!(decode_text(&[0xfe, 0xff, 0, b'h', 0, b'i']), "hi");
        // UTF-16 LE sin BOM (lo que deja PowerShell 5 en algunos `.txt`).
        assert_eq!(decode_text(&[b'a', 0, b'b', 0, b'c', 0, b'd', 0]), "abcd");
        // Corte a mitad de un carácter (se leen 256 KB): no rompe.
        assert_eq!(decode_text(b"ab\xc3"), "ab\u{fffd}");
        assert_eq!(decode_text(&[0xff, 0xfe, b'h', 0, b'i']), "h\u{fffd}");
    }

    #[test]
    fn pixel_buffers_have_a_ceiling_and_never_overflow() {
        assert_eq!(px_len(2, 3, MAX_PX_BYTES), Some(24));
        // El lienzo de un GIF de pocos bytes que dice ser 65535 x 65535.
        assert_eq!(px_len(65_535, 65_535, GIF_CANVAS_BYTES), None);
        assert_eq!(px_len(u32::MAX, u32::MAX, usize::MAX), None, "sin desbordar");
        assert_eq!(px_len(0, 100, MAX_PX_BYTES), None);
        assert_eq!(px_len(4000, 4000, GIF_CANVAS_BYTES), Some(64_000_000));
        assert_eq!(px_len(4001, 4000, GIF_CANVAS_BYTES), None);
    }

    #[test]
    fn gif_frames_outside_the_canvas_do_not_panic() {
        let mut canvas = vec![0u8; 4 * 4 * 4];
        let px = vec![255u8; 3 * 3 * 4];
        // Fotograma que se sale por la derecha y por abajo, y uno fuera del todo.
        blend(&mut canvas, 4, 4, &px, 3, 3, 2, 2);
        blend(&mut canvas, 4, 4, &px, 3, 3, 60_000, 60_000);
        assert_eq!(&canvas[(2 * 4 + 2) * 4..(2 * 4 + 2) * 4 + 4], &[255, 255, 255, 255]);
        assert_eq!(&canvas[0..4], &[0, 0, 0, 0]);
        // Un píxel de origen corto (búfer más pequeño de lo dicho) tampoco.
        blend(&mut canvas, 4, 4, &px[..8], 3, 3, 0, 0);
        clear(&mut canvas, 4, 4, 2, 2, 50, 50);
        clear(&mut canvas, 4, 4, 60_000, 60_000, 5, 5);
        // El búfer trae 2 píxeles: pinta esos dos y para en el tercero.
        assert_eq!(&canvas[0..12], &[255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0]);
        assert_eq!(&canvas[(2 * 4 + 2) * 4..(2 * 4 + 2) * 4 + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn sizes_and_dates_read_well() {
        assert_eq!(fmt_size(0), "0 bytes");
        assert_eq!(fmt_size(1), "1 byte");
        assert_eq!(fmt_size(999), "999 bytes");
        assert_eq!(fmt_size(12_345), "12.3 KB");
        assert_eq!(fmt_size(3_400_000), "3.4 MB");
        assert_eq!(fmt_size(5_000_000_000), "5.0 GB");
        // 2026-12-20 14:05 (100 ns desde 1601).
        let secs_1601_to_1970: u64 = 11_644_473_600;
        let unix = 1_797_775_500u64; // 2026-12-20 14:05:00
        assert_eq!(fmt_filetime((unix + secs_1601_to_1970) * 10_000_000), "20 Dec 2026, 14:05");
        assert_eq!(fmt_filetime(secs_1601_to_1970 * 10_000_000), "1 Jan 1970, 00:00");
    }

    #[test]
    fn exif_orientation() {
        assert_eq!(exif_turns(1), (0, false));
        assert_eq!(exif_turns(2), (0, true));
        assert_eq!(exif_turns(3), (2, false));
        assert_eq!(exif_turns(4), (2, true));
        assert_eq!(exif_turns(5), (1, true));
        assert_eq!(exif_turns(6), (1, false));
        assert_eq!(exif_turns(7), (3, true));
        assert_eq!(exif_turns(8), (3, false));
        assert_eq!(exif_turns(0), (0, false));
        assert_eq!(exif_turns(42), (0, false));
    }
}
