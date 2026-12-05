//! Remote access to the app: the same page and API from outside, on a port
//! of its own that the home router forwards to this computer
//! (TR3600-5G-Box/modemist-remote-access-plan-v0.1.md).
//!
//! - HTTPS only, with a certificate this app signs for the domain set here
//!   (`modemist_certs::Store::open_domain`); a phone installs its root once
//!   from `/cert` on that port. Plain HTTP on the port is only redirected.
//! - An API key, made here and shown in the settings, is pasted into the
//!   page once: it becomes an HttpOnly cookie. Without it only the page
//!   shell, the certificate files and the login answer. Five wrong keys from
//!   one address lock it out for ten minutes. A new key logs everyone out.
//! - Requests that pass are handed to the app's local router as if they
//!   came from this computer (Host and Origin rewritten, the key removed),
//!   except what stays local: the raw AT terminal, installing into modules,
//!   drivers, the setup wizard's apply, the call sound setup, the app's
//!   preferences and these settings.
//! - Call sound: the WebRTC answer's candidates are replaced by this
//!   computer's public addresses on the same port number over UDP, and UDP
//!   arriving there is passed on to the call's real address (the app's own
//!   WebRTC on loopback, or the capability inside the module), like a port
//!   forward. DTLS/SRTP stay end to end; the module needs no change.
//!
//! `GET/POST /api/v1/app/remote` and `POST /api/v1/app/remote/key` are the
//! settings (local only).

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use modemist_http::{error, json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::AbortHandle;
use tower::ServiceExt;

/// The default port (TCP for HTTPS, UDP for call sound).
pub const DEFAULT_PORT: u16 = 7443;
const COOKIE: &str = "modemist_key";
/// Wrong keys from one address before it is locked out, and for how long.
const MAX_FAILS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(600);
/// Call sound: peers idle this long are forgotten; at most this many.
const PEER_IDLE: Duration = Duration::from_secs(60);
const MAX_PEERS: usize = 32;

type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// What is kept in `<dir>/remote.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    /// The domain phones use (it must point at this home's address).
    pub domain: String,
    pub port: u16,
    /// The API key; made on first use.
    pub key: String,
}

impl Default for Config {
    fn default() -> Config {
        Config { enabled: false, domain: String::new(), port: DEFAULT_PORT, key: String::new() }
    }
}

/// Remote access: its settings and, while enabled, its listener and the
/// call sound relay. Cheap to clone.
#[derive(Clone)]
pub struct Remote {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    /// The app's local router, which requests are handed to.
    local: Router,
    cfg: Mutex<Config>,
    run: Mutex<Run>,
    fails: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    log: Option<Log>,
}

#[derive(Default)]
struct Run {
    tasks: Vec<AbortHandle>,
    error: String,
    store: Option<modemist_certs::Store>,
    relay: Option<Arc<Relay>>,
}

