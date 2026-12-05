//! What every Modemist HTTP server shares (the capability and the app):
//!
//! - [`local_only`]: the request checks of `docs/cap-api-v1.md` §5.1 —
//!   loopback (or one named) Host only (defeats DNS rebinding), same-origin
//!   Origin only, `application/json` bodies for changes (defeats cross-site
//!   forms), no CORS, `nosniff`, `no-referrer`;
//! - [`error`] / [`json`]: JSON answers with `Cache-Control: no-store`;
//! - [`serve`]: plain HTTP, and with the `tls` feature HTTPS on the same
//!   port (the first byte of a TLS connection is 0x16).

pub mod pwa;

use std::net::IpAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

/// A JSON answer with `Cache-Control: no-store`.
pub fn json<T: Serialize>(status: StatusCode, v: &T) -> Response {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    let mut r = (status, body).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// `{"error": msg}` with the given status.
pub fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    #[derive(Serialize)]
    struct E {
        error: String,
    }
    json(status, &E { error: msg.into() })
}

/// Hosts that requests may name besides loopback (inside a module: its USB
/// network address).
#[derive(Clone, Default)]
pub struct Hosts(pub Arc<Vec<String>>);

impl Hosts {
    pub fn new(extra: impl IntoIterator<Item = String>) -> Hosts {
        Hosts(Arc::new(extra.into_iter().collect()))
    }

    fn allowed(&self, host: &str) -> bool {
        let h = strip_port(host);
        if h.eq_ignore_ascii_case("localhost") {
            return true;
        }
        if let Ok(ip) = h.parse::<IpAddr>() {
            if ip.is_loopback() {
                return true;
            }
        }
        self.0.iter().any(|a| a.eq_ignore_ascii_case(h))
    }
}

/// "host:port" / "[v6]:port" / "host" → host without brackets.
fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match host.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
}

/// Middleware: the local-only checks. Use with
/// `axum::middleware::from_fn_with_state(hosts, local_only)`.
pub async fn local_only(axum::extract::State(hosts): axum::extract::State<Hosts>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))
        .unwrap_or_default();
    if !hosts.allowed(&host) {
        return error(StatusCode::FORBIDDEN, "forbidden host");
    }
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let ok = origin.to_str().ok().and_then(|o| {
            let (scheme, rest) = o.split_once("://")?;
            ((scheme == "http" || scheme == "https") && rest.trim_end_matches('/') == host).then_some(())
        });
        if ok.is_none() {
            return error(StatusCode::FORBIDDEN, "forbidden origin");
        }
    }
    // A JSON content type cannot be sent cross-site without a CORS
    // preflight, which is never approved (no CORS headers at all).
    if req.method() == Method::POST || req.method() == Method::PUT || req.method() == Method::PATCH {
        let ct = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !ct.starts_with("application/json") {
            return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content type must be application/json");
        }
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    resp
}

/// Wraps a router in the local-only checks.
pub fn guarded(router: axum::Router, hosts: Hosts) -> axum::Router {
    router.layer(axum::middleware::from_fn_with_state(hosts, local_only))
}

/// Reads a JSON body (limit `max` bytes); on failure, the 400 answer.
pub async fn read_json<T: serde::de::DeserializeOwned>(body: Body, max: usize) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, max)
        .await
        .map_err(|e| error(StatusCode::BAD_REQUEST, format!("bad body: {e}")))?;
    if bytes.is_empty() {
        return serde_json::from_slice(b"{}").map_err(|e| error(StatusCode::BAD_REQUEST, format!("bad JSON: {e}")));
    }
    serde_json::from_slice(&bytes).map_err(|e| error(StatusCode::BAD_REQUEST, format!("bad JSON: {e}")))
}

/// One Server-Sent Event: `event: <ty>` and the JSON data.
pub fn sse_event<T: Serialize>(ty: &str, data: &T) -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .event(ty)
        .data(serde_json::to_string(data).unwrap_or_else(|_| "{}".into()))
}

/// Serves `router` on `listener` until the task is dropped. With `tls`,
/// connections that start with a TLS handshake get HTTPS and the others
/// plain HTTP, on the same port.
pub async fn serve(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    #[cfg(feature = "tls")] tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>,
) -> std::io::Result<()> {
    #[cfg(feature = "tls")]
    {
        let cell = Arc::new(LateTls::new());
        if let Some(t) = tls {
            let _ = cell.set(t);
        }
        serve_late(listener, router, cell).await
    }
    #[cfg(not(feature = "tls"))]
    serve_inner(listener, router).await
}

/// A TLS configuration that may arrive after the server started (a module
/// right after power-on has to wait for the kernel's random numbers to load
/// its keys; plain HTTP serves meanwhile).
#[cfg(feature = "tls")]
pub type LateTls = std::sync::OnceLock<Arc<tokio_rustls::rustls::ServerConfig>>;

/// [`serve`] with a TLS configuration that is set later: until it is, a
/// connection that starts with a TLS handshake is closed.
#[cfg(feature = "tls")]
pub async fn serve_late(listener: tokio::net::TcpListener, router: axum::Router, tls: Arc<LateTls>) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let svc = hyper_util::service::TowerToHyperService::new(router);
            let mut first = [0u8; 1];
            if matches!(stream.peek(&mut first).await, Ok(1)) && first[0] == 0x16 {
                let Some(cfg) = tls.get().cloned() else { return };
                let acc = tokio_rustls::TlsAcceptor::from(cfg);
                if let Ok(Ok(tls)) = tokio::time::timeout(std::time::Duration::from_secs(10), acc.accept(stream)).await {
                    let io = hyper_util::rt::TokioIo::new(tls);
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).with_upgrades().await;
                }
                return;
            }
            let io = hyper_util::rt::TokioIo::new(stream);
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).with_upgrades().await;
        });
    }
}

#[cfg(not(feature = "tls"))]
async fn serve_inner(listener: tokio::net::TcpListener, router: axum::Router) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        tokio::spawn(async move {
            let svc = hyper_util::service::TowerToHyperService::new(router);
            let io = hyper_util::rt::TokioIo::new(stream);
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).with_upgrades().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};

    #[test]
    fn hosts() {
        let h = Hosts::new(["192.168.225.1".to_string()]);
        for ok in ["127.0.0.1:7280", "localhost", "LOCALHOST:1", "[::1]:80", "192.168.225.1:7280", "127.0.0.2"] {
            assert!(h.allowed(ok), "{ok}");
        }
        for bad in ["evil.example", "evil.example:7280", "192.168.225.2:7280", "", "127.0.0.1.nip.io"] {
            assert!(!h.allowed(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn checks() {
        let app = guarded(
            axum::Router::new().route("/x", get(|| async { "ok" })).route("/y", post(|| async { "ok" })),
            Hosts::default(),
        );
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        tokio::spawn(serve(
            ln,
            app,
            #[cfg(feature = "tls")]
            None,
        ));
        let raw = |req: String| async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut b = vec![0u8; 1024];
            let n = s.read(&mut b).await.unwrap();
            String::from_utf8_lossy(&b[..n]).into_owned()
        };
        let r = raw(format!("GET /x HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 200") && r.contains("nosniff"), "{r}");
        let r = raw("GET /x HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n".into()).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        let r = raw(format!("GET /x HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.example\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        let r = raw(format!("GET /x HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        let r = raw(format!(
            "POST /y HTTP/1.1\r\nHost: {addr}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ))
        .await;
        assert!(r.starts_with("HTTP/1.1 415"), "{r}");
        let r = raw(format!(
            "POST /y HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ))
        .await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    }
}
