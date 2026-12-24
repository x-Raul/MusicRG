//! Buscador global (Ctrl+Espacio): archivos, carpetas y programas de todos
//! los discos fijos, al instante, al estilo de Spotlight + Everything.
//!
//! - `index`: los nombres en memoria y la búsqueda (memmem SIMD en paralelo).
//! - `engine`: el recorrido de los discos, la caché y el vigilante de cambios.
//! - `ui`: la ventana flotante.
//! - `thumbs`: miniaturas y vista previa de imágenes (hilo aparte).
//! - `voice`: lo dicho con Av Pág → abrir una app o buscar.
//!
//! El plan para añadir IA local está en `docs/search-ai-plan.md`.

mod engine;
mod index;
mod thumbs;
mod ui;
mod voice;

pub use engine::set_skip;
pub use ui::awake_changed;

/// Letras de los discos fijos (`C`, `D`...), para elegir en los ajustes.
pub fn drive_letters() -> Vec<char> {
    engine::fixed_drives().iter().filter_map(|d| d.chars().next()).collect()
}

/// Registra Ctrl+Espacio. El índice no se carga hasta que se abre el
/// buscador, y se suelta un rato después de cerrarlo (con "Always" en los
/// ajustes, se carga ya y no se suelta).
pub fn spawn() {
    let engine = engine::Engine::new();
    ui::spawn(engine);
}

#[cfg(test)]
mod bench {
    /// `cargo test --release search::bench -- --ignored --nocapture`:
    /// recorre los discos de verdad y mide unas cuantas búsquedas.
    #[test]
    #[ignore = "recorre los discos de verdad"]
    fn real_disks() {
        let e = super::engine::Engine::new();
        let t = std::time::Instant::now();
        e.scan_now();
        println!("indexed {} entries in {:.2?}", e.len(), t.elapsed());
        let t = std::time::Instant::now();
        let p = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("MusicRG\\search.idx");
        let bytes = std::fs::read(&p).unwrap_or_default();
        let ix = super::index::Index::from_bytes(&bytes);
        println!("cache {} MB loaded in {:.2?} ok={}", bytes.len() >> 20, t.elapsed(), ix.is_some());
        for q in ["a", "e", "musicrg", "main.rs", "readme", "chrome", "src\\main", "informe pdf", "zzzzqx"] {
            let t = std::time::Instant::now();
            let hits = e.search(q, 60);
            println!("{q:>12}: {:>3} hits in {:>7.2?}  top: {}", hits.len(), t.elapsed(), hits.first().map_or("", |h| h.path.as_str()));
        }
        // Con filtro de tipo (`img:`/`vid:`), que pide más resultados.
        for (q, m) in [("", super::index::Media::Images), ("playa", super::index::Media::Images), ("", super::index::Media::Videos)] {
            let t = std::time::Instant::now();
            let hits = e.search_media(q, m, 200);
            println!("{:>12}: {:>3} hits in {:>7.2?}  top: {}", format!("{}{q}", m.prefix()), hits.len(), t.elapsed(), hits.first().map_or("", |h| h.path.as_str()));
        }
    }
}
