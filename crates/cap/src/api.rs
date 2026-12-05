//! The HTTP API v1 (§5): handlers, request checks, status codes. A port of
//! the Go `server` package without the app-only routes (setup, sound cards,
//! audio setup).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use futures_util::{Stream, StreamExt, stream};
use modemist_http::{error, json, read_json, sse_event};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::calls::{CallFail, CallState};
use crate::error::Error;
use crate::manager::Inner;
use crate::settings::ApnChange;
use crate::types::{Event, EventKind, Place, now};

type Reply = Result<Response, Response>;

#[derive(Clone)]
pub(crate) struct App(pub Arc<Inner>);

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn ok<T: Serialize>(v: &T) -> Response {
    json(StatusCode::OK, v)
}

fn fail(e: &Error) -> Response {
    error(status(e.status()), e.to_string())
}

fn empty() -> Response {
    ok(&serde_json::json!({}))
}

/// The routes, without the local-only checks.
pub(crate) fn routes(inner: Arc<Inner>) -> Router {
    const M: &str = "/api/v1/modules/{id}";
    Router::new()
        .route("/api/v1/info", get(info))
        .route("/api/v1/modules", get(modules))
        .route("/api/v1/events", get(events))
        .route(&format!("{M}/state"), get(state))
        .route(&format!("{M}/at"), post(at))
        .route(&format!("{M}/sms"), get(sms_list).post(sms_send))
        .route(&format!("{M}/sms/{{sid}}/read"), post(sms_read))
        .route(&format!("{M}/sms/{{sid}}"), delete(sms_delete))
        .route(&format!("{M}/features"), get(features))
        .route(&format!("{M}/features/{{name}}"), get(feature_query).post(feature_set))
        .route(&format!("{M}/radio"), post(radio))
        .route(&format!("{M}/apn"), get(apn).post(apn_set))
        .route(&format!("{M}/calls"), get(calls).post(dial))
        .route(&format!("{M}/calls/answer"), post(answer))
        .route(&format!("{M}/calls/hangup"), post(hangup))
        .route(&format!("{M}/calls/hold"), post(hold))
        .route(&format!("{M}/calls/dtmf"), post(dtmf))
        .route(&format!("{M}/calls/seen"), post(calls_seen))
        .route(&format!("{M}/calls/log/{{cid}}"), delete(call_log_delete))
        .route(&format!("{M}/calls/audio"), get(audio))
        .route(&format!("{M}/calls/sound"), post(sound_open).delete(sound_close))
        .with_state(App(inner))
        .merge(modemist_http::pwa::routes())
        .fallback(|| async { error(StatusCode::NOT_FOUND, "not found") })
}

/// The module named in the path must be this one.
fn module(app: &App, id: &str) -> Result<(), Response> {
    if id.is_empty() || app.0.id() != id {
        return Err(error(StatusCode::NOT_FOUND, format!("no module {id} (see /api/v1/modules)")));
    }
    Ok(())
}

async fn info(State(app): State<App>, headers: HeaderMap) -> Response {
    ok(&app.0.info(app.0.paired(&headers)))
}

async fn modules(State(app): State<App>) -> Response {
    ok(&app.0.list())
}

async fn events(State(app): State<App>) -> Sse<impl Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let rx = app.0.subscribe();
    // Start with the module list and the module's state.
    let list = app.0.list();
    let mut first = vec![Event { module: String::new(), time: now(), kind: EventKind::Modules(Arc::new(list.clone())) }];
    if let Some(m) = list.modules.first() {
        first.push(Event { module: m.id.clone(), time: now(), kind: EventKind::State(Arc::new(app.0.state())) });
    }
    let first = stream::iter(first.into_iter().map(|e| Ok(sse_event(e.type_name(), &e))));
    let rest = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(e) => return Some((Ok(sse_event(e.type_name(), &e)), rx)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue, // slow: events lost
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(first.chain(rest)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text(" keepalive"))
}

async fn state(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    Ok(ok(&app.0.state()))
}

// ------------------------------------------------------------------ AT

