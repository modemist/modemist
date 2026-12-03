//! A small JSON API so tests (tests/blackbox) can play the network side:
//! deliver SMS, ring, hang up, and look at what the module was told. The
//! same paths, bodies and answers as the Go fake's control.go.
//!
//! ```text
//! POST /sms          {"from", "text"}         a message arrives
//! POST /call         {"number"}               an incoming call rings
//! POST /hangup                                the far end hangs up
//! POST /busy                                  the called number is busy
//! POST /auto-answer  {"ms"}                   outgoing calls are answered after ms (0 = never)
//! POST /ring-every   {"ms"}
//! POST /dial-result  {"final"}                next ATD answers this instead of OK
//! POST /set          {"cmd", "lines": [...]}  replace a canned answer
//! POST /inject       {"line"}                 an unsolicited line
//! POST /require-apn  {"apn"}
//! POST /radio-off
//! POST /remove       {"index"}                delete a stored message behind the backend's back
//! GET  /sent                                  PDUs sent with AT+CMGS
//! GET  /stored                                indexes in the module's storage
//! GET  /log                                   every command received (upper-cased)
//! GET  /auth?cid=1                            the login stored for a context
//! GET  /boots                                 how many times it started
//! ```

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use modemist_fakemodem::Modem;
use serde::Deserialize;
use serde_json::{Value, json};

/// A request body; absent and null fields are empty, as in Go.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Body {
    from: Option<String>,
    text: Option<String>,
    number: Option<String>,
    ms: Option<i64>,
    #[serde(rename = "final")]
    final_result: Option<String>,
    cmd: Option<String>,
    lines: Option<Vec<String>>,
    line: Option<String>,
    apn: Option<String>,
    index: Option<i64>,
}

fn ok(v: Value) -> Response {
    let mut s = serde_json::to_string(&v).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    ([(header::CONTENT_TYPE, "application/json")], s).into_response()
}

fn bad(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        format!("{msg}\n"),
    )
        .into_response()
}

fn ms(n: Option<i64>) -> Duration {
    Duration::from_millis(n.unwrap_or(0).max(0) as u64)
}

type Action = fn(&Modem, Body) -> Result<(), String>;

fn action(f: Action) -> axum::routing::MethodRouter<Modem> {
    post(move |State(m): State<Modem>, body: Bytes| async move {
        let b = if body.iter().all(u8::is_ascii_whitespace) {
            Body::default()
        } else {
            // JSON null decodes into an empty body, as in Go.
            match serde_json::from_slice::<Option<Body>>(&body) {
                Ok(b) => b.unwrap_or_default(),
                Err(e) => return bad(&e.to_string()),
            }
        };
        match f(&m, b) {
            Ok(()) => ok(json!({})),
            Err(e) => bad(&e),
        }
    })
}

/// Serves the control API on `addr`; returns its URL.
pub async fn control(m: Modem, addr: &str) -> io::Result<String> {
    let ln = tokio::net::TcpListener::bind(addr).await?;
    let url = format!("http://{}", ln.local_addr()?);
    let app = Router::new()
        .route(
            "/sms",
            action(|m, b| {
                m.deliver_sms(&b.from.unwrap_or_default(), &b.text.unwrap_or_default())
                    .map_err(|e| e.to_string())
            }),
        )
        .route(
            "/call",
            action(|m, b| {
                m.incoming_call(&b.number.unwrap_or_default());
                Ok(())
            }),
        )
        .route(
            "/hangup",
            action(|m, _| {
                m.remote_hangup();
                Ok(())
            }),
        )
        .route(
            "/busy",
            action(|m, _| {
                m.remote_busy();
                Ok(())
            }),
        )
        .route(
            "/auto-answer",
            action(|m, b| {
                m.set_auto_answer(ms(b.ms));
                Ok(())
            }),
        )
        .route(
            "/ring-every",
            action(|m, b| {
                m.set_ring_every(ms(b.ms));
                Ok(())
            }),
        )
        .route(
            "/dial-result",
            action(|m, b| {
                m.set_dial_result(&b.final_result.unwrap_or_default());
                Ok(())
            }),
        )
        .route(
            "/set",
            action(|m, b| {
                m.set(&b.cmd.unwrap_or_default(), b.lines.unwrap_or_default());
                Ok(())
            }),
        )
        .route(
            "/inject",
            action(|m, b| {
                m.inject(&b.line.unwrap_or_default());
                Ok(())
            }),
        )
        .route(
            "/require-apn",
            action(|m, b| {
                m.require_apn(&b.apn.unwrap_or_default());
                Ok(())
            }),
        )
        .route(
            "/radio-off",
            action(|m, _| {
                m.set_radio_off();
                Ok(())
            }),
        )
        .route(
            "/remove",
            action(|m, b| {
                if let Ok(i) = u32::try_from(b.index.unwrap_or(0)) {
                    m.remove_stored(i);
                }
                Ok(())
            }),
        )
        .route(
            "/sent",
            get(|State(m): State<Modem>| async move { ok(json!(m.sent())) }),
        )
        .route(
            "/stored",
            get(|State(m): State<Modem>| async move { ok(json!(m.stored())) }),
        )
        .route(
            "/log",
            get(|State(m): State<Modem>| async move { ok(json!(m.received())) }),
        )
        .route(
            "/auth",
            get(
                |State(m): State<Modem>, Query(q): Query<HashMap<String, String>>| async move {
                    let cid = q
                        .get("cid")
                        .and_then(|c| c.parse::<i64>().ok())
                        .unwrap_or(0);
                    ok(json!({"auth": m.auth(cid)}))
                },
            ),
        )
        .route(
            "/boots",
            get(|State(m): State<Modem>| async move { ok(json!({"boots": m.boots()})) }),
        )
        .with_state(m);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(ln, app).await {
            eprintln!("modemist-fake: control API: {e}");
        }
    });
    Ok(url)
}
