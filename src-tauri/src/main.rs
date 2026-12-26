#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod art;
mod audio;
mod autostart;
mod awake;
mod bars;
mod swell;
mod lock;
mod log;
mod media;
mod menu_icons;
mod mixer;
mod mixer_audio;
mod mixer_media;
mod on_top;
mod overlay;
mod panel;
mod player;
mod quicklook;
mod screen;
mod search;
mod settings;
mod taskbar;
mod timer;
mod tray;
mod updater;
mod waves;

use lock::lock;
use overlay::{Action, NowPlaying, Overlay};
use settings::Settings;
use tauri::{AppHandle, Manager, Theme, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tray::{fill_pins, Header, Pins};

const THEME_CSS: &str = include_str!("../inject/theme.css");
const SHELL_JS: &str = include_str!("../inject/shell.js");
/// Puente de medios genérico (`window.__rg`) para cualquier web del reproductor.
const MEDIA_BRIDGE_JS: &str = include_str!("../inject/media-bridge.js");

/// Color de fondo del tema (--rg-bg). La barra de título se pinta igual.
const BG: (u8, u8, u8) = (0x0b, 0x0b, 0x0f);

/// Flags de Chromium. Los tres primeros `ms*` son los que Tauri pone por defecto;
/// el resto apaga servicios que un reproductor no usa. No se desactivan las
/// actualizaciones de componentes: el DRM (Widevine) llega por ahí.
///
/// `msPlayReadyWin10` y `HardwareSecureDecryption` quitan el DRM `PlayReady` por
/// hardware: con él Windows marca la ventana como contenido protegido y NVIDIA
/// apaga Instant Replay mientras la app está abierta. Sin `PlayReady`, Apple
/// Music usa Widevine (software), igual que en Chrome, y la grabación sigue.
const BROWSER_ARGS: &str = concat!(
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,",
    "msEdgeTranslate,Translate,OptimizationHints,MediaRouter,DialMediaRouteProvider,",
    "msEdgeShoppingUI,msEdgeCollections,",
    "msPlayReadyWin10,HardwareSecureDecryption",
    " --autoplay-policy=no-user-gesture-required",
    " --renderer-process-limit=2",
    " --disable-domain-reliability",
    " --no-pings",
);

/// Solo en desarrollo: `MUSICRG_DEBUG_PORT=9222` abre la depuración remota de
/// Chromium para inspeccionar la página desde fuera.
fn browser_args() -> String {
    #[cfg(debug_assertions)]
    if let Ok(port) = std::env::var("MUSICRG_DEBUG_PORT") {
        return format!("{BROWSER_ARGS} --remote-debugging-port={port}");
    }
    BROWSER_ARGS.to_string()
}

// Los comandos de Tauri reciben sus argumentos por valor (los deserializa el
// propio Tauri), así que `needless_pass_by_value` no aplica.

/// La página avisa de cada cambio de canción o de play/pausa (ver `shell.js`).
#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
fn now_playing(
    app: AppHandle,
    overlay: tauri::State<Overlay>,
    playing: bool,
    title: String,
    artist: String,
    art: String,
    pos: Option<f64>,
    dur: Option<f64>,
) {
    #[cfg(debug_assertions)]
    {
        eprintln!("[musicrg] now_playing playing={playing} title={title:?} art={}", !art.is_empty());
        if std::env::var_os("MUSICRG_DEMO").is_some() {
            return; // en modo demo manda la canción falsa
        }
    }
    let clip = |s: &str| s.chars().take(300).collect::<String>();
    let secs = |v: Option<f64>| v.filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(0.0);
    let np = NowPlaying {
        playing,
        title: clip(&title),
        artist: clip(&artist),
        art: clip(&art),
        pos: secs(pos),
        dur: secs(dur),
    };
    mixer_media::page_time(&np.title, np.pos, np.dur);
    app.state::<Header>().set_own(&np);
    player::set_own_playing(playing);
    overlay.now_playing(np);
}

/// La página manda los nombres de lo que hay en Destacar (ver `shell.js`), en
/// orden. Al pulsar uno, la página reproduce el de esa posición: aquí solo
/// viajan nombres, nada que se vaya a ejecutar.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn pins(app: AppHandle, pins: tauri::State<Pins>, names: Vec<String>) {
    let names: Vec<String> = names.into_iter().take(30).map(|n| n.chars().take(200).collect()).collect();
    let mut st = lock(&pins.state);
    if st.names != names {
        fill_pins(&app, &pins.menu, &names);
        if let Ok(dir) = app.path().config_dir() {
            settings::save_pins(&dir, &names);
        }
    }
    st.names = names;
    st.live = true;
    if let Some(want) = st.pending.take() {
        if let (Some(i), Some(win)) = (st.names.iter().position(|n| *n == want), app.get_webview_window("main")) {
            let _ = win.eval(format!("window.__rg&&window.__rg.playPin({i})"));
        }
    }
}

