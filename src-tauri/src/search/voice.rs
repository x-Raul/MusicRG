//! Lo que se dijo con Av Pág: ¿abrir una app o buscar? Y, si es abrir,
//! ¿hay una app que encaje sin dudas? Todo puro: la ventana solo lo aplica.

use super::index::Hit;
use crate::ai::nl::fold;

/// Qué hacer con lo dicho.
#[derive(Debug, PartialEq, Eq)]
pub enum Intent {
    /// Abrir la app con este nombre.
    Open(String),
    /// Escribir esto en la caja.
    Search(String),
    /// No se dijo nada útil ("abre" a secas).
    Nothing,
}

const OPEN: &[&str] = &["abre", "abrir", "abreme", "lanza", "ejecuta", "inicia", "pon", "open", "launch", "start"];
const SEARCH: &[&str] = &["busca", "buscar", "buscame", "encuentra", "search", "find"];
const ARTICLES: &[&str] = &["el", "la", "los", "las", "un", "una", "the"];

/// Lo dicho → abrir o buscar. El texto que queda conserva lo original.
pub fn intent(text: &str) -> Intent {
    let words: Vec<&str> = text.split_whitespace().collect();
    let Some(first) = words.first() else { return Intent::Nothing };
    let first = fold(first.trim_matches(|c: char| !c.is_alphanumeric()));
    let rest = |skip_articles: bool| {
        let mut r = &words[1..];
        while skip_articles && r.first().is_some_and(|w| ARTICLES.contains(&fold(w).as_str())) {
            r = &r[1..];
        }
        r.join(" ")
    };
    let (open, rest) = if OPEN.contains(&first.as_str()) {
        (true, rest(true))
    } else if SEARCH.contains(&first.as_str()) {
        (false, rest(false))
    } else {
        (false, words.join(" "))
    };
    match (open, rest.is_empty()) {
        (_, true) => Intent::Nothing,
        (true, false) => Intent::Open(rest),
        (false, false) => Intent::Search(rest),
    }
}

/// Un programa: acceso directo, ejecutable o app de ClickOnce/web.
pub fn is_app(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    [".lnk", ".exe", ".appref-ms", ".url"].iter().any(|e| l.ends_with(e))
}

/// La app que encaja sin dudas con lo dicho: la única que se llama igual
/// o, si ninguna, la única que empieza por ello.
pub fn clear_app(apps: &[Hit], said: &str) -> Option<usize> {
    let said = fold(said.trim());
    if said.is_empty() {
        return None;
    }
    let stems: Vec<String> = apps
        .iter()
        .map(|h| {
            let name = &h.path[h.name_at..];
            fold(name.rfind('.').map_or(name, |d| &name[..d]))
        })
        .collect();
    let only = |f: &dyn Fn(&str) -> bool| {
        let mut it = stems.iter().enumerate().filter(|(_, s)| f(s));
        match (it.next(), it.next()) {
            (Some((i, _)), None) => Some(Some(i)),
            (Some(_), Some(_)) => Some(None),
            _ => None,
        }
    };
    match only(&|s| s == said) {
        Some(found) => found,
        None => only(&|s| s.starts_with(&said)).flatten(),
    }
}

/// `WM_KEYDOWN` de verdad, no la repetición de una tecla mantenida (bit 30).
pub fn first_press(lparam: isize) -> bool {
    lparam & (1 << 30) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(p: &str) -> Hit {
        Hit { path: p.into(), name_at: p.rfind('\\').map_or(0, |i| i + 1), mark: (0, 0), dir: false, score: 0 }
    }

    #[test]
    fn intent_open() {
        assert_eq!(intent("abre spotify"), Intent::Open("spotify".into()));
        assert_eq!(intent("ábreme el excel"), Intent::Open("excel".into()));
        assert_eq!(intent("Launch Steam"), Intent::Open("Steam".into()));
    }

    #[test]
    fn intent_open_without_target() {
        assert_eq!(intent("abre"), Intent::Nothing);
        assert_eq!(intent("ábreme el"), Intent::Nothing);
    }

    #[test]
    fn intent_search() {
        assert_eq!(intent("busca la factura de la luz"), Intent::Search("la factura de la luz".into()));
        assert_eq!(intent("fotos de la playa"), Intent::Search("fotos de la playa".into()));
        assert_eq!(intent("ponencia final"), Intent::Search("ponencia final".into()));
    }

    #[test]
    fn clear_app_single() {
        let b = [hit(r"C:\x\Spotify.lnk"), hit(r"C:\x\Steam.lnk")];
        assert_eq!(clear_app(&b, "spotify"), Some(0));
        let a = [hit(r"C:\x\Spotify Helper.exe"), hit(r"C:\x\Spotify.lnk")];
        assert_eq!(clear_app(&a, "spotify"), Some(1));
        let c = [hit(r"C:\x\Spotify Helper.exe"), hit(r"C:\y\Spotify Beta.lnk")];
        assert_eq!(clear_app(&c, "spotify"), None);
        assert_eq!(clear_app(&[hit(r"C:\x\Visual Studio Code.lnk")], "visual"), Some(0));
    }

    #[test]
    fn clear_app_ambiguous() {
        let a = [hit(r"C:\a\Excel.lnk"), hit(r"C:\b\Excel.lnk")];
        assert_eq!(clear_app(&a, "excel"), None);
        assert_eq!(clear_app(&[], "excel"), None);
    }

    #[test]
    fn apps_by_extension() {
        assert!(is_app(r"C:\x\Steam.LNK"));
        assert!(is_app(r"C:\x\a.appref-ms"));
        assert!(!is_app(r"C:\x\notes.txt"));
    }

    #[test]
    fn repeat_flag() {
        assert!(first_press(0x0001_0001));
        assert!(!first_press(0x4001_0001));
    }
}
