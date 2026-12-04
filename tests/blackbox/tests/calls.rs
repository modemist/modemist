//! Voice calls: incoming, outgoing, log, DTMF, call sound status.

use modemist_blackbox::*;
use serde_json::{Value, json};

fn log(v: &Value) -> Vec<Value> {
    list(&v["log"])
}

#[tokio::test]
async fn idle_with_an_empty_log() {
    let e = Env::new().await;
    let (s, v) = e.cap.get(&e.cap.m("/calls")).await;
    assert_eq!(s, 200);
    assert_eq!(v["current"]["status"], json!("idle"));
    assert!(log(&v).is_empty());
    assert_eq!(v["sim"], json!("iccid:89860012345678901234"));
    assert_eq!(v["audio"]["state"], json!("unsupported"), "RM520N: data-only, no call sound");
    assert_eq!(v["sound"]["connected"], json!(false));
}

#[tokio::test]
async fn incoming_answer_hang_up() {
    let e = Env::new().await;
    let mut ev = e.cap.events().await;
    e.fake.post("/call", json!({"number": "13800138000"})).await;
    // RING may come before the caller's number (+CLIP / +CLCC).
    let v = ev.wait("call", 10, |v| v["call"]["status"] == json!("incoming") && v["call"]["number"].is_string()).await;
    assert_eq!(v["call"]["number"], json!("13800138000"));
    assert_eq!(v["call"]["direction"], json!("in"));

    let (s, v) = e.cap.post(&e.cap.m("/calls/answer"), json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert!(e.fake.log().await.contains(&"ATA".to_string()));
    e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("active")).await;

    let (s, v) = e.cap.post(&e.cap.m("/calls/dtmf"), json!({"keys": "1#"})).await;
    assert_eq!(s, 200, "{v}");
    assert!(e.fake.log().await.iter().any(|c| c.starts_with("AT+VTS")));

    // hold and take back (AT+CHLD=2 swaps active and held)
    let (s, v) = e.cap.post(&e.cap.m("/calls/hold"), json!({"hold": false})).await;
    assert_eq!(s, 409, "nothing on hold yet: {v}");
    let (s, v) = e.cap.post(&e.cap.m("/calls/hold"), json!({"hold": true})).await;
    assert_eq!(s, 200, "{v}");
    assert!(e.fake.log().await.contains(&"AT+CHLD=2".to_string()));
    e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("held")).await;
    let (s, v) = e.cap.post(&e.cap.m("/calls/dtmf"), json!({"keys": "1"})).await;
    assert_eq!(s, 409, "no keys while held: {v}");
    let (s, v) = e.cap.post(&e.cap.m("/calls/hold"), json!({"hold": false})).await;
    assert_eq!(s, 200, "{v}");
    e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("active")).await;

    let (s, v) = e.cap.post(&e.cap.m("/calls/hangup"), json!({})).await;
    assert_eq!(s, 200, "{v}");
    let v = e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("idle")).await;
    let l = log(&v);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["direction"], json!("in"));
    assert_eq!(l[0]["number"], json!("13800138000"));
    assert_eq!(l[0]["result"], json!("answered"));
    assert!(l[0]["answered_at"].is_string() && l[0]["ended_at"].is_string());
}

#[tokio::test]
async fn missed_call_is_new_until_seen() {
    let e = Env::new().await;
    e.fake.post("/call", json!({"number": "10010"})).await;
    e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("incoming")).await;
    e.fake.post("/hangup", json!({})).await;
    let v = e.cap.wait_for(&e.cap.m("/calls"), 15, |v| v["current"]["status"] == json!("idle") && !log(v).is_empty()).await;
    let l = log(&v);
    assert_eq!(l[0]["result"], json!("missed"));
    assert_eq!(l[0]["new"], json!(true));

    let (s, _) = e.cap.post(&e.cap.m("/calls/seen"), json!({})).await;
    assert_eq!(s, 200);
    let (_, v) = e.cap.get(&e.cap.m("/calls")).await;
    assert_ne!(log(&v)[0]["new"], json!(true));

    let id = log(&v)[0]["id"].as_u64().unwrap();
    let (s, _) = e.cap.delete(&e.cap.m(&format!("/calls/log/{id}"))).await;
    assert_eq!(s, 200);
    let (_, v) = e.cap.get(&e.cap.m("/calls")).await;
    assert!(log(&v).is_empty());
    let (s, _) = e.cap.delete(&e.cap.m(&format!("/calls/log/{id}"))).await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn outgoing_answered_then_far_end_hangs_up() {
    let e = Env::new().await;
    e.fake.post("/auto-answer", json!({"ms": 1500})).await;
    let (s, v) = e.cap.post(&e.cap.m("/calls"), json!({"number": "10086"})).await;
    assert_eq!(s, 200, "{v}");
    assert!(["dialing", "alerting", "active"].contains(&v["call"]["status"].as_str().unwrap()), "{v}");
    assert!(e.fake.log().await.contains(&"ATD10086;".to_string()));
    let (s, _) = e.cap.post(&e.cap.m("/calls"), json!({"number": "10010"})).await;
    assert_eq!(s, 409, "one call at a time");
    e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("active")).await;
    e.fake.post("/hangup", json!({})).await;
    let v = e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("idle")).await;
    let l = log(&v);
    assert_eq!(l[0]["direction"], json!("out"));
    assert_eq!(l[0]["result"], json!("answered"));
}

#[tokio::test]
async fn outgoing_busy() {
    let e = Env::new().await;
    let (s, _) = e.cap.post(&e.cap.m("/calls"), json!({"number": "10086"})).await;
    assert_eq!(s, 200);
    e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] != json!("idle")).await;
    e.fake.post("/busy", json!({})).await;
    let v = e.cap.wait_for(&e.cap.m("/calls"), 10, |v| v["current"]["status"] == json!("idle") && !log(v).is_empty()).await;
    assert_eq!(log(&v)[0]["result"], json!("busy"));
}

#[tokio::test]
async fn nothing_to_answer_or_hang_up() {
    let e = Env::new().await;
    let (s, _) = e.cap.post(&e.cap.m("/calls/answer"), json!({})).await;
    assert_eq!(s, 409);
    let (s, _) = e.cap.post(&e.cap.m("/calls/dtmf"), json!({"keys": "1"})).await;
    assert_eq!(s, 409);
    let (s, _) = e.cap.post(&e.cap.m("/calls"), json!({"number": "1;ATH"})).await;
    assert_eq!(s, 400, "a number is digits, +, *, #");
}

#[tokio::test]
async fn audio_status_and_a_bad_sound_offer() {
    let e = Env::new().await;
    let (s, v) = e.cap.get(&e.cap.m("/calls/audio")).await;
    assert_eq!(s, 200);
    assert_eq!(v["template"], json!("none"));
    assert_eq!(v["state"], json!("unsupported"));
    assert!(v["reason"].is_string());
    let (s, _) = e.cap.post(&e.cap.m("/calls/sound"), json!({"type": "offer", "sdp": "garbage"})).await;
    assert_eq!(s, 400);
    let (s, _) = e.cap.delete(&e.cap.m("/calls/sound")).await;
    assert_eq!(s, 200);
}