impl Drop for Run {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Remote {
    /// Loads the settings from `dir` (made if missing, with a new key) and
    /// starts listening if remote access is on. Call inside a tokio runtime.
    /// `local` is the app's own router (with its local-only checks).
    pub async fn new(dir: impl AsRef<Path>, local: Router, log: Option<Log>) -> Remote {
        let dir = dir.as_ref().to_path_buf();
        let mut cfg: Config = std::fs::read(dir.join("remote.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if cfg.port == 0 {
            cfg.port = DEFAULT_PORT;
        }
        let fresh = cfg.key.is_empty();
        if fresh {
            cfg.key = new_key();
        }
        let r = Remote {
            inner: Arc::new(Inner {
                dir,
                local,
                cfg: Mutex::new(cfg),
                run: Mutex::new(Run::default()),
                fails: Mutex::new(HashMap::new()),
                log,
            }),
        };
        if fresh {
            r.save();
        }
        r.restart().await;
        r
    }

    fn log(&self, m: &str) {
        if let Some(l) = &self.inner.log {
            l(&format!("remote: {m}"));
        }
    }

    pub fn config(&self) -> Config {
        self.inner.cfg.lock().unwrap().clone()
    }

    fn save(&self) {
        let cfg = self.config();
        let _ = std::fs::create_dir_all(&self.inner.dir);
        let body = serde_json::to_vec_pretty(&cfg).unwrap_or_default();
        if let Err(e) = write_private(&self.inner.dir.join("remote.json"), &body) {
            self.log(&format!("cannot save the settings: {e}"));
        }
    }

    /// Stops what runs and starts again from the settings.
    async fn restart(&self) {
        *self.inner.run.lock().unwrap() = Run::default();
        let cfg = self.config();
        if !cfg.enabled {
            return;
        }
        let run = match self.start(&cfg).await {
            Ok(run) => {
                self.log(&format!("listening on port {} for https://{}:{}/", cfg.port, cfg.domain, cfg.port));
                run
            }
            Err(e) => {
                self.log(&e);
                let mut r = Run::default();
                r.error = e;
                r
            }
        };
        *self.inner.run.lock().unwrap() = run;
    }

    async fn start(&self, cfg: &Config) -> Result<Run, String> {
        if cfg.domain.is_empty() {
            return Err("no domain set".into());
        }
        let dir = self.inner.dir.join("certs");
        let domain = cfg.domain.clone();
        let store = tokio::task::spawn_blocking(move || modemist_certs::Store::open_domain(dir, &domain))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mut tls = store.server_config().map_err(|e| e.to_string())?;
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = Arc::new(tls);
        let tcp = bind_tcp(cfg.port).await.map_err(|e| format!("TCP port {}: {e}", cfg.port))?;
        let udp = bind_udp(cfg.port).await.map_err(|e| format!("UDP port {}: {e}", cfg.port))?;
        let relay = Arc::new(Relay::new(udp.clone()));
        let mut tasks = vec![];
        let gate = Router::new().fallback(gate).with_state(Gate { remote: self.clone(), store: store.clone(), relay: relay.clone() });
        let plain = Router::new().fallback(redirect);
        for ln in tcp {
            let (gate, plain, tls) = (gate.clone(), plain.clone(), tls.clone());
            tasks.push(tokio::spawn(serve(ln, tls, gate, plain)).abort_handle());
        }
        for (i, _) in udp.iter().enumerate() {
            tasks.push(tokio::spawn(relay.clone().run(i)).abort_handle());
        }
        let mut run = Run::default();
        run.tasks = tasks;
        run.store = Some(store);
        run.relay = Some(relay);
        Ok(run)
    }

    /// The settings and what runs, for the page.
    pub async fn status(&self) -> Value {
        let cfg = self.config();
        let (running, err, cert) = {
            let run = self.inner.run.lock().unwrap();
            let cert = run.store.as_ref().map(|s| json!({"name": s.root_name(), "fingerprint": s.fingerprint()}));
            (!run.tasks.is_empty(), run.error.clone(), cert)
        };
        let (v4, v6) = if cfg.enabled && !cfg.domain.is_empty() { public_addrs(&cfg.domain, cfg.port).await } else { (vec![], vec![]) };
        let url = if cfg.domain.is_empty() { String::new() } else { format!("https://{}:{}/", cfg.domain, cfg.port) };
        json!({
            "enabled": cfg.enabled,
            "domain": cfg.domain,
            "port": cfg.port,
            "key": cfg.key,
            "running": running,
            "error": err,
            "url": url,
            "cert": cert,
            "public_v4": v4,
            "public_v6": v6,
        })
    }

    /// The settings routes (local only).
    pub fn routes(&self) -> Router {
        let r = Router::new()
            .route("/api/v1/app/remote", get(settings_get).post(settings_set))
            .route("/api/v1/app/remote/key", post(key_new))
            .with_state(self.clone());
        modemist_http::guarded(r, modemist_http::Hosts::default())
    }

    /// Changes the settings (each field optional) and restarts.
    pub async fn set(&self, enabled: Option<bool>, domain: Option<&str>, port: Option<u16>) -> Result<(), String> {
        let mut next = self.config();
        if let Some(d) = domain {
            let d = d.trim().trim_end_matches('.').to_ascii_lowercase();
            if !d.is_empty() && !valid_domain(&d) {
                return Err(format!("not a domain name: {d}"));
            }
            next.domain = d;
        }
        if let Some(p) = port {
            if p < 1024 || p == 7280 {
                return Err("the port must be 1024 to 65535, and not 7280".into());
            }
            next.port = p;
        }
        if let Some(e) = enabled {
            next.enabled = e;
        }
        if next.enabled && next.domain.is_empty() {
            return Err("set the domain first".into());
        }
        *self.inner.cfg.lock().unwrap() = next;
        self.save();
        self.restart().await;
        Ok(())
    }

    /// A new API key: every phone has to paste the new one.
    pub fn new_key(&self) {
        self.inner.cfg.lock().unwrap().key = new_key();
        self.save();
    }

    /// Whether `given` is the key.
    fn key_ok(&self, given: &str) -> bool {
        let key = self.inner.cfg.lock().unwrap().key.clone();
        !key.is_empty() && same(given.as_bytes(), key.as_bytes())
    }

    fn locked(&self, ip: IpAddr) -> bool {
        let mut f = self.inner.fails.lock().unwrap();
        match f.get(&ip) {
            Some((n, at)) if at.elapsed() < LOCKOUT => *n >= MAX_FAILS,
            Some(_) => {
                f.remove(&ip);
                false
            }
            None => false,
        }
    }

    fn failed(&self, ip: IpAddr) {
        let mut f = self.inner.fails.lock().unwrap();
        f.retain(|_, (_, at)| at.elapsed() < LOCKOUT);
        let e = f.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        e.1 = Instant::now();
        if e.0 == MAX_FAILS {
            drop(f);
            self.log(&format!("{ip}: {MAX_FAILS} wrong keys, locked out for {} minutes", LOCKOUT.as_secs() / 60));
        }
    }

    fn succeeded(&self, ip: IpAddr) {
        self.inner.fails.lock().unwrap().remove(&ip);
    }
}

async fn settings_get(State(r): State<Remote>) -> Response {
    json(StatusCode::OK, &r.status().await)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SettingsRequest {
    enabled: Option<bool>,
    domain: Option<String>,
    port: Option<u16>,
}

/// `POST /api/v1/app/remote {"enabled"?, "domain"?, "port"?}`.
async fn settings_set(State(r): State<Remote>, body: Body) -> Response {
    let req: SettingsRequest = match modemist_http::read_json(body, 4 << 10).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = r.set(req.enabled, req.domain.as_deref(), req.port).await {
        return error(StatusCode::BAD_REQUEST, e);
    }
    json(StatusCode::OK, &r.status().await)
}

/// `POST /api/v1/app/remote/key`: a new key.
async fn key_new(State(r): State<Remote>) -> Response {
    r.new_key();
    json(StatusCode::OK, &r.status().await)
}

// ------------------------------------------------------------------ the gate

#[derive(Clone)]
struct Gate {
    remote: Remote,
    store: modemist_certs::Store,
    relay: Arc<Relay>,
}

/// The page shell: loads without the key (it then asks for it).
fn public_path(path: &str) -> bool {
    matches!(path, "/" | "/index.html" | "/manifest.webmanifest" | "/sw.js") || path.starts_with("/icons/")
}

/// What stays on this computer.
fn local_only_path(method: &Method, path: &str) -> bool {
    let module = |rest: &str| {
        path.strip_prefix("/api/v1/modules/")
            .and_then(|p| p.split_once('/'))
            .is_some_and(|(_, r)| r == rest || r.starts_with(&format!("{rest}/")))
    };
    path.starts_with("/api/v1/app/remote")
        || path.starts_with("/api/v1/app/modules/")
        || path == "/api/v1/app/driver"
        || (path == "/api/v1/app/prefs" && method != Method::GET)
        || module("at")
        || module("calls/audio/setup")
        || module("setup/apply")
}

fn remote_error(status: StatusCode, msg: &str) -> Response {
    json(status, &json!({"error": msg, "remote": true}))
}

fn cookie_key(req: &Request) -> Option<String> {
    req.headers().get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|c| {
        let (k, v) = c.trim().split_once('=')?;
        (k == COOKIE).then(|| v.to_string())
    })
}

fn bearer_key(req: &Request) -> Option<String> {
    req.headers().get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(|s| s.trim().to_string())
}

async fn gate(State(g): State<Gate>, req: Request) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let peer = canonical(peer);
    let cfg = g.remote.config();
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let host_name = host.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(host.as_str(), |(h, _)| h);
    if !host_name.eq_ignore_ascii_case(&cfg.domain) {
        return remote_error(StatusCode::MISDIRECTED_REQUEST, &format!("open https://{}:{}/", cfg.domain, cfg.port));
    }
    if let Some(o) = req.headers().get(header::ORIGIN)
        && o.to_str().ok() != Some(format!("https://{host}").as_str())
    {
        return remote_error(StatusCode::FORBIDDEN, "forbidden origin");
    }
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    // the certificate: before anything is trusted
    if method == Method::GET && (path == modemist_certs::GUIDE_PATH || path.starts_with("/cert/")) {
        return cert_file(&g, &cfg, &path);
    }
    if path == "/api/v1/remote/login" && method == Method::POST {
        return login(&g, peer, req).await;
    }
    if path == "/api/v1/remote/logout" && method == Method::POST {
        let mut r = json(StatusCode::OK, &json!({}));
        r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_static("modemist_key=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict"));
        return r;
    }
    if !(method == Method::GET && public_path(&path)) {
        let given = cookie_key(&req).or_else(|| bearer_key(&req));
        match given {
            Some(k) if g.remote.locked(peer) => {
                let _ = k;
                return remote_error(StatusCode::TOO_MANY_REQUESTS, "too many wrong keys: try again in 10 minutes");
            }
            Some(k) if g.remote.key_ok(&k) => {}
            Some(_) => {
                g.remote.failed(peer);
                return remote_error(StatusCode::UNAUTHORIZED, "wrong API key");
            }
            None => return remote_error(StatusCode::UNAUTHORIZED, "API key needed"),
        }
        if local_only_path(&method, &path) {
            return remote_error(StatusCode::FORBIDDEN, "not available remotely");
        }
    }

