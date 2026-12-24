//! El índice: todos los nombres de archivo y carpeta de los discos, en
//! memoria y compactos, como Everything.
//!
//! Cada entrada es un nombre (no una ruta) y el número de su carpeta padre:
//! la ruta se reconstruye subiendo por los padres solo para los pocos
//! resultados que se enseñan.
//!
//! Para que quepa en poco:
//! - Cada nombre distinto se guarda una sola vez (`README.md`, `index.js`...
//!   se repiten miles de veces) y las entradas van ordenadas por nombre, así
//!   que de un nombre se pasa a sus entradas con `first[nombre]..first[nombre+1]`.
//! - Los nombres se guardan solo en minúsculas (`fold`), seguidos y
//!   separados por `\0`; dónde iban las mayúsculas va aparte (`caps`), en
//!   uno o dos bytes por nombre.
//!
//! Buscar es pasar `memchr::memmem` (SIMD) sobre `fold` de una sola vez, en
//! varios hilos: unos milisegundos para millones de nombres.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use memchr::memmem;

/// Sin padre (raíz de un disco).
pub const NONE: u32 = u32::MAX;
/// Bit de `meta`: es una carpeta. El resto son los minutos desde 2000 de la
/// última escritura.
const DIR: u32 = 1 << 31;

/// Lo que va juntando el recorrido de los discos, tal cual llega. `finish`
/// lo convierte en un `Index`.
pub struct Raw {
    text: Vec<u8>,
    start: Vec<u32>,
    parent: Vec<u32>,
    meta: Vec<u32>,
}

impl Raw {
    pub fn new() -> Self {
        Self { text: Vec::new(), start: Vec::new(), parent: Vec::new(), meta: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.start.len()
    }

    /// Añade una entrada y devuelve su número (provisional: `finish` los cambia).
    pub fn push(&mut self, name: &str, parent: u32, dir: bool, minutes: u32) -> u32 {
        let id = self.start.len() as u32;
        self.start.push(self.text.len() as u32);
        self.text.extend_from_slice(name.as_bytes());
        self.parent.push(parent);
        self.meta.push((minutes & !DIR) | if dir { DIR } else { 0 });
        id
    }

    fn name(&self, i: usize) -> &[u8] {
        let end = self.start.get(i + 1).map_or(self.text.len(), |&s| s as usize);
        &self.text[self.start[i] as usize..end]
    }

    /// Ordena las entradas por nombre, junta los repetidos y renumera los padres.
    pub fn finish(self) -> Index {
        let n = self.len();
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_unstable_by(|&a, &b| self.name(a as usize).cmp(self.name(b as usize)));
        let mut new_id = vec![0u32; n];
        for (pos, &old) in order.iter().enumerate() {
            new_id[old as usize] = pos as u32;
        }
        let mut ix = Index::default();
        ix.fold.push(0);
        let mut prev: Option<&[u8]> = None;
        for (pos, &old) in order.iter().enumerate() {
            let name = self.name(old as usize);
            if prev != Some(name) {
                ix.add_name(std::str::from_utf8(name).unwrap_or("?"));
                ix.first.push(pos as u32);
                prev = Some(name);
            }
            let p = self.parent[old as usize];
            ix.parent.push(if p == NONE { NONE } else { new_id[p as usize] });
            ix.meta.push(self.meta[old as usize]);
        }
        ix.first.push(n as u32);
        ix.caps_start.push(ix.caps.len() as u32);
        ix
    }
}

#[derive(Default)]
pub struct Index {
    /// `\0nombre\0nombre\0...\0`: los nombres distintos, en minúsculas.
    fold: Vec<u8>,
    /// Dónde empieza cada nombre en `fold`.
    name_start: Vec<u32>,
    /// Por nombre, cómo volver a las mayúsculas (ver `add_name`).
    caps: Vec<u8>,
    caps_start: Vec<u32>,
    /// Por nombre, su primera entrada (las entradas van ordenadas por
    /// nombre); con uno más al final.
    first: Vec<u32>,
    /// Por entrada.
    parent: Vec<u32>,
    meta: Vec<u32>,
}

impl Index {
    pub fn len(&self) -> usize {
        self.parent.len()
    }

