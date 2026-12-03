//! `modemist serve`: the app's local server without a window (the Tauri app
//! runs the same thing in-process). For development and tests.
//!
//!     modemist serve [--listen 127.0.0.1:7280] [--fake N | --tty PATH | --dev SEL [--if N]]
//!                    [--data DIR | --data :memory:] [--poll 5s] [--module-binary PATH]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use modemist_host::hub::{Hub, HubConfig};
use modemist_host::scan::{FakeScanner, Scanner, TtyScanner, UsbScanner};

fn usage() -> ! {
    eprintln!(
        "usage: modemist serve [--listen 127.0.0.1:7280] [--fake N | --tty PATH | --dev VID:PID|BUS.ADDR [--if N]] [--data DIR|:memory:] [--poll 5s] [--module-binary PATH]"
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
    if cfg!(target_os = "macos") {
        home.map(|h| h.join("Library/Application Support/Modemist"))
    } else if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        Some(PathBuf::from(x).join("Modemist"))
    } else {
        home.map(|h| h.join(".config/Modemist"))
    }
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("serve") {
        usage();
    }
    let (mut listen, mut fake, mut tty, mut dev, mut iface, mut data, mut poll) =
        ("127.0.0.1:7280".to_string(), 0usize, None, None, None, None::<String>, Duration::from_secs(5));
    let mut module_binary = None;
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
    } else if let Some(dir) = config_dir() {
        cfg.setup.store = Some(Arc::new(modemist_host::setup::FileStore::new(dir.join("setup.json"))));
    }
    let installed = Arc::new(match (fake > 0, config_dir()) {
        (false, Some(dir)) => modemist_host::install::Installed::open(dir.join("installed.json")),
        _ => modemist_host::install::Installed::memory(),
    });
    let inst = installed.clone();
    cfg.installed = Arc::new(move |id: &str| inst.get(id).is_some());
    cfg.module_binary = module_binary;
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| {
        eprintln!("modemist serve: {listen}: {e}");
        std::process::exit(1)
    });
    eprintln!("modemist: http://{}/", ln.local_addr().unwrap());
    let app = modemist_host::router::router_with(hub, Arc::new(|_| None), Some(installed));
    if let Err(e) = modemist_http::serve(ln, app, None).await {
        eprintln!("modemist serve: {e}");
        std::process::exit(1);
    }
}
