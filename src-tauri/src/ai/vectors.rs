//! Índice vectorial pequeño a propósito: solo las carpetas del usuario.
//!
//! Cada trozo (el nombre del archivo, o un pedazo de su texto) es un vector
//! cuantizado a `i8` con su escala: con 512 dimensiones, medio KB por trozo.
//! La búsqueda es por fuerza bruta (100 000 trozos ≈ 50 MB, unos ms): sin
//! HNSW ni base de datos hasta que haga falta.
//!
//! Archivo: `%LOCALAPPDATA%\MusicRG\vectors.idx`. En la cabecera va el `id`
//! del modelo: si se cambia de modelo en `ai.json`, el índice viejo no vale y
//! se rehace solo.
//!
//! Formato 2: cada documento lleva además su tipo (`Kind`). Los índices del
//! formato 1 se leen como archivos normales.

use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Doc {
    pub path: String,
    /// Segundos desde 1970 (UTC) de la última escritura.
    pub mtime: u64,
    pub size: u64,
    pub kind: Kind,
}

/// Qué se embebió de un documento.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    /// El nombre y, si es de texto, el contenido.
    #[default]
    File,
    /// Imagen: el nombre y su pie de foto (lo que se ve en ella).
    Image,
    /// Imagen que no se pudo describir (muy pequeña, rota, formato sin
    /// códec): solo el nombre, y no se reintenta hasta que cambie.
    ImageSkipped,
}

impl Kind {
    fn to_u8(self) -> u8 {
        match self {
            Self::File => 0,
            Self::Image => 1,
            Self::ImageSkipped => 2,
        }
    }

    fn from_u8(b: u8) -> Self {
        match b {
            1 => Self::Image,
            2 => Self::ImageSkipped,
            _ => Self::File,
        }
    }
}

#[derive(Default)]
pub struct Store {
    pub id: String,
    pub dims: usize,
    docs: Vec<Doc>,
    /// Borrados (se quitan del todo al guardar).
    dead: Vec<bool>,
    by_path: HashMap<String, u32>,
    chunk_doc: Vec<u32>,
    scale: Vec<f32>,
    data: Vec<i8>,
}

const MAGIC_V1: &[u8; 8] = b"RGVEC\x00\x00\x01";
const MAGIC: &[u8; 8] = b"RGVEC\x00\x00\x02";

impl Store {
    pub fn new(id: &str, dims: usize) -> Self {
        Self { id: id.to_string(), dims, ..Self::default() }
    }

    pub fn docs(&self) -> usize {
        self.dead.iter().filter(|d| !**d).count()
    }

    #[cfg(test)]
    pub fn chunks(&self) -> usize {
        self.chunk_doc.len()
    }

    pub fn get(&self, path: &str) -> Option<&Doc> {
        self.by_path.get(path).map(|&i| &self.docs[i as usize])
    }

    pub fn doc(&self, i: u32) -> &Doc {
        &self.docs[i as usize]
    }

    pub fn paths(&self) -> Vec<String> {
        self.by_path.keys().cloned().collect()
    }

    pub fn remove(&mut self, path: &str) {
        if let Some(i) = self.by_path.remove(path) {
            self.dead[i as usize] = true;
        }
    }

    /// Sustituye (o añade) un documento con sus trozos ya calculados.
    pub fn put(&mut self, doc: Doc, vecs: &[Vec<f32>]) {
        self.remove(&doc.path);
        let i = self.docs.len() as u32;
        self.by_path.insert(doc.path.clone(), i);
        self.docs.push(doc);
        self.dead.push(false);
        for v in vecs {
            if v.len() != self.dims {
                continue;
            }
            let m = v.iter().fold(0f32, |a, x| a.max(x.abs()));
            let s = if m > 0.0 { m / 127.0 } else { 1.0 };
            self.chunk_doc.push(i);
            self.scale.push(s);
            self.data.extend(v.iter().map(|x| (x / s).round().clamp(-127.0, 127.0) as i8));
        }
    }