    /// Bytes que ocupa en memoria (aprox.).
    pub fn bytes(&self) -> usize {
        self.fold.len() + self.caps.len() + 4 * (self.name_start.len() + self.caps_start.len() + self.first.len() + 2 * self.len())
    }

    /// Guarda un nombre: en minúsculas en `fold` y, en `caps`, las posiciones
    /// (en bytes, como diferencias en LEB128) de los caracteres que eran
    /// mayúsculas. Si al volver no saliera idéntico (casos raros de Unicode),
    /// se guarda el original entero tras un byte 0xFF.
    fn add_name(&mut self, name: &str) {
        self.name_start.push(self.fold.len() as u32);
        self.caps_start.push(self.caps.len() as u32);
        let at = self.fold.len();
        fold_into(&mut self.fold, name);
        let low = &self.fold[at..];
        let mut code = Vec::new();
        let mut last = 0usize;
        for ((i, c), l) in name.char_indices().zip(std::str::from_utf8(low).unwrap_or("").chars()) {
            if c != l {
                let mut d = i - last;
                last = i;
                loop {
                    let b = (d & 0x7f) as u8;
                    d >>= 7;
                    if d == 0 {
                        code.push(b);
                        break;
                    }
                    code.push(b | 0x80);
                }
            }
        }
        if restore(low, &code).as_deref() == Some(name) {
            self.caps.extend_from_slice(&code);
        } else {
            self.caps.push(0xff);
            self.caps.extend_from_slice(name.as_bytes());
        }
        self.fold.push(0);
    }

    fn names(&self) -> usize {
        self.name_start.len()
    }

    fn name_end(&self, u: usize) -> usize {
        self.name_start.get(u + 1).map_or(self.fold.len() - 1, |&s| s as usize - 1)
    }

    fn fold_name(&self, u: usize) -> &[u8] {
        &self.fold[self.name_start[u] as usize..self.name_end(u)]
    }

    fn orig_name(&self, u: usize) -> String {
        let code = &self.caps[self.caps_start[u] as usize..self.caps_start[u + 1] as usize];
        if code.first() == Some(&0xff) {
            return String::from_utf8_lossy(&code[1..]).into_owned();
        }
        restore(self.fold_name(u), code).unwrap_or_default()
    }

    /// El nombre de una entrada.
    fn name_of(&self, e: usize) -> usize {
        self.first.partition_point(|&f| f as usize <= e) - 1
    }

    /// Ruta completa (`C:\carpeta\nombre`), original o en minúsculas.
    fn path(&self, e: usize, folded: bool) -> String {
        let mut parts = Vec::with_capacity(12);
        let mut cur = e as u32;
        while cur != NONE && parts.len() < 256 {
            parts.push(self.name_of(cur as usize));
            cur = self.parent[cur as usize];
        }
        let mut out = String::with_capacity(parts.len() * 16);
        for (k, &u) in parts.iter().rev().enumerate() {
            if k > 0 {
                out.push('\\');
            }
            if folded {
                out.push_str(std::str::from_utf8(self.fold_name(u)).unwrap_or(""));
            } else {
                out.push_str(&self.orig_name(u));
            }
        }
        if parts.len() == 1 {
            out.push('\\'); // "C:" a secas es "la carpeta actual de C:"
        }
        out
    }

    // -- Caché en disco ------------------------------------------------------