    // to the local router, as from this computer
    let (mut parts, body) = req.into_parts();
    let h = &mut parts.headers;
    h.remove(header::COOKIE);
    h.remove(header::AUTHORIZATION);
    h.remove(header::REFERER);
    h.insert(header::HOST, HeaderValue::from_static("127.0.0.1"));
    if h.contains_key(header::ORIGIN) {
        h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1"));
    }
    parts.extensions = Default::default();
    let sound = method == Method::POST && is_sound_path(&path);
    let resp = match g.remote.inner.local.clone().oneshot(Request::from_parts(parts, body)).await {
        Ok(r) => r,
        Err(e) => match e {},
    };
    let mut resp = if sound && resp.status() == StatusCode::OK { relay_answer(&g, &cfg, resp).await } else { resp };
    resp.headers_mut().insert("x-modemist-remote", HeaderValue::from_static("1"));
    resp
}

fn is_sound_path(path: &str) -> bool {
    path.strip_prefix("/api/v1/modules/").and_then(|p| p.split_once('/')).is_some_and(|(_, r)| r == "calls/sound")
}

async fn login(g: &Gate, peer: IpAddr, req: Request) -> Response {
    if g.remote.locked(peer) {
        return remote_error(StatusCode::TOO_MANY_REQUESTS, "too many wrong keys: try again in 10 minutes");
    }
    let ct = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !ct.starts_with("application/json") {
        return remote_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content type must be application/json");
    }
    let v: Value = match modemist_http::read_json(req.into_body(), 1 << 10).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let key = v["key"].as_str().unwrap_or("").trim();
    if !g.remote.key_ok(key) {
        g.remote.failed(peer);
        return remote_error(StatusCode::UNAUTHORIZED, "wrong API key");
    }
    g.remote.succeeded(peer);
    g.remote.log(&format!("{peer}: logged in"));
    let mut r = json(StatusCode::OK, &json!({}));
    let c = format!("{COOKIE}={key}; Path=/; Max-Age=34560000; HttpOnly; Secure; SameSite=Strict");
    if let Ok(v) = HeaderValue::from_str(&c) {
        r.headers_mut().insert(header::SET_COOKIE, v);
    }
    r
}

