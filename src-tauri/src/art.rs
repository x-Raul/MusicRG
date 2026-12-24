//! Descarga y decodifica la carátula con lo que ya trae Windows (`URLMon` + WIC):
//! sin crates de HTTP ni de imagen. Corre en un hilo corto, una vez por canción.
//! Las carátulas de otras apps llegan ya como bytes (ver `media.rs`).

use windows::core::{Interface, HSTRING};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::Urlmon::URLOpenBlockingStreamW;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IStream, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::SHCreateMemStream;

/// Solo se descargan imágenes de los servidores de Apple; la URL viene de la
/// página y no queremos que pueda pedir cualquier cosa.
pub fn allowed(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    ["mzstatic.com", "apple.com"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Devuelve `px`×`px` píxeles BGRA premultiplicados.
pub fn fetch(url: &str, px: u32) -> Option<Vec<u8>> {
    if !allowed(url) || px == 0 {
        return None;
    }
    // SAFETY: COM se inicia y se cierra en este mismo hilo, emparejado; los
    // objetos COM que usa `decode` se sueltan antes de `CoUninitialize`.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
        let out = decode(url, px);
        CoUninitialize();
        out
    }
}

/// Igual que `fetch`, pero con la imagen ya en memoria (PNG, JPEG...).
pub fn decode_bytes(bytes: &[u8], px: u32) -> Option<Vec<u8>> {
    if bytes.is_empty() || px == 0 {
        return None;
    }
    // SAFETY: igual que en `fetch`; `SHCreateMemStream` copia `bytes`, así
    // que el stream no depende del préstamo.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
        let out = SHCreateMemStream(Some(bytes)).and_then(|s| decode_stream(&s, px));
        CoUninitialize();
        out
    }
}

/// # Safety
/// COM tiene que estar iniciado en el hilo que llama.
unsafe fn decode(url: &str, px: u32) -> Option<Vec<u8>> {
    let mut stream: Option<IStream> = None;
    URLOpenBlockingStreamW(None, &HSTRING::from(url), &raw mut stream, 0, None).ok()?;
    decode_stream(&stream?, px)
}

