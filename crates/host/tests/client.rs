//! Reading a capability's event stream (the app passing on the events of a
//! capability inside a module).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answers one request with an event stream: `parts` written one by one
/// (a short pause between them, so they arrive as separate chunks), then
/// silence with the connection left open.
async fn server(parts: Vec<Vec<u8>>) -> String {
    let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/v1/events", ln.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut s, _) = ln.accept().await.unwrap();
        let mut req = [0u8; 1024];
        let _ = s.read(&mut req).await;
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n").await.unwrap();
        for p in parts {
            s.write_all(format!("{:x}\r\n", p.len()).as_bytes()).await.unwrap();
            s.write_all(&p).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
            s.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(60)).await; // open, silent
        drop(s);
    });
    url
}

#[tokio::test]
async fn a_silent_stream_counts_as_broken() {
    let url = server(vec![b"event: state\ndata: {\"n\":1}\n\n".to_vec()]).await;
    let got = Arc::new(Mutex::new(vec![]));
    let g = got.clone();
    let t = Instant::now();
    let r = modemist_host::client::sse(&url, Duration::from_millis(400), move |ty, v| {
        g.lock().unwrap().push((ty.to_string(), v));
        true
    })
    .await;
    assert!(r.is_err(), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(5), "gave up after {:?}", t.elapsed());
    assert_eq!(*got.lock().unwrap(), vec![("state".to_string(), serde_json::json!({"n": 1}))]);
}

#[tokio::test]
async fn a_character_split_between_chunks_stays_whole() {
    let ev = "event: sms\ndata: {\"text\":\"你好，信号\"}\n\n".as_bytes().to_vec();
    let cut = ev.iter().position(|&b| b >= 0x80).unwrap() + 1; // inside 你
    let url = server(vec![ev[..cut].to_vec(), ev[cut..].to_vec()]).await;
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let _ = modemist_host::client::sse(&url, Duration::from_millis(400), move |_, v| {
        g.lock().unwrap().push(v);
        false
    })
    .await;
    assert_eq!(*got.lock().unwrap(), vec![serde_json::json!({"text": "你好，信号"})]);
}