fn cert_file(g: &Gate, cfg: &Config, path: &str) -> Response {
    let url = format!("https://{}:{}/", cfg.domain, cfg.port);
    let (body, ty, name): (Vec<u8>, &str, Option<&str>) = match path {
        modemist_certs::GUIDE_PATH | "/cert/" => (g.store.guide(&url).into_bytes(), "text/html; charset=utf-8", None),
        modemist_certs::CER_PATH => (g.store.root_der().to_vec(), modemist_certs::CER_TYPE, Some("modemist-remote.cer")),
        modemist_certs::MOBILECONFIG_PATH => (g.store.mobileconfig(), modemist_certs::MOBILECONFIG_TYPE, Some("modemist-remote.mobileconfig")),
        modemist_certs::MOBILECONFIG_APP_PATH => (
            g.store.mobileconfig_with_app(&url, modemist_http::pwa::APPLE_TOUCH_ICON),
            modemist_certs::MOBILECONFIG_TYPE,
            Some("modemist-remote-app.mobileconfig"),
        ),
        _ => return remote_error(StatusCode::NOT_FOUND, "not found"),
    };
    let mut r = (StatusCode::OK, body).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ty));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(n) = name.and_then(|n| HeaderValue::from_str(&format!("attachment; filename=\"{n}\"")).ok()) {
        h.insert(header::CONTENT_DISPOSITION, n);
    }
    r
}

