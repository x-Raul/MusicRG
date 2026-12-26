//! Ajustes en `%APPDATA%\MusicRG\settings.json`. Se cambian desde la
//! ventana de ajustes o el menú de la bandeja; `widget_offset` solo a mano,
//! por si el widget choca con algo, y `screen_off_minutes` también a mano
//! (minutos de "Screen care").

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

/// Cuándo pide MusicRG la resolución de temporizador más fina (0,5 ms).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimerMode {
    /// Nunca: lo que decida Windows.
    #[default]
    Off,
    /// Siempre que MusicRG esté abierta.
    Always,
}

impl TimerMode {
    pub const ALL: [Self; 2] = [Self::Off, Self::Always];

    fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Always => "always",
        }
    }
}

/// Cómo se pinta la barra de tareas de Windows (`taskbar.rs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskbarStyle {
    /// Como la pinta Windows.
    #[default]
    Off,
    /// Sin fondo: se ve lo que hay detrás tal cual.
    Clear,
    /// Vidrio esmerilado: lo de detrás desenfocado, sin el tinte gris.
    Blur,
}

impl TaskbarStyle {
    pub const ALL: [Self; 3] = [Self::Off, Self::Clear, Self::Blur];

    fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Clear => "clear",
            Self::Blur => "blur",
        }
    }
}

/// Posición en `WidgetStyle::ALL` del estilo elegido.
static ACTIVE_STYLE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

/// Aspecto del widget de la barra de tareas (y de la barra del reproductor).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WidgetStyle {
    /// El de siempre: barras del audio en el color de acento.
    Classic,
    /// One UI 9: colores de la carátula y cinco olas en el progreso.
    #[default]
    Dynamic,
    /// "Pro": las olas rellenas de One UI 9, con crestas blancas (`swell`).
    V2,
}

impl WidgetStyle {
    pub const ALL: [Self; 3] = [Self::Classic, Self::Dynamic, Self::V2];

    pub fn key(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Dynamic => "dynamic",
            Self::V2 => "v2",
        }
    }

    /// El siguiente (Ctrl + rueda sobre el widget); `back`, el anterior.
    pub fn cycle(self, back: bool) -> Self {
        let n = Self::ALL.len();
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[if back { (i + n - 1) % n } else { (i + 1) % n }]
    }

    /// El elegido ahora (lo dicen los ajustes; lo lee el mezclador, que
    /// dibuja su línea de tiempo con el mismo efecto que el widget).
    pub fn active() -> Self {
        Self::ALL.get(usize::from(ACTIVE_STYLE.load(Ordering::Relaxed))).copied().unwrap_or_default()
    }

    pub(crate) fn activate(self) {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        ACTIVE_STYLE.store(i as u8, Ordering::Relaxed);
    }

    /// Usa los colores de la carátula (todos menos el clásico).
    pub fn colorful(self) -> bool {
        self != Self::Classic
    }
}

/// Acento ya resuelto (0xRRGGBB), el que pinta toda la app.
static ACTIVE_ACCENT: AtomicU32 = AtomicU32::new(Accent::DEFAULT_RGB);
/// Posición en `Accent::ALL` del elegido.
static ACCENT_PICK: AtomicU32 = AtomicU32::new(0);
/// Color de la última canción con carátula (0xRRGGBB), para `Accent::Song`.
static SONG_RGB: AtomicU32 = AtomicU32::new(Accent::DEFAULT_RGB);

/// El color de acento de la app (0xRRGGBB), para pintar sobre fondo oscuro.
pub fn accent() -> u32 {
    ACTIVE_ACCENT.load(Ordering::Relaxed)
}

/// Color de acento de toda la app: mezclador, widget, ajustes, buscador y
/// página del reproductor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Accent {
    #[default]
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
    Pink,
    /// El que tenga puesto Windows.
    Windows,
    /// El de la carátula de lo que suena, como la barra de música.
    Song,
}