/// # Safety
/// COM tiene que estar iniciado en el hilo que llama.
unsafe fn decode_stream(stream: &IStream, px: u32) -> Option<Vec<u8>> {
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let dec = wic.CreateDecoderFromStream(stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    // Recorte cuadrado centrado: las miniaturas de vídeo son 16:9 y se
    // deformarían al escalarlas a un cuadrado.
    let (mut w, mut h) = (0u32, 0u32);
    frame.GetSize(&raw mut w, &raw mut h).ok()?;
    let src: IWICBitmapSource = if w != h && w > 0 && h > 0 {
        let side = w.min(h);
        let rect =
            WICRect { X: ((w - side) / 2) as i32, Y: ((h - side) / 2) as i32, Width: side as i32, Height: side as i32 };
        let clip = wic.CreateBitmapClipper().ok()?;
        clip.Initialize(&frame, &raw const rect).ok()?;
        clip.cast().ok()?
    } else {
        frame.cast().ok()?
    };
    let scaler = wic.CreateBitmapScaler().ok()?;
    scaler.Initialize(&src, px, px, WICBitmapInterpolationModeFant).ok()?;
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(
        &scaler,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )
    .ok()?;
    let mut buf = vec![0u8; (px * px * 4) as usize];
    conv.CopyPixels(std::ptr::null(), px * 4, &mut buf).ok()?;
    Some(buf)
}

/// Dos colores vivos de la carátula (RGB `0xRRGGBB`): el principal y uno de
/// otro tono para el degradado. `None` si es casi gris (blanco y negro,
/// portadas lisas): entonces se usa el acento de Windows.
///
/// Histograma de tonos (24 cubetas de 15°) con cada píxel pesado por lo vivo
/// que es (saturación × brillo), como hace One UI con su color dinámico. Los
/// píxeles casi negros, casi blancos o grises no votan.
pub fn palette(bgra: &[u8]) -> Option<(u32, u32)> {
    const BINS: usize = 24;
    // Por cubeta: peso y suma de r, g, b pesados.
    let mut acc = [[0f32; 4]; BINS];
    let mut total = 0f32;
    for p in bgra.as_chunks::<4>().0 {
        let a = f32::from(p[3]);
        if a < 128.0 {
            continue;
        }
        // Premultiplicado: se deshace para tener el color real.
        let (r, g, b) = (f32::from(p[2]) / a, f32::from(p[1]) / a, f32::from(p[0]) / a);
        let (h, s, v) = hsv(r, g, b);
        if v < 0.18 || s < 0.22 {
            continue;
        }
        let w = s * v * s;
        let i = ((h / 360.0 * BINS as f32) as usize).min(BINS - 1);
        acc[i][0] += w;
        acc[i][1] += r * w;
        acc[i][2] += g * w;
        acc[i][3] += b * w;
        total += w;
    }
    let px = (bgra.len() / 4).max(1) as f32;
    // Menos de un ~3 % de color vivo: la carátula es gris a efectos prácticos.
    if total < px * 0.03 {
        return None;
    }
    // Se suaviza con las cubetas vecinas para que un tono partido en dos no pierda.
    let score = |i: usize| acc[i][0] + f32::midpoint(acc[(i + 1) % BINS][0], acc[(i + BINS - 1) % BINS][0]);
    let best = (0..BINS).max_by(|&a, &b| score(a).total_cmp(&score(b)))?;
    let avg = |i: usize| {
        let c = acc[i];
        rgb(c[1] / c[0], c[2] / c[0], c[3] / c[0])
    };
    let main = avg(best);
    // Segundo color: el mejor tono a 3 cubetas (45°) o más, si tiene algo de peso.
    let far = |i: usize| {
        let d = i.abs_diff(best);
        d.min(BINS - d) >= 3
    };
    let second = (0..BINS)
        .filter(|&i| far(i) && acc[i][0] > acc[best][0] * 0.12)
        .max_by(|&a, &b| acc[a][0].total_cmp(&acc[b][0]))
        .map_or_else(|| shift_hue(main, 28.0), avg);
    Some((main, second))
}

/// Cinco colores para las olas del widget, como el reproductor de One UI 9:
/// hasta cuatro tonos vivos distintos de la carátula (de más a menos
/// presente) y, al final, uno claro para la cuña de debajo. Todos vivos y
/// claros para verse sobre el fondo oscuro de la tarjeta. Vacío si la
/// carátula es casi gris.
pub fn swatches(bgra: &[u8]) -> Vec<u32> {
    const BINS: usize = 24;
    let mut acc = [[0f32; 4]; BINS];
    let mut light = [0f32; 4];
    for p in bgra.as_chunks::<4>().0 {
        let a = f32::from(p[3]);
        if a < 128.0 {
            continue;
        }
        let (r, g, b) = (f32::from(p[2]) / a, f32::from(p[1]) / a, f32::from(p[0]) / a);
        let (h, s, v) = hsv(r, g, b);
        if v > 0.75 && s < 0.25 {
            light = [light[0] + 1.0, light[1] + r, light[2] + g, light[3] + b];
        }
        if v < 0.18 || s < 0.22 {
            continue;
        }
        let w = s * s * v;
        let i = ((h / 360.0 * BINS as f32) as usize).min(BINS - 1);
        acc[i] = [acc[i][0] + w, acc[i][1] + r * w, acc[i][2] + g * w, acc[i][3] + b * w];
    }
    let px = (bgra.len() / 4).max(1) as f32;
    let mut order: Vec<usize> = (0..BINS).collect();
    order.sort_by(|&a, &b| acc[b][0].total_cmp(&acc[a][0]));
    let mut picked: Vec<usize> = Vec::new();
    for i in order {
        if acc[i][0] < px * 0.004 || picked.len() >= 4 {
            break;
        }
        if picked.iter().any(|&j| {
            let d = i.abs_diff(j);
            d.min(BINS - d) < 2
        }) {
            continue;
        }
        picked.push(i);
    }
    if picked.is_empty() {
        return Vec::new();
    }
    let tone = |c: u32| {
        let (r, g, b) = split(c);
        let (h, s, v) = hsv(r, g, b);
        let (r, g, b) = from_hsv(h, s.clamp(0.6, 0.9), v.clamp(0.8, 1.0));
        rgb(r, g, b)
    };
    let mut out: Vec<u32> =
        picked.iter().map(|&i| tone(rgb(acc[i][1] / acc[i][0], acc[i][2] / acc[i][0], acc[i][3] / acc[i][0]))).collect();
    while out.len() < 4 {
        let last = out[out.len() - 1];
        out.push(shift_hue(last, 28.0));
    }
    // La cuña: lo claro de la carátula si lo hay; si no, el tono principal muy claro.
    let cream = if light[0] > px * 0.02 {
        let (r, g, b) = (light[1] / light[0], light[2] / light[0], light[3] / light[0]);
        let (h, s, _) = hsv(r, g, b);
        let (r, g, b) = from_hsv(h, s.min(0.3), 0.95);
        rgb(r, g, b)
    } else {
        let (r, g, b) = split(out[0]);
        let (h, _, _) = hsv(r, g, b);
        let (r, g, b) = from_hsv(h, 0.25, 0.97);
        rgb(r, g, b)
    };
    out.push(cream);
    out
}

fn hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d <= f32::EPSILON {
        0.0
    } else if (max - r).abs() <= f32::EPSILON {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if (max - g).abs() <= f32::EPSILON {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max > 0.0 { d / max } else { 0.0 }, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match (h.rem_euclid(360.0) / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    (r + m, g + m, b + m)
}

fn rgb(r: f32, g: f32, b: f32) -> u32 {
    let q = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u32;
    q(r) << 16 | q(g) << 8 | q(b)
}

fn split(c: u32) -> (f32, f32, f32) {
    let f = |s: u32| ((c >> s) & 0xff) as f32 / 255.0;
    (f(16), f(8), f(0))
}

fn shift_hue(c: u32, deg: f32) -> u32 {
    let (r, g, b) = split(c);
    let (h, s, v) = hsv(r, g, b);
    let (r, g, b) = from_hsv(h + deg, s, v);
    rgb(r, g, b)
}

/// Ajusta un color de la carátula para que se lea sobre la barra de tareas:
/// sobre fondo oscuro, claro y vivo; sobre fondo claro, más oscuro.
pub fn readable(c: u32, light_bg: bool) -> u32 {
    let (r, g, b) = split(c);
    let (h, s, v) = hsv(r, g, b);
    let (s, v) = if light_bg { (s.max(0.55), v.clamp(0.35, 0.62)) } else { (s.clamp(0.35, 0.8), v.max(0.88)) };
    let (r, g, b) = from_hsv(h, s, v);
    rgb(r, g, b)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod palette_tests {
    use super::{palette, readable, split};

    fn img(colors: &[(u32, usize)]) -> Vec<u8> {
        let mut v = Vec::new();
        for &(c, n) in colors {
            for _ in 0..n {
                v.extend_from_slice(&[(c & 0xff) as u8, (c >> 8 & 0xff) as u8, (c >> 16 & 0xff) as u8, 255]);
            }
        }
        v
    }

    #[test]
    fn gray_art_has_no_palette() {
        assert_eq!(palette(&img(&[(0x10_1010, 500), (0xee_eeee, 500), (0x80_8080, 500)])), None);
    }

    #[test]
    fn picks_the_vivid_colour_over_the_large_dull_area() {
        // Mucho negro y gris, una mancha roja: manda el rojo.
        let (main, second) = palette(&img(&[(0x05_0505, 800), (0x70_7070, 600), (0xe0_2020, 200)])).unwrap();
        let (r, g, b) = split(main);
        assert!(r > 0.8 && g < 0.25 && b < 0.25, "{main:06x}");
        assert_ne!(main, second);
    }

    #[test]
    fn second_colour_is_another_hue_when_there_is_one() {
        let (main, second) = palette(&img(&[(0x20_40e0, 600), (0xf0_c020, 300)])).unwrap();
        let (_, _, b) = split(main);
        let (r, g, _) = split(second);
        assert!(b > 0.8 && r > 0.8 && g > 0.6, "{main:06x} {second:06x}");
    }

    #[test]
    fn five_swatches_with_a_light_one_last() {
        let sw = super::swatches(&img(&[(0x10_1010, 300), (0xe0_3020, 300), (0x20_60e0, 200), (0xf0_f0e8, 200)]));
        assert_eq!(sw.len(), 5);
        let (r, g, b) = split(sw[4]);
        assert!(r.min(g).min(b) > 0.7, "{:06x}", sw[4]);
        assert_eq!(super::swatches(&img(&[(0x80_8080, 400)])), Vec::<u32>::new());
    }

    #[test]
    fn readable_lightens_on_dark_and_darkens_on_light() {
        let navy = 0x10_1850;
        let (r, g, b) = split(readable(navy, false));
        assert!(r.max(g).max(b) > 0.85);
        let (r, g, b) = split(readable(0xff_f080, true));
        assert!(r.max(g).max(b) < 0.65);
    }
}

#[cfg(test)]
mod tests {
    use super::allowed;

    #[test]
    fn only_apple_hosts() {
        assert!(allowed("https://is1-ssl.mzstatic.com/image/thumb/a/96x96bb.jpg"));
        assert!(allowed("https://music.apple.com/x.jpg"));
        assert!(!allowed("http://is1-ssl.mzstatic.com/a.jpg"));
        assert!(!allowed("https://evil.com/mzstatic.com/a.jpg"));
        assert!(!allowed("https://mzstatic.com.evil.com/a.jpg"));
        assert!(!allowed("file:///C:/x.jpg"));
    }
}

#[cfg(test)]
mod net_tests {
    #[test]
    #[ignore = "descarga una imagen real de internet"]
    fn decodes_real_artwork() {
        let url = "https://is1-ssl.mzstatic.com/image/thumb/Music125/v4/7e/0e/1b/7e0e1b4a-0f0e-4d2b-8f46-2c1c8bfbd0cf/source/96x96bb.jpg";
        let px = super::fetch(url, 48);
        eprintln!("got {:?}", px.as_ref().map(Vec::len));
    }
}
