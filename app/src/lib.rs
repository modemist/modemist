//! The Modemist app: the local server of `modemist-host` (hub + routing +
//! setup wizard + the page) running in-process, shown in a Tauri window.
//! The page needs no Tauri APIs; the menu bar / tray icon and the system
//! notifications follow the hub's events from here.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use modemist_host::hub::{Hub, HubConfig};
use modemist_host::scan::Scanner;
use serde_json::Value;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_notification::NotificationExt;

#[cfg(target_os = "android")]
mod android;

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
    #[cfg(not(target_os = "android"))]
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
    let app = modemist_host::router::router_with(hub.clone(), Arc::new(|_| None), Some(installed));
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
                        let _ = app.notification().builder().title(format!("短信 {peer}")).body(text).show();
                    }
                }
            }
            Some("call") => {
                let c = &ev["call"];
                let now = c["status"] == "incoming";
                let was = ringing.insert(module, now).unwrap_or(false);
                if now && !was {
                    let number = c["number"].as_str().unwrap_or("未知号码");
                    let _ = app.notification().builder().title("来电").body(number).show();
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
        let level = dbm.map(|d| match d {
            d if d >= -75 => 1.0,
            d if d >= -85 => 0.75,
            d if d >= -95 => 0.5,
            _ => 0.25,
        });
        let _ = app.run_on_main_thread(move || tray_symbol(&tray, level));
    }
    let _ = (app, dbm);
}

/// macOS menu bar icon as an SF Symbol (vector, follows light / dark mode):
/// signal bars lit by `level` 0.0–1.0, or a struck-through antenna when None.
#[cfg(target_os = "macos")]
fn tray_symbol(tray: &tauri::tray::TrayIcon, level: Option<f64>) {
    let _ = tray.with_inner_tray_icon(move |t| {
        use objc2::MainThreadMarker;
        use objc2_app_kit::NSImage;
        use objc2_foundation::NSString;
        let (Some(item), Some(mtm)) = (t.ns_status_item(), MainThreadMarker::new()) else { return };
        let Some(button) = item.button(mtm) else { return };
        let desc = NSString::from_str("Modemist");
        #[allow(unused_unsafe)]
        let img = unsafe {
            match level {
                Some(v) => NSImage::imageWithSystemSymbolName_variableValue_accessibilityDescription(
                    &NSString::from_str("cellularbars"),
                    v,
                    Some(&desc),
                ),
                None => NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str("antenna.radiowaves.left.and.right.slash"),
                    Some(&desc),
                ),
            }
        };
        if let Some(img) = img {
            img.setTemplate(true);
            button.setImage(Some(&img));
        }
        // tray-icon catches clicks with its own transparent view, sized only
        // when the icon goes through tray-icon; we set the image ourselves,
        // so make that view fill the button and follow its size.
        use objc2_app_kit::NSAutoresizingMaskOptions as M;
        for v in button.subviews().iter() {
            if v.class().name().to_bytes() == b"TaoTrayTarget" {
                v.setFrame(button.bounds());
                v.setAutoresizingMask(M::ViewWidthSizable | M::ViewHeightSizable);
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default().plugin(tauri_plugin_notification::init());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::plugin());
    let builder = builder.setup(|app| {
        let data = app.path().app_data_dir()?;
        let (url, hub) = tauri::async_runtime::block_on(start(app.handle().clone(), data))?;
        let win = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.parse()?));
        #[cfg(desktop)]
        let win = win.title("Modemist").inner_size(1000.0, 760.0).min_inner_size(380.0, 560.0);
        win.build()?;
        #[cfg(desktop)]
        {
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::TrayIconBuilder;
            let show = MenuItem::with_id(app, "show", "显示窗口", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let tray = TrayIconBuilder::with_id("main");
            #[cfg(not(target_os = "macos"))]
            let tray = tray.icon(app.default_window_icon().cloned().expect("icon"));
            let tray = tray
                .tooltip("Modemist")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, e| match e.id().as_ref() {
                    "show" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            #[cfg(target_os = "macos")]
            tray_symbol(&tray, None);
            let _ = tray;
        }
        tauri::async_runtime::spawn(follow(app.handle().clone(), hub));
        Ok(())
    });
    #[cfg(desktop)]
    let builder = builder.on_window_event(|w, e| {
        // Closing the window hides it; the tray icon keeps the app running.
        if let tauri::WindowEvent::CloseRequested { api, .. } = e {
            api.prevent_close();
            let _ = w.hide();
        }
    });
    builder.build(tauri::generate_context!()).expect("error while building the Modemist app").run(|_app, _e| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = _e {
            show_main(_app);
        }
    });
}