    const MAGIC: &'static [u8; 8] = b"RGIDX\x00\x00\x02";

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bytes() + 64);
        out.extend_from_slice(Self::MAGIC);
        let u32s = [&self.name_start, &self.caps_start, &self.first, &self.parent, &self.meta];
        for v in u32s {
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(&(self.fold.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.caps.len() as u32).to_le_bytes());
        for v in u32s {
            for x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        out.extend_from_slice(&self.fold);
        out.extend_from_slice(&self.caps);
        out
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.get(..8)? != Self::MAGIC {
            return None;
        }
        let rd = |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize);
        let lens: Vec<usize> = (0..7).map(|k| rd(8 + k * 4)).collect::<Option<_>>()?;
        let mut at = 8 + 7 * 4;
        let mut arr = |n: usize| -> Option<Vec<u32>> {
            let s = b.get(at..at + n * 4)?;
            at += n * 4;
            Some(s.as_chunks::<4>().0.iter().map(|s| u32::from_le_bytes(*s)).collect())
        };
        let name_start = arr(lens[0])?;
        let caps_start = arr(lens[1])?;
        let first = arr(lens[2])?;
        let parent = arr(lens[3])?;
        let meta = arr(lens[4])?;
        let fold = b.get(at..at + lens[5])?.to_vec();
        let caps = b.get(at + lens[5]..at + lens[5] + lens[6])?.to_vec();
        let ix = Self { fold, name_start, caps, caps_start, first, parent, meta };
        // Que nada apunte fuera: una caché rota no debe tumbar la app.
        let names = ix.name_start.len();
        let n = ix.parent.len();
        let ok = ix.caps_start.len() == names + 1
            && ix.first.len() == names + 1
            && ix.meta.len() == n
            && ix.first.last() == Some(&(n as u32))
            && ix.first.windows(2).all(|w| w[0] <= w[1])
            && ix.name_start.windows(2).all(|w| w[0] < w[1])
            && ix.name_start.last().is_none_or(|&s| (s as usize) < ix.fold.len())
            && ix.caps_start.windows(2).all(|w| w[0] <= w[1])
            && ix.caps_start.last().is_some_and(|&s| s as usize == ix.caps.len())
            && ix.parent.iter().all(|&p| p == NONE || (p as usize) < n)
            && ix.fold.first() == Some(&0)
            && ix.fold.last() == Some(&0)
            && std::str::from_utf8(&ix.fold).is_ok();
        ok.then_some(ix)
    }
}

/// Vuelve a poner las mayúsculas en `low` según las posiciones de `code`.
fn restore(low: &[u8], code: &[u8]) -> Option<String> {
    let mut s = std::str::from_utf8(low).ok()?.to_string();
    let (mut pos, mut d, mut shift) = (0usize, 0usize, 0u32);
    for &b in code {
        d |= usize::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 != 0 {
            continue;
        }
        pos += d;
        let c = s.get(pos..)?.chars().next()?;
        let mut up = c.to_uppercase();
        let u = match (up.next(), up.next()) {
            (Some(u), None) if u.len_utf8() == c.len_utf8() => u,
            _ => return None,
        };
        s.replace_range(pos..pos + c.len_utf8(), u.encode_utf8(&mut [0; 4]));
        (d, shift) = (0, 0);
    }
    Some(s)
}

/// Minúsculas sin cambiar la longitud en bytes: ASCII siempre; el resto,
/// solo si su minúscula ocupa lo mismo (Á→á, Ñ→ñ...).
pub fn fold_into(out: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        out.extend(s.bytes().map(|c| c.to_ascii_lowercase()));
        return;
    }
    let mut buf = [0u8; 4];
    for c in s.chars() {
        let mut low = c.to_lowercase();
        let l = match (low.next(), low.next()) {
            (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
            _ => c,
        };
        out.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
    }
}

pub fn fold(s: &str) -> String {
    let mut v = Vec::with_capacity(s.len());
    fold_into(&mut v, s);
    String::from_utf8(v).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Búsqueda

/// Extensiones (en minúsculas) que son imagen y vídeo: tienen miniatura y
/// son lo que deja pasar el filtro `img:`/`vid:`.
pub const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif", "ico", "svg", "raw", "cr2", "nef", "arw",
    "dng",
];
pub const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "webm", "avi"];

/// Filtro por tipo que se escribe delante de la consulta.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Media {
    Images,
    Videos,
}

impl Media {
    pub fn exts(self) -> &'static [&'static str] {
        match self {
            Self::Images => IMAGE_EXTS,
            Self::Videos => VIDEO_EXTS,
        }
    }

    /// El prefijo con que se escribe (el que ponen Ctrl+I y el chip).
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Images => "img:",
            Self::Videos => "vid:",
        }
    }
}

