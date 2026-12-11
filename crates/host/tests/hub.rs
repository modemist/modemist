//! The app's hub and local server with fake modules on a fake USB bus.

use std::sync::Arc;
use std::time::{Duration, Instant};

use modemist_host::hub::{Hub, HubConfig, RemoteLookup};
use modemist_host::scan::FakeScanner;
use serde_json::{Value, json};

struct App {
    base: String,
    http: reqwest::Client,
    scanner: Arc<FakeScanner>,
    _hub: Arc<Hub>,
}

async fn start(n: usize, tweak: impl FnOnce(&mut HubConfig)) -> App {
    start_with(Arc::new(FakeScanner::with_modules(n)), tweak).await
}

async fn start_with(scanner: Arc<FakeScanner>, tweak: impl FnOnce(&mut HubConfig)) -> App {
    let mut cfg = HubConfig::new(scanner.clone(), modemist_cap::Profiles::builtin());
    cfg.scan_every = Duration::from_millis(300);
    cfg.poll = Duration::from_secs(1);
    cfg.remote = Arc::new(|_, _| Box::pin(async { None }));
    cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
    cfg.setup.nics = Arc::new(|_| Box::pin(async { Err(modemist_host::setup::NicError::NotUsb) }));
    tweak(&mut cfg);
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(modemist_http::serve(ln, modemist_host::router::router(hub.clone(), Arc::new(|_| None)), None));
    App { base, http: reqwest::Client::builder().no_proxy().build().unwrap(), scanner, _hub: hub }
}

impl App {
    async fn get(&self, path: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}{path}", self.base)).send().await.unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self.http.post(format!("{}{path}", self.base)).json(&body).send().await.unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }

    async fn wait(&self, path: &str, secs: u64, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let (_, v) = self.get(path).await;
            if ok(&v) {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out on {path}: {v:#}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn modules(&self, n: usize) -> Vec<Value> {
        let v = self
            .wait("/api/v1/modules", 20, |v| {
                v["modules"].as_array().is_some_and(|a| a.len() == n && a.iter().all(|m| m["connected"] == json!(true)))
            })
            .await;
        v["modules"].as_array().unwrap().clone()
    }
}

fn id_of(imei: &str) -> String {
    modemist_cap::module_id(&format!("imei:{imei}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn several_modules_each_with_its_capability() {
    let app = start(2, |_| {}).await;
    let mods = app.modules(2).await;
    let ids: Vec<&str> = mods.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&id_of("860000000000001").as_str()) && ids.contains(&id_of("860000000000002").as_str()), "{ids:?}");
    for m in &mods {
        assert_eq!(m["place"], json!("app"));
        assert!(m["setup"]["checked"].is_boolean(), "{m}");
        let id = m["id"].as_str().unwrap();
        let st = app.wait(&format!("/api/v1/modules/{id}/state"), 10, |v| v["ready"] == json!(true)).await;
        assert_eq!(st["identity"]["model"], json!("RM520N-GL"));
    }
    // An SMS to the first module arrives as an event naming it, through the app.
    let id = id_of("860000000000001");
    let key = app.scanner.bus.devices()[0].key.clone();
    let mut ev = app.http.get(format!("{}/api/v1/events", app.base)).send().await.unwrap();
    app.scanner.bus.modem(&key).unwrap().deliver_sms("10086", "through the app").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buf = String::new();
    loop {
        let chunk = tokio::time::timeout_at(deadline.into(), ev.chunk()).await.expect("sms event").unwrap().unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        if buf.contains("through the app") {
            break;
        }
    }
    assert!(buf.contains("event: sms"));
    assert!(buf.contains(&format!("\"module\":\"{id}\"")));
    let (s, v) = app.get(&format!("/api/v1/modules/{id}/sms")).await;
    assert_eq!(s, 200);
    assert!(v["messages"].as_array().unwrap().iter().any(|m| m["text"] == json!("through the app")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_module_gets_its_instance_back() {
    let app = start(1, |_| {}).await;
    let id = id_of("860000000000001");
    let m = app.modules(1).await;
    let first_key = m[0]["usb"].as_str().unwrap().to_string();
    let (s, v) = app.post(&format!("/api/v1/modules/{id}/sms"), json!({"to": "10086", "text": "before"})).await;
    assert_eq!(s, 200, "{v}");
    // Restart (the fake bus re-enumerates it under a new key).
    let (s, v) = app.post(&format!("/api/v1/modules/{id}/at"), json!({"cmd": "AT+CFUN=1,1", "force": true})).await;
    assert!(s == 200 || s == 504 || s == 503, "{s} {v}");
    app.wait("/api/v1/modules", 15, |v| v["modules"][0]["connected"] == json!(false)).await;
    let v = app
        .wait("/api/v1/modules", 20, |v| v["modules"][0]["connected"] == json!(true) && v["modules"][0]["usb"] != json!(first_key))
        .await;
    assert_eq!(v["modules"].as_array().unwrap().len(), 1, "same module, not a second one");
    assert_eq!(v["modules"][0]["id"], json!(id));
    // Its messages (kept by the same instance) are still there.
    let (_, b) = app.get(&format!("/api/v1/modules/{id}/sms")).await;
    assert!(b["messages"].as_array().unwrap().iter().any(|m| m["text"] == json!("before")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capability_inside_the_module_is_used_instead() {
    // The "module-resident" capability: an instance on its own AT stream to
    // the same fake module, served on another port.
    let scanner = Arc::new(FakeScanner::with_modules(1));
    let key = scanner.bus.devices()[0].key.clone();
    let modem = scanner.bus.modem(&key).unwrap();
    let (a, b) = tokio::io::duplex(1 << 16);
    let m2 = modem.clone();
    tokio::spawn(async move {
        let _ = m2.serve(b).await;
    });
    let inside = modemist_cap::Instance::start(modemist_cap::Config::default());
    let _conn = inside.attach(a);
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inside_base = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(modemist_http::serve(ln, inside.router(), None));
    let id = id_of("860000000000001");
    let ib = inside_base.clone();
    let remote: RemoteLookup = Arc::new(move |_, wanted| {
        let ib = ib.clone();
        Box::pin(async move {
            let v = modemist_host::client::get_json(&format!("{ib}/api/v1/info")).await.ok()?;
            (v["module"] == json!(wanted)).then_some(ib)
        })
    });
    // Wait until the inside capability knows its module.
    let deadline = Instant::now() + Duration::from_secs(10);
    while inside.id().is_empty() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let mut cfg = HubConfig::new(scanner.clone(), modemist_cap::Profiles::builtin());
    cfg.scan_every = Duration::from_millis(300);
    cfg.remote = remote;
    cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
    cfg.setup.nics = Arc::new(|_| Box::pin(async { Err(modemist_host::setup::NicError::NotUsb) }));
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(modemist_http::serve(ln, modemist_host::router::router(hub.clone(), Arc::new(|_| None)), None));
    let app = App { base, http: reqwest::Client::builder().no_proxy().build().unwrap(), scanner, _hub: hub };

    let mods = app.modules(1).await;
    assert_eq!(mods[0]["place"], json!("module"), "{:#}", mods[0]);
    // Its address, for the About page's QR code.
    assert_eq!(mods[0]["web"], json!(inside_base), "{:#}", mods[0]);
    // The wizard reads the module's own state and message box (not "off").
    let v = app.wait("/api/v1/modules", 10, |v| v["modules"][0]["setup"]["sms"] == json!("ok")).await;
    assert_eq!(v["modules"][0]["setup"]["network"], json!("unknown"), "fake modules have no network interface here");
    // Requests go to the capability inside (it is the one that sent this).
    let (s, v) = app.post(&format!("/api/v1/modules/{id}/sms"), json!({"to": "10086", "text": "via the module"})).await;
    assert_eq!(s, 200, "{v}");
    let msgs = inside.sms().messages.clone();
    assert!(msgs.iter().any(|m| m.text == "via the module"), "sent by the capability inside");
    let (s, st) = app.get(&format!("/api/v1/modules/{id}/state")).await;
    assert_eq!(s, 200);
    assert_eq!(st["identity"]["imei"], json!("860000000000001"));
    // The wizard still works (commands on this computer's own AT port).
    let (s, rep) = app.get(&format!("/api/v1/modules/{id}/setup?refresh=1")).await;
    assert_eq!(s, 200, "{rep}");
    assert!(rep["items"].as_array().unwrap().iter().any(|i| i["id"] == json!("module")));
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_but_unreachable_gets_management_only() {
    let app = start(1, |cfg| cfg.installed = Arc::new(|_| true)).await;
    let id = id_of("860000000000001");
    let mods = app.modules(1).await;
    assert_eq!(mods[0]["place"], json!("none"));
    assert!(mods[0].get("web").is_none(), "no address to show");
    let (s, v) = app.get(&format!("/api/v1/modules/{id}/sms")).await;
    assert_eq!(s, 503, "{v}");
    assert!(v["error"].as_str().unwrap().contains("USB network mode"));
    let (s, _) = app.get(&format!("/api/v1/modules/{id}/setup")).await;
    assert_eq!(s, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_apply_through_the_app() {
    let app = start(2, |_| {}).await;
    app.modules(2).await;
    // Module 2 is fresh from the shop: IMS / USB mode / auto dial suggestions.
    let id = id_of("860000000000002");
    let rep = app
        .wait(&format!("/api/v1/modules/{id}/setup"), 20, |v| {
            v["items"].as_array().is_some_and(|a| a.iter().any(|i| i["status"] == json!("suggest")))
        })
        .await;
    let items: Vec<String> =
        rep["items"].as_array().unwrap().iter().filter(|i| i["status"] == json!("suggest")).map(|i| i["id"].as_str().unwrap().to_string()).collect();
    let (s, v) = app.post(&format!("/api/v1/modules/{id}/setup/apply"), json!({"items": items, "force": true})).await;
    assert_eq!(s, 202, "{v}");
    let done = app
        .wait(&format!("/api/v1/modules/{id}/setup"), 60, |v| v["apply"]["running"] == json!(false) && v["apply"]["done_at"].is_string())
        .await;
    assert!(done["apply"]["error"].is_null(), "{:#}", done["apply"]);
    let (s, v) = app.post(&format!("/api/v1/modules/{id}/setup/dismiss"), json!({"item": "usb_mode"})).await;
    assert_eq!(s, 200, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn local_only() {
    let app = start(1, |_| {}).await;
    let r = app.http.get(format!("{}/api/v1/modules", app.base)).header("Host", "evil.example").send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = app.http.post(format!("{}/api/v1/modules/x/sms", app.base)).header("Content-Type", "text/plain").body("{}").send().await.unwrap();
    assert_eq!(r.status(), 415);
    let (s, v) = app.get("/api/v1/info").await;
    assert_eq!(s, 200);
    assert_eq!(v["place"], json!("app"));
    let page = app.http.get(format!("{}/", app.base)).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("<html"));
    // The About page's QR code.
    let r = app.http.get(format!("{}/api/v1/app/qr?text=http%3A%2F%2F192.168.225.1%3A7280%2Fcert", app.base)).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/svg+xml");
    assert!(r.text().await.unwrap().contains("<svg"));
    let r = app.http.get(format!("{}/api/v1/app/qr", app.base)).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let r = app.http.get(format!("{}/api/v1/app/qr?text={}", app.base, "x".repeat(3000))).send().await.unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn install_needs_confirmation_and_usb() {
    let scanner = Arc::new(FakeScanner::with_modules(1));
    let mut cfg = HubConfig::new(scanner.clone(), modemist_cap::Profiles::builtin());
    cfg.scan_every = Duration::from_millis(300);
    cfg.remote = Arc::new(|_, _| Box::pin(async { None }));
    cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
    cfg.setup.nics = Arc::new(|_| Box::pin(async { Err(modemist_host::setup::NicError::NotUsb) }));
    cfg.module_binary = Some(std::env::current_exe().unwrap());
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ln.local_addr().unwrap());
    let installed = Arc::new(modemist_host::install::Installed::memory());
    tokio::spawn(modemist_http::serve(ln, modemist_host::router::router_with(hub.clone(), Arc::new(|_| None), Some(installed)), None));
    let app = App { base, http: reqwest::Client::builder().no_proxy().build().unwrap(), scanner, _hub: hub };
    app.modules(1).await;
    let id = id_of("860000000000001");
    let (s, v) = app.post(&format!("/api/v1/app/modules/{id}/install"), json!({})).await;
    assert_eq!(s, 409, "{v}");
    assert!(v["error"].as_str().unwrap().contains("confirm"));
    let (s, v) = app.post(&format!("/api/v1/app/modules/{id}/install"), json!({"confirm": true})).await;
    assert_eq!(s, 409, "{v}");
    assert!(v["error"].as_str().unwrap().contains("USB"), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_coming_back_is_announced() {
    let app = start(1, |_| {}).await;
    let id = id_of("860000000000001");
    app.modules(1).await;
    let mut ev = app.http.get(format!("{}/api/v1/events", app.base)).send().await.unwrap();
    let (s, _) = app.post(&format!("/api/v1/modules/{id}/at"), json!({"cmd": "AT+CFUN=1,1", "force": true})).await;
    assert!(s == 200 || s == 504 || s == 503);
    // The stream must say it went away and then that it is back.
    let deadline = Instant::now() + Duration::from_secs(25);
    let (mut buf, mut saw_down) = (String::new(), false);
    loop {
        let chunk = tokio::time::timeout_at(deadline.into(), ev.chunk()).await.expect("modules events").unwrap().unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buf.find("\n\n") {
            let block: String = buf.drain(..end + 2).collect();
            if !block.starts_with("event: modules") {
                continue;
            }
            let data: Value = serde_json::from_str(block.lines().nth(1).unwrap().trim_start_matches("data: ")).unwrap();
            let m = &data["modules"]["modules"][0];
            if m["connected"] == json!(false) {
                saw_down = true;
            } else if saw_down && m["connected"] == json!(true) {
                return;
            }
        }
    }
}

/// A module that comes back is announced as connected before its
/// capability has matched the profile (it still reads the identity): a
/// feature list read then is empty. The page reads it again when a state
/// event names the profile, so that event must come. (Before, the page kept
/// the empty list, stopped polling the serving cell and showed the readings
/// from before the restart for good.)
#[tokio::test(flavor = "multi_thread")]
async fn the_profile_follows_a_module_that_comes_back() {
    let app = start(1, |_| {}).await;
    let id = id_of("860000000000001");
    app.modules(1).await;
    let key = app.scanner.bus.devices()[0].key.clone();
    // Slow to identify, like a real module just after it started.
    app.scanner.bus.modem(&key).unwrap().set_slow("AT+CGMR", Duration::from_millis(1500));
    let mut ev = app.http.get(format!("{}/api/v1/events", app.base)).send().await.unwrap();
    let (s, _) = app.post(&format!("/api/v1/modules/{id}/at"), json!({"cmd": "AT+CFUN=1,1", "force": true})).await;
    assert!(s == 200 || s == 504 || s == 503);
    let deadline = Instant::now() + Duration::from_secs(25);
    let (mut buf, mut saw_down, mut early) = (String::new(), false, None);
    loop {
        let chunk = tokio::time::timeout_at(deadline.into(), ev.chunk()).await.expect("state events").unwrap().unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buf.find("\n\n") {
            let block: String = buf.drain(..end + 2).collect();
            if !block.starts_with("event: state") {
                continue;
            }
            let data: Value = serde_json::from_str(block.lines().nth(1).unwrap().trim_start_matches("data: ")).unwrap();
            assert_eq!(data["module"], json!(id));
            let st = &data["state"];
            if st["connected"] != json!(true) {
                saw_down = true;
                continue;
            }
            if !saw_down {
                continue;
            }
            if st["profile"].is_null() {
                if early.is_none() {
                    // what a page reading the features right now gets
                    let (s, f) = app.get(&format!("/api/v1/modules/{id}/features")).await;
                    assert_eq!(s, 200, "{f}");
                    early = Some(f);
                }
                continue;
            }
            assert_eq!(st["profile"]["id"], json!("quectel-rm520n"), "{st}");
            let early = early.expect("a state event while the profile was not known yet");
            assert!(early["features"].as_array().unwrap().is_empty() && early["profile"].is_null(), "{early}");
            let (_, f) = app.get(&format!("/api/v1/modules/{id}/features")).await;
            assert_eq!(f["profile"]["id"], json!("quectel-rm520n"));
            assert!(f["features"].as_array().unwrap().iter().any(|x| x["name"] == json!("serving_cell")), "{f}");
            return;
        }
    }
}

/// Installed inside, not reachable at first (QMI on a Mac, or the program
/// still starting): management only. Once the capability inside answers
/// (after a USB mode switch to ECM), the hub moves the module to it by
/// itself, without the app being restarted.
#[tokio::test(flavor = "multi_thread")]
async fn moves_to_the_capability_inside_once_it_answers() {
    let scanner = Arc::new(FakeScanner::with_modules(1));
    let key = scanner.bus.devices()[0].key.clone();
    let modem = scanner.bus.modem(&key).unwrap();
    let (a, b) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let _ = modem.serve(b).await;
    });
    let inside = modemist_cap::Instance::start(modemist_cap::Config::default());
    let _conn = inside.attach(a);
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inside_base = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(modemist_http::serve(ln, inside.router(), None));
    let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (ib, up2) = (inside_base.clone(), up.clone());
    let remote: RemoteLookup = Arc::new(move |_, wanted| {
        let (ib, up) = (ib.clone(), up2.clone());
        Box::pin(async move {
            if !up.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            let v = modemist_host::client::get_json(&format!("{ib}/api/v1/info")).await.ok()?;
            (v["module"] == json!(wanted)).then_some(ib)
        })
    });

    let mut cfg = HubConfig::new(scanner.clone(), modemist_cap::Profiles::builtin());
    cfg.scan_every = Duration::from_millis(300);
    cfg.recheck_every = Duration::from_millis(300);
    cfg.remote = remote;
    cfg.installed = Arc::new(|_| true);
    cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
    cfg.setup.nics = Arc::new(|_| Box::pin(async { Err(modemist_host::setup::NicError::NotUsb) }));
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(modemist_http::serve(ln, modemist_host::router::router(hub.clone(), Arc::new(|_| None)), None));
    let app = App { base, http: reqwest::Client::builder().no_proxy().build().unwrap(), scanner, _hub: hub };
    let id = id_of("860000000000001");

    let mods = app.modules(1).await;
    assert_eq!(mods[0]["place"], json!("none"));
    // The wizard says why instead of reporting "no SIM".
    let rep = app
        .wait(&format!("/api/v1/modules/{id}/setup"), 10, |v| v["items"].as_array().is_some_and(|a| a.iter().any(|i| i["id"] == json!("capability"))))
        .await;
    let sim = rep["items"].as_array().unwrap().iter().find(|i| i["id"] == json!("sim")).unwrap().clone();
    assert_eq!(sim["status"], json!("skip"), "{sim}");

    up.store(true, std::sync::atomic::Ordering::SeqCst);
    app.wait("/api/v1/modules", 15, |v| v["modules"][0]["place"] == json!("module") && v["modules"][0]["connected"] == json!(true)).await;
    let (s, v) = app.post(&format!("/api/v1/modules/{id}/sms"), json!({"to": "10086", "text": "after the switch"})).await;
    assert_eq!(s, 200, "{v}");
    assert!(inside.sms().messages.iter().any(|m| m.text == "after the switch"), "sent by the capability inside");
    let (_, v) = app.get("/api/v1/modules").await;
    assert_eq!(v["modules"].as_array().unwrap().len(), 1, "still one module: {v:#}");
    // The wizard now reads the module's own state.
    app.wait("/api/v1/modules", 10, |v| v["modules"][0]["setup"]["sms"] == json!("ok")).await;
}

/// A module that already has the capability inside (installed from another
/// computer, or shipped that way) but no record on this computer: found on
/// the module itself, so this app does not start a second one that would
/// read and delete the same messages. The pairing secret read from the
/// module is used for requests passed on to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_capability_found_inside_is_not_doubled() {
    use modemist_fakemodem::fakeusb;
    let bus = fakeusb::FakeBus::new();
    let m = fakeusb::with_imei("860000000000007");
    m.set("AT+CGMM", ["QDC507", "OK"]);
    m.set_usb_pid(0, 0x0125);
    bus.plug(&m);
    let rm = fakeusb::with_imei("860000000000008"); // RM520N: no install section, not asked
    bus.plug(&rm);
    let scanner = Arc::new(FakeScanner { bus });
    let asked = Arc::new(std::sync::Mutex::new(vec![]));
    let a2 = asked.clone();
    let secret = "ab".repeat(32);
    let s2 = secret.clone();
    let app = start_with(scanner, move |cfg| {
        cfg.inside = Arc::new(move |c, dir| {
            a2.lock().unwrap().push((c.pid, dir.clone()));
            let s = s2.clone();
            Box::pin(async move { (dir == "/data/modemist").then_some(s) })
        });
    })
    .await;
    let mods = app.modules(2).await;
    let place = |imei: &str| mods.iter().find(|m| m["id"] == json!(id_of(imei))).unwrap()["place"].clone();
    assert_eq!(place("860000000000007"), json!("none"));
    assert_eq!(place("860000000000008"), json!("app"));
    assert_eq!(*asked.lock().unwrap(), vec![(0x0125, "/data/modemist".to_string())], "only the module whose profile says where");
    assert_eq!(app._hub.found_secret(&id_of("860000000000007")), Some(secret));
}

/// A device whose AT port has no driver on this computer (as the Windows
/// scanner reports it): listed with what can be done, and the page's
/// driver actions reach the driver tool.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_driver_is_listed_and_fixed_on_request() {
    use modemist_host::scan::{BoxFuture, Candidate, Opened, Scanner};
    use modemist_host::windev::{AT_GUID, DriverAction, DriverNeed};

    const KEY: &str = "2C7C:0801/5&1A2B3C4D&0&3";
    const IFACE: &str = r"USB\VID_2C7C&PID_0801&MI_02\6&2A9E1B&0&0002";
    struct NoDriver;
    impl Scanner for NoDriver {
        fn scan(&self) -> BoxFuture<'_, std::io::Result<Vec<Candidate>>> {
            let need = DriverNeed {
                key: KEY.into(),
                part: "at".into(),
                state: "no_driver".into(),
                interface: Some(2),
                fixes: vec!["winusb".into(), "download".into()],
                url: "https://example.com/driver".into(),
                source: "vendor".into(),
                instance: IFACE.into(),
                ..Default::default()
            };
            let c = Candidate {
                key: KEY.into(),
                vid: 0x2C7C,
                pid: 0x0801,
                no_at: true,
                reason: "interface 2 (the AT port) has no driver".into(),
                drivers: vec![need],
                ..Default::default()
            };
            Box::pin(async move { Ok(vec![c]) })
        }
        fn open<'a>(&'a self, _c: &'a Candidate) -> BoxFuture<'a, std::io::Result<Opened>> {
            Box::pin(async { Err(std::io::Error::other("no driver")) })
        }
    }

    let done: Arc<std::sync::Mutex<Vec<DriverAction>>> = Arc::default();
    let mut cfg = HubConfig::new(Arc::new(NoDriver), modemist_cap::Profiles::builtin());
    cfg.scan_every = Duration::from_millis(200);
    cfg.remote = Arc::new(|_, _| Box::pin(async { None }));
    cfg.setup.store = Some(Arc::new(modemist_host::setup::MemStore::default()));
    let d = done.clone();
    cfg.drivers = Arc::new(move |a| {
        d.lock().unwrap().push(a);
        Box::pin(async { Ok("done".to_string()) })
    });
    let hub = Hub::new(cfg);
    let h = hub.clone();
    tokio::spawn(async move { h.run().await });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(modemist_http::serve(ln, modemist_host::router::router(hub.clone(), Arc::new(|_| None)), None));
    let app = App { base, http: reqwest::Client::builder().no_proxy().build().unwrap(), scanner: Arc::new(FakeScanner::with_modules(0)), _hub: hub };

    let v = app.wait("/api/v1/modules", 10, |v| v["devices"][0]["drivers"].is_array()).await;
    let need = &v["devices"][0]["drivers"][0];
    assert_eq!(need["part"], "at");
    assert_eq!(need["fixes"], json!(["winusb", "download"]));
    assert!(need.get("instance").is_none(), "instance IDs stay in the app: {need}");

    let ask = |action: &str, confirm: bool| json!({"key": KEY, "part": "at", "action": action, "confirm": confirm});
    assert_eq!(app.post("/api/v1/app/driver", ask("update", false)).await.0, 409, "not offered for this one");
    assert_eq!(app.post("/api/v1/app/driver", json!({"key": "nope", "part": "at", "action": "download"})).await.0, 404);
    let (s, v) = app.post("/api/v1/app/driver", ask("download", false)).await;
    assert_eq!((s, &v["ok"]), (200, &json!(true)), "{v}");
    assert_eq!(app.post("/api/v1/app/driver", ask("winusb", false)).await.0, 409, "changing a driver needs confirm");
    let (s, v) = app.post("/api/v1/app/driver", ask("winusb", true)).await;
    assert_eq!((s, v["message"].as_str()), (200, Some("done")), "{v}");
    assert_eq!(
        *done.lock().unwrap(),
        vec![
            DriverAction::Open("https://example.com/driver".into()),
            DriverAction::BindWinUsb { instance: IFACE.into(), guid: AT_GUID.into() },
        ]
    );
}
