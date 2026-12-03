//! SMS: receive, join long messages, read marks, delete, send, archive.

use modemist_blackbox::*;
use serde_json::{Value, json};

const LONG_ZH: &str = "尊敬的客户，您本月套餐内通用流量已使用 80%。尊敬的客户，您本月套餐内通用流量已使用 80%。尊敬的客户，您本月套餐内通用流量已使用 80%。";

fn messages(v: &Value) -> Vec<Value> {
    list(&v["messages"])
}

fn find<'a>(msgs: &'a [Value], text: &str) -> Option<&'a Value> {
    msgs.iter().find(|m| m["text"] == json!(text))
}

#[tokio::test]
async fn box_has_storage_and_sim() {
    let e = Env::new().await;
    let (s, v) = e.cap.get(&e.cap.m("/sms")).await;
    assert_eq!(s, 200);
    assert_eq!(v["sim"], json!("iccid:89860012345678901234"));
    assert_eq!(v["storage"]["name"], json!("ME"));
    assert_eq!(v["storage"]["total"], json!(50));
    assert!(messages(&v).is_empty());
    assert!(v["updated_at"].is_string());
}

#[tokio::test]
async fn a_new_message_arrives() {
    let e = Env::new().await;
    let mut ev = e.cap.events().await;
    e.fake.post("/sms", json!({"from": "+8613800138000", "text": "Your verification code is 482913."})).await;
    let v = ev.wait("sms", 10, |v| !list(&v["sms"]["messages"]).is_empty()).await;
    assert_eq!(v["module"], json!(e.cap.id));
    let (_, b) = e.cap.get(&e.cap.m("/sms")).await;
    let msgs = messages(&b);
    let m = find(&msgs, "Your verification code is 482913.").expect("the message");
    assert_eq!(m["direction"], json!("in"));
    assert_eq!(m["status"], json!("received"));
    assert_eq!(m["peer"], json!("+8613800138000"));
    assert_eq!(m["unread"], json!(true));
    assert_eq!(m["parts"], json!(1));
    assert_eq!(m["have"], json!(1));
    assert!(m["id"].as_str().unwrap().starts_with("m-"));
    assert!(m["time"].is_string());
}

#[tokio::test]
async fn long_chinese_messages_are_joined() {
    let e = Env::new().await;
    e.fake.post("/sms", json!({"from": "10086", "text": LONG_ZH})).await;
    let b = e.cap.wait_for(&e.cap.m("/sms"), 10, |v| find(&messages(v), LONG_ZH).is_some()).await;
    let msgs = messages(&b);
    assert_eq!(msgs.len(), 1, "one joined message: {b:#}");
    let m = &msgs[0];
    assert_eq!(m["peer"], json!("10086"));
    assert!(m["parts"].as_i64().unwrap() >= 2);
    assert_eq!(m["parts"], m["have"]);
}

#[tokio::test]
async fn read_mark_and_delete() {
    let e = Env::new().await;
    e.fake.post("/sms", json!({"from": "10086", "text": "hello"})).await;
    let b = e.cap.wait_for(&e.cap.m("/sms"), 10, |v| find(&messages(v), "hello").is_some()).await;
    let id = find(&messages(&b), "hello").unwrap()["id"].as_str().unwrap().to_string();

    let (s, v) = e.cap.post(&e.cap.m(&format!("/sms/{id}/read")), json!({})).await;
    assert_eq!(s, 200, "{v}");
    let (_, b) = e.cap.get(&e.cap.m("/sms")).await;
    assert_ne!(find(&messages(&b), "hello").unwrap()["unread"], json!(true));

    let (s, v) = e.cap.delete(&e.cap.m(&format!("/sms/{id}"))).await;
    assert_eq!(s, 200, "{v}");
    // The Go backend updates its list a moment later; the Rust one at once.
    e.cap.wait_for(&e.cap.m("/sms"), 5, |v| find(&messages(v), "hello").is_none()).await;
    assert!(e.fake.stored().await.is_empty(), "gone from the module too");
    assert!(e.fake.log().await.iter().any(|c| c.starts_with("AT+CMGD=")));

    let (s, _) = e.cap.delete(&e.cap.m(&format!("/sms/{id}"))).await;
    assert_eq!(s, 404);
    let (s, _) = e.cap.post(&e.cap.m("/sms/m-nothing/read"), json!({})).await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn send_short_and_long() {
    let e = Env::new().await;
    let (s, m) = e.cap.post(&e.cap.m("/sms"), json!({"to": "10086", "text": "CXLL"})).await;
    assert_eq!(s, 200, "{m}");
    assert_eq!(m["direction"], json!("out"));
    assert_eq!(m["status"], json!("sent"));
    assert_eq!(m["peer"], json!("10086"));
    assert_eq!(m["text"], json!("CXLL"));
    assert!(m["id"].as_str().unwrap().starts_with("s-"));
    assert_eq!(e.fake.sent().await.len(), 1);

    let (s, m) = e.cap.post(&e.cap.m("/sms"), json!({"to": "10086", "text": LONG_ZH})).await;
    assert_eq!(s, 200, "{m}");
    let parts = m["parts"].as_i64().unwrap();
    assert!(parts >= 2, "{m}");
    assert_eq!(e.fake.sent().await.len() as i64, 1 + parts);
    let (_, b) = e.cap.get(&e.cap.m("/sms")).await;
    assert!(find(&messages(&b), LONG_ZH).is_some(), "sent messages are listed");
}

#[tokio::test]
async fn send_needs_to_and_text() {
    let e = Env::new().await;
    for body in [json!({"to": "", "text": "x"}), json!({"to": "10086", "text": ""}), json!({"text": "x"})] {
        let (s, v) = e.cap.post(&e.cap.m("/sms"), body.clone()).await;
        assert_eq!(s, 400, "{body} -> {v}");
        assert!(v["error"].is_string());
    }
}

#[tokio::test]
async fn archived_messages_leave_the_module_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = Data::Dir(dir.path().to_path_buf());
    let e = Env::with_data(&data).await;
    e.fake.post("/sms", json!({"from": "10086", "text": "keep me"})).await;
    e.cap.wait_for(&e.cap.m("/sms"), 10, |v| find(&messages(v), "keep me").is_some()).await;
    // Once safely archived, the received message is removed from the module.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !e.fake.stored().await.is_empty() {
        assert!(std::time::Instant::now() < deadline, "still in the module");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let (_, b) = e.cap.get(&e.cap.m("/sms")).await;
    let m = find(&messages(&b), "keep me").unwrap().clone();
    assert_eq!(m["in_module"], json!(false));
    assert_eq!(b["auto_clean"], json!(true));

    let Env { fake, cap } = e;
    cap.stop().await;
    let cap = Cap::start(&fake, &data).await;
    let (_, b) = cap.get(&cap.m("/sms")).await;
    let msgs = messages(&b);
    let again = find(&msgs, "keep me").expect("still in the archive after a restart");
    assert_eq!(again["id"], m["id"], "same id");
}

#[tokio::test]
async fn without_an_archive_messages_stay_in_the_module() {
    let e = Env::new().await;
    e.fake.post("/sms", json!({"from": "10086", "text": "stay"})).await;
    e.cap.wait_for(&e.cap.m("/sms"), 10, |v| find(&messages(v), "stay").is_some()).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(e.fake.stored().await.len(), 1);
    let (_, b) = e.cap.get(&e.cap.m("/sms")).await;
    assert_eq!(find(&messages(&b), "stay").unwrap()["in_module"], json!(true));
}