/// Botones propios de la ventana (no hay barra de título nativa). Solo estas
/// acciones: la página no recibe acceso general a la API de ventanas.
/// Devuelve si "Always on top" está activo, para pintar la chincheta.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn window_ctl(window: WebviewWindow, action: String) -> bool {
    if action == "on_top" {
        return tray::toggle_on_top(window.app_handle());
    }
    let _ = match action.as_str() {
        "minimize" => window.minimize(),
        "maximize" if window.is_maximized().unwrap_or(false) => window.unmaximize(),
        "maximize" => window.maximize(),
        // Igual que la X nativa: pasa por `CloseRequested` y se esconde en la bandeja.
        "close" => window.close(),
        "drag" => window.start_dragging(),
        _ => Ok(()), // "state": solo pregunta
    };
    on_top::wanted()
}

fn main() {
    // `musicrg.exe --timer-helper <pid>`: el ayudante sin ventanas que sostiene
    // los 0,5 ms (ver `timer`). No arranca nada más.
    if timer::helper_main() {
        return;
    }
    log::init();
    // Solo en desarrollo: MUSICRG_OSD_DEMO=1 alterna el aviso de Bloq Mayús
    // cada pocos segundos y deja convivir con la MusicRG instalada.
    let osd_demo = cfg!(debug_assertions) && std::env::var_os("MUSICRG_OSD_DEMO").is_some();
    // Solo en desarrollo: MUSICRG_SETTINGS_DEMO=1 abre la ventana de ajustes
    // al arrancar, sin reproductor y conviviendo con la MusicRG instalada.
    let settings_demo = cfg!(debug_assertions) && std::env::var_os("MUSICRG_SETTINGS_DEMO").is_some();
    // Solo en desarrollo: MUSICRG_SEARCH_DEMO=1 abre el buscador al arrancar,
    // sin reproductor y conviviendo con la MusicRG instalada.
    let search_demo = cfg!(debug_assertions) && std::env::var_os("MUSICRG_SEARCH_DEMO").is_some();
    let settings_demo = settings_demo || search_demo;
    let mut builder = tauri::Builder::default();
    if !osd_demo && !settings_demo {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| tray::open_settings(app)));
    }
    let result = builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![now_playing, window_ctl, pins])
        .setup(move |app| {
            let config_dir = app.path().config_dir().ok();
            let prefs = config_dir.as_deref().map_or_else(Settings::default, settings::load);
            let handle = app.handle().clone();
            let overlay = Overlay::spawn(prefs.widget, prefs.caps, prefs.others, move |action| match action {
                // Pulsar el widget abre el mezclador, con lo que suena arriba.
                Action::Open => tray::open_mixer(&handle),
                Action::Style(style) => tray::set_style(&handle, style),
                Action::Toggle | Action::Next => {
                    let cmd = match action {
                        Action::Next => "next",
                        _ => "toggle",
                    };
                    if let Some(win) = handle.get_webview_window("main") {
                        let _ = win.eval(format!("window.__rg&&window.__rg.cmd('{cmd}')"));
                    }
                }
            });
            overlay.set_flat(prefs.flat);
            overlay.set_style(prefs.style);
            app.manage(overlay);
            awake::set(prefs.keep_awake);
            // Qué apps suenan, para apartar del mezclador las que llevan rato calladas.
            mixer_audio::watch();
            on_top::init(prefs.on_top);
            screen::set(prefs.screen_care, settings::screen_off_minutes());
            taskbar::set(prefs.taskbar);
            quicklook::explorer::set_enabled(prefs.quicklook_explorer);
            ai::set_enabled(prefs.ai);
            search::set_skip(prefs.search_skip);
            timer::set_mode(prefs.timer);
            // Los ajustes vigentes existen antes que el reproductor (que lee
            // de ellos qué web abrir) y que el menú.
            app.manage(tray::Prefs::new(prefs, config_dir.clone()));
            player::init(app.handle());
            // La cabecera del menú existe desde ya: lo que suene antes de que
            // se monte el menú queda guardado y se muestra al montarlo.
            app.manage(Header::new(prefs.others));
            // Lo que suena en otras apps (navegador, Spotify...) para el widget
            // y para la cabecera del menú.
            // Cómo hablar con la página del reproductor (puente de medios).
            let page = app.handle().clone();
            media::set_page(move |js| {
                if let Some(w) = page.get_webview_window("main") {
                    let _ = w.eval(js);
                }
            });
            spawn_media(app.handle().clone());
            // Buscador global: Ctrl+Espacio (índice en segundo plano).
            if search_demo || (!osd_demo && !settings_demo) {
                search::spawn();
            }
            #[cfg(debug_assertions)]
            dev_demos(app.handle(), osd_demo);

            // Arrancada por Windows al iniciar sesión: solo widget, aviso de
            // Bloq Mayús y bandeja. Abierta a mano, RG Tools. El reproductor
            // (WebView2, cientos de MB) no se crea hasta que se pide.
            tray::build(app, prefs, config_dir.as_deref())?;
            if !autostart::launched_at_login() && !settings_demo && !osd_demo {
                tray::open_settings(app.handle());
            }
            if settings_demo && !search_demo {
                tray::open_settings(app.handle());
                // Y con MUSICRG_PLAYER_DEMO=1, el reproductor escondido (para
                // probar "Free memory when idle" con MUSICRG_IDLE_SECS).
                if std::env::var_os("MUSICRG_PLAYER_DEMO").is_some() {
                    open_player(app.handle(), false);
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Maximizar suspende "Always on top"; restaurar lo devuelve.
            if let WindowEvent::Resized(_) = event {
                if let Some(win) = window.app_handle().get_webview_window(window.label()) {
                    on_top::apply(&win);
                }
            }
            // Cerrar = esconder en la bandeja; la música sigue, salvo con "Free
            // memory when idle" en "Instant" (ver `player`). "Quit" está en el menú.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                player::set_hidden(true);
                if let Some(win) = window.app_handle().get_webview_window(window.label()) {
                    set_low_memory(&win, true);
                }
            }
        })
        .build(tauri::generate_context!());
    match result {
        Ok(app) => app.run(|_, event| {
            // Descargar el reproductor (o tenerlo apagado) deja la app sin
            // ventanas de Tauri, y eso no es salir: MusicRG sigue en la
            // bandeja. Solo sale con "Quit" (`exit(0)` trae código).
            if let tauri::RunEvent::ExitRequested { api, code: None, .. } = event {
                api.prevent_exit();
            }
        }),
        Err(e) => {
            log::line(&format!("failed to start: {e}"));
            std::process::exit(1);
        }
    }
}