impl Accent {
    pub const ALL: [Self; 9] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
        Self::Pink,
        Self::Windows,
        Self::Song,
    ];
    const DEFAULT_RGB: u32 = 0x00ff_4d6d;

    pub fn key(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Purple => "purple",
            Self::Pink => "pink",
            Self::Windows => "windows",
            Self::Song => "song",
        }
    }

    /// Su color (0xRRGGBB); el de Windows se lee del registro.
    pub fn rgb(self) -> u32 {
        match self {
            Self::Red => Self::DEFAULT_RGB,
            Self::Orange => 0x00ff_8a3d,
            Self::Yellow => 0x00f5_c542,
            Self::Green => 0x003d_dc84,
            Self::Blue => 0x004c_c2ff,
            Self::Purple => 0x00a6_78ff,
            Self::Pink => 0x00ff_6ac1,
            Self::Windows => crate::overlay::windows_accent(false),
            Self::Song => SONG_RGB.load(Ordering::Relaxed),
        }
    }

    /// El elegido ahora.
    pub fn active() -> Self {
        Self::ALL.get(ACCENT_PICK.load(Ordering::Relaxed) as usize).copied().unwrap_or_default()
    }

    /// Lo pone como acento de la app (y relee el de Windows si es ese).
    pub fn activate(self) {
        let i = Self::ALL.iter().position(|a| *a == self).unwrap_or(0);
        ACCENT_PICK.store(i as u32, Ordering::Relaxed);
        ACTIVE_ACCENT.store(self.rgb(), Ordering::Relaxed);
    }

    /// Anota el color de la canción (`None`: carátula gris, el rojo por
    /// defecto). `true` si con eso cambió el acento de la app.
    pub fn set_song(c: Option<u32>) -> bool {
        SONG_RGB.store(c.unwrap_or(Self::DEFAULT_RGB), Ordering::Relaxed);
        if Self::active() != Self::Song {
            return false;
        }
        let new = Self::Song.rgb();
        ACTIVE_ACCENT.swap(new, Ordering::Relaxed) != new
    }
}

/// Un color 0xRRGGBB como lo escribe CSS.
pub fn css_hex(c: u32) -> String {
    format!("#{:06x}", c & 0x00ff_ffff)
}

/// Qué web abre el reproductor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Player {
    #[default]
    AppleMusic,
    Spotify,
    YouTubeMusic,
    /// La dirección que haya escrito el usuario (`custom_url`).
    Custom,
    /// Sin reproductor: MusicRG no abre ningún proceso de navegador
    /// (WebView2); quedan el widget, el aviso y la bandeja.
    Off,
}

impl Player {
    pub const ALL: [Self; 5] = [Self::AppleMusic, Self::Spotify, Self::YouTubeMusic, Self::Custom, Self::Off];

    fn key(self) -> &'static str {
        match self {
            Self::AppleMusic => "apple_music",
            Self::Spotify => "spotify",
            Self::YouTubeMusic => "youtube_music",
            Self::Custom => "custom",
            Self::Off => "off",
        }
    }

    /// Dirección fija de cada servicio (`None` para la propia y para Off).
    pub fn url(self) -> Option<&'static str> {
        match self {
            Self::AppleMusic => Some("https://music.apple.com/"),
            Self::Spotify => Some("https://open.spotify.com/"),
            Self::YouTubeMusic => Some("https://music.youtube.com/"),
            Self::Custom | Self::Off => None,
        }
    }
}

/// Cada campo es una opción independiente de la ventana de ajustes.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Widget "sonando ahora" sobre la barra de tareas.
    pub widget: bool,
    /// Aviso al pulsar Bloq Mayús.
    pub caps: bool,
    /// El widget muestra también lo que suena en otras apps (navegador...).
    pub others: bool,
    /// Barras del widget apoyadas abajo en vez de centradas.
    pub flat: bool,
    /// Estilo del widget y de la barra del reproductor. Antes era una casilla
    /// (`dynamic_style`), que se sigue leyendo y escribiendo.
    pub style: WidgetStyle,
    /// Color de acento de toda la app.
    pub accent: Accent,
    /// Impide que el PC se suspenda y que se apague la pantalla.
    pub keep_awake: bool,
    /// Apaga la pantalla tras unos minutos sin tocar ratón ni teclado.
    pub screen_care: bool,
    /// Ventana del reproductor siempre por encima de las demás.
    pub on_top: bool,
    /// Fondo de la barra de tareas de Windows.
    pub taskbar: TaskbarStyle,
    pub timer: TimerMode,
    pub player: Player,
    /// Espacio en el Explorador abre Quick Look.
    pub quicklook_explorer: bool,
    /// IA local en el buscador (además de `enabled` en `ai.json`).
    pub ai: bool,
    /// Discos que el buscador se salta: bit 0 = `A:`, bit 2 = `C:`... Los
    /// discos nuevos entran solos.
    pub search_skip: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            widget: true,
            caps: true,
            others: true,
            flat: false,
            style: WidgetStyle::Dynamic,
            accent: Accent::Red,
            keep_awake: false,
            screen_care: false,
            on_top: false,
            taskbar: TaskbarStyle::Off,
            timer: TimerMode::Off,
            player: Player::AppleMusic,
            quicklook_explorer: true,
            ai: true,
            search_skip: 0,
        }
    }
}

