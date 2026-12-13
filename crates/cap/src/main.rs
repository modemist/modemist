//! `modemist-cap`: the capability as a program, inside a module (or for
//! tests on a computer). See `docs/cap-api-v1.md` §3.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use modemist_cap::{Config, DeviceInfo, Instance, Place, Profiles};
use modemist_store::Store;

const USAGE: &str = "\
usage: modemist-cap --at PATH|tcp://H:P --listen ADDR:PORT --data DIR|:memory:
                    [--sound-stream tcp://H:P|PATH] [--place module|host]
                    [--keep-in-module] [--poll 5s]

  --at              the module's AT stream: a device (/dev/smd8, a tty) or tcp://host:port
  --listen          loopback, or the module's own address (never all addresses);
                    not loopback = HTTPS and HTTP on that port, with the module's certificates
  --data            archive (modemist.redb), certificates (tls/), pairing secret (secret);
                    :memory: keeps nothing (received messages then stay in the module)
  --sound-stream    call sound: raw 8 kHz mono S16LE, both directions
  --place           what info.place says (default: module unless --listen is loopback)
  --keep-in-module  do not remove archived messages from the module
  --poll            status refresh interval (default 5s)
";

struct Args {
    at: String,
    listen: String,
    data: String,
    sound_stream: Option<String>,
    place: Option<Place>,
    keep_in_module: bool,
    poll: Duration,
}

fn parse_duration(s: &str) -> Option<Duration> {
    let (num, unit) = match s.find(|c: char| !(c.is_ascii_digit() || c == '.')) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let n: f64 = num.parse().ok()?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "s" => n,
        "m" => n * 60.0,
        _ => return None,
    };
    (secs > 0.0 && secs < 86_400.0).then(|| Duration::from_secs_f64(secs))
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        at: String::new(),
        listen: String::new(),
        data: String::new(),
        sound_stream: None,
        place: None,
        keep_in_module: false,
        poll: Duration::from_secs(5),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next()).ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--at" => a.at = value()?,
            "--listen" => a.listen = value()?,
            "--data" => a.data = value()?,
            "--sound-stream" => a.sound_stream = Some(value()?),
            "--place" => {
                a.place = Some(match value()?.as_str() {
                    "module" => Place::Module,
                    "host" => Place::Host,
                    other => return Err(format!("--place {other}: use module or host")),
                })
            }
            "--keep-in-module" => a.keep_in_module = true,
            "--poll" => {
                let v = value()?;
                a.poll = parse_duration(&v).ok_or_else(|| format!("--poll {v}: use e.g. 5s or 500ms"))?;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--version" => {
                println!("modemist-cap {}", modemist_cap::VERSION);
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    for (v, f) in [(&a.at, "--at"), (&a.listen, "--listen"), (&a.data, "--data")] {
        if v.is_empty() {
            return Err(format!("{f} is required"));
        }
    }
    Ok(a)
}

fn log_line(msg: &str) {
    let t = time::OffsetDateTime::now_utc();
    eprintln!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {msg}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    );
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("modemist-cap: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("modemist-cap: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, e)) => {
            eprintln!("modemist-cap: {e}");
            ExitCode::from(code)
        }
    }
}

fn listen_addr(s: &str) -> Result<SocketAddr, String> {
    if let Some(port) = s.strip_prefix("localhost:") {
        let port: u16 = port.parse().map_err(|_| format!("--listen {s}: bad port"))?;
        return Ok(SocketAddr::from(([127, 0, 0, 1], port)));
    }
    s.parse().map_err(|_| format!("--listen {s}: want ADDRESS:PORT"))
}

/// A directory only the owner can read.
fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