/// Lo que suena en otras apps (navegador, Spotify...) para el widget y para la
/// cabecera del menú.
fn spawn_media(handle: AppHandle) {
    media::spawn(move |np, own| {
        if media::OWN_FROM_PAGE.load(std::sync::atomic::Ordering::Relaxed) {
            player::set_ext_playing(np.playing);
            handle.state::<Header>().set_ext(&np);
            overlay::external(np);
            return;
        }
        // Spotify, YouTube Music...: la página no cuenta nada; su
        // sesión multimedia hace de "lo que suena en MusicRG".
        let (mine, other) = if own { (np, NowPlaying::default()) } else { (NowPlaying::default(), np) };
        player::set_own_playing(mine.playing);
        player::set_ext_playing(other.playing);
        let header = handle.state::<Header>();
        header.set_own(&mine);
        header.set_ext(&other);
        handle.state::<Overlay>().now_playing(mine);
        overlay::external(other);
    });
}

/// Solo en desarrollo: `MUSICRG_DEMO=1` finge una canción sonando para probar
/// el widget sin tocar el reproductor; `MUSICRG_OSD_DEMO=1` alterna el aviso.
#[cfg(debug_assertions)]
fn dev_demos(app: &AppHandle, osd_demo: bool) {
    if std::env::var_os("MUSICRG_DEMO").is_some() {
        app.state::<Overlay>().now_playing(NowPlaying {
            playing: true,
            title: "Dark Dream (RG Tools demo)".into(),
            artist: "Test artist".into(),
            art: std::env::var("MUSICRG_DEMO_ART").unwrap_or_default(),
            pos: 60.0,
            dur: 200.0,
        });
    }
    if osd_demo {
        let handle = app.clone();
        let slow: f32 = std::env::var("MUSICRG_OSD_SLOW").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);
        std::thread::spawn(move || {
            let mut on = true;
            loop {
                std::thread::sleep(std::time::Duration::from_secs_f32(1.0));
                handle.state::<Overlay>().demo_osd(on);
                std::thread::sleep(std::time::Duration::from_secs_f32(2.2 * slow));
                on = !on;
            }
        });
    }
}

fn show(app: &AppHandle) {
    // Sin reproductor, "mostrar MusicRG" es abrir sus ajustes.
    if player::off(app) {
        tray::open_settings(app);
        return;
    }
    match app.get_webview_window("main") {
        Some(win) => {
            set_low_memory(&win, false);
            player::set_hidden(false);
            let _ = win.unminimize();
            let _ = win.show();
            let _ = win.set_focus();
        }
        None => open_player(app, true),
    }
}