/// Plain HTTP on the remote port: to HTTPS.
async fn redirect(req: Request) -> Response {
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let pq = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let to = format!("https://{host}{pq}");
    match HeaderValue::from_str(&to) {
        Ok(v) if !host.is_empty() => (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, v)]).into_response(),
        _ => error(StatusCode::BAD_REQUEST, "use https"),
    }
}

// ------------------------------------------------------------------ serving

async fn bind_tcp(port: u16) -> std::io::Result<Vec<TcpListener>> {
    // [::] is both IPv4 and IPv6 on macOS and Linux; on Windows it is IPv6
    // only, and 0.0.0.0 can then be bound as well.
    let mut out = vec![];
    let mut last = None;
    for addr in [SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port), SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port)] {
        match TcpListener::bind(addr).await {
            Ok(l) => out.push(l),
            Err(e) => last = Some(e),
        }
    }
    if out.is_empty() { Err(last.unwrap_or_else(|| std::io::Error::other("cannot listen"))) } else { Ok(out) }
}

async fn bind_udp(port: u16) -> std::io::Result<Vec<Arc<UdpSocket>>> {
    let mut out = vec![];
    let mut last = None;
    for addr in [SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port), SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port)] {
        match UdpSocket::bind(addr).await {
            Ok(s) => out.push(Arc::new(s)),
            Err(e) => last = Some(e),
        }
    }
    if out.is_empty() { Err(last.unwrap_or_else(|| std::io::Error::other("cannot listen"))) } else { Ok(out) }
}

