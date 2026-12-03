//! Module list, info, state, raw AT, security, events.

use modemist_blackbox::*;
use serde_json::json;

#[tokio::test]
async fn module_is_listed_with_its_id() {
    let e = Env::new().await;
    let (s, v) = e.cap.get("/api/v1/modules").await;
    assert_eq!(s, 200);
    let mods = list(&v["modules"]);
    assert_eq!(mods.len(), 1, "one module: {v}");
    let m = &mods[0];
    assert_eq!(m["connected"], json!(true));
    assert_eq!(m["imei"], json!("860000000000001"));
    assert_eq!(m["id"], json!(module_id("860000000000001")));
    assert_eq!(m["model"], json!("RM520N-GL"));
    assert_eq!(m["profile"], json!("quectel-rm520n"));
    assert!(m["last_seen"].is_string());
}

#[tokio::test]
async fn info_describes_the_capability() {
    only_rust!();
    let e = Env::new().await;
    let (s, v) = e.cap.get("/api/v1/info").await;
    assert_eq!(s, 200);
    assert_eq!(v["program"], json!("modemist-cap"));
    assert_eq!(v["api"], json!(1));
    assert_eq!(v["place"], json!("host"), "loopback listen = host");
    assert_eq!(v["module"], json!(e.cap.id));
    assert_eq!(v["connected"], json!(true));
    assert_eq!(v["abilities"]["sms"], json!(true));
    assert_eq!(v["abilities"]["at"], json!(true), "on loopback the AT endpoint is open");
    assert!(v["version"].is_string());
}

#[tokio::test]
async fn state_has_identity_signal_and_network() {
    let e = Env::new().await;
    let (s, st) = e.cap.get(&e.cap.m("/state")).await;
    assert_eq!(s, 200);
    assert_eq!(st["connected"], json!(true));
    assert_eq!(st["ready"], json!(true));
    let id = &st["identity"];
    assert_eq!(id["manufacturer"], json!("Quectel"));
    assert_eq!(id["model"], json!("RM520N-GL"));
    assert_eq!(id["imei"], json!("860000000000001"));
    assert_eq!(id["iccid"], json!("89860012345678901234"));
    assert_eq!(st["profile"]["id"], json!("quectel-rm520n"));
    assert_eq!(st["sim"], json!("READY"));
    assert_eq!(st["radio"], json!(1));
    let sig = &st["signal"];
    assert_eq!(sig["rssi_dbm"], json!(-65));
    assert_eq!(sig["rsrp_dbm"], json!(-85));
    assert_eq!(sig["ss_sinr_db"], json!(14.5));
    let net = &st["network"];
    assert_eq!(net["operator"]["name"], json!("CHINA MOBILE"));
    assert_eq!(net["operator"]["act_name"], json!("5G SA"));
    assert_eq!(net["lte"], json!({"stat": 1, "name": "home"}));
    assert_eq!(net["nr"]["stat"], json!(1));
    assert_eq!(net["ims"]["registered"], json!(true));
    let ctx = list(&st["data"]["contexts"]);
    assert_eq!(ctx[0]["apn"], json!("cmnet"));
    assert_eq!(ctx[1]["ims"], json!(true));
    assert!(st["updated_at"].is_string());
}

#[tokio::test]
async fn unknown_module_is_404() {
    let e = Env::new().await;
    let (s, v) = e.cap.get("/api/v1/modules/00000000/state").await;
    assert_eq!(s, 404);
    assert!(v["error"].is_string());
}

#[tokio::test]
async fn at_runs_one_command() {
    let e = Env::new().await;
    let (s, v) = e.cap.post(&e.cap.m("/at"), json!({"cmd": "AT+CSQ"})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["final"], json!("OK"));
    assert_eq!(v["command"], json!("AT+CSQ"));
    assert!(list(&v["lines"]).iter().any(|l| l.as_str().unwrap().starts_with("+CSQ:")));
    assert!(v["elapsed_ms"].is_number());
    assert!(e.fake.log().await.contains(&"AT+CSQ".to_string()));
}

#[tokio::test]
async fn at_error_answer_is_not_ok() {
    let e = Env::new().await;
    e.fake.post("/set", json!({"cmd": "AT+QTEST", "lines": ["ERROR"]})).await;
    let (s, v) = e.cap.post(&e.cap.m("/at"), json!({"cmd": "AT+QTEST"})).await;
    assert_eq!(s, 200);
    assert_eq!(v["ok"], json!(false));
    assert_eq!(v["final"], json!("ERROR"));
}

