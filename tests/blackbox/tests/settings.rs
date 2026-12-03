//! Module settings: profile features, radio, APN.

use modemist_blackbox::*;
use serde_json::json;

#[tokio::test]
async fn features_come_from_the_profile() {
    let e = Env::new().await;
    let (s, v) = e.cap.get(&e.cap.m("/features")).await;
    assert_eq!(s, 200);
    assert_eq!(v["profile"]["id"], json!("quectel-rm520n"));
    let fs = list(&v["features"]);
    let names: Vec<&str> = fs.iter().map(|f| f["name"].as_str().unwrap()).collect();
    for want in ["serving_cell", "bands", "network_mode", "ims", "reboot"] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    let bands = fs.iter().find(|f| f["name"] == json!("bands")).unwrap();
    assert_eq!(bands["query"], json!(true));
    assert_eq!(bands["level"], json!("warn"));
    assert!(list(&bands["variants"]).contains(&json!("lte")));
    assert_eq!(bands["params"]["bands"]["Type"].is_null() && bands["params"]["bands"]["type"].is_null(), false);
}

#[tokio::test]
async fn query_a_feature() {
    let e = Env::new().await;
    let (s, v) = e.cap.get(&e.cap.m("/features/serving_cell")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["feature"], json!("serving_cell"));
    assert!(!list(&v["records"]).is_empty(), "{v}");

    let (s, v) = e.cap.get(&e.cap.m("/features/network_mode")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(list(&v["records"])[0]["mode"], json!("AUTO"));

    let (s, _) = e.cap.get(&e.cap.m("/features/no_such_thing")).await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn change_a_setting() {
    let e = Env::new().await;
    let (s, v) = e.cap.post(&e.cap.m("/features/network_mode"), json!({"params": {"mode": "LTE"}})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(list(&v["commands"]), vec![json!(r#"AT+QNWPREFCFG="mode_pref",LTE"#)]);
    assert!(e.fake.log().await.contains(&r#"AT+QNWPREFCFG="MODE_PREF",LTE"#.to_string()));

    let (s, _) = e.cap.post(&e.cap.m("/features/network_mode"), json!({"params": {"mode": "6G"}})).await;
    assert_eq!(s, 400, "not an allowed value");
}

#[tokio::test]
async fn risky_settings_need_force() {
    let e = Env::new().await;
    let body = json!({"variant": "lte", "params": {"bands": [1, 3]}});
    let (s, v) = e.cap.post(&e.cap.m("/features/bands"), body.clone()).await;
    assert_eq!(s, 409, "{v}");
    assert!(!e.fake.log().await.iter().any(|c| c.starts_with(r#"AT+QNWPREFCFG="LTE_BAND","#)));
    let mut forced = body;
    forced["force"] = json!(true);
    let (s, v) = e.cap.post(&e.cap.m("/features/bands"), forced).await;
    assert_eq!(s, 200, "{v}");
    assert!(e.fake.log().await.contains(&r#"AT+QNWPREFCFG="LTE_BAND",1:3"#.to_string()));
}

#[tokio::test]
async fn radio_off_and_on() {
    let e = Env::new().await;
    let (s, v) = e.cap.post(&e.cap.m("/radio"), json!({"on": false})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["radio"], json!(4));
    let st = e.cap.wait_for(&e.cap.m("/state"), 10, |v| v["radio"] == json!(4)).await;
    assert_eq!(st["radio_off_by_user"], json!(true));

    let (s, v) = e.cap.post(&e.cap.m("/radio"), json!({"on": true})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["radio"], json!(1));
    e.cap.wait_for(&e.cap.m("/state"), 10, |v| v["radio"] == json!(1)).await;

    let (s, _) = e.cap.post(&e.cap.m("/radio"), json!({})).await;
    assert_eq!(s, 400);
}

#[tokio::test]
async fn apn_read_and_write() {
    let e = Env::new().await;
    let (s, v) = e.cap.get(&e.cap.m("/apn")).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["cid"], json!(1));
    assert_eq!(v["apn"], json!("cmnet"));
    assert_eq!(v["type"], json!("IPV4V6"));
    assert!(list(&v["contexts"]).len() >= 2);

    let (s, v) = e
        .cap
        .post(&e.cap.m("/apn"), json!({"apn": "cmiot", "auth": "pap", "username": "u1", "password": "p1"}))
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["apn"], json!("cmiot"));
    assert_eq!(v["restart_needed"], json!(true));
    assert_eq!(v["username"], json!("u1"));
    assert!(e.fake.log().await.iter().any(|c| c.starts_with(r#"AT+CGDCONT=1,"IPV4V6","CMIOT""#)));
    let auth = e.fake.get("/auth?cid=1").await;
    assert!(auth["auth"].as_str().unwrap().contains("u1"), "{auth}");

    let (s, _) = e.cap.post(&e.cap.m("/apn"), json!({"cid": 2, "apn": "x"})).await;
    assert_eq!(s, 400, "the IMS context is not for data");
    let (s, _) = e.cap.post(&e.cap.m("/apn"), json!({"apn": "bad apn!"})).await;
    assert_eq!(s, 400);
}
