//! `modemist serve`: the app's local server without a window (the Tauri app
//! runs the same thing in-process). For development and tests.
//!
//!     modemist serve [--listen 127.0.0.1:7280] [--fake N | --tty PATH|COMn | --dev SEL [--if N]]
//!                    [--data DIR | --data :memory:] [--poll 5s] [--module-binary PATH] [--module-kit DIR] [--remote DIR]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use modemist_host::hub::{Hub, HubConfig};
use modemist_host::scan::{FakeScanner, Scanner, TtyScanner, UsbScanner};

fn usage() -> ! {
    eprintln!(
        "usage: modemist serve [--listen 127.0.0.1:7280] [--fake N | --tty PATH|COMn | --dev VID:PID|BUS.ADDR|COMn [--if N]] [--data DIR|:memory:] [--poll 5s] [--module-binary PATH] [--module-kit DIR] [--remote DIR]"
    );
    std::process::exit(2)
}

fn duration(s: &str) -> Option<Duration> {
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = n.parse().ok()?;
    Some(match unit {
        "ms" => Duration::from_millis(n),
        "s" | "" => Duration::from_secs(n),
        "m" => Duration::from_secs(n * 60),
        _ => return None,
    })
}

pub fn config_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Modemist"))
    } else if cfg!(target_os = "macos") {
        home.map(|h| h.join("Library/Application Support/Modemist"))
    } else if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        Some(PathBuf::from(x).join("Modemist"))
    } else {
        home.map(|h| h.join(".config/Modemist"))
    }
}

/// `modemist adb-shell [--dev VID:PID|BUS.ADDR] CMD…`: runs shell commands
/// over a module's ADB interface (development: looking inside a module).
/// `--push LOCAL:REMOTE[:MODE]` (repeatable, octal mode, default 644) copies
/// files in first.
async fn adb_shell(mut args: impl Iterator<Item = String>) {
    let mut sel = None;
    let mut cmds = vec![];
    let mut pushes = vec![];
    while let Some(a) = args.next() {
        if a == "--dev" {
            sel = args.next();
        } else if a == "--push" {
            pushes.push(args.next().unwrap_or_else(|| usage()));
        } else {
            cmds.push(a);
        }
    }
    let devs = modemist_host::usb::list(None).unwrap_or_else(|e| {
        eprintln!("modemist adb-shell: {e}");
        std::process::exit(1)
    });
    let dev = devs
        .into_iter()
        .filter(|d| match &sel {
            Some(s) => d.key == *s || format!("{:04x}:{:04x}", d.vid, d.pid).eq_ignore_ascii_case(s),
            None => modemist_host::usb::is_cellular_vendor(d.vid),
        })
        .find(|d| modemist_host::install::adb_interface(&d.interfaces).is_some())
        .unwrap_or_else(|| {
            eprintln!("modemist adb-shell: no module with an ADB interface");
            std::process::exit(1)
        });
    let n = modemist_host::install::adb_interface(&dev.interfaces).unwrap();
    let h = dev.open().unwrap_or_else(|e| {
        eprintln!("modemist adb-shell: {e}");
        std::process::exit(1)
    });
    let s = modemist_host::usb::UsbStream::open(&h, n, format!("usb {} adb", dev.key)).unwrap_or_else(|e| {
        eprintln!("modemist adb-shell: interface {n}: {e}");
        std::process::exit(1)
    });
    let mut adb = modemist_adb::Adb::connect(s, Duration::from_secs(5)).await.unwrap_or_else(|e| {
        eprintln!("modemist adb-shell: {e}");
        std::process::exit(1)
    });
    eprintln!("# {} ({:04x}:{:04x}, interface {n}): {}", dev.key, dev.vid, dev.pid, adb.banner);
    for p in pushes {
        let mut it = p.splitn(3, ':');
        let (Some(local), Some(remote)) = (it.next(), it.next()) else { usage() };
        let mode = it.next().map(|m| u32::from_str_radix(m, 8).unwrap_or_else(|_| usage())).unwrap_or(0o644);
        let data = std::fs::read(local).unwrap_or_else(|e| {
            eprintln!("modemist adb-shell: {local}: {e}");
            std::process::exit(1)
        });
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs() as u32).unwrap_or(0);
        match adb.push(&data, remote, mode, now).await {
            Ok(()) => println!("pushed {local} -> {remote} ({} bytes, {mode:o})", data.len()),
            Err(e) => {
                eprintln!("modemist adb-shell: push {remote}: {e}");
                std::process::exit(1)
            }
        }
    }
    for c in cmds {
        println!("$ {c}");
        match adb.shell(&c).await {
            Ok(out) => print!("{}", String::from_utf8_lossy(&out)),
            Err(e) => println!("[{e}]"),
        }
    }
}