/// Barras apoyadas en una base (`Settings::flat`), para quien las dibuja.
static FLAT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// ¿Van las barras de sonido apoyadas en su base en vez de centradas?
pub fn flat_bars() -> bool {
    FLAT.load(Ordering::Relaxed)
}

static OFFSET: OnceLock<Option<f32>> = OnceLock::new();
static SCREEN_OFF: AtomicU32 = AtomicU32::new(SCREEN_OFF_DEFAULT);
/// Minutos del buscador; 0 = sin elegir.
static SEARCH_AWAKE: AtomicU32 = AtomicU32::new(0);
/// Minutos de "Free memory when idle" (`FREE_NEVER`: apagado).
static FREE_AFTER: AtomicU32 = AtomicU32::new(FREE_AFTER_DEFAULT);

/// Minutos que se ofrecen para "Screen care" (en la ventana y en la bandeja).
pub const SCREEN_MINUTES: [u32; 5] = [5, 10, 15, 30, 60];

/// Posición en `SCREEN_MINUTES` del valor más cercano a `m` (puede venir
/// otro a mano en el JSON).
pub fn nearest_screen_minutes(m: u32) -> usize {
    nearest(&SCREEN_MINUTES, m)
}

fn nearest(options: &[u32], m: u32) -> usize {
    (0..options.len()).min_by_key(|&i| options[i].abs_diff(m)).unwrap_or(0)
}

/// "Always" en `SEARCH_MINUTES`: listo desde que arranca RG y nunca se descarga.
pub const SEARCH_ALWAYS: u32 = u32::MAX;

/// Minutos que se ofrecen para dejar listo el buscador tras cerrarlo.
pub const SEARCH_MINUTES: [u32; 6] = [SEARCH_ALWAYS, 5, 10, 15, 30, 60];

/// Los que sigue listo si no se eligen otros.
const SEARCH_AWAKE_DEFAULT: u32 = 5;

/// Posición en `SEARCH_MINUTES` del valor más cercano a `m`.
pub fn nearest_search_minutes(m: u32) -> usize {
    nearest(&SEARCH_MINUTES, m)
}

/// Minutos elegidos (`search_awake_minutes`, de 1 a 240, o "always":
/// `SEARCH_ALWAYS`). `None`: sin elegir;
/// los modelos siguen entonces el `idle_unload_secs` de `ai.json`.
pub fn search_awake_chosen() -> Option<u32> {
    Some(SEARCH_AWAKE.load(Ordering::Relaxed)).filter(|m| *m > 0)
}

/// Minutos que el índice y la IA siguen en memoria con el buscador cerrado.
pub fn search_awake_minutes() -> u32 {
    search_awake_chosen().unwrap_or(SEARCH_AWAKE_DEFAULT)
}

/// Cambia esos minutos (de 1 a 240, o `SEARCH_ALWAYS`) y los guarda.
pub fn set_search_awake_minutes(dir: Option<&std::path::Path>, minutes: u32) {
    let m = if minutes == SEARCH_ALWAYS { minutes } else { minutes.clamp(1, 240) };
    SEARCH_AWAKE.store(m, Ordering::Relaxed);
    if let Some(dir) = dir {
        update(dir, |v| v["search_awake_minutes"] = if m == SEARCH_ALWAYS { json!("always") } else { json!(m) });
    }
}

fn search_minutes_from_json(v: &Value) -> Option<u32> {
    if v["search_awake_minutes"] == "always" {
        return Some(SEARCH_ALWAYS);
    }
    v["search_awake_minutes"].as_u64().map(|m| m.clamp(1, 240) as u32)
}

/// Minutos cerrado y en silencio antes de descargar el reproductor, si no se
/// cambian.
const FREE_AFTER_DEFAULT: u32 = 30;

