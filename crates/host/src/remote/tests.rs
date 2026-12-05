use super::*;

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("modemist-remote-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A local router that echoes what it got (behind the same local-only
/// checks as the app's), plus a fake call sound answer.
fn local() -> Router {
    async fn echo(req: Request) -> Response {
        let h = req.headers();
        let get = |k: header::HeaderName| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        json(
            StatusCode::OK,
            &json!({"path": req.uri().path(), "host": get(header::HOST), "origin": get(header::ORIGIN), "cookie": get(header::COOKIE), "auth": get(header::AUTHORIZATION)}),
        )
    }
    async fn sound() -> Response {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\na=candidate:abc 1 udp 2130706431 127.0.0.1 50123 typ host\r\na=candidate:abd 1 udp 2130706430 192.168.1.5 50124 typ host\r\na=end-of-candidates\r\n";
        json(StatusCode::OK, &json!({"type": "answer", "sdp": sdp}))
    }
    let r = Router::new().route("/api/v1/modules/{id}/calls/sound", post(sound)).fallback(echo);
    modemist_http::guarded(r, modemist_http::Hosts::default())
}

async fn gate_for(dir: &Path) -> (Router, Remote, Arc<Relay>) {
    let remote = Remote::new(dir, local(), None).await;
    remote.set(Some(false), Some("home.example.com"), Some(7443)).await.unwrap();
    let store = modemist_certs::Store::open_domain(dir.join("certs"), "home.example.com").unwrap();
    let relay = Arc::new(Relay::new(vec![Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())]));
    let g = Router::new().fallback(gate).with_state(Gate { remote: remote.clone(), store, relay: relay.clone() });
    (g, remote, relay)
}

struct Req<'a> {
    method: &'a str,
    path: &'a str,
    host: &'a str,
    peer: &'a str,
    headers: Vec<(&'a str, String)>,
    body: &'a str,
}