/// `modemist install --binary PATH [--dev SEL] [--at DEV] [--iface IF]
/// [--prepare SHELL] [--flags FLAGS] [--secret-file PATH]`: copies the
/// capability into a module over ADB and starts it (development; the app
/// does the same from its page).
async fn install_cmd(mut args: impl Iterator<Item = String>) {
    let mut plan = modemist_host::install::Plan::default();
    let (mut sel, mut binary, mut secret_file) = (None, None, None);
    let mut kit: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        let mut v = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--dev" => sel = Some(v()),
            "--binary" => binary = Some(v()),
            "--kit" => kit = Some(PathBuf::from(v())),
            "--at" => plan.at = v(),
            "--iface" => plan.iface = v(),
            "--dir" => plan.dir = v(),
            "--prepare" => plan.prepare = Some(v()),
            "--flags" => plan.flags = v(),
            "--secret-file" => secret_file = Some(v()),
            _ => usage(),
        }
    }
    let binary = std::fs::read(binary.unwrap_or_else(|| usage())).unwrap_or_else(|e| {
        eprintln!("modemist install: {e}");
        std::process::exit(1)
    });
    let devs = modemist_host::usb::list(None).unwrap_or_else(|e| {
        eprintln!("modemist install: {e}");
        std::process::exit(1)
    });
    let dev = devs
        .into_iter()
        .filter(|d| match &sel {
            Some(s) => d.key == *s || format!("{:04x}:{:04x}", d.vid, d.pid).eq_ignore_ascii_case(s),
            None => modemist_host::usb::is_cellular_vendor(d.vid),
        })
        .find(|d| modemist_host::install::adb_interface(&d.interfaces).is_some())
        .unwrap_or_else(|| {
            eprintln!("modemist install: no module with an ADB interface");
            std::process::exit(1)
        });
    let n = modemist_host::install::adb_interface(&dev.interfaces).unwrap();
    let h = dev.open().unwrap_or_else(|e| {
        eprintln!("modemist install: {e}");
        std::process::exit(1)
    });
    let s = modemist_host::usb::UsbStream::open(&h, n, format!("usb {} adb", dev.key)).unwrap_or_else(|e| {
        eprintln!("modemist install: interface {n}: {e}");
        std::process::exit(1)
    });
    let mut adb = modemist_adb::Adb::connect(s, Duration::from_secs(5)).await.unwrap_or_else(|e| {
        eprintln!("modemist install: {e}");
        std::process::exit(1)
    });
    let secret = modemist_host::install::new_secret();
    if let Some(p) = &secret_file {
        let _ = std::fs::write(p, &secret);
    }
    match modemist_host::install::install(&mut adb, &plan, &binary, &secret, kit.as_deref()).await {
        Ok(rep) => println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default()),
        Err(e) => {
            eprintln!("modemist install: {e}");
            std::process::exit(1)
        }
    }
}