/// HTTPS on `ln` (connections that start with a TLS handshake); anything
/// else gets `plain` (a redirect). The peer's address is in the request's
/// `ConnectInfo<SocketAddr>`.
async fn serve(ln: TcpListener, tls: Arc<tokio_rustls::rustls::ServerConfig>, app: Router, plain: Router) {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    loop {
        let Ok((stream, peer)) = ln.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (app, plain, acceptor) = (app.clone(), plain.clone(), acceptor.clone());
        tokio::spawn(async move {
            let mut first = [0u8; 1];
            let is_tls = matches!(tokio::time::timeout(Duration::from_secs(10), stream.peek(&mut first)).await, Ok(Ok(1))) && first[0] == 0x16;
            if is_tls {
                let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await else { return };
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(s), with_peer(app, peer))
                    .await;
            } else {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), with_peer(plain, peer))
                    .await;
            }
        });
    }
}

fn with_peer(
    router: Router,
    peer: SocketAddr,
) -> impl hyper::service::Service<hyper::Request<hyper::body::Incoming>, Response = Response, Error = Infallible, Future = impl Send> + Clone {
    hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let mut req = req.map(Body::new);
        req.extensions_mut().insert(ConnectInfo(peer));
        router.clone().oneshot(req)
    })
}

// ------------------------------------------------------------------ call sound

/// Passes UDP from phones to the current call's address and back.
struct Relay {
    socks: Vec<Arc<UdpSocket>>,
    state: Mutex<RelayState>,
}

#[derive(Default)]
struct RelayState {
    target: Option<SocketAddr>,
    peers: HashMap<(usize, SocketAddr), Peer>,
}

struct Peer {
    up: Arc<UdpSocket>,
    task: AbortHandle,
    last: Instant,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.state.lock().unwrap().peers.clear();
    }
}

impl Relay {
    fn new(socks: Vec<Arc<UdpSocket>>) -> Relay {
        Relay { socks, state: Mutex::new(RelayState::default()) }
    }

    /// A new call: its real address; earlier peers are dropped.
    fn set_target(&self, to: SocketAddr) {
        let mut st = self.state.lock().unwrap();
        st.peers.clear();
        st.target = Some(to);
    }

    async fn run(self: Arc<Self>, i: usize) {
        let sock = self.socks[i].clone();
        let mut buf = vec![0u8; 2048];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else { continue };
            let up = {
                let mut st = self.state.lock().unwrap();
                let Some(target) = st.target else { continue };
                let now = Instant::now();
                if let Some(p) = st.peers.get_mut(&(i, from)) {
                    p.last = now;
                    Some((p.up.clone(), target))
                } else {
                    st.peers.retain(|_, p| now.duration_since(p.last) < PEER_IDLE);
                    if st.peers.len() >= MAX_PEERS {
                        None
                    } else {
                        let bind: SocketAddr = if target.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
                        let up = std::net::UdpSocket::bind(bind)
                            .and_then(|s| s.set_nonblocking(true).map(|_| s))
                            .and_then(UdpSocket::from_std)
                            .ok()
                            .map(Arc::new);
                        up.map(|up| {
                            let back = tokio::spawn(back(up.clone(), sock.clone(), from)).abort_handle();
                            st.peers.insert((i, from), Peer { up: up.clone(), task: back, last: now });
                            (up, target)
                        })
                    }
                }
            };
            if let Some((up, target)) = up {
                let _ = up.send_to(&buf[..n], target).await;
            }
        }
    }
}

/// What the call's real address sends back to one phone address.
async fn back(up: Arc<UdpSocket>, public: Arc<UdpSocket>, to: SocketAddr) {
    let mut buf = vec![0u8; 2048];
    loop {
        let Ok((n, _)) = up.recv_from(&mut buf).await else { continue };
        let _ = public.send_to(&buf[..n], to).await;
    }
}