#[tokio::test]
async fn at_risky_needs_force_and_imei_writes_are_blocked() {
    let e = Env::new().await;
    let cmd = r#"AT+QCFG="usbnet",1"#;
    let (s, v) = e.cap.post(&e.cap.m("/at"), json!({"cmd": cmd})).await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["guard"]["level"], json!("warning"));
    assert!(v["guard"]["reason"].as_str().unwrap().len() > 10);
    assert!(!e.fake.log().await.iter().any(|c| c.starts_with(r#"AT+QCFG="USBNET",1"#)), "not sent without force");
    let (s, v) = e.cap.post(&e.cap.m("/at"), json!({"cmd": cmd, "force": true})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["ok"], json!(true));

    let (s, v) = e.cap.post(&e.cap.m("/at"), json!({"cmd": r#"AT+EGMR=1,7,"861234567890123""#, "force": true})).await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(v["guard"]["level"], json!("blocked"));
    assert!(!e.fake.log().await.iter().any(|c| c.starts_with("AT+EGMR")));
}

#[tokio::test]
async fn at_rejects_what_is_not_one_at_line() {
    let e = Env::new().await;
    for cmd in ["ATI\r\nAT+CFUN=0", "hello", ""] {
        let (s, _) = e.cap.post(&e.cap.m("/at"), json!({"cmd": cmd})).await;
        assert_eq!(s, 400, "{cmd:?}");
    }
}

#[tokio::test]
async fn foreign_host_and_origin_are_refused() {
    let e = Env::new().await;
    let url = format!("{}/api/v1/modules", e.cap.base);
    let r = e.cap.http.get(&url).header("Host", "evil.example").send().await.unwrap();
    assert_eq!(r.status(), 403, "DNS rebinding: foreign Host");
    let r = e.cap.http.get(&url).header("Origin", "http://evil.example").send().await.unwrap();
    assert_eq!(r.status(), 403, "foreign Origin");
    let own = format!("http://127.0.0.1:{}", e.cap.port);
    let r = e.cap.http.get(&url).header("Origin", own).send().await.unwrap();
    assert_eq!(r.status(), 200, "own Origin");
    assert!(r.headers().get("access-control-allow-origin").is_none(), "no CORS");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    let r = e.cap.http.get(&url).header("Host", format!("localhost:{}", e.cap.port)).send().await.unwrap();
    assert_eq!(r.status(), 200, "localhost is loopback");
}

#[tokio::test]
async fn changes_need_a_json_body() {
    let e = Env::new().await;
    let url = format!("{}{}", e.cap.base, e.cap.m("/at"));
    let r = e
        .cap
        .http
        .post(&url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("cmd=AT")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 415, "a cross-site form cannot post");
    let url = format!("{}{}", e.cap.base, e.cap.m("/sms"));
    let r = e.cap.http.post(&url).header("Content-Type", "text/plain").body(r#"{"to":"1","text":"x"}"#).send().await.unwrap();
    assert_eq!(r.status(), 415);
}

#[tokio::test]
async fn events_start_with_modules_then_state() {
    let e = Env::new().await;
    let mut ev = e.cap.events().await;
    let (t, v) = ev.next(5).await;
    assert_eq!(t, "modules");
    assert_eq!(list(&v["modules"]["modules"])[0]["id"], json!(e.cap.id));
    assert!(v["time"].is_string());
    let (t, v) = ev.next(5).await;
    assert_eq!(t, "state");
    assert_eq!(v["module"], json!(e.cap.id));
    assert_eq!(v["state"]["identity"]["imei"], json!("860000000000001"));
}

#[tokio::test]
async fn unsolicited_lines_are_events() {
    let e = Env::new().await;
    let mut ev = e.cap.events().await;
    e.fake.post("/inject", json!({"line": "+QIND: \"FOTA\",\"START\""})).await;
    let v = ev.wait("urc", 5, |v| v["line"].as_str().unwrap_or("").starts_with("+QIND:")).await;
    assert_eq!(v["module"], json!(e.cap.id));
}

#[tokio::test]
async fn state_follows_the_module() {
    let e = Env::new().await;
    e.fake.post("/set", json!({"cmd": "AT+CSQ", "lines": ["+CSQ: 10,99", "OK"]})).await;
    let mut ev = e.cap.events().await;
    // A refresh happens at the poll interval (5 s by default) or after a command.
    let _ = e.cap.post(&e.cap.m("/at"), json!({"cmd": "ATI"})).await;
    let v = ev.wait("state", 12, |v| v["state"]["signal"]["rssi_dbm"] == json!(-93)).await;
    assert_eq!(v["module"], json!(e.cap.id));
}