/// `img: playa` → (imágenes, `playa`). Sin prefijo, (ninguno, todo).
/// Prefijos: `img:`, `foto:`, `image:` (imágenes) y `vid:`, `video:` (vídeo),
/// sin importar mayúsculas ni los espacios de delante.
pub fn media_prefix(text: &str) -> (Option<Media>, &str) {
    const PREFIXES: &[(&str, Media)] =
        &[("img:", Media::Images), ("foto:", Media::Images), ("image:", Media::Images), ("vid:", Media::Videos), ("video:", Media::Videos)];
    let t = text.trim_start();
    for (p, m) in PREFIXES {
        if t.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)) {
            return (Some(*m), t[p.len()..].trim_start());
        }
    }
    (None, text)
}

/// ¿La extensión del nombre (ya en minúsculas) es una de `exts`?
fn ext_in(name: &[u8], exts: &[&str]) -> bool {
    let Some(d) = name.iter().rposition(|&c| c == b'.').filter(|&d| d > 0) else { return false };
    let e = &name[d + 1..];
    exts.iter().any(|x| x.as_bytes() == e)
}

/// Lo que se escribió, ya troceado: cada término tiene que aparecer en el
/// nombre; los que llevan `\` o `/`, en la ruta completa.
pub struct Query {
    pub names: Vec<String>,
    pub paths: Vec<String>,
    /// Solo archivos con estas extensiones (vacío: cualquiera).
    pub exts: &'static [&'static str],
    /// No se escribió nada más que el filtro: vale cualquier nombre.
    pub any: bool,
}

impl Query {
    /// Con filtro de tipo. Sin términos, todos los de ese tipo (los
    /// recientes y de las carpetas del usuario, primero).
    pub fn media(text: &str, media: Media) -> Self {
        let mut q = Self::parse(text).unwrap_or(Self { names: vec![".".into()], paths: Vec::new(), exts: &[], any: true });
        q.exts = media.exts();
        q
    }

    pub fn parse(text: &str) -> Option<Self> {
        let mut names = Vec::new();
        let mut paths = Vec::new();
        for t in fold(text).split_whitespace() {
            if t.contains(['\\', '/']) {
                let t = t.replace('/', "\\");
                // La última parte (`docs\informe` → `informe`) también debe
                // estar en el nombre: así sigue habiendo algo que buscar rápido.
                if let Some(last) = t.rsplit('\\').next().filter(|s| !s.is_empty()) {
                    names.push(last.to_string());
                }
                paths.push(t);
            } else {
                names.push(t.to_string());
            }
        }
        if names.is_empty() {
            return None;
        }
        // El más largo primero: es el que menos aciertos da al recorrer todo.
        names.sort_by_key(|t| Reverse(t.len()));
        Some(Self { names, paths, exts: &[], any: false })
    }
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub path: String,
    /// Dónde empieza el nombre dentro de `path` (bytes).
    pub name_at: usize,
    /// Dónde cae el primer término dentro del nombre (bytes) y su largo.
    pub mark: (usize, usize),
    pub dir: bool,
    pub score: i32,
}

/// Una entrada que no está en el índice (llegó por el vigilante después del
/// último recorrido).
pub struct Extra {
    pub path: String,
    pub fold: String,
    pub dir: bool,
    pub minutes: u32,
}

/// Cuántos candidatos pasan a la segunda criba (la que mira la ruta).
const SHORTLIST: usize = 400;