/// "Off" de "Free memory when idle" en `FREE_AFTER`.
const FREE_NEVER: u32 = u32::MAX;

/// Lo que ofrece "Free memory when idle": `None` = "Off" (no se descarga
/// nunca); 0 = "Instant" (al cerrar la ventana, aunque esté sonando); el
/// resto, minutos cerrado y en silencio.
pub const FREE_OPTIONS: [Option<u32>; 7] = [None, Some(0), Some(5), Some(10), Some(15), Some(30), Some(60)];

/// Posición en `FREE_OPTIONS` de lo más cercano a `m`.
pub fn nearest_free_option(m: Option<u32>) -> usize {
    let far = |o: Option<u32>| o.zip(m).map_or(u32::MAX, |(o, m)| o.abs_diff(m));
    if m.is_none() {
        return 0;
    }
    (1..FREE_OPTIONS.len()).min_by_key(|&i| far(FREE_OPTIONS[i])).unwrap_or(0)
}

/// Lo elegido en "Free memory when idle" (como en `FREE_OPTIONS`).
pub fn free_after_minutes() -> Option<u32> {
    Some(FREE_AFTER.load(Ordering::Relaxed)).filter(|m| *m != FREE_NEVER)
}

/// Lo cambia (hasta 240 minutos) y lo guarda: `free_memory_when_idle` dice si
/// está encendido y `free_memory_minutes`, los minutos.
pub fn set_free_after_minutes(dir: Option<&std::path::Path>, minutes: Option<u32>) {
    let minutes = minutes.map(|m| m.min(240));
    FREE_AFTER.store(minutes.unwrap_or(FREE_NEVER), Ordering::Relaxed);
    if let Some(dir) = dir {
        update(dir, |v| {
            v["free_memory_when_idle"] = json!(minutes.is_some());
            if let Some(m) = minutes {
                v["free_memory_minutes"] = json!(m);
            }
        });
    }
}

fn free_minutes_from_json(v: &Value) -> Option<u32> {
    if v["free_memory_when_idle"].as_bool() == Some(false) {
        return None;
    }
    Some(v["free_memory_minutes"].as_u64().map_or(FREE_AFTER_DEFAULT, |m| m.min(240) as u32))
}

/// Minutos sin actividad antes de apagar la pantalla, si no se cambian.
pub const SCREEN_OFF_DEFAULT: u32 = 10;

/// Distancia (en píxeles a escala 100 %) desde el borde izquierdo de la barra.
pub fn widget_offset() -> Option<f32> {
    OFFSET.get().copied().flatten()
}

/// Minutos de "Screen care" (`screen_off_minutes`, de 1 a 240).
pub fn screen_off_minutes() -> u32 {
    SCREEN_OFF.load(Ordering::Relaxed)
}

/// Cambia los minutos de "Screen care" (de 1 a 240) y los guarda.
pub fn set_screen_off_minutes(dir: Option<&std::path::Path>, minutes: u32) {
    let m = minutes.clamp(1, 240);
    SCREEN_OFF.store(m, Ordering::Relaxed);
    if let Some(dir) = dir {
        update(dir, |v| v["screen_off_minutes"] = json!(m));
    }
}

fn minutes_from_json(v: &Value) -> u32 {
    v["screen_off_minutes"].as_u64().map_or(SCREEN_OFF_DEFAULT, |m| m.clamp(1, 240) as u32)
}

fn path(dir: &std::path::Path) -> PathBuf {
    dir.join("MusicRG").join("settings.json")
}

/// Un ajuste se cambia leyendo, tocando y escribiendo el archivo entero: de
/// uno en uno, que se guarda desde varios hilos.
static WRITE: Mutex<()> = Mutex::new(());

/// Lo que hay en el disco.
enum Disk {
    Missing,
    Good(Value),
    /// Está, pero no es un objeto JSON (cortado, o mal editado a mano).
    Damaged,
    /// Está, pero ahora no se puede leer (bloqueado, sin permiso).
    Unreadable,
}

fn read_disk(file: &std::path::Path) -> Disk {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Disk::Missing,
        Err(_) => return Disk::Unreadable,
    };
    // PowerShell y algunos editores ponen un BOM que `serde_json` no admite.
    let text = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    match serde_json::from_slice::<Value>(text) {
        Ok(v) if v.is_object() => Disk::Good(v),
        _ => Disk::Damaged,
    }
}

