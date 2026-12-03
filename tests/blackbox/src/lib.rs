//! Harness for the black-box tests of the capability API v1
//! (`docs/cap-api-v1.md`).
//!
//! Each test starts its own fake module (a pseudo-terminal plus a control
//! API, see `legacy/cmd/fakemodem/control.go`) and its own copy of the
//! implementation under test, talking to it only over HTTP.
//!
//! Which implementation: `MODEMIST_IMPL=rust` (default) runs
//! `<target>/debug/modemist-cap` (or `MODEMIST_CAP_BIN`); `MODEMIST_IMPL=go`
//! runs `legacy/modemist serve` (or `MODEMIST_GO_BIN`). The fake module is
//! `<target>/debug/modemist-fake` (or `MODEMIST_FAKE_BIN`; the Go one,
//! `legacy/fakemodem`, takes the same flags). `<target>` is
//! `$CARGO_TARGET_DIR`, else `target`: build both first with
//! `cargo build -p modemist-cap -p modemist-fakemodem`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

pub use serde_json;

/// The repository root (two levels above this crate).
pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Impl {
    Go,
    Rust,
}

impl Impl {
    pub fn current() -> Impl {
        match std::env::var("MODEMIST_IMPL").as_deref() {
            Ok("go") => Impl::Go,
            _ => Impl::Rust,
        }
    }
}

fn bin(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| repo().join(default))
}

/// A binary of this workspace: `$CARGO_TARGET_DIR/debug/<name>`, else
/// `target/debug/<name>`.
fn workspace_bin(var: &str, name: &str) -> PathBuf {
    if let Some(p) = std::env::var_os(var) {
        return PathBuf::from(p);
    }
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| repo().join("target"));
    let target = if target.is_absolute() { target } else { repo().join(target) };
    target.join("debug").join(name)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A fake module: a pseudo-terminal that answers like a Quectel RM520N-GL,
/// plus a control API to play the network side.
pub struct Fake {
    _child: Child,
    pub tty: String,
    pub control: String,
    http: reqwest::Client,
}

impl Fake {
    pub async fn start() -> Fake {
        Self::start_with(&[]).await
    }

    pub async fn start_with(args: &[&str]) -> Fake {
        let mut child = Command::new(workspace_bin("MODEMIST_FAKE_BIN", "modemist-fake"))
            .args(["--control", "127.0.0.1:0", "--json"])
            .args(args)
            .stdin(Stdio::piped()) // kept open: the fake reads commands from stdin
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start the fake module (build it: cargo build -p modemist-fakemodem)");
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(Duration::from_secs(10), out.next_line())
            .await
            .expect("fake module did not start")
            .unwrap()
            .expect("fake module printed nothing");
        let v: Value = serde_json::from_str(&line).expect("fake module's JSON line");
        Fake {
            _child: child,
            tty: v["tty"].as_str().unwrap().to_string(),
            control: v["control"].as_str().unwrap().to_string(),
            http: reqwest::Client::new(),
        }
    }

    pub async fn post(&self, path: &str, body: Value) {
        let r = self.http.post(format!("{}{}", self.control, path)).json(&body).send().await.unwrap();
        assert!(r.status().is_success(), "fake {path}: {}", r.text().await.unwrap());
    }

    pub async fn get(&self, path: &str) -> Value {
        self.http.get(format!("{}{}", self.control, path)).send().await.unwrap().json().await.unwrap()
    }

    /// Every command the module received so far (upper-cased).
    pub async fn log(&self) -> Vec<String> {
        strings(&self.get("/log").await)
    }

    pub async fn sent(&self) -> Vec<String> {
        strings(&self.get("/sent").await)
    }

    pub async fn stored(&self) -> Vec<i64> {
        self.get("/stored").await.as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect()
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
}

/// The implementation under test, connected to a fake module.
pub struct Cap {
    child: Option<Child>,
    pub imp: Impl,
    pub base: String,
    pub port: u16,
    pub id: String,
    pub http: reqwest::Client,
}

/// Where the archive lives: nowhere, or a directory kept across restarts.
#[derive(Clone)]
pub enum Data {
    Memory,
    Dir(PathBuf),
}

impl Cap {
    pub async fn start(fake: &Fake, data: &Data) -> Cap {
        let imp = Impl::current();
        let port = free_port();
        let listen = format!("127.0.0.1:{port}");
        let mut cmd = match imp {
            Impl::Go => {
                let mut c = Command::new(bin("MODEMIST_GO_BIN", "legacy/modemist"));
                let db = match data {
                    Data::Memory => ":memory:".to_string(),
                    Data::Dir(d) => d.join("modemist.db").display().to_string(),
                };
                c.args(["serve", "--tty", &fake.tty, "--listen", &listen, "--db", &db]);
                c
            }
            Impl::Rust => {
                let mut c = Command::new(workspace_bin("MODEMIST_CAP_BIN", "modemist-cap"));
                let d = match data {
                    Data::Memory => ":memory:".to_string(),
                    Data::Dir(d) => d.display().to_string(),
                };
                c.args(["--at", &fake.tty, "--listen", &listen, "--data", &d]);
                c
            }
        };
        let log = std::env::var_os("MODEMIST_TEST_LOG").is_some();
        let child = cmd
            .stdin(Stdio::null())
            .stdout(if log { Stdio::inherit() } else { Stdio::null() })
            .stderr(if log { Stdio::inherit() } else { Stdio::null() })
            .kill_on_drop(true)
            .spawn()
            .expect("start the implementation under test");
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut cap = Cap { child: Some(child), imp, base: format!("http://{listen}"), port, id: String::new(), http };
        // Wait for the module to be listed and its first status read done.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(r) = cap.http.get(format!("{}/api/v1/modules", cap.base)).send().await {
                if let Ok(v) = r.json::<Value>().await {
                    if let Some(m) = v["modules"].as_array().and_then(|a| a.first()) {
                        if m["connected"] == json!(true) {
                            cap.id = m["id"].as_str().unwrap().to_string();
                            let (_, st) = cap.get(&format!("/api/v1/modules/{}/state", cap.id)).await;
                            if st["ready"] == json!(true) {
                                return cap;
                            }
                        }
                    }
                }
            }
            assert!(Instant::now() < deadline, "the implementation did not list a ready module in 30 s");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn stop(mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill().await;
            let _ = c.wait().await;
        }
    }