impl Index {
    /// Los `limit` mejores resultados. `now` en minutos desde 2000.
    pub fn search(&self, q: &Query, extra: &[Extra], now: u32, limit: usize) -> Vec<Hit> {
        let first = q.names[0].as_bytes();
        let rest: Vec<memmem::Finder<'_>> = q.names[1..].iter().map(|t| memmem::Finder::new(t.as_bytes())).collect();
        let finder = memmem::Finder::new(first);
        let filt = !q.exts.is_empty();
        let mark_len = if q.any { 0 } else { first.len() };

        // 1. Recorrido de todos los nombres, por trozos en paralelo. Cada
        //    hilo se queda con sus `SHORTLIST` mejores por la nota del nombre.
        let threads = if self.fold.len() > 4 << 20 {
            std::thread::available_parallelism().map_or(4, std::num::NonZero::get).clamp(2, 8)
        } else {
            1
        };
        let chunk = self.fold.len().div_ceil(threads);
        let mut cuts = vec![0usize];
        for k in 1..threads {
            let mut c = (k * chunk).min(self.fold.len());
            while c < self.fold.len() && self.fold[c] != 0 {
                c += 1;
            }
            cuts.push(c);
        }
        cuts.push(self.fold.len());
        cuts.dedup();

        let scan = |from: usize, to: usize| -> Vec<(i32, u32)> {
            let mut top: BinaryHeap<Reverse<(i32, u32)>> = BinaryHeap::with_capacity(SHORTLIST + 1);
            if self.names() == 0 {
                return Vec::new();
            }
            let hay = &self.fold[..to];
            let mut at = from;
            while at < to {
                let Some(p) = finder.find(&hay[at..]) else { break };
                let pos = at + p;
                let u = self.name_start.partition_point(|&s| s as usize <= pos) - 1;
                let name = self.fold_name(u);
                at = self.name_end(u) + 1;
                if !rest.iter().all(|f| f.find(name).is_some()) || (filt && !ext_in(name, q.exts)) {
                    continue;
                }
                let base = name_score(name, pos - self.name_start[u] as usize, first.len());
                for e in self.first[u]..self.first[u + 1] {
                    if filt && self.meta[e as usize] & DIR != 0 {
                        continue;
                    }
                    let s = base + meta_score(name, self.meta[e as usize], now);
                    if top.len() < SHORTLIST {
                        top.push(Reverse((s, e)));
                    } else if top.peek().is_some_and(|Reverse((w, _))| s > *w) {
                        top.pop();
                        top.push(Reverse((s, e)));
                    }
                }
            }
            top.into_iter().map(|Reverse(x)| x).collect()
        };
        let mut short: Vec<(i32, u32)> = if cuts.len() > 2 {
            std::thread::scope(|sc| {
                let hs: Vec<_> = cuts.windows(2).map(|w| sc.spawn(move || scan(w[0], w[1]))).collect();
                hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
            })
        } else {
            scan(0, self.fold.len())
        };
        short.sort_unstable_by_key(|&(s, _)| Reverse(s));
        short.truncate(SHORTLIST);

        // 2. Para los candidatos, la ruta: términos con `\` y nota por sitio.
        let mut hits = Vec::with_capacity(short.len() + extra.len());
        for (s, e) in short {
            let e = e as usize;
            let fpath = self.path(e, true);
            if !q.paths.iter().all(|t| fpath.contains(t.as_str())) {
                continue;
            }
            let name = self.fold_name(self.name_of(e));
            let mark = if q.any { 0 } else { memmem::find(name, first).unwrap_or(0) };
            let path = self.path(e, false);
            hits.push(Hit {
                name_at: path.len().saturating_sub(name.len()),
                path,
                mark: (mark, mark_len),
                dir: self.meta[e] & DIR != 0,
                score: s + path_score(&fpath),
            });
        }
        // Lo que llegó después del recorrido.
        extra_hits(q, extra, now, &mut hits);
        hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.len().cmp(&b.path.len())));
        hits.dedup_by(|a, b| a.path == b.path);
        hits.truncate(limit);
        hits
    }
}

/// Lo que llegó por el vigilante después del último recorrido.
fn extra_hits(q: &Query, extra: &[Extra], now: u32, hits: &mut Vec<Hit>) {
    if extra.is_empty() {
        return;
    }
    let first = q.names[0].as_bytes();
    let rest: Vec<memmem::Finder<'_>> = q.names[1..].iter().map(|t| memmem::Finder::new(t.as_bytes())).collect();
    let filt = !q.exts.is_empty();
    let mark_len = if q.any { 0 } else { first.len() };
    for x in extra {
        let name_at = x.fold.rfind('\\').map_or(0, |i| i + 1);
        let name = &x.fold.as_bytes()[name_at..];
        let Some(mark) = memmem::find(name, first) else { continue };
        if !rest.iter().all(|f| f.find(name).is_some())
            || !q.paths.iter().all(|t| x.fold.contains(t.as_str()))
            || (filt && (x.dir || !ext_in(name, q.exts)))
        {
            continue;
        }
        let meta = x.minutes | if x.dir { DIR } else { 0 };
        hits.push(Hit {
            path: x.path.clone(),
            name_at,
            mark: (if q.any { 0 } else { mark }, mark_len),
            dir: x.dir,
            score: name_score(name, mark, first.len()) + meta_score(name, meta, now) + path_score(&x.fold),
        });
    }
}

