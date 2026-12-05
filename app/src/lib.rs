//! The Modemist app: the local server of `modemist-host` (hub + routing +
//! setup wizard + the page) running in-process, shown in a Tauri window.
//! The page needs no Tauri APIs; the menu bar / tray icon and the system
//! notifications follow the hub's events from here. Clicking the icon opens
//! the page's menu bar panel (`#/tray`) in a small window under it.
//! `/api/v1/app/prefs` is the app's own: the page's language (for the menu
//! and the notifications) and opening at login.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use modemist_host::hub::{Hub, HubConfig};
use modemist_host::scan::Scanner;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_notification::NotificationExt;

#[cfg(target_os = "android")]
mod android;

/// Started at login: only the menu bar / tray icon, no window.
#[cfg(desktop)]
const AT_LOGIN: &str = "--at-login";

/// The page is in English (it says so through `/api/v1/app/prefs`).
static EN: AtomicBool = AtomicBool::new(false);

/// The menu / notification text in the page's language.
fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if EN.load(Ordering::Relaxed) { en } else { zh }
}

/// The tray menu's items, to rename them with the language.
#[cfg(desktop)]
struct TrayMenu(tauri::menu::MenuItem<tauri::Wry>, tauri::menu::MenuItem<tauri::Wry>);

fn set_lang(app: &AppHandle, en: bool) {
    if EN.swap(en, Ordering::Relaxed) == en {
        return;
    }
    #[cfg(desktop)]
    if let Some(m) = app.try_state::<TrayMenu>() {
        let _ = m.0.set_text(tr("显示窗口", "Show Window"));
        let _ = m.1.set_text(tr("退出", "Quit"));
    }
    let _ = app;
}

/// Open at login: None where the platform has no such thing (Android).
fn autostart(app: &AppHandle) -> Option<bool> {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        app.autolaunch().is_enabled().ok()
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
        None
    }
}

fn set_autostart(app: &AppHandle, on: bool) -> Result<(), String> {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        let l = app.autolaunch();
        if on { l.enable() } else { l.disable() }.map_err(|e| e.to_string())
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, on);
        Err("not on this system".into())
    }
}

fn prefs_now(app: &AppHandle) -> Response {
    let lang = if EN.load(Ordering::Relaxed) { "en" } else { "zh" };
    modemist_http::json(StatusCode::OK, &json!({"lang": lang, "autostart": autostart(app)}))
}

/// `GET /api/v1/app/prefs`: `{"lang", "autostart": bool | null}`.
async fn prefs_get(State(app): State<AppHandle>) -> Response {
    prefs_now(&app)
}