#[tokio::main]
async fn main() {
    // Started elevated to set up a driver (Windows): do that and stop.
    if let Some(code) = modemist_host::windev::helper_main() {
        std::process::exit(code);
    }
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("serve") => {}
        Some("adb-shell") => return adb_shell(args).await,
        Some("install") => return install_cmd(args).await,
        _ => usage(),
    }
    let (mut listen, mut fake, mut tty, mut dev, mut iface, mut data, mut poll) =
        ("127.0.0.1:7280".to_string(), 0usize, None, None, None, None::<String>, Duration::from_secs(5));
    let mut module_binary = None;
    let mut module_kit = None;
    let mut remote_dir = None;
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| usage());
        match a.trim_start_matches('-') {
            "listen" => listen = val(),
            "fake" => fake = val().parse().unwrap_or_else(|_| usage()),
            "tty" => tty = Some(val()),
            "dev" => dev = Some(val()),
            "if" => iface = Some(val().parse::<u8>().unwrap_or_else(|_| usage())),
            "data" => data = Some(val()),
            "poll" => poll = duration(&val()).unwrap_or_else(|| usage()),
            "module-binary" => module_binary = Some(PathBuf::from(val())),
            "module-kit" => module_kit = Some(PathBuf::from(val())),
            "remote" => remote_dir = Some(PathBuf::from(val())),
            _ => usage(),
        }
    }
    let ip: std::net::IpAddr = listen.rsplit_once(':').and_then(|(h, _)| h.trim_matches(['[', ']']).parse().ok()).unwrap_or_else(|| usage());
    if !ip.is_loopback() {
        eprintln!("modemist serve: only loopback addresses are allowed");
        std::process::exit(2);
    }
    let profiles = modemist_cap::Profiles::builtin();
    let scanner: Arc<dyn Scanner> = if fake > 0 {
        Arc::new(FakeScanner::with_modules(fake))
    } else if let Some(t) = tty {
        Arc::new(TtyScanner { path: t })
    } else if cfg!(windows) {
        let mut c = modemist_host::windev::WinScanner::new(Arc::new(profiles.registry().clone()));
        c.only = dev;
        c.iface = iface;
        Arc::new(c)
    } else {
        let mut u = UsbScanner::new(Arc::new(profiles.registry().clone()));
        u.only = dev;
        u.iface = iface;
        Arc::new(u)
    };
    let mut cfg = HubConfig::new(scanner, profiles);
    cfg.poll = poll;
    cfg.data = match data.as_deref() {
        Some(":memory:") => None,
        Some(d) => Some(PathBuf::from(d)),
        None if fake > 0 => None,
        None => config_dir(),
    };
    cfg.log = Some(Arc::new(|m: &str| eprintln!("modemist: {m}")));
    if fake > 0 {
        cfg.remote = Arc::new(|_, _| Box::pin(async { None }));
        cfg.sound = Some(Arc::new(modemist_media::Loopback { delay: Duration::ZERO, beep: true }));
        cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
        cfg.setup.nics = Arc::new(|_| Box::pin(async { Err(modemist_host::setup::NicError::NotUsb) }));
    } else {
        if let Some(dir) = config_dir() {
            cfg.setup.store = Some(Arc::new(modemist_host::setup::FileStore::new(dir.join("setup.json"))));
        }
        // modules whose call sound is on their USB sound card (uac_at)
        if modemist_soundcard::SUPPORTED {
            cfg.sound_card = Some(Arc::new(modemist_soundcard::source));
        }
    }
    let installed = Arc::new(match (fake > 0, config_dir()) {
        (false, Some(dir)) => modemist_host::install::Installed::open(dir.join("installed.json")),
        _ => modemist_host::install::Installed::memory(),
    });
    let inst = installed.clone();
    cfg.installed = Arc::new(move |id: &str| inst.get(id).is_some());
    cfg.module_binary = module_binary;
    cfg.module_kit = module_kit;
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| {
        eprintln!("modemist serve: {listen}: {e}");
        std::process::exit(1)
    });
    eprintln!("modemist: http://{}/", ln.local_addr().unwrap());
    let mut app = modemist_host::router::router_with(hub, Arc::new(|_| None), Some(installed));
    if let Some(dir) = remote_dir {
        let remote = modemist_host::remote::Remote::new(dir, app.clone(), Some(Arc::new(|m: &str| eprintln!("modemist: {m}")))).await;
        app = app.merge(remote.routes());
    }
    if let Err(e) = modemist_http::serve(ln, app, None).await {
        eprintln!("modemist serve: {e}");
        std::process::exit(1);
    }
}
