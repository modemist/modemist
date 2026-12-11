//! Talking to a capability that runs inside a module: plain HTTP over the
//! module's USB network (the module also serves HTTPS on the same port, for
//! browsers; the app does not need it).

use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use http_body_util::BodyExt;
use hyper::Request;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;

pub fn client() -> &'static Client<HttpConnector, Body> {
    static C: OnceLock<Client<HttpConnector, Body>> = OnceLock::new();
    C.get_or_init(|| {
        let mut conn = HttpConnector::new();
        conn.set_connect_timeout(Some(std::time::Duration::from_secs(2)));
        conn.set_nodelay(true);
        Client::builder(TokioExecutor::new()).build(conn)
    })
}

/// How long [`get_json`] waits for the whole answer. A capability that
/// is there answers in well under a second; one whose module was unplugged
/// may never answer on a connection kept from before.
const GET_WAIT: Duration = Duration::from_secs(8);

/// GET → JSON.
pub async fn get_json(url: &str) -> Result<Value, String> {
    let req = Request::get(url).body(Body::empty()).map_err(|e| e.to_string())?;
    let read = async {
        let resp = client().request(req).await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("{url}: {}", resp.status()));
        }
        let bytes = resp.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    };
    tokio::time::timeout(GET_WAIT, read).await.map_err(|_| format!("{url}: no answer in {} s", GET_WAIT.as_secs()))?
}

/// Reads Server-Sent Events from `url` until the stream ends or `on`
/// returns false; `on` gets each event's type and JSON data.
///
/// A stream that says nothing (not even its keepalive) for `idle` counts as
/// broken: a module unplugged and plugged in again leaves the connection
/// open on this side with nobody at the other end, and a read on it would
/// wait forever.
pub async fn sse(url: &str, idle: Duration, mut on: impl FnMut(&str, Value) -> bool) -> Result<(), String> {
    let silent = || format!("{url}: nothing for {} s", idle.as_secs_f32());
    let req = Request::get(url).header("accept", "text/event-stream").body(Body::empty()).map_err(|e| e.to_string())?;
    let resp = tokio::time::timeout(idle, client().request(req)).await.map_err(|_| silent())?.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("{url}: {}", resp.status()));
    }
    let mut body = resp.into_body();
    // Bytes until a whole event is in: a chunk may end inside a character.
    let mut buf: Vec<u8> = vec![];
    while let Some(frame) = tokio::time::timeout(idle, body.frame()).await.map_err(|_| silent())? {
        let frame = frame.map_err(|e| e.to_string())?;
        let Some(chunk) = frame.data_ref() else { continue };
        buf.extend_from_slice(chunk);
        while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
            let raw: Vec<u8> = buf.drain(..end + 2).collect();
            let block = String::from_utf8_lossy(&raw);
            let (mut ty, mut data) = (String::new(), String::new());
            for l in block.lines() {
                if let Some(v) = l.strip_prefix("event:") {
                    ty = v.trim().to_string();
                } else if let Some(v) = l.strip_prefix("data:") {
                    data.push_str(v.trim_start());
                }
            }
            if ty.is_empty() {
                continue;
            }
            if !on(&ty, serde_json::from_str(&data).unwrap_or(Value::Null)) {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Passes a request on to `base` (same path and query), returning the
/// answer as it is. Hop-by-hop and origin headers are not passed on; the
/// module's capability checks Host, so it is set to the module's address.
pub async fn forward(base: &str, req: axum::extract::Request, secret: Option<&str>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let pq = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
    let url = format!("{base}{pq}");
    let (parts, body) = req.into_parts();
    let mut b = Request::builder().method(parts.method).uri(&url);
    for (k, v) in parts.headers.iter() {
        let n = k.as_str();
        if matches!(n, "host" | "origin" | "referer" | "connection" | "cookie" | "authorization") {
            continue;
        }
        b = b.header(k, v);
    }
    if let Some(s) = secret {
        b = b.header("authorization", format!("Bearer {s}"));
    }
    let Ok(out) = b.body(body) else {
        return modemist_http::error(axum::http::StatusCode::BAD_REQUEST, "bad request");
    };
    match client().request(out).await {
        Ok(resp) => {
            let (parts, body) = resp.into_parts();
            axum::response::Response::from_parts(parts, Body::new(body))
        }
        Err(e) => modemist_http::error(axum::http::StatusCode::BAD_GATEWAY, format!("module's capability: {e}")).into_response(),
    }
}