/// The answer to a call sound offer: candidates replaced by the public
/// addresses, the relay pointed at the real one.
async fn relay_answer(g: &Gate, cfg: &Config, resp: Response) -> Response {
    let (parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 256 << 10).await else {
        return error(StatusCode::BAD_GATEWAY, "call sound: bad answer");
    };
    let mut v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Response::from_parts(parts, Body::from(bytes)),
    };
    let Some(sdp) = v["sdp"].as_str() else { return Response::from_parts(parts, Body::from(bytes)) };
    let (v4, v6) = public_addrs(&cfg.domain, cfg.port).await;
    let publics: Vec<IpAddr> = v4.into_iter().map(IpAddr::V4).chain(v6.into_iter().map(IpAddr::V6)).collect();
    if publics.is_empty() {
        return remote_error(
            StatusCode::BAD_GATEWAY,
            "call sound from outside: the domain does not point at a public IPv4 address and this computer has no global IPv6 address",
        );
    }
    let Some((sdp, target)) = rewrite_answer(sdp, &publics, cfg.port) else {
        return remote_error(StatusCode::BAD_GATEWAY, "call sound: the answer has no address");
    };
    g.relay.set_target(target);
    g.remote.log(&format!("call sound: {} -> {target}", publics.iter().map(|ip| ip.to_string()).collect::<Vec<_>>().join(", ")));
    v["sdp"] = Value::String(sdp);
    let mut r = json(StatusCode::OK, &v);
    let _ = parts;
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Replaces the answer's candidates with `publics` on `port` (UDP host
/// candidates); returns the new SDP and the first original UDP address.
fn rewrite_answer(sdp: &str, publics: &[IpAddr], port: u16) -> Option<(String, SocketAddr)> {
    let nl = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut target = None;
    let mut out: Vec<String> = vec![];
    let mut placed = false;
    for line in sdp.split(nl) {
        if let Some(c) = line.strip_prefix("a=candidate:") {
            let f: Vec<&str> = c.split_whitespace().collect();
            if target.is_none()
                && f.len() >= 6
                && f[2].eq_ignore_ascii_case("udp")
                && let (Ok(ip), Ok(p)) = (f[4].parse::<IpAddr>(), f[5].parse::<u16>())
            {
                target = Some(SocketAddr::new(ip, p));
            }
            if !placed {
                placed = true;
                for (i, ip) in publics.iter().enumerate() {
                    out.push(format!("a=candidate:{} 1 udp {} {ip} {port} typ host", i + 1, 2130706431u32 - i as u32));
                }
            }
            continue;
        }
        out.push(line.to_string());
    }
    Some((out.join(nl), target?))
}

/// The public addresses phones can reach this computer at: the domain's
/// global IPv4 addresses (the home router forwards the port here) and this
/// computer's global IPv6 addresses.
async fn public_addrs(domain: &str, port: u16) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    let mut v4 = vec![];
    if let Ok(Ok(addrs)) = tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((domain, port))).await {
        for a in addrs {
            if let IpAddr::V4(ip) = a.ip()
                && global_v4(ip)
                && !v4.contains(&ip)
            {
                v4.push(ip);
            }
        }
    }
    let v6 = crate::hostnet::global_v6().into_iter().take(4).collect();
    (v4, v6)
}

fn global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || (a == 100 && (b & 0xc0) == 64))
}

/// An IPv4-mapped IPv6 address as IPv4.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

// ------------------------------------------------------------------ small things

/// `mk_` and 32 letters and digits (about 190 bits).
fn new_key() -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::from("mk_");
    while out.len() < 35 {
        let bytes = modemist_certs::random_bytes(64).expect("random numbers");
        for b in bytes {
            if b < 248 && out.len() < 35 {
                out.push(char::from(A[usize::from(b % 62)]));
            }
        }
    }
    out
}

/// Compares in time that depends on the length only.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn valid_domain(d: &str) -> bool {
    d.len() <= 253
        && d.contains('.')
        && d.split('.').all(|l| {
            !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && !d.rsplit('.').next().unwrap_or("").bytes().all(|b| b.is_ascii_digit())
}

fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests;