/// La copia de la última versión buena, junto al original.
fn backup(file: &std::path::Path) -> PathBuf {
    file.with_extension("json.bak")
}

fn read_backup(file: &std::path::Path) -> Option<Value> {
    match read_disk(&backup(file)) {
        Disk::Good(v) => Some(v),
        _ => None,
    }
}

fn read(dir: &std::path::Path) -> Value {
    let file = path(dir);
    match read_disk(&file) {
        Disk::Good(v) => v,
        Disk::Missing => Value::Null,
        Disk::Damaged | Disk::Unreadable => read_backup(&file).unwrap_or(Value::Null),
    }
}

pub fn load(dir: &std::path::Path) -> Settings {
    let v = read(dir);
    let _ = OFFSET.set(v["widget_offset"].as_f64().map(|f| f as f32));
    SCREEN_OFF.store(minutes_from_json(&v), Ordering::Relaxed);
    SEARCH_AWAKE.store(search_minutes_from_json(&v).unwrap_or(0), Ordering::Relaxed);
    FREE_AFTER.store(free_minutes_from_json(&v).unwrap_or(FREE_NEVER), Ordering::Relaxed);
    let s = from_json(&v);
    FLAT.store(s.flat, Ordering::Relaxed);
    s.style.activate();
    s.accent.activate();
    s
}

/// Lo que falte o no tenga el tipo esperado se queda con el valor por defecto.
fn from_json(v: &Value) -> Settings {
    let d = Settings::default();
    let flag = |key: &str, default: bool| v[key].as_bool().unwrap_or(default);
    // Antes era una casilla (`timer_resolution`): marcada equivale a "siempre".
    let timer = match v["timer_mode"].as_str() {
        // El modo "auto" ya no existe: quien lo tenía lo quería encendido.
        Some("auto") => TimerMode::Always,
        Some(s) => TimerMode::ALL.into_iter().find(|m| m.key() == s).unwrap_or(d.timer),
        None if v["timer_resolution"].as_bool() == Some(true) => TimerMode::Always,
        None => d.timer,
    };
    let taskbar = v["taskbar_style"]
        .as_str()
        .and_then(|s| TaskbarStyle::ALL.into_iter().find(|t| t.key() == s))
        .unwrap_or(d.taskbar);
    // Sin `widget_style` (versiones de antes), lo dice la casilla vieja.
    let style = match v["widget_style"].as_str().and_then(|s| WidgetStyle::ALL.into_iter().find(|w| w.key() == s)) {
        Some(w) => w,
        // "Pro v1" ya no existe: quien lo tenía pasa al otro Pro.
        None if v["widget_style"] == "v1" => WidgetStyle::V2,
        None => match v["dynamic_style"].as_bool() {
            Some(false) => WidgetStyle::Classic,
            Some(true) => WidgetStyle::Dynamic,
            None => d.style,
        },
    };
    let player = v["player"].as_str().and_then(|s| Player::ALL.into_iter().find(|p| p.key() == s)).unwrap_or(d.player);
    let accent = v["accent"].as_str().and_then(|s| Accent::ALL.into_iter().find(|a| a.key() == s)).unwrap_or(d.accent);
    Settings {
        widget: flag("widget", d.widget),
        caps: flag("caps_lock_toast", d.caps),
        others: flag("other_apps", d.others),
        flat: flag("flat_bars", d.flat),
        style,
        accent,
        keep_awake: flag("keep_awake", d.keep_awake),
        screen_care: flag("screen_care", d.screen_care),
        on_top: flag("always_on_top", d.on_top),
        taskbar,
        timer,
        player,
        quicklook_explorer: flag("quicklook_explorer", d.quicklook_explorer),
        ai: flag("ai_search", d.ai),
        search_skip: v["search_skip_drives"].as_str().map_or(d.search_skip, drive_mask),
    }
}

/// "DE" → bits de `D:` y `E:` (lo que no sea una letra se ignora).
fn drive_mask(s: &str) -> u32 {
    s.chars().filter(char::is_ascii_alphabetic).fold(0, |m, c| m | 1 << (c.to_ascii_uppercase() as u8 - b'A'))
}

/// Bits → "DE": legible a mano en el JSON.
fn drive_letters(mask: u32) -> String {
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| char::from(b'A' + i)).collect()
}

