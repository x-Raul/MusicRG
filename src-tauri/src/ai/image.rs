//! Imágenes para el pie de foto: cuáles se describen y cómo se mandan.
//!
//! Antes de ir al modelo, cada imagen se reduce con WIC (lo que ya trae
//! Windows, sin crates de imagen) a un JPEG de como mucho `MAX_SIDE` px de
//! lado largo, girada según su EXIF: así al servidor llegan ~100 KB y no una
//! foto de 20 MB, y el modelo ve la foto derecha.
//!
//! Sobre `unsafe`: solo llamadas COM/WIC/Shell, con COM iniciado en el hilo
//! que llama (`jpeg_for_caption` lo inicia y lo cierra emparejado).

use std::path::PathBuf;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IStream, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::VT_UI2;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, SHCreateMemStream, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

use super::indexer::ext_of;

/// Lo que WIC suele poder leer (WebP/HEIC/AVIF si están sus códecs; si no,
/// la imagen se marca como no descrita y no se reintenta).
pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "bmp", "gif", "tif", "tiff", "webp", "heic", "heif", "avif", "jxr"];
/// Más grandes no se describen (fotos RAW enormes, escaneos).
pub const MAX_BYTES: u64 = 20 * 1024 * 1024;
/// Iconos, emojis, píxeles de seguimiento: nada que describir.
pub const MIN_SIDE: u32 = 64;
/// Lado largo de lo que se manda al modelo.
pub const MAX_SIDE: u32 = 768;

pub fn is_image(path: &str) -> bool {
    let e = ext_of(path);
    IMAGE_EXTS.contains(&e.as_str())
}

/// ¿Se intenta describir? Por extensión y tamaño en disco (lo de los
/// píxeles se mira al abrirla).
pub fn is_candidate(path: &str, size: u64) -> bool {
    size > 0 && size <= MAX_BYTES && is_image(path)
}

/// Tamaño al que se reduce, o `None` si es demasiado pequeña.
pub fn fit(w: u32, h: u32, max: u32) -> Option<(u32, u32)> {
    if w.min(h) < MIN_SIDE {
        return None;
    }
    let long = w.max(h);
    if long <= max {
        return Some((w, h));
    }
    let k = f64::from(max) / f64::from(long);
    let sw = ((f64::from(w) * k).round() as u32).max(1);
    let sh = ((f64::from(h) * k).round() as u32).max(1);
    Some((sw, sh))
}

/// Orientación EXIF (1–8) → giro de WIC. Las de espejo + giro (5, 7) se
/// quedan solo con el giro: el modelo describe igual una foto en espejo.
pub fn transform_for(orientation: u16) -> WICBitmapTransformOptions {
    match orientation {
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        5 | 6 => WICBitmapTransformRotate90,
        7 | 8 => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

/// Por qué no se manda una imagen.
#[derive(Debug, PartialEq, Eq)]
pub enum Skip {
    /// Menos de `MIN_SIDE` px de lado corto.
    TooSmall,
    /// No se pudo leer (rota, formato sin códec, desapareció).
    Unreadable,
}

/// La imagen lista para el modelo: JPEG de como mucho `MAX_SIDE` px.
pub fn jpeg_for_caption(path: &str) -> Result<Vec<u8>, Skip> {
    // SAFETY: COM se inicia y se cierra en este hilo, emparejado (solo si
    // `CoInitializeEx` fue bien); los objetos COM de `encode` se sueltan
    // antes de `CoUninitialize`.
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let out = encode(path);
        if com {
            CoUninitialize();
        }
        out
    }
}

/// # Safety
/// COM tiene que estar iniciado en el hilo que llama.
unsafe fn encode(path: &str) -> Result<Vec<u8>, Skip> {
    let bad = |_| Skip::Unreadable;
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(bad)?;
    let dec = wic.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).map_err(bad)?;
    let frame = dec.GetFrame(0).map_err(bad)?;
    let (mut w, mut h) = (0u32, 0u32);
    frame.GetSize(&raw mut w, &raw mut h).map_err(bad)?;
    let (sw, sh) = fit(w, h, MAX_SIDE).ok_or(Skip::TooSmall)?;
    let scaler = wic.CreateBitmapScaler().map_err(bad)?;
    scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeFant).map_err(bad)?;
    let mut src: IWICBitmapSource = scaler.into();
    let t = transform_for(orientation(&frame).unwrap_or(1));
    if t != WICBitmapTransformRotate0 {
        let rot = wic.CreateBitmapFlipRotator().map_err(bad)?;
        rot.Initialize(&src, t).map_err(bad)?;
        src = rot.into();
    }
    let conv = wic.CreateFormatConverter().map_err(bad)?;
    conv.Initialize(&src, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
        .map_err(bad)?;
    let (mut ow, mut oh) = (0u32, 0u32);
    conv.GetSize(&raw mut ow, &raw mut oh).map_err(bad)?;

    let stream: IStream = SHCreateMemStream(None).ok_or(Skip::Unreadable)?;
    let enc = wic.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).map_err(bad)?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache).map_err(bad)?;
    let mut fe: Option<IWICBitmapFrameEncode> = None;
    enc.CreateNewFrame(&raw mut fe, std::ptr::null_mut()).map_err(bad)?;
    let fe = fe.ok_or(Skip::Unreadable)?;
    fe.Initialize(None).map_err(bad)?;
    fe.SetSize(ow, oh).map_err(bad)?;
    let mut fmt = GUID_WICPixelFormat24bppBGR;
    fe.SetPixelFormat(&raw mut fmt).map_err(bad)?;
    fe.WriteSource(&conv, std::ptr::null()).map_err(bad)?;
    fe.Commit().map_err(bad)?;
    enc.Commit().map_err(bad)?;

    let mut st = STATSTG::default();
    stream.Stat(&raw mut st, STATFLAG_NONAME).map_err(bad)?;
    stream.Seek(0, STREAM_SEEK_SET, None).map_err(bad)?;
    let mut buf = vec![0u8; st.cbSize as usize];
    let mut read = 0u32;
    stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&raw mut read)).ok().map_err(bad)?;
    buf.truncate(read as usize);
    if buf.is_empty() {
        return Err(Skip::Unreadable);
    }
    Ok(buf)
}