/// `POST /api/v1/app/prefs {"lang"?: "zh" | "en", "autostart"?: bool}`.
async fn prefs_set(State(app): State<AppHandle>, body: Body) -> Response {
    let v: Value = match modemist_http::read_json(body, 1 << 10).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(l) = v["lang"].as_str() {
        set_lang(&app, l == "en");
    }
    if let Some(on) = v["autostart"].as_bool()
        && let Err(e) = set_autostart(&app, on)
    {
        return modemist_http::error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    prefs_now(&app)
}

/// Where the page is served: 7280 when free (a stable origin keeps the
/// page's own storage across launches), else any free port.
async fn listen() -> std::io::Result<tokio::net::TcpListener> {
    match tokio::net::TcpListener::bind("127.0.0.1:7280").await {
        Ok(l) => Ok(l),
        Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await,
    }
}

fn scanner(app: &AppHandle, profiles: &modemist_cap::Profiles) -> (Arc<dyn Scanner>, bool) {
    // Development without hardware: MODEMIST_FAKE=N on the desktop, or a
    // build with the `fake` feature (Android, where there is no env).
    let fake = if cfg!(feature = "fake") { Some(2) } else { std::env::var("MODEMIST_FAKE").ok().and_then(|v| v.parse::<usize>().ok()) };
    if let Some(n) = fake.filter(|n| *n > 0) {
        return (Arc::new(modemist_host::scan::FakeScanner::with_modules(n)), true);
    }
    let _ = app;
    // Windows: the AT port is a COM port (vendor driver) or a WinUSB
    // interface; the scanner also says which drivers are missing.
    #[cfg(windows)]
    {
        (Arc::new(modemist_host::windev::WinScanner::new(Arc::new(profiles.registry().clone()))), false)
    }
    #[cfg(not(any(target_os = "android", windows)))]
    {
        (Arc::new(modemist_host::scan::UsbScanner::new(Arc::new(profiles.registry().clone()))), false)
    }
    #[cfg(target_os = "android")]
    {
        let usb = app.state::<android::UsbHandle>().0.clone();
        (Arc::new(android::AndroidScanner { usb, profiles: Arc::new(profiles.registry().clone()) }), false)
    }
}

async fn start(app: AppHandle, data: PathBuf) -> std::io::Result<(String, Arc<Hub>)> {
    let profiles = modemist_cap::Profiles::builtin();
    let (scanner, fake) = scanner(&app, &profiles);
    let installed = Arc::new(modemist_host::install::Installed::open(data.join("installed.json")));
    let mut cfg = HubConfig::new(scanner, profiles);
    let inst = installed.clone();
    cfg.installed = Arc::new(move |id: &str| inst.get(id).is_some());
    // The module build of the capability, bundled as a resource.
    cfg.module_binary = app
        .path()
        .resource_dir()
        .ok()
        .map(|d| d.join("resources").join("modemist-cap-armv7"))
        .filter(|p| p.exists());
    // Files for modules that profiles name in install.files (e.g. a call
    // sound helper), bundled under resources/kit.
    cfg.module_kit = app.path().resource_dir().ok().map(|d| d.join("resources").join("kit")).filter(|p| p.is_dir());
    cfg.log = Some(Arc::new(|m: &str| eprintln!("modemist: {m}")));
    if fake {
        cfg.remote = Arc::new(|_, _| Box::pin(async { None }));
        cfg.sound = Some(Arc::new(modemist_media::Loopback { delay: Duration::ZERO, beep: true }));
        cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
        cfg.setup.nics = Arc::new(|_| Box::pin(async { Err(modemist_host::setup::NicError::NotUsb) }));
    } else {
        cfg.data = Some(data.clone());
        cfg.setup.store = Some(Arc::new(modemist_host::setup::FileStore::new(data.join("setup.json"))));
        // modules whose call sound is on their USB sound card (uac_at)
        if modemist_soundcard::SUPPORTED {
            #[cfg(target_os = "android")]
            modemist_soundcard::set_lister(android::sound_lister(app.state::<android::UsbHandle>().0.clone()));
            cfg.sound_card = Some(Arc::new(modemist_soundcard::source));
        }
    }
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = listen().await?;
    let url = format!("http://{}/", ln.local_addr()?);
    let own = axum::Router::new()
        .route("/api/v1/app/prefs", axum::routing::get(prefs_get).post(prefs_set))
        .with_state(app.clone());
    let base = modemist_http::guarded(own, modemist_http::Hosts::default())
        .merge(modemist_host::router::router_with(hub.clone(), Arc::new(|_| None), Some(installed)));
    // Remote access (off until turned on in the settings): the same router
    // from outside, over HTTPS with the API key.
    let remote = modemist_host::remote::Remote::new(data.join("remote"), base.clone(), Some(Arc::new(|m: &str| eprintln!("modemist: {m}")))).await;
    let app = base.merge(remote.routes());
    tokio::spawn(async move {
        if let Err(e) = modemist_http::serve(ln, app, None).await {
            eprintln!("modemist: server: {e}");
        }
    });
    Ok((url, hub))
}

#[cfg(desktop)]
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Follows the hub: the menu bar icon shows the best signal, and new
/// messages and incoming calls become system notifications.
async fn follow(app: AppHandle, hub: Arc<Hub>) {
    let mut rx = hub.subscribe();
    let mut seen_sms: HashMap<String, HashSet<String>> = HashMap::new();
    let mut ringing: HashMap<String, bool> = HashMap::new();
    let mut rssi: HashMap<String, Option<i64>> = HashMap::new();
    loop {
        let ev = match rx.recv().await {
            Ok(v) => v,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        let module = ev["module"].as_str().unwrap_or("").to_string();
        match ev["type"].as_str() {
            Some("state") => {
                let st = &ev["state"];
                let v = if st["connected"] == Value::Bool(true) { st["signal"]["rssi_dbm"].as_i64() } else { None };
                rssi.insert(module, v);
                let best = rssi.values().flatten().max().copied();
                tray_signal(&app, best);
            }
            Some("sms") => {
                let msgs = ev["sms"]["messages"].as_array().cloned().unwrap_or_default();
                let first = !seen_sms.contains_key(&module);
                let seen = seen_sms.entry(module).or_default();
                for m in msgs {
                    let Some(id) = m["id"].as_str() else { continue };
                    if seen.insert(id.to_string()) && !first && m["direction"] == "in" && m["unread"] == Value::Bool(true) {
                        let peer = m["peer"].as_str().unwrap_or("");
                        let text = m["text"].as_str().unwrap_or("");
                        let title = format!("{} {peer}", tr("短信", "SMS from"));
                        let _ = app.notification().builder().title(title).body(text).show();
                    }
                }
            }
            Some("call") => {
                let c = &ev["call"];
                let now = c["status"] == "incoming";
                let was = ringing.insert(module, now).unwrap_or(false);
                if now && !was {
                    let number = c["number"].as_str().filter(|n| !n.is_empty()).unwrap_or(tr("未知号码", "Unknown number"));
                    let _ = app.notification().builder().title(tr("来电", "Incoming call")).body(number).show();
                }
            }
            _ => {}
        }
    }
}

/// The menu bar icon from the signal (dBm); None = no module / no signal.
fn tray_signal(app: &AppHandle, dbm: Option<i64>) {
    #[cfg(target_os = "macos")]
    if let Some(tray) = app.tray_by_id("main") {
        let lit = match dbm {
            Some(d) if d >= -85 => 2,
            Some(d) if d >= -100 => 1,
            _ => 0,
        };
        let _ = app.run_on_main_thread(move || tray_template(&tray, lit));
    }
    let _ = (app, dbm);
}

/// macOS menu bar icon (Stitch "多平台图标与 Menu Bar 规范"): the outline
/// SIM card as a template image, so it follows the menu bar's light / dark;
/// its two arcs light up with the signal (0, 1 or 2 lit). Drawn by
/// icons/src/make.py at 18 pt @2x.
#[cfg(target_os = "macos")]
fn tray_template(tray: &tauri::tray::TrayIcon, lit: usize) {
    const ART: [&[u8]; 3] = [include_bytes!("../icons/tray-0.png"), include_bytes!("../icons/tray-1.png"), include_bytes!("../icons/tray-2.png")];
    if let Ok(img) = tauri::image::Image::from_bytes(ART[lit.min(2)]) {
        let _ = tray.set_icon_templated(Some(img));
    }
}

/// The menu bar panel (Stitch "Modemist · 菜单栏弹窗"): the page as `#/tray`
/// in a small borderless window under the icon, on macOS over the system's
/// popover material. The page asks for things by navigating to
/// `/__app/<what>?…` (size, open, hide, quit); those navigations are caught
/// here and cancelled, so the page needs no Tauri APIs.
#[cfg(desktop)]
mod panel {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, Rect, Url, WebviewUrl, WebviewWindowBuilder};

    pub const LABEL: &str = "tray";
    /// When the panel last hid itself on losing focus: a click on the icon
    /// takes the focus first, and must not open it again right away.
    static HIDDEN_AT: Mutex<Option<Instant>> = Mutex::new(None);

    pub fn build(app: &AppHandle, base: &str) -> Result<(), Box<dyn std::error::Error>> {
        let fx = cfg!(target_os = "macos");
        let url: Url = format!("{base}#/tray{}", if fx { "?fx=1" } else { "" }).parse()?;
        let h = app.clone();
        let win = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(url))
            .title("Modemist")
            .inner_size(if fx { 340.0 } else { 360.0 }, 320.0)
            .decorations(false)
            .resizable(false)
            .maximizable(false)
            .minimizable(false)
            .skip_taskbar(true)
            .always_on_top(true)
            .visible_on_all_workspaces(true)
            .visible(false)
            .focused(false)
            .transparent(true)
            .shadow(fx)
            .on_navigation(move |u| command(&h, u));
        #[cfg(target_os = "macos")]
        let win = {
            use tauri::utils::config::WindowEffectsConfig;
            use tauri::window::{Effect, EffectState};
            win.effects(WindowEffectsConfig { effects: vec![Effect::Popover], state: Some(EffectState::Active), radius: Some(12.0), color: None, interactive: false })
        };
        win.build()?;
        Ok(())
    }

    /// Opens the panel under (or, with the taskbar at the bottom, above) the
    /// icon, or closes it.
    pub fn toggle(app: &AppHandle, icon: Rect) {
        let Some(win) = app.get_webview_window(LABEL) else { return };
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
            return;
        }
        if HIDDEN_AT.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
            return;
        }
        let scale = win.scale_factor().unwrap_or(1.0);
        let p = icon.position.to_physical::<f64>(scale);
        let s = icon.size.to_physical::<f64>(scale);
        let size = win.outer_size().unwrap_or_default();
        let (w, h) = (size.width as f64, size.height as f64);
        let mut x = p.x + s.width / 2.0 - w / 2.0;
        let mut y = p.y + s.height + 4.0 * scale;
        if let Ok(Some(m)) = app.monitor_from_point(p.x + s.width / 2.0, p.y + s.height / 2.0) {
            let (mx, my) = (m.position().x as f64, m.position().y as f64);
            let (mw, mh) = (m.size().width as f64, m.size().height as f64);
            x = x.clamp(mx + 6.0 * scale, (mx + mw - w - 6.0 * scale).max(mx));
            if p.y > my + mh / 2.0 {
                y = p.y - h - 4.0 * scale;
            }
        }
        let _ = win.set_position(PhysicalPosition::new(x, y));
        let _ = win.show();
        let _ = win.set_focus();
    }

    pub fn hide(app: &AppHandle) {
        if let Some(win) = app.get_webview_window(LABEL) {
            if win.is_visible().unwrap_or(false) {
                *HIDDEN_AT.lock().unwrap() = Some(Instant::now());
                let _ = win.hide();
            }
        }
    }

    /// `/__app/<what>` from the panel's page: do it and cancel the navigation.
    fn command(app: &AppHandle, u: &Url) -> bool {
        let Some(what) = u.path().strip_prefix("/__app/") else { return true };
        let what = what.to_string();
        let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
        let h = app.clone();
        let _ = app.run_on_main_thread(move || run(&h, &what, &q));
        false
    }

    fn run(app: &AppHandle, what: &str, q: &HashMap<String, String>) {
        let num = |k: &str| q.get(k).and_then(|v| v.parse::<f64>().ok());
        match what {
            "size" => {
                if let (Some(w), Some(h), Some(win)) = (num("w"), num("h"), app.get_webview_window(LABEL)) {
                    let _ = win.set_size(LogicalSize::new(w.clamp(200.0, 600.0), h.clamp(80.0, 900.0)));
                }
            }
            "open" => {
                hide(app);
                super::show_main(app);
                let page = q.get("page").map(String::as_str).unwrap_or("");
                if let (false, Some(main)) = (page.is_empty(), app.get_webview_window("main")) {
                    let module = q.get("module").map(String::as_str).unwrap_or("");
                    let js = format!(
                        "if ({m}) selectModule({m}); go({p});",
                        m = serde_json::to_string(module).unwrap_or_default(),
                        p = serde_json::to_string(page).unwrap_or_default()
                    );
                    let _ = main.eval(&js);
                }
            }
            "hide" => hide(app),
            "quit" => app.exit(0),
            _ => {}
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Started elevated to set up a driver (Windows): do that and stop.
    #[cfg(windows)]
    if let Some(code) = modemist_host::windev::helper_main() {
        std::process::exit(code);
    }
    let builder = tauri::Builder::default();
    // first, so a second launch stops before it starts anything
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec![AT_LOGIN])));
    let builder = builder.plugin(tauri_plugin_notification::init());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::plugin());
    let builder = builder.setup(|app| {
        let data = app.path().app_data_dir()?;
        let (url, hub) = tauri::async_runtime::block_on(start(app.handle().clone(), data))?;
        let win = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.parse()?));
        #[cfg(desktop)]
        let win = win
            .title("Modemist")
            .inner_size(1000.0, 760.0)
            .min_inner_size(380.0, 560.0)
            .visible(!std::env::args().any(|a| a == AT_LOGIN));
        win.build()?;
        #[cfg(desktop)]
        panel::build(app.handle(), &url)?;
        #[cfg(desktop)]
        {
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
            let show = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            app.manage(TrayMenu(show.clone(), quit.clone()));
            let tray = TrayIconBuilder::with_id("main");
            #[cfg(not(target_os = "macos"))]
            let tray = tray.icon(app.default_window_icon().cloned().expect("icon"));
            #[cfg(target_os = "macos")]
            let tray = tray.icon_templated(tauri::image::Image::from_bytes(include_bytes!("../icons/tray-0.png"))?);
            let tray = tray
                .tooltip("Modemist")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, e| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } = e {
                        panel::toggle(tray.app_handle(), rect);
                    }
                })
                .on_menu_event(|app, e| match e.id().as_ref() {
                    "show" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            let _ = tray;
        }
        tauri::async_runtime::spawn(follow(app.handle().clone(), hub));
        // Development: MODEMIST_PANEL=1 opens the menu bar panel once, 3 s
        // after start, to look at it without clicking the icon.
        #[cfg(desktop)]
        if std::env::var_os("MODEMIST_PANEL").is_some() {
            let h = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                let h2 = h.clone();
                let _ = h.run_on_main_thread(move || {
                    if let Some(rect) = h2.tray_by_id("main").and_then(|t| t.rect().ok().flatten()) {
                        panel::toggle(&h2, rect);
                    }
                });
            });
        }
        Ok(())
    });
    #[cfg(desktop)]
    let builder = builder.on_window_event(|w, e| match e {
        // Closing the window hides it; the tray icon keeps the app running.
        tauri::WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            let _ = w.hide();
        }
        // The menu bar panel goes away when it loses focus, like a menu.
        tauri::WindowEvent::Focused(false) if w.label() == panel::LABEL => panel::hide(w.app_handle()),
        _ => {}
    });
    builder.build(tauri::generate_context!()).expect("error while building the Modemist app").run(|_app, _e| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = _e {
            show_main(_app);
        }
    });
}