pub fn save(dir: &std::path::Path, s: Settings) {
    FLAT.store(s.flat, Ordering::Relaxed);
    s.style.activate();
    update(dir, |v| {
        v["widget"] = json!(s.widget);
        v["caps_lock_toast"] = json!(s.caps);
        v["other_apps"] = json!(s.others);
        v["flat_bars"] = json!(s.flat);
        v["widget_style"] = json!(s.style.key());
        v["accent"] = json!(s.accent.key());
        // Para versiones anteriores, que solo conocen la casilla.
        v["dynamic_style"] = json!(s.style.colorful());
        v["keep_awake"] = json!(s.keep_awake);
        v["screen_care"] = json!(s.screen_care);
        v["always_on_top"] = json!(s.on_top);
        v["taskbar_style"] = json!(s.taskbar.key());
        v["timer_mode"] = json!(s.timer.key());
        v["player"] = json!(s.player.key());
        v["quicklook_explorer"] = json!(s.quicklook_explorer);
        v["ai_search"] = json!(s.ai);
        v["search_skip_drives"] = json!(drive_letters(s.search_skip));
        if let Some(o) = v.as_object_mut() {
            o.remove("timer_resolution");
        }
    });
}

/// Dirección propia del reproductor ("custom"), ya comprobada.
pub fn load_custom_url(dir: &std::path::Path) -> Option<String> {
    read(dir)["custom_url"].as_str().and_then(clean_url)
}

pub fn save_custom_url(dir: &std::path::Path, url: &str) {
    update(dir, |v| v["custom_url"] = json!(url));
}

/// Acepta solo `https://` con un host; añade el esquema si falta. Devuelve
/// la dirección tal como se va a abrir.
pub fn clean_url(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() || s.len() > 2000 || s.chars().any(char::is_whitespace) {
        return None;
    }
    let s = if s.contains("://") { s.to_string() } else { format!("https://{s}") };
    let url = tauri::Url::parse(&s).ok()?;
    (url.scheme() == "https" && url.host_str().is_some_and(|h| h.contains('.'))).then(|| url.to_string())
}

/// Última lista de Destacar que mandó la página: así el menú de la bandeja
/// la tiene aunque el reproductor aún no se haya abierto.
pub fn load_pins(dir: &std::path::Path) -> Vec<String> {
    read(dir)["pins"].as_array().map_or_default(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
}

pub fn save_pins(dir: &std::path::Path, names: &[String]) {
    update(dir, |v| v["pins"] = json!(names));
}

fn update(dir: &std::path::Path, f: impl FnOnce(&mut Value)) {
    let _one = crate::lock::lock(&WRITE);
    let file = path(dir);
    let mut v = match read_disk(&file) {
        Disk::Good(v) => v,
        Disk::Missing => json!({}),
        Disk::Damaged => {
            // El dañado se aparta para poder rescatar algo a mano.
            let _ = std::fs::copy(&file, file.with_extension("json.bad"));
            read_backup(&file).unwrap_or_else(|| json!({}))
        }
        // No se sabe qué hay: mejor no guardar este cambio que borrar el resto.
        Disk::Unreadable => return,
    };
    f(&mut v);
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&v) {
        if write_whole(&file, text.as_bytes()).is_ok() {
            let _ = std::fs::copy(&file, backup(&file));
        }
    }
}

