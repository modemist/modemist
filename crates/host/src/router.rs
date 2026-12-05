//! The app's local server (`docs/cap-api-v1.md` §6.2, §7): the page loads
//! from here and every API call goes here. Module requests are routed to
//! the module's capability — in this process, or inside the module — and
//! the app's own parts (module list, merged events, setup wizard, call
//! audio setup) are served here.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use futures_util::stream::{self, Stream, StreamExt};
use modemist_http::{error, json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower::ServiceExt;

use crate::hub::{Hub, Place};
use crate::setup;

/// Secrets for capabilities this app installed into modules (pairing).
pub type Secrets = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct App {
    hub: Arc<Hub>,
    routes: Arc<Mutex<HashMap<String, Router>>>,
    secrets: Secrets,
    installed: Option<Arc<crate::install::Installed>>,
}

/// The whole local server, with the local-only checks.
pub fn router(hub: Arc<Hub>, secrets: Secrets) -> Router {
    router_with(hub, secrets, None)
}

/// [`router`] plus installing into modules (`installed` keeps what was
/// installed and the pairing secrets; it also answers `secrets`).
/// `GET /api/v1/sound-cards`: this computer's sound cards (macOS; an empty
/// list elsewhere), e.g. to see whether a module's USB sound card is there.
async fn sound_cards() -> Response {
    match tokio::task::spawn_blocking(modemist_soundcard::cards).await {
        Ok(Ok(cards)) => json(StatusCode::OK, &cards),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub fn router_with(hub: Arc<Hub>, secrets: Secrets, installed: Option<Arc<crate::install::Installed>>) -> Router {
    let app = App { hub, routes: Arc::new(Mutex::new(HashMap::new())), secrets, installed };
    const M: &str = "/api/v1/modules/{id}";
    let r = Router::new()
        .route("/api/v1/info", get(info))
        .route("/api/v1/modules", get(modules))
        .route("/api/v1/events", get(events))
        .route("/api/v1/sound-cards", get(sound_cards))
        .route(&format!("{M}/setup"), get(setup_get))
        .route(&format!("{M}/setup/apply"), post(setup_apply))
        .route(&format!("{M}/setup/dismiss"), post(setup_dismiss))
        .route(&format!("{M}/calls/audio/setup"), post(audio_setup))
        .route("/api/v1/app/modules/{id}/install", post(install))
        .route("/api/v1/app/driver", post(driver))
        .route("/api/v1/app/qr", get(qr))
        .route(&format!("{M}/{{*rest}}"), any(module_route))
        .with_state(app)
        .merge(modemist_http::pwa::routes());
    modemist_http::guarded(r, modemist_http::Hosts::default())
}

async fn info() -> Response {
    json(
        StatusCode::OK,
        &serde_json::json!({"program": "modemist", "version": env!("CARGO_PKG_VERSION"), "api": 1, "place": "app"}),
    )
}

/// `GET /api/v1/app/qr?text=…`: the text as a QR code (SVG, black on white
/// with the quiet zone), for the About page.
async fn qr(Query(q): Query<HashMap<String, String>>) -> Response {
    use qrcode::render::svg;
    let Some(text) = q.get("text").filter(|t| !t.is_empty() && t.len() <= 1024) else {
        return error(StatusCode::BAD_REQUEST, "text: 1 to 1024 bytes");
    };
    let Ok(code) = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M) else {
        return error(StatusCode::BAD_REQUEST, "too long for a QR code");
    };
    let image = code
        .render::<svg::Color>()
        .min_dimensions(256, 256)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build();
    let mut r = image.into_response();
    let h = r.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("image/svg+xml"));
    h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    r
}

async fn modules(State(app): State<App>) -> Response {
    json(StatusCode::OK, &app.hub.list())
}

async fn events(State(app): State<App>) -> Sse<impl Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let hub = app.hub.clone();
    let rx = hub.subscribe();
    let mut first = vec![modemist_http::sse_event("modules", &with_type("modules", serde_json::json!({"modules": hub.list()})))];
    for m in hub.modules() {
        if let Some(st) = hub.state_json(&m.id).await {
            first.push(modemist_http::sse_event("state", &serde_json::json!({"type": "state", "module": m.id, "state": st})));
        }
    }
    let live = tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|ev| async move {
        let v = ev.ok()?;
        let ty = v["type"].as_str()?.to_string();
        Some(modemist_http::sse_event(&ty, &v))
    });
    Sse::new(stream::iter(first).chain(live).map(Ok)).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)).text("keepalive"))
}

fn with_type(ty: &str, mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("type".into(), Value::String(ty.into()));
        o.insert("time".into(), Value::String(now()));
    }
    v
}

fn now() -> String {
    time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

fn no_module(id: &str) -> Response {
    error(StatusCode::NOT_FOUND, format!("no module {id} (see /api/v1/modules)"))
}

#[derive(Deserialize)]
struct Refresh {
    refresh: Option<String>,
}

async fn setup_get(State(app): State<App>, Path(id): Path<String>, Query(q): Query<Refresh>) -> Response {
    let Some(m) = app.hub.module(&id) else { return no_module(&id) };
    let rep = if q.refresh.as_deref().is_some_and(|v| !v.is_empty() && v != "0") { m.runner.check().await } else { m.runner.report() };
    json(StatusCode::OK, &rep)
}

async fn setup_apply(State(app): State<App>, Path(id): Path<String>, req: Request) -> Response {
    let Some(m) = app.hub.module(&id) else { return no_module(&id) };
    let body: setup::ApplyRequest = match modemist_http::read_json(req.into_body(), 64 << 10).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (status, resp) = m.runner.handle_apply(&body).await;
    json(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), &resp)
}