#[derive(Deserialize, Default)]
#[serde(default)]
struct AtRequest {
    cmd: String,
    timeout_ms: i64,
    force: bool,
    /// Answer to a "> " prompt (SMS text); empty cancels.
    text: String,
}

#[derive(Serialize)]
struct GuardReply {
    level: &'static str,
    reason: String,
}

#[derive(Serialize)]
struct AtReply {
    command: String,
    lines: Vec<String>,
    #[serde(rename = "final", skip_serializing_if = "String::is_empty")]
    fin: String,
    ok: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    prompted: bool,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    guard: Option<GuardReply>,
}

fn guard_reply(e: &Error) -> Option<GuardReply> {
    e.guard().map(|f| GuardReply { level: f.level.name(), reason: f.reason.clone() })
}

async fn at(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap, body: Body) -> Reply {
    module(&app, &id)?;
    if !app.0.at_open(&headers) {
        return Err(fail(&Error::PairingNeeded));
    }
    let req: AtRequest = read_json(body, 16 << 10).await?;
    let cmd = req.cmd.trim();
    if !cmd.to_uppercase().starts_with("AT") || cmd.contains(['\r', '\n']) {
        return Err(error(StatusCode::BAD_REQUEST, "cmd must be a single line starting with AT"));
    }
    let timeout = match req.timeout_ms {
        n if n <= 0 => Duration::from_secs(10),
        n => Duration::from_millis(n as u64).min(Duration::from_secs(600)),
    };
    match app.0.exec_user(cmd, timeout, req.force, &req.text).await {
        Ok(r) => Ok(ok(&AtReply {
            ok: r.ok(),
            command: r.command,
            lines: r.lines,
            fin: r.fin,
            prompted: r.prompted,
            elapsed_ms: r.elapsed.as_millis() as u64,
            error: String::new(),
            guard: None,
        })),
        Err(e) => Ok(json(
            status(e.status()),
            &AtReply {
                command: cmd.to_string(),
                lines: vec![],
                fin: String::new(),
                ok: false,
                prompted: false,
                elapsed_ms: 0,
                error: e.to_string(),
                guard: guard_reply(&e),
            },
        )),
    }
}

// ------------------------------------------------------------------ SMS

async fn sms_list(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    Ok(ok(&*app.0.sms_box()))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SendRequest {
    to: String,
    text: String,
}

async fn sms_send(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let req: SendRequest = read_json(body, 64 << 10).await?;
    if req.to.trim().is_empty() || req.text.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "to and text are required"));
    }
    app.0.send_sms(&req.to, &req.text).await.map(|m| ok(&m)).map_err(|e| fail(&e))
}

async fn sms_read(State(app): State<App>, Path((id, sid)): Path<(String, String)>) -> Reply {
    module(&app, &id)?;
    app.0.mark_sms_read(&sid).map_err(|e| fail(&e))?;
    Ok(empty())
}

async fn sms_delete(State(app): State<App>, Path((id, sid)): Path<(String, String)>) -> Reply {
    module(&app, &id)?;
    app.0.delete_sms(&sid).await.map_err(|e| fail(&e))?;
    Ok(empty())
}

// ------------------------------------------------------------------ features

async fn features(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    Ok(ok(&app.0.features()))
}