/// Primero a un temporal y luego se cambia por el bueno: un corte a medias
/// no deja el archivo cortado.
fn write_whole(file: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = file.with_extension("json.tmp");
    let mut t = std::fs::File::create(&tmp)?;
    t.write_all(bytes)?;
    t.sync_all()?;
    drop(t);
    std::fs::rename(&tmp, file)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        clean_url, css_hex, from_json, minutes_from_json, Accent, Player, Settings, TaskbarStyle, TimerMode, WidgetStyle,
        SCREEN_OFF_DEFAULT,
    };

    #[test]
    fn skipped_drives_read_back_as_letters() {
        assert_eq!(super::drive_letters(super::drive_mask("de")), "DE");
        let s = from_json(&json!({ "search_skip_drives": "D", "ai_search": false }));
        assert_eq!(s.search_skip, 1 << 3);
        assert!(!s.ai);
        assert_eq!(from_json(&json!({})).search_skip, 0);
    }

    #[test]
    fn missing_keys_use_defaults() {
        assert_eq!(from_json(&serde_json::Value::Null), Settings::default());
        assert_eq!(from_json(&json!({ "widget": "yes", "timer_mode": "fast" })), Settings::default());
    }

    #[test]
    fn reads_every_option() {
        let v = json!({
            "widget": false, "caps_lock_toast": false, "other_apps": false,
            "flat_bars": true, "dynamic_style": false, "keep_awake": true, "screen_care": true,
            "always_on_top": true, "taskbar_style": "blur", "timer_mode": "auto",
            "player": "off",
        });
        let s = from_json(&v);
        assert!(
            !s.widget && !s.caps && !s.others && s.flat && s.keep_awake && s.screen_care && s.on_top
        );
        assert_eq!(s.style, WidgetStyle::Classic);
        assert_eq!(s.taskbar, TaskbarStyle::Blur);
        assert_eq!(s.timer, TimerMode::Always);
        assert_eq!(s.player, Player::Off);
    }

    #[test]
    fn widget_style_reads_new_key_then_old_checkbox() {
        assert_eq!(from_json(&json!({ "widget_style": "v1", "dynamic_style": false })).style, WidgetStyle::V2);
        assert_eq!(from_json(&json!({ "widget_style": "v2" })).style, WidgetStyle::V2);
        assert_eq!(from_json(&json!({ "widget_style": "classic" })).style, WidgetStyle::Classic);
        assert_eq!(from_json(&json!({ "dynamic_style": true })).style, WidgetStyle::Dynamic);
        assert_eq!(from_json(&json!({ "dynamic_style": false })).style, WidgetStyle::Classic);
        assert_eq!(from_json(&json!({ "widget_style": "nope" })).style, WidgetStyle::Dynamic);
    }

    #[test]
    fn accent_defaults_to_red_and_reads_every_color() {
        assert_eq!(from_json(&json!({})).accent, Accent::Red);
        assert_eq!(from_json(&json!({ "accent": "nope" })).accent, Accent::Red);
        for a in Accent::ALL {
            assert_eq!(from_json(&json!({ "accent": a.key() })).accent, a);
        }
        assert_eq!(css_hex(Accent::Red.rgb()), "#ff4d6d");
        // El rojo por defecto es el que trae el tema de la página.
        assert!(include_str!("../inject/theme.css").contains("--rg-accent: #ff4d6d;"));
    }

    #[test]
    fn song_accent_follows_the_cover_only_when_picked() {
        Accent::Green.activate();
        assert!(!Accent::set_song(Some(0x0012_3456)));
        assert_eq!(super::accent(), Accent::Green.rgb());
        // Al elegirlo toma ya el color de lo que suena.
        Accent::Song.activate();
        assert_eq!(super::accent(), 0x0012_3456);
        assert!(!Accent::set_song(Some(0x0012_3456)));
        assert!(Accent::set_song(Some(0x0065_4321)));
        assert_eq!(super::accent(), 0x0065_4321);
        // Carátula gris: el rojo por defecto.
        assert!(Accent::set_song(None));
        assert_eq!(super::accent(), Accent::Red.rgb());
        Accent::Red.activate();
    }

    #[test]
    fn widget_style_cycles_both_ways() {
        for w in WidgetStyle::ALL {
            assert_eq!(w.cycle(false).cycle(true), w);
        }
        assert_eq!(WidgetStyle::V2.cycle(false), WidgetStyle::Classic);
        assert_eq!(WidgetStyle::Classic.cycle(true), WidgetStyle::V2);
    }

    #[test]
    fn screen_off_minutes_are_clamped() {
        assert_eq!(minutes_from_json(&serde_json::Value::Null), SCREEN_OFF_DEFAULT);
        assert_eq!(minutes_from_json(&json!({ "screen_off_minutes": 5 })), 5);
        assert_eq!(minutes_from_json(&json!({ "screen_off_minutes": 0 })), 1);
        assert_eq!(minutes_from_json(&json!({ "screen_off_minutes": 9999 })), 240);
        assert_eq!(minutes_from_json(&json!({ "screen_off_minutes": "x" })), SCREEN_OFF_DEFAULT);
    }

    #[test]
    fn search_minutes_are_optional_and_clamped() {
        let read = |v| super::search_minutes_from_json(&v);
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({ "search_awake_minutes": "x" })), None);
        assert_eq!(read(json!({ "search_awake_minutes": 0 })), Some(1));
        assert_eq!(read(json!({ "search_awake_minutes": 45 })), Some(45));
        assert_eq!(read(json!({ "search_awake_minutes": 9999 })), Some(240));
        assert_eq!(read(json!({ "search_awake_minutes": "always" })), Some(super::SEARCH_ALWAYS));
        assert_eq!(super::nearest_search_minutes(super::SEARCH_ALWAYS), 0);
        assert_eq!(super::nearest_search_minutes(1), 1);
        assert_eq!(super::nearest_search_minutes(240), 5);
    }

    #[test]
    fn free_memory_can_be_off_instant_or_minutes() {
        let read = |v| super::free_minutes_from_json(&v);
        assert_eq!(read(json!({})), Some(30));
        assert_eq!(read(json!({ "free_memory_when_idle": true })), Some(30));
        assert_eq!(read(json!({ "free_memory_when_idle": false })), None);
        assert_eq!(read(json!({ "free_memory_when_idle": false, "free_memory_minutes": 5 })), None);
        assert_eq!(read(json!({ "free_memory_minutes": 0 })), Some(0));
        assert_eq!(read(json!({ "free_memory_minutes": 9999 })), Some(240));
        for (i, o) in super::FREE_OPTIONS.into_iter().enumerate() {
            assert_eq!(super::nearest_free_option(o), i);
        }
        assert_eq!(super::nearest_free_option(Some(240)), 6);
    }

    #[test]
    fn old_timer_checkbox_means_always() {
        assert_eq!(from_json(&json!({ "timer_resolution": true })).timer, TimerMode::Always);
        assert_eq!(from_json(&json!({ "timer_resolution": false })).timer, TimerMode::Off);
        assert_eq!(from_json(&json!({ "timer_resolution": true, "timer_mode": "off" })).timer, TimerMode::Off);
    }

    /// Carpeta de configuración vacía y propia de cada prueba.
    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("musicrg-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("MusicRG"));
        dir
    }

    #[test]
    fn damaged_file_recovers_from_the_backup() {
        let dir = temp_dir("damaged");
        super::save_custom_url(&dir, "https://tidal.com/");
        let _ = std::fs::write(super::path(&dir), "{ \"custom_url\": ");
        assert_eq!(super::load_custom_url(&dir).as_deref(), Some("https://tidal.com/"));
        super::save_pins(&dir, &["B".into()]);
        assert_eq!(super::load_custom_url(&dir).as_deref(), Some("https://tidal.com/"));
        assert_eq!(super::load_pins(&dir), ["B"]);
        assert!(super::path(&dir).with_extension("json.bad").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bom_is_not_damage() {
        let dir = temp_dir("bom");
        let _ = std::fs::write(super::path(&dir), b"\xef\xbb\xbf{ \"widget_offset\": 200 }");
        super::save_pins(&dir, &["A".into()]);
        assert_eq!(super::read(&dir)["widget_offset"], 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_file_is_never_overwritten() {
        let dir = temp_dir("unreadable");
        // Una carpeta con ese nombre: existe y no se puede leer como archivo.
        let _ = std::fs::create_dir_all(super::path(&dir));
        super::save_pins(&dir, &["A".into()]);
        assert!(super::path(&dir).is_dir());
        assert!(!super::path(&dir).with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_from_several_threads_all_stay() {
        let dir = temp_dir("threads");
        std::thread::scope(|s| {
            for i in 0..8 {
                let dir = &dir;
                s.spawn(move || super::update(dir, |v| v[format!("k{i}")] = json!(i)));
            }
        });
        let v = super::read(&dir);
        assert!((0..8).all(|i| v[format!("k{i}")] == i), "{v}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urls_are_https_only() {
        assert_eq!(clean_url("music.youtube.com").as_deref(), Some("https://music.youtube.com/"));
        assert_eq!(clean_url(" https://tidal.com/browse ").as_deref(), Some("https://tidal.com/browse"));
        assert_eq!(clean_url("http://example.com"), None);
        assert_eq!(clean_url("file:///C:/x.html"), None);
        assert_eq!(clean_url("javascript:alert(1)"), None);
        assert_eq!(clean_url("localhost"), None);
        assert_eq!(clean_url("a b.com"), None);
        assert_eq!(clean_url(""), None);
    }
}