async fn run(a: Args) -> Result<(), (u8, String)> {
    let usage = |e: String| (2u8, e);
    let listen = listen_addr(&a.listen).map_err(usage)?;
    let ip = listen.ip();
    if ip.is_unspecified() {
        return Err(usage(format!(
            "--listen {}: not every address; use loopback or the module's own address (e.g. 192.168.225.1:7280)",
            a.listen
        )));
    }
    let loopback = ip.is_loopback();
    let place = a.place.unwrap_or(if loopback { Place::Host } else { Place::Module });
    let log: modemist_cap::Log = Arc::new(log_line);

    let data_dir = (a.data != ":memory:").then(|| PathBuf::from(&a.data));
    let store = match &data_dir {
        None => {
            log_line("archive: in memory only (received messages stay in the module)");
            Store::memory()
        }
        Some(d) => {
            private_dir(d).map_err(|e| (1, format!("{}: {e}", d.display())))?;
            let path = d.join("modemist.redb");
            let st = Store::open(&path).map_err(|e| (1, e.to_string()))?;
            log_line(&format!("archive: {}", path.display()));
            st
        }
    };

    #[cfg(feature = "sound")]
    let sound: Option<Arc<dyn modemist_media::Source>> = match &a.sound_stream {
        None => None,
        Some(spec) => Some(Arc::new(modemist_media::Stream::at(spec).map_err(|e| usage(e.to_string()))?)),
    };
    #[cfg(not(feature = "sound"))]
    if a.sound_stream.is_some() {
        return Err(usage("--sound-stream: this build has no call sound".into()));
    }

    let hosts: Vec<String> = if loopback { vec![] } else { vec![ip.to_string()] };

    // HTTPS on a module address (§5.4). Loading or making the certificates
    // needs the kernel's random numbers, which a module right after
    // power-on may not have for a minute or two (the QDC507: ~100 s, the
    // FM650: ~120 s). So plain HTTP, the AT port and SMS start now; HTTPS
    // joins when ready, sooner with the clock's jitter (entropy::seed).
    #[cfg(feature = "https")]
    let certs: Option<Arc<std::sync::OnceLock<modemist_certs::Store>>> = (!loopback).then(|| Arc::new(std::sync::OnceLock::new()));
    #[cfg(feature = "https")]
    let late_tls = Arc::new(modemist_http::LateTls::new());
    #[cfg(feature = "https")]
    if let Some(cell) = certs.clone() {
        let dir = match &data_dir {
            Some(d) => d.join("tls"),
            None => std::env::temp_dir().join(format!("modemist-cap-tls-{}", std::process::id())),
        };
        let tls = late_tls.clone();
        let since = Instant::now();
        tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            {
                use modemist_cap::entropy::{LIMIT, Seeded, seed};
                match seed(LIMIT) {
                    Seeded::Ready => {}
                    Seeded::Done { took, bits } => log_line(&format!(
                        "random numbers ready after {} ms (the clock's jitter, {bits} bits)",
                        took.as_millis()
                    )),
                    Seeded::Failed(e) => log_line(&format!("random numbers: {e}; waiting for the kernel")),
                }
            }
            let st = match modemist_certs::Store::open(&dir, ip) {
                Ok(st) => st,
                Err(e) => return log_line(&format!("certificates ({}): {e}; serving plain HTTP only", dir.display())),
            };
            let mut cfg = match st.server_config() {
                Ok(c) => c,
                Err(e) => return log_line(&format!("TLS: {e}; serving plain HTTP only")),
            };
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            log_line(&format!(
                "certificate ready after {} s: install it from http://{listen}/cert (fingerprint {}), then open https://{listen}/",
                since.elapsed().as_secs(),
                st.fingerprint()
            ));
            let _ = cell.set(st);
            let _ = tls.set(Arc::new(cfg));
        });
    }
    #[cfg(not(feature = "https"))]
    if !loopback {
        log_line("this build has no HTTPS: serving plain HTTP only");
    }

    let device = DeviceInfo { port: a.at.clone(), ..DeviceInfo::default() };
    let inst = Instance::start(Config {
        place,
        store,
        profiles: Profiles::builtin(),
        #[cfg(feature = "sound")]
        sound,
        #[cfg(feature = "sound")]
        sound_ips: if loopback { vec![] } else { vec![ip] },
        keep_in_module: a.keep_in_module,
        poll: a.poll,
        hosts: hosts.clone(),
        device: device.clone(),
        fallback_key: Some(format!("serial:{}", a.at)),
        secret_file: data_dir.as_ref().map(|d| d.join("secret")),
        #[cfg(feature = "https")]
        https: !loopback,
        log: Some(log.clone()),
        ..Config::default()
    });

    let routes = inst.routes();
    #[cfg(feature = "https")]
    let routes = match &certs {
        Some(cell) => routes.merge(late_cert_routes(cell.clone())),
        None => routes,
    };
    let router = modemist_http::guarded(routes, modemist_http::Hosts::new(hosts));
    let ln = tokio::net::TcpListener::bind(listen).await.map_err(|e| (1, format!("{listen}: {e}")))?;
    let place_name = if place == Place::Host { "host" } else { "module" };
    log_line(&format!("modemist-cap {} serving http://{listen}/ (place {place_name})", modemist_cap::VERSION));

    #[cfg(feature = "https")]
    let server = tokio::spawn(modemist_http::serve_late(ln, router, late_tls));
    #[cfg(not(feature = "https"))]
    let server = tokio::spawn(async move { axum::serve(ln, router).await });

    // The AT stream: reopened with back-off when it breaks.
    let at_inst = inst.clone();
    let at = a.at.clone();
    tokio::spawn(async move {
        let mut wait = Duration::from_secs(1);
        let mut last_err = String::new();
        loop {
            match modemist_at::port::open(&at).await {
                Ok(stream) => {
                    last_err.clear();
                    let since = Instant::now();
                    at_inst.attach_with(stream, device.clone()).closed().await;
                    if since.elapsed() > Duration::from_secs(10) {
                        wait = Duration::from_secs(1);
                        continue;
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg != last_err {
                        log(&format!("waiting for the module: {msg}"));
                        last_err = msg;
                    }
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(10));
        }
    });

    tokio::select! {
        r = server => {
            return Err((1, format!("server stopped: {r:?}")));
        }
        _ = shutdown() => {}
    }
    log_line("stopping");
    inst.detach();
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

/// The certificate pages (`/cert` …) once the certificates are loaded; 503
/// until then.
#[cfg(feature = "https")]
fn late_cert_routes(cell: Arc<std::sync::OnceLock<modemist_certs::Store>>) -> axum::Router {
    use axum::response::IntoResponse;
    use tower::ServiceExt;
    let mut r = axum::Router::new();
    for path in [
        modemist_certs::GUIDE_PATH,
        modemist_certs::CER_PATH,
        modemist_certs::MOBILECONFIG_PATH,
        modemist_certs::MOBILECONFIG_APP_PATH,
    ] {
        let cell = cell.clone();
        r = r.route(
            path,
            axum::routing::get(move |req: axum::extract::Request| async move {
                match cell.get() {
                    Some(st) => modemist_cap::cert_routes(st.clone()).oneshot(req).await.into_response(),
                    None => modemist_http::error(
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "the certificates are still being prepared (the module has just started); try again in a minute",
                    ),
                }
            }),
        );
    }
    r
}

/// Ctrl-C or SIGTERM.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
