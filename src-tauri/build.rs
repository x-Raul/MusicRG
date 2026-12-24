// En un script de compilación, abortar con un mensaje claro es lo correcto.
#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};

/// Tinta de los iconos del menú: clara para el menú oscuro, oscura para el claro.
const TINTS: [(&str, &str); 2] = [("dark", "#E6E6E6"), ("light", "#1F1F1F")];
/// Windows pinta los iconos de menú siempre a 16×16 (ver `muda`).
const ICON_PX: u32 = 16;

fn main() {
    menu_icons();
    tap_dll();
    visible_name();
    // La página de Apple Music (remota) solo puede llamar a estos comandos;
    // el permiso se concede en capabilities/apple-music.json.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
        "now_playing",
        "window_ctl",
        "pins",
    ])))
    .expect("tauri-build");
}

/// El nombre que Windows enseña del .exe (Administrador de tareas, mezclador,
/// propiedades) es "RG Tools". `productName` sigue siendo `MusicRG` porque de
/// él salen la carpeta de instalación y las claves del registro: cambiarlo
/// haría que una actualización instalara otra app al lado. Aquí solo se cambia
/// para los datos de versión que incrusta `tauri-build`.
fn visible_name() {
    let mut conf: serde_json::Value = std::env::var("TAURI_CONFIG")
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    conf["productName"] = "RG Tools".into();
    std::env::set_var("TAURI_CONFIG", conf.to_string());
}

/// Compila `tap/` (la DLL de "Taskbar background" que se carga en Explorer)
/// en su propia carpeta y la deja en `resources/musicrg_tap.dll`.
/// `tauri.conf.json` la declara como recurso: el instalador la pone junto a
/// `musicrg.exe` y `tauri-build` (más abajo) la copia a `target\<perfil>\`
/// para desarrollo. Va aparte y no dentro del ejecutable: un .exe que lleva
/// otro ejecutable dentro y lo suelta en disco parece malware a Defender.
fn tap_dll() {
    println!("cargo:rerun-if-changed=tap/src");
    println!("cargo:rerun-if-changed=tap/Cargo.toml");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::create_dir_all("resources").expect("crear resources/");
    let dll = Path::new("resources").join("musicrg_tap.dll");
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        // Fuera de Windows no se usa: basta con que exista.
        std::fs::write(&dll, []).expect("escribir DLL vacía");
        return;
    }
    let target = out.join("tap-target");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // Siempre en release (y con su perfil: pequeña): va dentro de Explorer.
    let status = std::process::Command::new(cargo)
        .args(["build", "--release", "--manifest-path", "tap/Cargo.toml", "--target-dir"])
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .expect("lanzar cargo para tap/");
    assert!(status.success(), "no se pudo compilar tap/");
    std::fs::copy(target.join("release").join("musicrg_tap.dll"), &dll).expect("copiar musicrg_tap.dll");
}

/// Rasteriza `icons/menu/*.svg` a RGBA de 16×16 (sin premultiplicar) en
/// `OUT_DIR/menu_<nombre>_<dark|light>.rgba`, que `menu_icons.rs` incluye.
fn menu_icons() {
    let dir = Path::new("icons/menu");
    println!("cargo:rerun-if-changed=icons/menu");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    for entry in std::fs::read_dir(dir).expect("icons/menu") {
        let path = entry.expect("icons/menu").path();
        if path.extension().is_none_or(|e| e != "svg") {
            continue;
        }
        let name = path.file_stem().and_then(|s| s.to_str()).expect("nombre de icono");
        let svg = std::fs::read_to_string(&path).expect("leer SVG");
        for (theme, tint) in TINTS {
            let tree =
                resvg::usvg::Tree::from_str(&svg.replace("currentColor", tint), &resvg::usvg::Options::default())
                    .expect("SVG válido");
            let mut pix = resvg::tiny_skia::Pixmap::new(ICON_PX, ICON_PX).expect("pixmap");
            let k = ICON_PX as f32 / tree.size().width();
            resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(k, k), &mut pix.as_mut());
            let rgba: Vec<u8> = pix
                .pixels()
                .iter()
                .flat_map(|p| {
                    let c = p.demultiply();
                    [c.red(), c.green(), c.blue(), c.alpha()]
                })
                .collect();
            std::fs::write(out.join(format!("menu_{name}_{theme}.rgba")), rgba).expect("escribir icono");
        }
    }
}