async fn setup_dismiss(State(app): State<App>, Path(id): Path<String>, req: Request) -> Response {
    let Some(m) = app.hub.module(&id) else { return no_module(&id) };
    let body: setup::DismissRequest = match modemist_http::read_json(req.into_body(), 4 << 10).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    match m.runner.handle_dismiss(&body) {
        Ok(rep) => json(StatusCode::OK, &rep),
        Err((status, msg)) => error(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), msg),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AudioSetupRequest {
    steps: Vec<String>,
    confirm: bool,
}

#[derive(Serialize)]
struct AudioSetupResponse {
    audio: modemist_cap::AudioStatus,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    restart_needed: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    confirm: Vec<modemist_cap::Step>,
}

async fn audio_setup(State(app): State<App>, Path(id): Path<String>, req: Request) -> Response {
    let Some(m) = app.hub.module(&id) else { return no_module(&id) };
    let Place::App(inst) = &m.place else {
        return error(StatusCode::CONFLICT, "the call sound of this module is set up by the capability inside it");
    };
    let body: AudioSetupRequest = match modemist_http::read_json(req.into_body(), 4 << 10).await {
        Ok(b) => b,
        Err(_) => return error(StatusCode::BAD_REQUEST, r#"body must be {"steps": [...], "confirm": true}"#),
    };
    let (audio, res) = inst.audio_setup(&body.steps, body.confirm).await;
    let mut out = AudioSetupResponse { audio, restart_needed: false, error: String::new(), confirm: vec![] };
    let status = match res {
        Ok(restart) => {
            out.restart_needed = restart;
            StatusCode::OK
        }
        Err(modemist_cap::SetupError::Confirm(steps)) => {
            out.error = "needs confirmation".into();
            out.confirm = steps;
            StatusCode::CONFLICT
        }
        Err(modemist_cap::SetupError::Step(e)) => {
            out.error = e;
            StatusCode::BAD_REQUEST
        }
        Err(modemist_cap::SetupError::Other(e)) => {
            out.error = e.to_string();
            StatusCode::from_u16(e.status()).unwrap_or(StatusCode::BAD_GATEWAY)
        }
    };
    json(status, &out)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct InstallRequest {
    confirm: bool,
}

/// `POST /api/v1/app/modules/{id}/install {"confirm": true}`: copies the
/// capability into the module over ADB and starts it there.
async fn install(State(app): State<App>, Path(id): Path<String>, req: Request) -> Response {
    let Some(installed) = app.installed.clone() else {
        return error(StatusCode::NOT_IMPLEMENTED, "installing into modules is not available here");
    };
    let body: InstallRequest = match modemist_http::read_json(req.into_body(), 1 << 10).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if !body.confirm {
        return error(StatusCode::CONFLICT, "installing writes to the module's flash and starts a program there: resend with confirm");
    }
    match app.hub.install(&id, &installed).await {
        Ok(rep) => {
            app.routes.lock().unwrap().retain(|k, _| !k.starts_with(&format!("{id}@")));
            json(StatusCode::OK, &rep)
        }
        Err((status, msg)) => error(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), msg),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DriverRequest {
    key: String,
    part: String,
    action: String,
    confirm: bool,
}

/// `POST /api/v1/app/driver {"key", "part", "action", "confirm"}`: does one
/// of the `fixes` of a missing driver (Windows; `drivers` in the module
/// and device lists). "winusb" changes a driver, so it needs `confirm`.
async fn driver(State(app): State<App>, req: Request) -> Response {
    let body: DriverRequest = match modemist_http::read_json(req.into_body(), 4 << 10).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if body.action == "winusb" && !body.confirm {
        return error(StatusCode::CONFLICT, "this binds Windows' WinUSB driver to an interface of the module (Windows asks for administrator approval): resend with confirm");
    }
    match app.hub.driver_fix(&body.key, &body.part, &body.action).await {
        Ok(message) => json(StatusCode::OK, &serde_json::json!({"ok": true, "message": message})),
        Err((status, msg)) => error(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), msg),
    }
}

/// Everything else under `{m}/…`: the module's capability answers.
async fn module_route(State(app): State<App>, Path((id, _rest)): Path<(String, String)>, req: Request) -> Response {
    let Some(m) = app.hub.module(&id) else { return no_module(&id) };
    match &m.place {
        Place::App(inst) => {
            // Cached per module object: a module placed again (its
            // capability moved) gets a new instance and new routes.
            let key = format!("{id}@{:p}", Arc::as_ptr(&m));
            let r = {
                let mut routes = app.routes.lock().unwrap();
                routes.retain(|k, _| !k.starts_with(&format!("{id}@")) || *k == key);
                routes.entry(key).or_insert_with(|| inst.routes()).clone()
            };
            // A fresh request: the outer route's path parameters live in the
            // extensions and would confuse the instance's own routes.
            let (mut parts, body) = req.into_parts();
            parts.extensions = Default::default();
            match r.oneshot(Request::from_parts(parts, body)).await {
                Ok(resp) => resp,
                Err(e) => match e {},
            }
        }
        Place::Module { base } => {
            let secret = (app.secrets)(&id)
                .or_else(|| app.installed.as_ref().and_then(|i| i.get(&id)).map(|e| e.secret))
                .or_else(|| app.hub.found_secret(&id));
            crate::client::forward(base, req, secret.as_deref()).await
        }
        Place::Unreachable => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Modemist runs inside this module, but this computer cannot reach it: switch the module's USB network mode to one this computer supports",
        )
        .into_response(),
    }
}