    /// Los `k` documentos más parecidos a `q` (coseno, el mejor de sus trozos).
    pub fn search(&self, q: &[f32], k: usize) -> Vec<(u32, f32)> {
        if q.len() != self.dims || self.dims == 0 {
            return Vec::new();
        }
        let mut best: HashMap<u32, f32> = HashMap::new();
        for (c, row) in self.data.chunks_exact(self.dims).enumerate() {
            let d = self.chunk_doc[c];
            if self.dead[d as usize] {
                continue;
            }
            let dot: f32 = row.iter().zip(q).map(|(&a, &b)| f32::from(a) * b).sum::<f32>() * self.scale[c];
            let e = best.entry(d).or_insert(f32::MIN);
            if dot > *e {
                *e = dot;
            }
        }
        let mut v: Vec<(u32, f32)> = best.into_iter().collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1));
        v.truncate(k);
        v
    }

    /// Sin los borrados: lo que se guarda.
    fn compact(&mut self) {
        if !self.dead.iter().any(|d| *d) {
            return;
        }
        let mut fresh = Self::new(&self.id, self.dims);
        let mut map = vec![u32::MAX; self.docs.len()];
        for (i, d) in self.docs.iter().enumerate() {
            if !self.dead[i] {
                map[i] = fresh.docs.len() as u32;
                fresh.by_path.insert(d.path.clone(), map[i]);
                fresh.docs.push(d.clone());
                fresh.dead.push(false);
            }
        }
        for (c, row) in self.data.chunks_exact(self.dims).enumerate() {
            let m = map[self.chunk_doc[c] as usize];
            if m != u32::MAX {
                fresh.chunk_doc.push(m);
                fresh.scale.push(self.scale[c]);
                fresh.data.extend_from_slice(row);
            }
        }
        *self = fresh;
    }

    #[allow(clippy::wrong_self_convention)] // compacta antes de serializar
    pub fn to_bytes(&mut self) -> Vec<u8> {
        self.compact();
        let mut b = Vec::with_capacity(64 + self.data.len() + self.chunk_doc.len() * 8 + self.docs.len() * 96);
        b.extend_from_slice(MAGIC);
        let put_str = |b: &mut Vec<u8>, s: &str| {
            b.extend_from_slice(&(s.len() as u32).to_le_bytes());
            b.extend_from_slice(s.as_bytes());
        };
        put_str(&mut b, &self.id);
        b.extend_from_slice(&(self.dims as u32).to_le_bytes());
        b.extend_from_slice(&(self.docs.len() as u32).to_le_bytes());
        for d in &self.docs {
            put_str(&mut b, &d.path);
            b.extend_from_slice(&d.mtime.to_le_bytes());
            b.extend_from_slice(&d.size.to_le_bytes());
            b.push(d.kind.to_u8());
        }
        b.extend_from_slice(&(self.chunk_doc.len() as u32).to_le_bytes());
        for (c, s) in self.chunk_doc.iter().zip(&self.scale) {
            b.extend_from_slice(&c.to_le_bytes());
            b.extend_from_slice(&s.to_le_bytes());
        }
        b.extend(self.data.iter().map(|&x| x as u8));
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let mut r = Reader { b, at: 0 };
        let v2 = match r.take(8)? {
            m if m == MAGIC => true,
            m if m == MAGIC_V1 => false,
            _ => return None,
        };
        let id = r.string()?;
        let dims = r.u32()? as usize;
        let mut s = Self::new(&id, dims);
        let n = r.u32()? as usize;
        for i in 0..n {
            let path = r.string()?;
            let mtime = r.u64()?;
            let size = r.u64()?;
            let kind = if v2 { Kind::from_u8(*r.take(1)?.first()?) } else { Kind::File };
            s.by_path.insert(path.clone(), i as u32);
            s.docs.push(Doc { path, mtime, size, kind });
            s.dead.push(false);
        }
        let chunks = r.u32()? as usize;
        for _ in 0..chunks {
            let d = r.u32()?;
            if d as usize >= n {
                return None;
            }
            s.chunk_doc.push(d);
            s.scale.push(f32::from_le_bytes(r.take(4)?.try_into().ok()?));
        }
        s.data = r.take(chunks.checked_mul(dims)?)?.iter().map(|&x| x as i8).collect();
        Some(s)
    }
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
}