async fn feature_query(State(app): State<App>, Path((id, name)): Path<(String, String)>) -> Reply {
    module(&app, &id)?;
    app.0.query_feature(&name).await.map(|r| ok(&r)).map_err(|e| fail(&e))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FeatureSetRequest {
    variant: String,
    params: Option<Map<String, Value>>,
    force: bool,
}

#[derive(Serialize)]
struct FeatureSetReply {
    #[serde(flatten)]
    res: crate::settings::SetResult,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    guard: Option<GuardReply>,
}

async fn feature_set(State(app): State<App>, Path((id, name)): Path<(String, String)>, body: Body) -> Reply {
    module(&app, &id)?;
    let req: FeatureSetRequest = read_json(body, 16 << 10).await?;
    let params = req.params.unwrap_or_default();
    match app.0.set_feature(&name, &req.variant, &params, req.force).await {
        Ok(res) => Ok(ok(&FeatureSetReply { res, error: String::new(), guard: None })),
        Err((res, e)) => Ok(json(
            status(e.status()),
            &FeatureSetReply { res, error: e.to_string(), guard: guard_reply(&e) },
        )),
    }
}

// ------------------------------------------------------------------ radio, APN

#[derive(Deserialize, Default)]
#[serde(default)]
struct RadioRequest {
    on: Option<bool>,
}

async fn radio(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let bad = || error(StatusCode::BAD_REQUEST, r#"body must be {"on": true} or {"on": false}"#);
    let req: RadioRequest = read_json(body, 1 << 10).await.map_err(|_| bad())?;
    let on = req.on.ok_or_else(bad)?;
    let n = app.0.set_radio(on).await.map_err(|e| fail(&e))?;
    Ok(ok(&serde_json::json!({ "radio": n })))
}

async fn apn(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    app.0.apn().await.map(|a| ok(&a)).map_err(|e| fail(&e))
}

async fn apn_set(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let ch: ApnChange = read_json(body, 4 << 10)
        .await
        .map_err(|_| error(StatusCode::BAD_REQUEST, r#"body must be JSON: {"apn": "..."}"#))?;
    app.0.set_apn(ch).await.map(|a| ok(&a)).map_err(|e| fail(&e))
}

// ------------------------------------------------------------------ calls

#[derive(Serialize)]
struct CallReply {
    call: CallState,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
}

fn call_reply(r: Result<CallState, CallFail>) -> Response {
    match r {
        Ok(call) => ok(&CallReply { call, error: String::new() }),
        Err(f) => json(status(f.error.status()), &CallReply { call: *f.state, error: f.error.to_string() }),
    }
}

async fn calls(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    Ok(ok(&app.0.calls()))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DialRequest {
    number: String,
}

async fn dial(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let req: DialRequest =
        read_json(body, 1 << 10).await.map_err(|_| error(StatusCode::BAD_REQUEST, r#"body must be {"number": "..."}"#))?;
    Ok(call_reply(app.0.dial(&req.number).await))
}

async fn answer(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    Ok(call_reply(app.0.answer().await))
}

async fn hangup(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    Ok(call_reply(app.0.hangup().await))
}

#[derive(Deserialize)]
struct HoldRequest {
    hold: bool,
}

async fn hold(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let req: HoldRequest =
        read_json(body, 1 << 10).await.map_err(|_| error(StatusCode::BAD_REQUEST, r#"body must be {"hold": true}"#))?;
    Ok(call_reply(app.0.hold(req.hold).await))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DtmfRequest {
    keys: String,
}

async fn dtmf(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let req: DtmfRequest =
        read_json(body, 1 << 10).await.map_err(|_| error(StatusCode::BAD_REQUEST, r#"body must be {"keys": "1#"}"#))?;
    app.0.send_dtmf(&req.keys).await.map_err(|e| fail(&e))?;
    Ok(empty())
}

async fn calls_seen(State(app): State<App>, Path(id): Path<String>) -> Reply {
    module(&app, &id)?;
    app.0.mark_calls_seen().map_err(|e| fail(&e))?;
    Ok(empty())
}

async fn call_log_delete(State(app): State<App>, Path((id, cid)): Path<(String, String)>) -> Reply {
    module(&app, &id)?;
    let cid: u64 = cid.parse().map_err(|_| error(StatusCode::BAD_REQUEST, "call id must be a number"))?;
    app.0.delete_call_log(cid).map_err(|e| fail(&e))?;
    Ok(empty())
}

fn query_has(q: Option<&str>, key: &str) -> bool {
    q.unwrap_or("").split('&').any(|kv| matches!(kv.split_once('='), Some((k, v)) if k == key && !v.is_empty()))
}

async fn audio(State(app): State<App>, Path(id): Path<String>, RawQuery(q): RawQuery) -> Reply {
    module(&app, &id)?;
    app.0.audio_refresh(query_has(q.as_deref(), "refresh")).await.map(|a| ok(&a)).map_err(|e| fail(&e))
}

#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
struct SdpMessage {
    #[serde(rename = "type")]
    kind: String,
    sdp: String,
}

async fn sound_open(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    let bad = || error(StatusCode::BAD_REQUEST, r#"body must be {"type": "offer", "sdp": "..."}"#);
    let req: SdpMessage = read_json(body, 64 << 10).await.map_err(|_| bad())?;
    if req.kind != "offer" {
        return Err(bad());
    }
    let sdp = app.0.open_sound(&req.sdp).await.map_err(|e| fail(&e))?;
    Ok(ok(&SdpMessage { kind: "answer".into(), sdp }))
}

async fn sound_close(State(app): State<App>, Path(id): Path<String>, body: Body) -> Reply {
    module(&app, &id)?;
    // the page may say how its side went (packets, playback): logged as is
    if let Ok(report) = read_json::<serde_json::Value>(body, 8 << 10).await
        && report.as_object().is_some_and(|o| !o.is_empty())
    {
        app.0.log(format!("sound: the page's report: {report}"));
    }
    app.0.close_sound();
    Ok(empty())
}

// ------------------------------------------------------------------ pairing and info

impl Inner {
    /// The request carries the pairing secret (`Authorization: Bearer …`,
    /// compared with the contents of `<data>/secret`).
    pub(crate) fn paired(&self, headers: &HeaderMap) -> bool {
        let Some(path) = &self.set.secret_file else { return false };
        let Some(given) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return false;
        };
        let Ok(secret) = std::fs::read_to_string(path) else { return false };
        let secret = secret.trim();
        !secret.is_empty() && constant_time_eq(given.trim().as_bytes(), secret.as_bytes())
    }

    /// Whether `POST {m}/at` is open to this request (§5.5).
    pub(crate) fn at_open(&self, headers: &HeaderMap) -> bool {
        self.set.place == Place::Host || self.paired(headers)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(feature = "https")]
/// `/cert`, `/cert/modemist-root.cer`, `/cert/modemist.mobileconfig`,
/// `/cert/modemist-app.mobileconfig` (§5.4).
pub fn cert_routes(store: modemist_certs::Store) -> Router {
    use modemist_certs::{CER_PATH, CER_TYPE, GUIDE_PATH, MOBILECONFIG_APP_PATH, MOBILECONFIG_PATH, MOBILECONFIG_TYPE};
    fn file(body: Vec<u8>, ty: &'static str, name: &'static str) -> Response {
        let mut r = body.into_response();
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ty));
        h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_static(name));
        r
    }
    let (a, b, c, d) = (store.clone(), store.clone(), store.clone(), store);
    Router::new()
        .route(
            GUIDE_PATH,
            get(move |headers: HeaderMap| async move {
                let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
                let mut r = a.guide(&format!("https://{host}/")).into_response();
                let h = r.headers_mut();
                h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
                h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                r
            }),
        )
        .route(
            CER_PATH,
            get(move || async move { file(b.root_der().to_vec(), CER_TYPE, r#"attachment; filename="modemist-root.cer""#) }),
        )
        .route(
            MOBILECONFIG_PATH,
            get(move || async move {
                file(c.mobileconfig(), MOBILECONFIG_TYPE, r#"attachment; filename="modemist.mobileconfig""#)
            }),
        )
        .route(
            MOBILECONFIG_APP_PATH,
            get(move |headers: HeaderMap| async move {
                let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
                let url = format!("https://{host}/");
                file(
                    d.mobileconfig_with_app(&url, modemist_http::pwa::APPLE_TOUCH_ICON),
                    MOBILECONFIG_TYPE,
                    r#"attachment; filename="modemist-app.mobileconfig""#,
                )
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert!(query_has(Some("refresh=1"), "refresh"));
        assert!(query_has(Some("a=b&refresh=yes"), "refresh"));
        assert!(!query_has(Some("refresh="), "refresh"));
        assert!(!query_has(None, "refresh"));
        assert!(constant_time_eq(b"abc", b"abc") && !constant_time_eq(b"abc", b"abd") && !constant_time_eq(b"ab", b"abc"));
    }
}
