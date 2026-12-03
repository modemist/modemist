//! A second str0m peer plays the page: it sends a level as PCMU and listens
//! for what comes back.

use super::*;
use crate::{BoxFuture, Loopback, Source, ulaw_decode};
use std::sync::atomic::{AtomicBool, Ordering};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::media::Direction;

const WAIT: Duration = Duration::from_secs(10);

/// The page's side before the answer.
struct Page {
    rtc: Rtc,
    sock: UdpSocket,
    mid: Mid,
    offer: String,
    pending: SdpPendingOffer,
}

async fn page_with(cfg: RtcConfig) -> Page {
    let mut rtc = cfg.build(Instant::now());
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    rtc.add_local_candidate(Candidate::host(sock.local_addr().unwrap(), "udp").unwrap());
    let mut api = rtc.sdp_api();
    let mid = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let (offer, pending) = api.apply().unwrap();
    Page { rtc, sock, mid, offer: offer.to_sdp_string(), pending }
}

async fn page() -> Page {
    page_with(RtcConfig::new().clear_codecs().enable_opus(true, false).enable_pcmu(true, false)).await
}

/// What the page hears: the loudest sample of each packet, and whether its
/// connection still lives.
struct Heard {
    levels: mpsc::UnboundedReceiver<i16>,
    task: JoinHandle<()>,
    hang_up: Arc<Notify>,
}

