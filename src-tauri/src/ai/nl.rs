//! Lenguaje natural → filtros: "el pdf de la factura de la luz de marzo" →
//! términos `factura luz`, extensión `pdf`, fechas de marzo.
//!
//! Las fechas y los tipos los sacan siempre estas reglas, que no se
//! equivocan ni se inventan nada. El modelo generativo (si está) solo
//! aporta términos y sinónimos ("luz" → "electricidad", "iberdrola"),
//! que es lo que hace bien. En las pruebas, un 4B se inventaba el mes
//! cuando la frase no lo decía, y adivinaba extensiones que dejaban fuera
//! lo bueno ("lo del gym" → docx/xlsx, y eran unas notas .txt).

/// Lo que se entendió de la frase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    /// Palabras que importan, sin acentos y en minúsculas.
    pub terms: Vec<String>,
    /// Extensiones aceptadas (vacío: cualquiera).
    pub exts: Vec<String>,
    /// Rango de fechas de modificación, en segundos desde 1970.
    pub after: Option<u64>,
    pub before: Option<u64>,
    /// Se dijo una fecha o un tipo: la frase es "natural", no un nombre.
    pub structured: bool,
}

/// Fecha local de hoy: (año, mes 1-12, día).
pub type Today = (i32, u32, u32);

const STOP: &[&str] = &[
    "el", "la", "los", "las", "lo", "un", "una", "unos", "unas", "de", "del", "al", "a", "en", "y", "o", "que", "con", "para",
    "por", "sobre", "mi", "mis", "tu", "tus", "su", "sus", "este", "esta", "ese", "esa", "aquel", "aquella", "donde", "cual",
    "archivo", "archivos", "fichero", "ficheros", "busca", "buscar", "encuentra", "quiero", "dame", "the", "of", "my", "file",
    "files", "from", "in", "and", "año", "ano", "mes", "semana", "dia", "pasado", "pasada", "hoy", "ayer", "anteayer",
];

const MONTHS: [&[&str]; 12] = [
    &["enero", "january", "jan"],
    &["febrero", "february", "feb"],
    &["marzo", "march", "mar"],
    &["abril", "april", "apr"],
    &["mayo", "may"],
    &["junio", "june", "jun"],
    &["julio", "july", "jul"],
    &["agosto", "august", "aug"],
    &["septiembre", "setiembre", "september", "sep", "sept"],
    &["octubre", "october", "oct"],
    &["noviembre", "november", "nov"],
    &["diciembre", "december", "dec"],
];

/// Palabras que dicen el tipo de archivo.
const KINDS: &[(&[&str], &[&str])] = &[
    (&["pdf", "pdfs"], &["pdf"]),
    (&["excel", "hoja", "hojas", "spreadsheet", "xlsx", "xls"], &["xlsx", "xls", "xlsm", "csv", "ods"]),
    (&["csv"], &["csv"]),
    (&["word", "docx", "doc"], &["docx", "doc", "odt", "rtf"]),
    (&["documento", "documentos", "document"], &["pdf", "docx", "doc", "odt", "txt", "md", "rtf"]),
    (&["texto", "txt", "notas", "nota"], &["txt", "md"]),
    (&["foto", "fotos", "imagen", "imagenes", "photo", "photos", "image", "captura", "capturas", "screenshot", "png", "jpg", "jpeg"], &["jpg", "jpeg", "png", "heic", "webp", "gif", "bmp", "raw", "dng"]),
    (&["video", "videos", "pelicula", "peliculas", "clip", "clips", "mp4", "mkv"], &["mp4", "mkv", "mov", "avi", "webm", "m4v"]),
    (&["cancion", "canciones", "musica", "audio", "audios", "song", "mp3", "flac"], &["mp3", "flac", "m4a", "wav", "ogg", "opus", "aac"]),
    (&["presentacion", "presentaciones", "powerpoint", "diapositivas", "pptx"], &["pptx", "ppt", "odp", "key"]),
    (&["zip", "comprimido", "rar", "7z"], &["zip", "rar", "7z", "tar", "gz"]),
    (&["programa", "app", "aplicacion", "exe", "instalador"], &["exe", "lnk", "msi"]),
];

/// Minúsculas y sin acentos.
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            c => c,
        })
        .collect()
}