/// Nota por el nombre: coincide entero, empieza igual, empieza una palabra;
/// más corto es mejor.
fn name_score(name: &[u8], pos: usize, len: usize) -> i32 {
    let stem = name.iter().rposition(|&c| c == b'.').filter(|&d| d > 0).unwrap_or(name.len());
    let mut s = 0;
    if pos == 0 {
        s += 400;
        // Con una sola letra, "se llama exactamente así" no dice nada.
        let exact = i32::from(len > 1);
        if name.len() == len {
            s += 600 * exact;
        } else if stem == len {
            s += 350 * exact;
        }
    } else if matches!(name[pos - 1], b' ' | b'-' | b'_' | b'.' | b'(' | b'[') {
        s += 220;
    } else if name[pos].is_ascii_alphanumeric() && name[pos - 1].is_ascii_digit() {
        s += 80;
    }
    s - name.len().min(80) as i32 * 2
}

/// Programas y carpetas suben; lo reciente sube.
fn meta_score(name: &[u8], meta: u32, now: u32) -> i32 {
    let stem = name.iter().rposition(|&c| c == b'.').filter(|&d| d > 0).unwrap_or(name.len());
    let mut s = 0;
    if matches!(&name[stem..], b".lnk" | b".exe" | b".appref-ms" | b".url") {
        s += 150;
    }
    if meta & DIR != 0 {
        s += 60;
    }
    let age = now.saturating_sub(meta & !DIR);
    s + match age {
        0..=1_440 => 120,
        1_441..=10_080 => 80,
        10_081..=43_200 => 40,
        _ => 0,
    }
}