/// La orientación EXIF del fotograma (JPEG: `/app1/ifd`; TIFF y otros: `/ifd`).
///
/// # Safety
/// COM tiene que estar iniciado en el hilo que llama.
unsafe fn orientation(frame: &IWICBitmapFrameDecode) -> Option<u16> {
    let q = frame.GetMetadataQueryReader().ok()?;
    for name in ["/app1/ifd/{ushort=274}", "/ifd/{ushort=274}"] {
        let mut pv = PROPVARIANT::default();
        if q.GetMetadataByName(&HSTRING::from(name), &raw mut pv).is_ok() {
            let inner = &pv.Anonymous.Anonymous;
            if inner.vt == VT_UI2 {
                return Some(inner.Anonymous.uiVal);
            }
        }
    }
    None
}

/// La carpeta Imágenes del usuario (aunque esté redirigida a `OneDrive`).
pub fn pictures_dir() -> Option<PathBuf> {
    // SAFETY: Shell devuelve una cadena que se copia y se libera con
    // `CoTaskMemFree`, como pide la API.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None).ok()?;
        let s = PCWSTR(p.0).to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_by_extension_and_size() {
        assert!(is_candidate("C:\\f\\Playa.JPG", 3_000_000));
        assert!(is_candidate("C:\\f\\cap.png", 1));
        assert!(is_candidate("C:\\f\\a.webp", MAX_BYTES));
        assert!(!is_candidate("C:\\f\\enorme.jpg", MAX_BYTES + 1));
        assert!(!is_candidate("C:\\f\\vacía.jpg", 0));
        assert!(!is_candidate("C:\\f\\notas.txt", 100));
        assert!(!is_candidate("C:\\f\\vídeo.mp4", 100));
        assert!(!is_candidate("C:\\f\\.jpg", 100));
        assert!(!is_candidate("C:\\f\\raw.cr2", 100));
    }

    #[test]
    fn fits_long_side_and_skips_tiny() {
        assert_eq!(fit(4000, 3000, 768), Some((768, 576)));
        assert_eq!(fit(1080, 1920, 768), Some((432, 768)));
        assert_eq!(fit(500, 300, 768), Some((500, 300)));
        assert_eq!(fit(64, 64, 768), Some((64, 64)));
        assert_eq!(fit(63, 2000, 768), None);
        assert_eq!(fit(32, 32, 768), None);
        // Muy apaisada: el lado corto nunca llega a 0.
        assert_eq!(fit(100_000, 64, 768), Some((768, 1)));
    }

    #[test]
    fn exif_orientation_to_rotation() {
        assert_eq!(transform_for(1), WICBitmapTransformRotate0);
        assert_eq!(transform_for(6), WICBitmapTransformRotate90);
        assert_eq!(transform_for(8), WICBitmapTransformRotate270);
        assert_eq!(transform_for(3), WICBitmapTransformRotate180);
        assert_eq!(transform_for(0), WICBitmapTransformRotate0);
        assert_eq!(transform_for(99), WICBitmapTransformRotate0);
    }

    /// Con WIC de verdad: una imagen hecha aquí, reducida a JPEG.
    #[test]
    fn encodes_a_real_image() {
        let dir = std::env::temp_dir().join("musicrg-ai-image-test");
        let _ = std::fs::create_dir_all(&dir);
        let big = dir.join("big.bmp");
        let tiny = dir.join("tiny.bmp");
        std::fs::write(&big, bmp(1600, 900)).ok();
        std::fs::write(&tiny, bmp(40, 40)).ok();
        let r = jpeg_for_caption(&big.to_string_lossy());
        let Ok(j) = r else { panic!("{r:?}") };
        assert!(j.starts_with(&[0xFF, 0xD8]), "JPEG");
        assert!(j.len() < 200_000);
        assert_eq!(jpeg_for_caption(&tiny.to_string_lossy()), Err(Skip::TooSmall));
        assert_eq!(jpeg_for_caption(&dir.join("no.jpg").to_string_lossy()), Err(Skip::Unreadable));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Un BMP de 24 bits con un degradado.
    fn bmp(w: u32, h: u32) -> Vec<u8> {
        let row = (w * 3).div_ceil(4) * 4;
        let size = 54 + row * h;
        let mut b = Vec::with_capacity(size as usize);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&[0; 24]);
        for y in 0..h {
            for x in 0..w {
                b.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128]);
            }
            b.resize(b.len() + (row - w * 3) as usize, 0);
        }
        b
    }
}