pub fn parse(text: &str, today: Today) -> Filters {
    let t = fold(text);
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let mut f = Filters::default();
    let (y, m, d) = today;

    // Año suelto ("2025") y mes ("marzo").
    let year = words.iter().filter_map(|w| w.parse::<i32>().ok()).find(|n| (1990..=y + 1).contains(n));
    let month = words.iter().enumerate().find_map(|(i, w)| {
        let k = MONTHS.iter().position(|names| names.contains(w))?;
        // "mar", "may"... sueltos son ambiguos en inglés; solo cuentan los
        // nombres en español o si van con "de"/"in".
        let long = MONTHS[k][0] == *w || w.len() > 4;
        let prev = i.checked_sub(1).map(|j| words[j]);
        (long || matches!(prev, Some("de" | "in"))).then_some(k as u32 + 1)
    });
    let has = |a: &str, b: &str| words.windows(2).any(|p| p[0] == a && p[1] == b);
    let day = |yy: i32, mm: u32, dd: u32| days_from_civil(yy, mm, dd) * 86_400;
    let today_start = day(y, m, d);
    let range = if let Some(mo) = month {
        // El último marzo que ya empezó (o el del año que se dijo).
        let yy = year.unwrap_or(if mo <= m { y } else { y - 1 });
        let (ny, nm) = if mo == 12 { (yy + 1, 1) } else { (yy, mo + 1) };
        Some((day(yy, mo, 1), day(ny, nm, 1)))
    } else if let Some(yy) = year {
        Some((day(yy, 1, 1), day(yy + 1, 1, 1)))
    } else if words.contains(&"hoy") || words.contains(&"today") {
        Some((today_start, today_start + 86_400))
    } else if words.contains(&"anteayer") {
        Some((today_start - 2 * 86_400, today_start - 86_400))
    } else if words.contains(&"ayer") || words.contains(&"yesterday") {
        Some((today_start - 86_400, today_start))
    } else if has("semana", "pasada") || has("last", "week") {
        Some((today_start - 14 * 86_400, today_start - 7 * 86_400 + 86_400))
    } else if has("esta", "semana") || has("this", "week") {
        Some((today_start - 7 * 86_400, today_start + 86_400))
    } else if has("mes", "pasado") || has("last", "month") {
        let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
        Some((day(py, pm, 1), day(y, m, 1)))
    } else if has("este", "mes") || has("this", "month") {
        Some((day(y, m, 1), today_start + 86_400))
    } else if has("año", "pasado") || has("ano", "pasado") || has("last", "year") {
        Some((day(y - 1, 1, 1), day(y, 1, 1)))
    } else if has("este", "año") || has("este", "ano") || has("this", "year") {
        Some((day(y, 1, 1), today_start + 86_400))
    } else {
        None
    };
    if let Some((a, b)) = range {
        f.after = Some(a.max(0) as u64);
        f.before = Some(b.max(0) as u64);
        f.structured = true;
    }

    for w in &words {
        if let Some((_, exts)) = KINDS.iter().find(|(names, _)| names.contains(w)) {
            for e in *exts {
                if !f.exts.iter().any(|x| x == e) {
                    f.exts.push((*e).to_string());
                }
            }
            f.structured = true;
            continue;
        }
        let is_month = month.is_some() && MONTHS.iter().any(|n| n.contains(w));
        let is_year = year.is_some_and(|yy| w.parse::<i32>().ok() == Some(yy));
        if STOP.contains(w) || is_month || is_year || w.len() < 2 {
            continue;
        }
        if !f.terms.iter().any(|x| x == w) {
            f.terms.push((*w).to_string());
        }
    }
    f
}

/// Días desde 1970-01-01 (algoritmo de Howard Hinnant).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(if m <= 2 { y - 1 } else { y });
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Hoy, en hora local.
pub fn today() -> Today {
    // SAFETY: solo rellena la estructura que devuelve.
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (i32::from(st.wYear), u32::from(st.wMonth), u32::from(st.wDay))
}

/// Mezcla lo que dijo el modelo (términos y sinónimos) con las reglas.
pub fn merge_model(f: &mut Filters, terms: &[String]) {
    for t in terms {
        for w in fold(t).split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() >= 2 && !STOP.contains(w)) {
            if !f.terms.iter().any(|x| x == w) && f.terms.len() < 12 {
                f.terms.push(w.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: Today = (2026, 12, 20);

    fn date(s: u64) -> String {
        // Inversa de `days_from_civil`, solo para leer los tests.
        let z = (s / 86_400) as i64 + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!("{y}-{m:02}-{d:02}")
    }

    fn range(f: &Filters) -> (String, String) {
        (f.after.map_or_default(date), f.before.map_or_default(date))
    }

    #[test]
    fn electricity_bill_of_march() {
        let f = parse("el pdf de la factura de la luz de marzo", TODAY);
        assert_eq!(f.terms, ["factura", "luz"]);
        assert_eq!(f.exts, ["pdf"]);
        assert_eq!(range(&f), ("2026-03-01".into(), "2026-04-01".into()));
        assert!(f.structured);
    }

    #[test]
    fn month_after_today_is_last_year() {
        let f = parse("fotos de la boda de diciembre", (2026, 11, 2));
        assert_eq!(range(&f), ("2025-12-01".into(), "2026-01-01".into()));
        assert!(f.exts.contains(&"jpg".to_string()));
        assert_eq!(f.terms, ["boda"]);
    }

    #[test]
    fn relative_dates() {
        assert_eq!(range(&parse("capturas de ayer", TODAY)), ("2026-12-19".into(), "2026-12-20".into()));
        assert_eq!(range(&parse("el excel del mes pasado", TODAY)), ("2026-11-01".into(), "2026-12-01".into()));
        assert_eq!(range(&parse("cumple de mi hermana del año pasado", TODAY)), ("2025-01-01".into(), "2026-01-01".into()));
        assert_eq!(range(&parse("contrato 2024", TODAY)), ("2024-01-01".into(), "2025-01-01".into()));
        assert_eq!(range(&parse("factura de enero de 2025", TODAY)), ("2025-01-01".into(), "2025-02-01".into()));
    }

    #[test]
    fn plain_names_stay_plain() {
        let f = parse("main.rs", TODAY);
        assert_eq!(f.terms, ["main", "rs"]);
        assert!(!f.structured && f.after.is_none());
        // "mar" suelto no es marzo.
        assert!(parse("mar mediterraneo", TODAY).after.is_none());
    }

    #[test]
    fn model_terms_are_merged_safely() {
        let mut f = parse("el pdf de la factura de la luz", TODAY);
        merge_model(&mut f, &["electricidad".into(), "Iberdrola".into(), "la luz".into()]);
        assert_eq!(f.terms, ["factura", "luz", "electricidad", "iberdrola"]);
        assert_eq!(f.exts, ["pdf"]);
    }
}