/// Nota por el sitio: el menú Inicio y las carpetas del usuario suben; las
/// tripas del sistema, las cachés y lo muy hondo bajan.
fn path_score(fpath: &str) -> i32 {
    let mut s = 0;
    if fpath.contains("\\start menu\\programs\\") {
        s += 350;
    }
    if fpath.contains("\\appdata\\") {
        s -= 250;
    }
    let rest = fpath.get(2..).unwrap_or("");
    if rest.starts_with("\\windows\\") || rest.starts_with("\\programdata\\") {
        s -= 450;
    }
    if fpath.contains("\\temp\\") || fpath.contains("cache") || fpath.contains("\\$") || fpath.contains("\\.") {
        s -= 200;
    }
    if let Some(u) = rest.strip_prefix("\\users\\") {
        let mut it = u.split('\\');
        let _user = it.next();
        if matches!(it.next(), Some("desktop" | "documents" | "downloads" | "music" | "pictures" | "videos" | "onedrive"))
        {
            s += 150;
        }
    }
    s - fpath.matches('\\').count() as i32 * 8
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample() -> Index {
        let mut ix = Raw::new();
        let c = ix.push("C:", NONE, true, 0);
        let users = ix.push("Users", c, true, 0);
        let me = ix.push("raul", users, true, 0);
        let docs = ix.push("Documents", me, true, 0);
        ix.push("Informe Anual.pdf", docs, false, 0);
        ix.push("Canción.mp3", docs, false, 0);
        ix.push("README.md", docs, false, 0);
        let win = ix.push("Windows", c, true, 0);
        ix.push("informe.log", win, false, 0);
        ix.push("README.md", win, false, 0);
        ix.push("ǅemal Ⅻ ß.txt", win, false, 0);
        ix.finish()
    }

    fn search(ix: &Index, q: &str) -> Vec<Hit> {
        ix.search(&Query::parse(q).unwrap(), &[], 0, 10)
    }

    #[test]
    fn finds_and_ranks() {
        let ix = sample();
        let hits = search(&ix, "informe");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, r"C:\Users\raul\Documents\Informe Anual.pdf");
        assert_eq!(&hits[0].path[hits[0].name_at..], "Informe Anual.pdf");
    }

    #[test]
    fn shared_names_keep_all_entries() {
        let ix = sample();
        let mut paths: Vec<String> = search(&ix, "readme").into_iter().map(|h| h.path).collect();
        paths.sort();
        assert_eq!(paths, [r"C:\Users\raul\Documents\README.md", r"C:\Windows\README.md"]);
    }

    #[test]
    fn multi_term_and_path() {
        let ix = sample();
        assert_eq!(search(&ix, "anual inf").len(), 1);
        let hits = search(&ix, r"windows\inf");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("informe.log"));
    }

    #[test]
    fn unicode_case() {
        let ix = sample();
        let hits = search(&ix, "CANCIÓN");
        assert_eq!(hits.len(), 1);
        assert_eq!(&hits[0].path[hits[0].name_at..], "Canción.mp3");
        let hits = search(&ix, "emal");
        assert_eq!(&hits[0].path[hits[0].name_at..], "ǅemal Ⅻ ß.txt");
    }

    #[test]
    fn media_prefixes() {
        assert_eq!(media_prefix("img: playa"), (Some(Media::Images), "playa"));
        assert_eq!(media_prefix("  FOTO:perro"), (Some(Media::Images), "perro"));
        assert_eq!(media_prefix("image:"), (Some(Media::Images), ""));
        assert_eq!(media_prefix("vid: valorant ace"), (Some(Media::Videos), "valorant ace"));
        assert_eq!(media_prefix("Video:x"), (Some(Media::Videos), "x"));
        assert_eq!(media_prefix("imagen playa"), (None, "imagen playa"));
        assert_eq!(media_prefix("mi img: algo"), (None, "mi img: algo"));
        assert_eq!(media_prefix("im"), (None, "im"));
        assert_eq!(media_prefix("ñañ"), (None, "ñañ"));
    }

    fn media_sample() -> Index {
        let mut ix = Raw::new();
        let c = ix.push("C:", NONE, true, 0);
        let pics = ix.push("Pictures", c, true, 0);
        ix.push("Playa 2024.JPG", pics, false, 0);
        ix.push("playa.txt", pics, false, 0);
        ix.push("playa.png", pics, true, 0); // carpeta con nombre de imagen
        ix.push("playa.mp4", pics, false, 0);
        ix.push("perro.webp", pics, false, 0);
        ix.finish()
    }

    #[test]
    fn media_filter() {
        let ix = media_sample();
        let names = |q: &Query| -> Vec<String> {
            let mut v: Vec<String> = ix.search(q, &[], 0, 10).into_iter().map(|h| h.path[h.name_at..].to_string()).collect();
            v.sort();
            v
        };
        assert_eq!(names(&Query::media("playa", Media::Images)), ["Playa 2024.JPG"]);
        assert_eq!(names(&Query::media("playa", Media::Videos)), ["playa.mp4"]);
        assert_eq!(names(&Query::media("", Media::Images)), ["Playa 2024.JPG", "perro.webp"]);
        // Sin filtro, todo sigue igual.
        assert_eq!(names(&Query::parse("playa").unwrap()).len(), 4);
        // Lo que llega por el vigilante también se filtra.
        let extra = [
            Extra { path: r"C:\n\playa.gif".into(), fold: r"c:\n\playa.gif".into(), dir: false, minutes: 0 },
            Extra { path: r"C:\n\playa.doc".into(), fold: r"c:\n\playa.doc".into(), dir: false, minutes: 0 },
        ];
        let hits = ix.search(&Query::media("playa", Media::Images), &extra, 0, 10);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|h| h.path.ends_with("playa.gif")));
        // Sin términos no hay nada que resaltar.
        assert!(ix.search(&Query::media("", Media::Images), &[], 0, 10).iter().all(|h| h.mark.1 == 0));
    }

    #[test]
    fn cache_roundtrip() {
        let ix = sample();
        let back = Index::from_bytes(&ix.to_bytes()).unwrap();
        assert_eq!(back.len(), ix.len());
        for e in 0..ix.len() {
            assert_eq!(back.path(e, false), ix.path(e, false));
        }
        assert!(Index::from_bytes(&ix.to_bytes()[..100]).is_none());
    }
}