pub fn path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("MusicRG").join("vectors.idx"))
}

/// El índice guardado, si es del mismo modelo; si no, uno vacío.
pub fn load(file: &std::path::Path, id: &str, dims: usize) -> Store {
    std::fs::read(file)
        .ok()
        .and_then(|b| Store::from_bytes(&b))
        .filter(|s| s.id == id && s.dims == dims)
        .unwrap_or_else(|| Store::new(id, dims))
}

pub fn save(p: &std::path::Path, s: &mut Store) {
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Primero a un temporal: un corte a medias no deja un índice roto.
    let tmp = p.with_extension("idx.tmp");
    if std::fs::write(&tmp, s.to_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn unit(v: &[f32]) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    fn doc(p: &str) -> Doc {
        Doc { path: p.into(), mtime: 1, size: 2, kind: Kind::File }
    }

    #[test]
    fn finds_nearest_and_survives_roundtrip() {
        let mut s = Store::new("m", 3);
        s.put(doc("a"), &[unit(&[1.0, 0.0, 0.0])]);
        s.put(doc("b"), &[unit(&[0.0, 1.0, 0.0]), unit(&[0.0, 0.7, 0.7])]);
        s.put(doc("c"), &[unit(&[0.0, 0.0, 1.0])]);
        let q = unit(&[0.1, 0.9, 0.1]);
        assert_eq!(s.search(&q, 1)[0].0, 1);
        s.remove("a");
        let mut back = Store::from_bytes(&s.to_bytes()).expect("roundtrip");
        assert_eq!(back.docs(), 2);
        assert_eq!(back.chunks(), 3);
        let top = back.search(&q, 2);
        assert_eq!(back.doc(top[0].0).path, "b");
        assert!((top[0].1 - 0.99).abs() < 0.02);
        assert!(back.get("a").is_none());
        back.put(doc("b"), &[unit(&[1.0, 1.0, 0.0])]);
        assert_eq!(back.docs(), 2);
    }

    #[test]
    fn keeps_kind_and_reads_format_1() {
        let mut s = Store::new("m", 2);
        s.put(Doc { kind: Kind::Image, ..doc("foto.jpg") }, &[vec![1.0, 0.0], vec![0.0, 1.0]]);
        s.put(Doc { kind: Kind::ImageSkipped, ..doc("rota.png") }, &[vec![1.0, 0.0]]);
        s.put(doc("a.txt"), &[vec![0.6, 0.8]]);
        let b = s.to_bytes();
        let back = Store::from_bytes(&b).expect("v2");
        assert_eq!(back.get("foto.jpg").map(|d| d.kind), Some(Kind::Image));
        assert_eq!(back.get("rota.png").map(|d| d.kind), Some(Kind::ImageSkipped));
        assert_eq!(back.get("a.txt").map(|d| d.kind), Some(Kind::File));
        assert_eq!(back.chunks(), 4);
        // El mismo índice en formato 1 (sin el byte de tipo): todo son archivos.
        let mut v1 = Vec::new();
        v1.extend_from_slice(MAGIC_V1);
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.push(b'm');
        v1.extend_from_slice(&2u32.to_le_bytes());
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.extend_from_slice(&5u32.to_le_bytes());
        v1.extend_from_slice(b"a.txt");
        v1.extend_from_slice(&1u64.to_le_bytes());
        v1.extend_from_slice(&2u64.to_le_bytes());
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.extend_from_slice(&0u32.to_le_bytes());
        v1.extend_from_slice(&1.0f32.to_le_bytes());
        v1.extend_from_slice(&[127, 0]);
        let old = Store::from_bytes(&v1).expect("v1");
        assert_eq!(old.get("a.txt"), Some(&doc("a.txt")));
        assert_eq!(old.chunks(), 1);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Store::from_bytes(b"nope").is_none());
        let mut s = Store::new("m", 2);
        s.put(doc("x"), &[vec![1.0, 0.0]]);
        let b = s.to_bytes();
        assert!(Store::from_bytes(&b[..b.len() - 1]).is_none());
    }
}