impl Page {
    /// Takes the answer and talks: `level` as PCMU every 20 ms.
    fn start(self, answer: &str, level: i16) -> Heard {
        let Page { mut rtc, sock, mid, pending, .. } = self;
        let answer = SdpAnswer::from_sdp_string(answer).unwrap();
        rtc.sdp_api().accept_answer(pending, answer).unwrap();
        let (tx, levels) = mpsc::unbounded_channel();
        let hang_up = Arc::new(Notify::new());
        let bye = hang_up.clone();
        let task = tokio::spawn(async move {
            let local = sock.local_addr().unwrap();
            let mut data = Vec::new();
            encode_ulaw(&mut data, &[level; FRAME_SAMPLES]);
            let mut next_send = Instant::now();
            let mut ts = 0u64;
            let mut buf = vec![0u8; 2000];
            loop {
                let timeout = loop {
                    match rtc.poll_output() {
                        Ok(Output::Timeout(t)) => break t,
                        Ok(Output::Transmit(t)) => {
                            let _ = sock.send_to(&t.contents, t.destination).await;
                        }
                        Ok(Output::Event(Event::MediaData(d))) => {
                            let loudest = d.data.iter().map(|&b| ulaw_decode(b)).max_by_key(|s| s.unsigned_abs());
                            let _ = tx.send(loudest.unwrap_or(0));
                        }
                        Ok(Output::Event(_)) => {}
                        Err(_) => return,
                    }
                };
                if !rtc.is_alive() {
                    return;
                }
                let now = Instant::now();
                if rtc.is_connected() && now >= next_send {
                    if let Some(w) = rtc.writer(mid) {
                        let pt = w.payload_params().find(|p| p.spec().codec == Codec::PCMU).map(|p| p.pt());
                        if let Some(pt) = pt {
                            let _ = w.write(pt, now, MediaTime::new(ts, Frequency::EIGHT_KHZ), data.clone());
                            ts += FRAME_SAMPLES as u64;
                        }
                    }
                    next_send = now + Duration::from_millis(20);
                    continue;
                }
                let wake = if rtc.is_connected() { timeout.min(next_send) } else { timeout };
                tokio::select! {
                    _ = bye.notified() => {
                        let _ = rtc.close();
                    }
                    r = sock.recv_from(&mut buf) => {
                        let Ok((n, source)) = r else { continue };
                        let Ok(contents) = buf[..n].try_into() else { continue };
                        let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: local, contents });
                        if rtc.handle_input(input).is_err() {
                            return;
                        }
                    }
                    _ = tokio::time::sleep_until(wake.into()) => {
                        if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Heard { levels, task, hang_up }
    }
}

impl Heard {
    /// Waits until the page hears something `test` likes.
    async fn until(&mut self, test: impl Fn(i16) -> bool) -> bool {
        tokio::time::timeout(WAIT, async {
            while let Some(v) = self.levels.recv().await {
                if test(v) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }
}

/// An endpoint that records what it gets and says `level`.
struct Probe {
    level: i16,
    got: mpsc::UnboundedSender<Frame>,
    closed: Arc<AtomicBool>,
}

impl Endpoint for Probe {
    fn read_frame<'a>(&'a self, buf: &'a mut Frame) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if self.closed.load(Ordering::SeqCst) {
                return Err(Error::Closed);
            }
            buf.fill(self.level);
            Ok(())
        })
    }
    fn write_frame(&self, frame: &Frame) {
        let _ = self.got.send(*frame);
    }
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

fn probe(level: i16) -> (Box<dyn Endpoint>, mpsc::UnboundedReceiver<Frame>, Arc<AtomicBool>) {
    let (got, rx) = mpsc::unbounded_channel();
    let closed = Arc::new(AtomicBool::new(false));
    (Box::new(Probe { level, got, closed: closed.clone() }), rx, closed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_loopback() {
    let api = Api::new(Options::default()).unwrap();
    let page = page().await;
    let (s, answer) = api.answer(&page.offer).await.unwrap();
    let mut heard = page.start(&answer, 8000);
    let ep = Loopback { delay: Duration::from_millis(40), beep: false }.open().await.unwrap();
    s.attach(ep, "loopback (test)");
    // our own voice comes back
    assert!(heard.until(|v| v > 6000).await, "never heard the loopback; stats {:?}", s.stats());
    let st = s.stats();
    assert!(st.up > 0 && st.down > 0 && st.attached && st.state == "connected", "stats {st:?}");
    assert_eq!(st.source, "loopback (test)");

    s.close();
    tokio::time::timeout(Duration::from_secs(2), s.closed()).await.expect("session did not end");
    let st = s.stats();
    assert!(!st.attached && st.state == "closed", "stats after close {st:?}");
    // the page was told (DTLS close_notify) and stops
    tokio::time::timeout(Duration::from_secs(5), heard.task).await.expect("the page did not notice the close").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_way_and_detach() {
    let api = Api::new(Options::default()).unwrap();
    let page = page().await;
    let (s, answer) = api.answer(&page.offer).await.unwrap();
    let mut heard = page.start(&answer, 8000);
    let (ep, mut got, closed) = probe(-5000);
    s.attach(ep, "probe");

    // page -> module
    let f = tokio::time::timeout(WAIT, got.recv()).await.expect("nothing reached the endpoint").unwrap();
    assert!(f.iter().all(|&v| (7000..9000).contains(&v)), "endpoint got {:?}", &f[..4]);
    // module -> page
    assert!(heard.until(|v| (-6000..-4000).contains(&v)).await, "the page never heard the endpoint");

    // a second endpoint replaces the first, which is closed
    let (ep2, mut got2, closed2) = probe(3000);
    s.attach(ep2, "probe 2");
    assert!(closed.load(Ordering::SeqCst), "replaced endpoint not closed");
    assert!(heard.until(|v| (2000..4000).contains(&v)).await, "the page never heard the second endpoint");
    assert!(tokio::time::timeout(WAIT, got2.recv()).await.unwrap().is_some());
    assert_eq!(s.stats().source, "probe 2");

    s.detach();
    assert!(closed2.load(Ordering::SeqCst), "detached endpoint not closed");
    let st = s.stats();
    assert!(!st.attached && st.source.is_empty(), "{st:?}");
    let (up, down) = (st.up, st.down);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let st = s.stats();
    assert_eq!((st.up, st.state.as_str()), (up, "connected"), "frames counted while detached");
    assert!(st.down <= down + 1, "frames sent while detached: {} -> {}", down, st.down);

    // dropping the session closes it; attaching then closes the endpoint
    let done = s.closed();
    s.close();
    let (ep3, _, closed3) = probe(0);
    s.attach(ep3, "late");
    assert!(closed3.load(Ordering::SeqCst) && s.is_closed() && !s.stats().attached);
    drop(s);
    tokio::time::timeout(Duration::from_secs(2), done).await.expect("session did not end");
}

#[tokio::test]
async fn page_hanging_up_ends_the_session() {
    let api = Api::new(Options::default()).unwrap();
    let page = page().await;
    let (s, answer) = api.answer(&page.offer).await.unwrap();
    let mut heard = page.start(&answer, 100);
    let (ep, mut got, closed) = probe(-5000);
    s.attach(ep, "probe");
    assert!(heard.until(|v| v < -4000).await, "not connected; {:?}", s.stats());
    assert!(got.recv().await.is_some());
    heard.hang_up.notify_one(); // the page closes its connection
    tokio::time::timeout(Duration::from_secs(5), s.closed()).await.expect("session did not end");
    assert!(s.is_closed() && closed.load(Ordering::SeqCst), "endpoint not closed");
    assert_eq!(s.stats().state, "closed");
}

#[tokio::test]
async fn refuses_offers_without_pcmu() {
    let api = Api::new(Options::default()).unwrap();
    for bad in ["v=0\r\n", ""] {
        let err = api.answer(bad).await.err().expect("accepted nonsense");
        assert!(err.is_bad_offer(), "{err}");
    }
    let opus_only = page_with(RtcConfig::new().clear_codecs().enable_opus(true, false)).await;
    let err = api.answer(&opus_only.offer).await.err().expect("accepted an offer without PCMU");
    assert!(err.is_bad_offer() && err.to_string().contains("PCMU"), "{err}");
    let huge = format!("{}{}", page().await.offer, "a=x\r\n".repeat(20_000));
    assert!(api.answer(&huge).await.err().unwrap().is_bad_offer());
}

#[tokio::test]
async fn answer_uses_only_given_addresses() {
    let api = Api::new(Options { ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)] }).unwrap();
    let page = page().await;
    let (_s, answer) = api.answer(&page.offer).await.unwrap();
    let cands: Vec<&str> = answer.lines().filter(|l| l.starts_with("a=candidate:")).collect();
    assert!(!cands.is_empty(), "no candidate:\n{answer}");
    for c in cands {
        assert!(c.contains(" 127.0.0.1 "), "candidate outside the allowed address: {c}");
    }
    assert!(answer.contains("PCMU/8000"), "{answer}");
    assert!(!answer.to_ascii_lowercase().contains("opus"), "answered a codec we do not carry:\n{answer}");
    assert!(Api::new(Options { ips: vec![IpAddr::V4(Ipv4Addr::UNSPECIFIED)] }).is_err());
}

#[tokio::test]
async fn takes_offers_with_mdns_candidates() {
    // Safari and Chrome hide their address behind a .local name until the
    // page has the microphone; the page then reaches us and we learn it
    let page = page().await;
    let offer = page.offer.replacen(
        "a=candidate:",
        "a=candidate:1 1 udp 2122260223 4b3c2a19-0f5e-4c0e-a1b2-c3d4e5f60718.local 54321 typ host generation 0\r\na=candidate:",
        1,
    );
    assert!(offer.contains(".local"));
    let api = Api::new(Options::default()).unwrap();
    api.answer(&offer).await.expect("refused an offer with an mDNS candidate");
}

#[test]
fn pcmu_in_sdp() {
    let sdp = |m: &str, maps: &str| format!("v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm={m}\r\n{maps}");
    assert!(pcmu_audio(&sdp("audio 9 UDP/TLS/RTP/SAVPF 111 0", "a=rtpmap:111 opus/48000/2\r\n")));
    assert!(pcmu_audio(&sdp("audio 9 UDP/TLS/RTP/SAVPF 111 96", "a=rtpmap:96 pcmu/8000\r\n")));
    assert!(!pcmu_audio(&sdp("audio 9 UDP/TLS/RTP/SAVPF 111", "a=rtpmap:111 opus/48000/2\r\n")));
    assert!(!pcmu_audio(&sdp("audio 0 UDP/TLS/RTP/SAVPF 0", "")), "rejected section");
    assert!(!pcmu_audio(&sdp("video 9 UDP/TLS/RTP/SAVPF 0", "")));
    assert!(!pcmu_audio(&sdp("audio 9 UDP/TLS/RTP/SAVPF 0", "a=rtpmap:0 opus/48000/2\r\n")), "0 remapped");
}

#[test]
fn stats_json() {
    let st = Stats { state: "connected".into(), attached: true, down: 3, up: 4, source: String::new() };
    assert_eq!(
        serde_json::to_value(&st).unwrap(),
        serde_json::json!({"state": "connected", "attached": true, "frames_down": 3, "frames_up": 4})
    );
    let st = Stats { source: "loopback (test)".into(), ..st };
    let v = serde_json::to_value(&st).unwrap();
    assert_eq!(v["source"], "loopback (test)");
    assert_eq!(serde_json::from_value::<Stats>(v).unwrap(), st);
}