    /// `{m}` of the document: this module's path prefix.
    pub fn m(&self, rest: &str) -> String {
        format!("/api/v1/modules/{}{}", self.id, rest)
    }

    pub async fn get(&self, path: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}{}", self.base, path)).send().await.unwrap();
        decode(r).await
    }

    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self.http.post(format!("{}{}", self.base, path)).json(&body).send().await.unwrap();
        decode(r).await
    }

    pub async fn delete(&self, path: &str) -> (u16, Value) {
        let r = self.http.delete(format!("{}{}", self.base, path)).send().await.unwrap();
        decode(r).await
    }

    /// Polls `path` until `ok` holds for its JSON (or panics after `secs`).
    pub async fn wait_for(&self, path: &str, secs: u64, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let (_, v) = self.get(path).await;
            if ok(&v) {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting on {path}; last answer: {v:#}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Subscribes to `/api/v1/events`; events arrive as (type, data).
    pub async fn events(&self) -> Events {
        let r = self.http.get(format!("{}/api/v1/events", self.base)).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(r.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut body = r.bytes_stream();
            let mut buf = String::new();
            while let Some(Ok(chunk)) = body.next().await {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(end) = buf.find("\n\n") {
                    let block: String = buf.drain(..end + 2).collect();
                    let (mut ty, mut data) = (String::new(), String::new());
                    for l in block.lines() {
                        if let Some(v) = l.strip_prefix("event: ") {
                            ty = v.to_string();
                        } else if let Some(v) = l.strip_prefix("data: ") {
                            data.push_str(v);
                        }
                    }
                    if !ty.is_empty() && tx.send((ty, serde_json::from_str(&data).unwrap_or(Value::Null))).is_err() {
                        return;
                    }
                }
            }
        });
        Events { rx }
    }
}

impl Drop for Cap {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.start_kill();
        }
    }
}

pub struct Events {
    rx: mpsc::UnboundedReceiver<(String, Value)>,
}

impl Events {
    /// The next event of this type for which `ok` holds, skipping others.
    pub async fn wait(&mut self, ty: &str, secs: u64, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some((t, v))) if t == ty && ok(&v) => return v,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("event stream ended while waiting for {ty}"),
                Err(_) => panic!("no {ty} event in {secs} s"),
            }
        }
    }

    pub async fn next(&mut self, secs: u64) -> (String, Value) {
        tokio::time::timeout(Duration::from_secs(secs), self.rx.recv())
            .await
            .expect("no event in time")
            .expect("event stream ended")
    }
}

async fn decode(r: reqwest::Response) -> (u16, Value) {
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, v)
}

/// A module id: the first 4 bytes of SHA-256 of `imei:<IMEI>`, hex.
pub fn module_id(imei: &str) -> String {
    hex::encode(&Sha256::digest(format!("imei:{imei}").as_bytes())[..4])
}

/// A list field that the Go backend may send as `null` when empty.
pub fn list(v: &Value) -> Vec<Value> {
    match v {
        Value::Null => vec![],
        Value::Array(a) => a.clone(),
        other => panic!("not a list: {other}"),
    }
}

/// A fake module and the implementation under test, connected.
pub struct Env {
    pub fake: Fake,
    pub cap: Cap,
}

impl Env {
    pub async fn new() -> Env {
        let fake = Fake::start().await;
        let cap = Cap::start(&fake, &Data::Memory).await;
        Env { fake, cap }
    }

    pub async fn with_data(data: &Data) -> Env {
        let fake = Fake::start().await;
        let cap = Cap::start(&fake, data).await;
        Env { fake, cap }
    }
}

/// Skips a test for implementations that do not have this part of v1.
#[macro_export]
macro_rules! only_rust {
    () => {
        if $crate::Impl::current() != $crate::Impl::Rust {
            eprintln!("skipped: not in the Go backend");
            return;
        }
    };
}