/// Crea la ventana del reproductor (la página de Apple Music). Se hace en
/// otro hilo: crear un WebView2 desde un evento del hilo principal puede
/// bloquear la app en Windows.
fn open_player(app: &AppHandle, visible: bool) {
    static OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if OPENING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        if app.get_webview_window("main").is_none() {
            if let Err(e) = build_player(&app, visible) {
                log::line(&format!("player: cannot open: {e}"));
            }
        }
        OPENING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

fn build_player(app: &AppHandle, visible: bool) -> Result<(), Box<dyn std::error::Error>> {
    // El tema con el acento elegido; el theme.css del usuario va después y manda.
    let accent = settings::css_hex(settings::accent());
    let theme = THEME_CSS.replace("#ff4d6d", &accent);
    let css = match app.path().config_dir() {
        Ok(dir) => {
            let user = std::fs::read_to_string(dir.join("MusicRG").join("theme.css")).unwrap_or_default();
            format!("{theme}\n{user}")
        }
        Err(_) => theme,
    };
    // Distinto en cada ventana: el acento que guarda la página solo vale para
    // sus recargas, no para una ventana creada después con otro color.
    let born = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_millis());
    // Reproductor apagado (Off): ni ventana ni procesos de WebView2.
    let Some(url) = player::url(app) else { return Ok(()) };
    let scripts = player::scripts(&url);
    let apple = scripts.shell;
    media::OWN_FROM_PAGE.store(apple, std::sync::atomic::Ordering::Relaxed);
    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.parse()?));
    // El puente de medios va en todas las webs: da `window.__rg` (play/pausa,
    // siguiente, seek) sin acceso a los comandos de la app.
    let mut script = if scripts.bridge { MEDIA_BRIDGE_JS.to_string() } else { String::new() };
    if apple {
        // Sin barra de título: la página ocupa toda la ventana y shell.js
        // pone los botones de minimizar / maximizar / cerrar.
        let style = format!("\"{}\"", tray::current(app).style.key());
        script.push('\n');
        script.push_str(
            &SHELL_JS
                .replace("__RG_CSS__", &serde_json::to_string(&css)?)
                .replace("__RG_DYNAMIC__", &style)
                .replace("__RG_ACCENT__", &format!("\"{accent}@{born}\"")),
        );
        builder = builder.decorations(false);
    }
    // Otro servicio: su web tal cual, con la barra de título de Windows.
    builder = builder.initialization_script(&script);
    let win = builder
        .title("RG Tools")
        .visible(visible)
        .inner_size(1180.0, 760.0)
        .min_inner_size(420.0, 320.0)
        .center()
        .shadow(true)
        .theme(Some(Theme::Dark))
        .background_color(tauri::webview::Color(BG.0, BG.1, BG.2, 255))
        .additional_browser_args(&browser_args())
        .always_on_top(on_top::wanted())
        .build()?;
    on_top::created();
    remember_browser_pid(&win);
    player::set_hidden(!visible);
    if visible {
        let _ = win.set_focus();
    } else {
        set_low_memory(&win, true);
    }
    Ok(())
}

/// Con la ventana en la bandeja, pide a WebView2 que suelte la memoria que
/// pueda (caches, páginas inactivas). El audio sigue sonando.
#[cfg(windows)]
fn set_low_memory(win: &WebviewWindow, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows_core::Interface;
    let level =
        if low { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL };
    let _ = win.with_webview(move |wv| {
        // SAFETY: Tauri llama a esto en el hilo de la interfaz, con el
        // controlador de WebView2 vivo durante todo el cierre.
        unsafe {
            if let Ok(core) = wv.controller().CoreWebView2() {
                if let Ok(core) = core.cast::<ICoreWebView2_19>() {
                    let _ = core.SetMemoryUsageTargetLevel(level);
                }
            }
        }
    });
}

/// El widget captura el audio del árbol de procesos de WebView2.
#[cfg(windows)]
fn remember_browser_pid(win: &WebviewWindow) {
    let _ = win.with_webview(|wv| {
        let mut pid = 0u32;
        // SAFETY: Tauri llama a esto en el hilo de la interfaz, con el
        // controlador vivo; `pid` es una variable local que vive toda la llamada.
        let ok = unsafe { wv.controller().CoreWebView2().and_then(|core| core.BrowserProcessId(&raw mut pid)) };
        if ok.is_ok() {
            audio::BROWSER_PID.store(pid, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

#[cfg(not(windows))]
fn remember_browser_pid(_: &WebviewWindow) {}

#[cfg(not(windows))]
fn set_low_memory(_: &WebviewWindow, _: bool) {}