impl<'a> Req<'a> {
    fn get(path: &'a str) -> Req<'a> {
        Req { method: "GET", path, host: "home.example.com:7443", peer: "203.0.113.9:5000", headers: vec![], body: "" }
    }
    fn post(path: &'a str, body: &'a str) -> Req<'a> {
        let mut r = Req::get(path);
        r.method = "POST";
        r.body = body;
        r.headers.push(("content-type", "application/json".into()));
        r
    }
    fn h(mut self, k: &'a str, v: impl Into<String>) -> Req<'a> {
        self.headers.push((k, v.into()));
        self
    }
}

async fn send(g: &Router, r: Req<'_>) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut b = axum::http::Request::builder().method(r.method).uri(r.path).header("host", r.host);
    for (k, v) in &r.headers {
        b = b.header(*k, v);
    }
    let mut req = b.body(Body::from(r.body.to_string())).unwrap();
    req.extensions_mut().insert(ConnectInfo::<SocketAddr>(r.peer.parse().unwrap()));
    let resp = g.clone().oneshot(req).await.unwrap();
    let (st, h) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (st, h, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn key_cookie_and_what_passes() {
    let dir = temp_dir("gate");
    let (g, remote, _) = gate_for(&dir).await;
    let key = remote.config().key;
    assert!(key.starts_with("mk_") && key.len() == 35, "{key}");
    let saved: Config = serde_json::from_slice(&std::fs::read(dir.join("remote.json")).unwrap()).unwrap();
    assert_eq!(saved.key, key);

    // wrong host: refused
    let (st, _, v) = send(&g, Req::get("/api/v1/info").h("cookie", format!("modemist_key={key}")).tap_host("evil.example.net")).await;
    assert_eq!(st, StatusCode::MISDIRECTED_REQUEST, "{v}");
    // no key: 401 that says it is remote
    let (st, _, v) = send(&g, Req::get("/api/v1/info")).await;
    assert_eq!((st, v["remote"].as_bool()), (StatusCode::UNAUTHORIZED, Some(true)));
    // the shell and the certificate need none
    for p in ["/", "/sw.js", "/icons/icon-192.png"] {
        let (st, _, _) = send(&g, Req::get(p)).await;
        assert_eq!(st, StatusCode::OK, "{p}");
    }
    let (st, h, _) = send(&g, Req::get("/cert/modemist-app.mobileconfig")).await;
    assert_eq!((st, h[header::CONTENT_TYPE].to_str().unwrap()), (StatusCode::OK, modemist_certs::MOBILECONFIG_TYPE));
    // login: sets an HttpOnly, Secure cookie
    let body = format!(r#"{{"key": "{key}"}}"#);
    let (st, h, _) = send(&g, Req::post("/api/v1/remote/login", &body).h("origin", "https://home.example.com:7443")).await;
    assert_eq!(st, StatusCode::OK);
    let c = h[header::SET_COOKIE].to_str().unwrap();
    assert!(c.starts_with(&format!("modemist_key={key};")) && c.contains("HttpOnly") && c.contains("Secure") && c.contains("SameSite=Strict"), "{c}");
    // with the cookie: passed on as local, key and cookie removed
    let (st, h, v) = send(&g, Req::get("/api/v1/info").h("cookie", format!("a=b; modemist_key={key}"))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!((v["host"].as_str(), v["cookie"].as_str(), v["auth"].as_str()), (Some("127.0.0.1"), Some(""), Some("")));
    assert_eq!(h["x-modemist-remote"], "1");
    // a change with the right Origin passes (rewritten for the local checks)
    let (st, _, v) = send(
        &g,
        Req::post("/api/v1/modules/m1/sms", "{}").h("authorization", format!("Bearer {key}")).h("origin", "https://home.example.com:7443"),
    )
    .await;
    assert_eq!((st, v["origin"].as_str()), (StatusCode::OK, Some("http://127.0.0.1")), "{v}");
    // another Origin: refused
    let (st, _, _) =
        send(&g, Req::post("/api/v1/modules/m1/sms", "{}").h("authorization", format!("Bearer {key}")).h("origin", "https://evil.example.net")).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // what stays local
    for (m, p) in [
        ("POST", "/api/v1/modules/m1/at"),
        ("POST", "/api/v1/modules/m1/calls/audio/setup"),
        ("POST", "/api/v1/modules/m1/setup/apply"),
        ("POST", "/api/v1/app/modules/m1/install"),
        ("POST", "/api/v1/app/driver"),
        ("POST", "/api/v1/app/prefs"),
        ("GET", "/api/v1/app/remote"),
        ("POST", "/api/v1/app/remote/key"),
    ] {
        let mut r = Req::post(p, "{}").h("authorization", format!("Bearer {key}"));
        r.method = m;
        let (st, _, v) = send(&g, r).await;
        assert_eq!((st, v["error"].as_str()), (StatusCode::FORBIDDEN, Some("not available remotely")), "{m} {p}");
    }
    for p in ["/api/v1/app/prefs", "/api/v1/modules/m1/state", "/api/v1/modules/m1/attach"] {
        let (st, _, _) = send(&g, Req::get(p).h("authorization", format!("Bearer {key}"))).await;
        assert_eq!(st, StatusCode::OK, "{p}");
    }
    // a new key logs the old one out
    remote.new_key();
    let (st, _, _) = send(&g, Req::get("/api/v1/info").h("cookie", format!("modemist_key={key}"))).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let _ = std::fs::remove_dir_all(&dir);
}

trait TapHost<'a> {
    fn tap_host(self, h: &'a str) -> Self;
}

impl<'a> TapHost<'a> for Req<'a> {
    fn tap_host(mut self, h: &'a str) -> Self {
        self.host = h;
        self
    }
}

#[tokio::test]
async fn lockout_after_five_wrong_keys() {
    let dir = temp_dir("lockout");
    let (g, remote, _) = gate_for(&dir).await;
    let key = remote.config().key;
    for _ in 0..5 {
        let (st, _, _) = send(&g, Req::post("/api/v1/remote/login", r#"{"key": "mk_wrong"}"#)).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let body = format!(r#"{{"key": "{key}"}}"#);
    let (st, _, _) = send(&g, Req::post("/api/v1/remote/login", &body)).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "locked even with the right key");
    // another address is not; IPv4-mapped IPv6 counts as the same address
    let mut r = Req::post("/api/v1/remote/login", &body);
    r.peer = "198.51.100.7:1";
    assert_eq!(send(&g, r).await.0, StatusCode::OK);
    let mut r = Req::get("/api/v1/info").h("cookie", format!("modemist_key={key}"));
    r.peer = "[::ffff:203.0.113.9]:5000";
    assert_eq!(send(&g, r).await.0, StatusCode::TOO_MANY_REQUESTS);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn answer_candidates_are_replaced() {
    let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\na=candidate:abc 1 udp 2130706431 192.168.225.1 50123 typ host\r\na=candidate:abd 1 udp 2130706430 127.0.0.1 50124 typ host\r\na=end-of-candidates\r\n";
    let publics: Vec<IpAddr> = vec!["203.0.113.5".parse().unwrap(), "2001:db8::5".parse().unwrap()];
    let (out, target) = rewrite_answer(sdp, &publics, 7443).unwrap();
    assert_eq!(target, "192.168.225.1:50123".parse().unwrap());
    assert_eq!(
        out,
        "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\na=candidate:1 1 udp 2130706431 203.0.113.5 7443 typ host\r\na=candidate:2 1 udp 2130706430 2001:db8::5 7443 typ host\r\na=end-of-candidates\r\n"
    );
    assert!(rewrite_answer("v=0\r\nm=audio 9 x 0\r\n", &publics, 7443).is_none());
}

#[test]
fn addresses_and_names() {
    for (ip, ok) in [("203.0.113.5", false), ("8.8.8.8", true), ("192.168.1.1", false), ("100.64.1.1", false), ("100.128.0.1", true), ("10.0.0.1", false)] {
        assert_eq!(global_v4(ip.parse().unwrap()), ok, "{ip}");
    }
    assert!(valid_domain("home.example.com") && !valid_domain("localhost") && !valid_domain("1.2.3.4") && !valid_domain("a_b.com"));
    assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
    assert_ne!(new_key(), new_key());
}

/// The relay passes UDP both ways between a "phone" and the call's address.
#[tokio::test]
async fn relay_passes_udp_both_ways() {
    let public = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let public_addr = public.local_addr().unwrap();
    let relay = Arc::new(Relay::new(vec![public]));
    tokio::spawn(relay.clone().run(0));
    let call = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    relay.set_target(call.local_addr().unwrap());
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    phone.send_to(b"ping", public_addr).await.unwrap();
    let mut buf = [0u8; 16];
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), call.recv_from(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf[..n], b"ping");
    call.send_to(b"pong", from).await.unwrap();
    let (n, from2) = tokio::time::timeout(Duration::from_secs(2), phone.recv_from(&mut buf)).await.unwrap().unwrap();
    assert_eq!((&buf[..n], from2), (&b"pong"[..], public_addr));
}

/// Through the gate, a call sound answer gets public candidates (here the
/// computer's own global IPv6, if it has one; else a clear error).
#[tokio::test]
async fn sound_answer_through_the_gate() {
    let dir = temp_dir("sound");
    let (g, remote, relay) = gate_for(&dir).await;
    let key = remote.config().key;
    let (st, _, v) = send(
        &g,
        Req::post("/api/v1/modules/m1/calls/sound", r#"{"type":"offer","sdp":"x"}"#)
            .h("authorization", format!("Bearer {key}"))
            .h("origin", "https://home.example.com:7443"),
    )
    .await;
    if crate::hostnet::global_v6().is_empty() {
        assert_eq!(st, StatusCode::BAD_GATEWAY, "{v}");
    } else {
        assert_eq!(st, StatusCode::OK, "{v}");
        let sdp = v["sdp"].as_str().unwrap();
        assert!(sdp.contains(" 7443 typ host") && !sdp.contains("127.0.0.1"), "{sdp}");
        assert_eq!(relay.state.lock().unwrap().target, Some("127.0.0.1:50123".parse().unwrap()));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
