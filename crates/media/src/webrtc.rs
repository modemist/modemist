//! The page's WebRTC connection (str0m, sans-IO, driven here on tokio).
//!
//! PCMU 8 kHz only; host candidates on the given addresses only (no STUN,
//! no TURN); the answer carries all candidates (no trickle). On a computer
//! the address is loopback (the page is served on 127.0.0.1); inside a
//! module it is the module's USB network address, where the iPad or
//! computer it is plugged into reaches it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::{Endpoint, Error, FRAME_SAMPLES, Frame, decode_ulaw, encode_ulaw};

/// Largest offer accepted.
const MAX_OFFER: usize = 64 << 10;
/// Without ICE + DTLS up by then, the connection has failed.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Disconnected this long (no consent from the page): failed.
const DISCONNECTED_TIMEOUT: Duration = Duration::from_secs(20);
/// How often the loop looks at its own timers at the latest.
const TICK: Duration = Duration::from_millis(500);
/// Larger RTP payloads are ignored (G.711: 8 bytes per ms).
const MAX_PAYLOAD: usize = 1600;

/// Where WebRTC may use addresses.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Addresses for host candidates; none: 127.0.0.1 only.
    pub ips: Vec<IpAddr>,
}

/// Builds the page's connections (the same for every module).
#[derive(Clone, Debug)]
pub struct Api {
    ips: Vec<IpAddr>,
}

/// Counts frames each way. JSON as in the Go backend:
/// `{"state", "attached", "frames_down", "frames_up", "source"?}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    /// The connection state, named as in browsers: `new`, `connecting`,
    /// `connected`, `disconnected`, `failed`, `closed`.
    pub state: String,
    /// A call's sound is connected.
    pub attached: bool,
    /// module -> page
    #[serde(rename = "frames_down")]
    pub down: u64,
    /// page -> module
    #[serde(rename = "frames_up")]
    pub up: u64,
    /// The source's name while attached.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

impl Api {
    pub fn new(opts: Options) -> Result<Api, Error> {
        let ips = if opts.ips.is_empty() { vec![IpAddr::V4(Ipv4Addr::LOCALHOST)] } else { opts.ips };
        if let Some(ip) = ips.iter().find(|ip| ip.is_unspecified() || ip.is_multicast()) {
            return Err(Error::Rtc(format!("{ip} cannot be a WebRTC address")));
        }
        Ok(Api { ips })
    }

    /// Takes the page's SDP offer and returns the session and its answer.
    /// The offer must carry an audio section offering PCMU; otherwise the
    /// error is [`Error::BadOffer`]. Must be called inside a tokio runtime;
    /// the session runs there until it is closed or the page goes away.
    pub async fn answer(&self, offer: &str) -> Result<(Session, String), Error> {
        if offer.len() > MAX_OFFER || !offer.contains("m=audio") {
            return Err(Error::BadOffer("no audio section".into()));
        }
        if !pcmu_audio(offer) {
            return Err(Error::BadOffer("the audio section does not offer PCMU (G.711 μ-law, 8 kHz)".into()));
        }
        let parsed = SdpOffer::from_sdp_string(offer).map_err(|e| Error::BadOffer(e.to_string()))?;

        let mut rtc = RtcConfig::new().clear_codecs().enable_pcmu(true, false).build(Instant::now());
        let mut socks = Vec::with_capacity(self.ips.len());
        for ip in &self.ips {
            let s = UdpSocket::bind(SocketAddr::new(*ip, 0)).await?;
            let local = s.local_addr()?;
            let c = Candidate::host(local, "udp").map_err(|e| Error::Rtc(e.to_string()))?;
            rtc.add_local_candidate(c);
            socks.push((Arc::new(s), local));
        }
        let answer = rtc.sdp_api().accept_offer(parsed).map_err(|e| Error::BadOffer(e.to_string()))?.to_sdp_string();
        if !pcmu_audio(&answer) {
            return Err(Error::BadOffer("no audio in common".into()));
        }

        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner { stats: Stats { state: "new".into(), ..Stats::default() }, ..Inner::default() }),
            stop: Notify::new(),
        });
        let (down_tx, down_rx) = mpsc::channel(8);
        let (done_tx, done_rx) = watch::channel(false);
        tokio::spawn(run(rtc, socks, shared.clone(), down_rx, done_tx));
        let session = Session { shared, down: down_tx, done: done_rx, rt: tokio::runtime::Handle::current() };
        Ok((session, answer))
    }
}

/// Whether an SDP has an audio section (port not 0) that carries PCMU:
/// static payload type 0, or any type mapped to `PCMU/8000`.
fn pcmu_audio(sdp: &str) -> bool {
    let mut found = false;
    for section in sdp.split("\nm=").skip(1) {
        let mut lines = section.lines();
        let mline: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
        if mline.len() < 4 || mline[0] != "audio" || mline[1] == "0" {
            continue;
        }
        let pts = &mline[3..];
        let mut mapped = Vec::new();
        for l in lines {
            let Some(rest) = l.trim_end().strip_prefix("a=rtpmap:") else { continue };
            let Some((pt, codec)) = rest.split_once(' ') else { continue };
            mapped.push(pt);
            if pts.contains(&pt) && codec.to_ascii_uppercase().starts_with("PCMU/8000") {
                found = true;
            }
        }
        if pts.contains(&"0") && !mapped.contains(&"0") {
            found = true;
        }
    }
    found
}

/// The page's connection for one module. A module's [`Endpoint`] is
/// attached while a call is answered; otherwise nothing flows. Dropping the
/// session closes it.
pub struct Session {
    shared: Arc<Shared>,
    down: mpsc::Sender<Vec<u8>>,
    done: watch::Receiver<bool>,
    rt: tokio::runtime::Handle,
}

struct Shared {
    inner: Mutex<Inner>,
    stop: Notify,
}

#[derive(Default)]
struct Inner {
    stats: Stats,
    closed: bool,
    ep: Option<Attached>,
}

struct Attached {
    ep: Arc<dyn Endpoint>,
    pump: JoinHandle<()>,
}

impl Attached {
    fn stop(self) {
        self.pump.abort();
        self.ep.close();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks the session closed and stops its endpoint.
    fn shut(&self) {
        let old = {
            let mut g = self.lock();
            g.closed = true;
            g.stats.attached = false;
            g.stats.source.clear();
            g.ep.take()
        };
        if let Some(a) = old {
            a.stop();
        }
    }

    fn set_state(&self, s: &str) {
        let mut g = self.lock();
        if g.stats.state != s {
            g.stats.state = s.to_string();
        }
    }
}

impl Session {
    /// Connects a call's endpoint (replacing one already attached; that one
    /// is closed). On a closed session the endpoint is closed at once.
    pub fn attach(&self, ep: Box<dyn Endpoint>, source: impl Into<String>) {
        let ep: Arc<dyn Endpoint> = Arc::from(ep);
        let old = {
            let mut g = self.shared.lock();
            if g.closed {
                drop(g);
                ep.close();
                return;
            }
            let pump = self.rt.spawn(downlink(ep.clone(), self.down.clone()));
            g.stats.attached = true;
            g.stats.source = source.into();
            g.ep.replace(Attached { ep, pump })
        };
        if let Some(a) = old {
            a.stop();
        }
    }

    /// Disconnects the call's endpoint and closes it.
    pub fn detach(&self) {
        let old = {
            let mut g = self.shared.lock();
            g.stats.attached = false;
            g.stats.source.clear();
            g.ep.take()
        };
        if let Some(a) = old {
            a.stop();
        }
    }

    /// The counters and the connection state.
    pub fn stats(&self) -> Stats {
        self.shared.lock().stats.clone()
    }

    /// Whether the session was closed (by [`Session::close`], the page, or
    /// a failed connection).
    pub fn is_closed(&self) -> bool {
        self.shared.lock().closed
    }

    /// Resolves when the session has ended and its sockets are closed;
    /// does not hold on to the session.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut done = self.done.clone();
        async move {
            let _ = done.wait_for(|d| *d).await;
        }
    }

    /// Ends the session: detaches the endpoint, tells the page (DTLS
    /// close_notify) and closes the sockets. Does not wait; see
    /// [`Session::closed`].
    pub fn close(&self) {
        self.shared.shut();
        self.shared.stop.notify_one();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

/// Reads the endpoint (it sets the pace) and hands encoded frames to the
/// session's loop.
async fn downlink(ep: Arc<dyn Endpoint>, tx: mpsc::Sender<Vec<u8>>) {
    let mut buf: Frame = [0; FRAME_SAMPLES];
    loop {
        if ep.read_frame(&mut buf).await.is_err() {
            return;
        }
        let mut data = Vec::with_capacity(FRAME_SAMPLES);
        encode_ulaw(&mut data, &buf);
        if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(data) {
            return;
        }
    }
}

type Packet = (Vec<u8>, SocketAddr, SocketAddr); // contents, from, to (ours)

async fn recv_loop(sock: Arc<UdpSocket>, local: SocketAddr, tx: mpsc::Sender<Packet>) {
    let mut buf = vec![0u8; 2000];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, from)) => {
                if tx.send((buf[..n].to_vec(), from, local)).await.is_err() {
                    return;
                }
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

fn transmit(socks: &[(Arc<UdpSocket>, SocketAddr)], t: &Transmit) {
    if let Some((s, _)) = socks.iter().find(|(_, local)| *local == t.source) {
        let _ = s.try_send_to(&t.contents, t.destination); // UDP: a full buffer drops
    }
}

/// The connection's loop: network, timers, our voice going out, the page's
/// voice coming in. Ends when closed, when the page closes, or when the
/// connection fails.
async fn run(
    mut rtc: Rtc,
    socks: Vec<(Arc<UdpSocket>, SocketAddr)>,
    shared: Arc<Shared>,
    mut down_rx: mpsc::Receiver<Vec<u8>>,
    done: watch::Sender<bool>,
) {
    let (net_tx, mut net_rx) = mpsc::channel::<Packet>(64);
    let readers: Vec<JoinHandle<()>> =
        socks.iter().map(|(s, local)| tokio::spawn(recv_loop(s.clone(), *local, net_tx.clone()))).collect();
    drop(net_tx);

    let start = Instant::now();
    let mut audio: Option<Mid> = None;
    let mut dtls_up = false;
    let mut disconnected_at: Option<Instant> = None;
    let mut rtp_time: u64 = 0; // samples
    let mut pcm: Vec<i16> = Vec::new();
    let mut pending: Vec<i16> = Vec::new();

    let failed = 'run: loop {
        // everything str0m has to say, until it wants to wait
        let timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(t)) => transmit(&socks, &t),
                Ok(Output::Event(ev)) => match ev {
                    Event::IceConnectionStateChange(st) => match st {
                        IceConnectionState::Checking if !dtls_up => shared.set_state("connecting"),
                        IceConnectionState::Connected | IceConnectionState::Completed => {
                            disconnected_at = None;
                            shared.set_state(if dtls_up { "connected" } else { "connecting" });
                        }
                        IceConnectionState::Disconnected => {
                            disconnected_at.get_or_insert_with(Instant::now);
                            shared.set_state("disconnected");
                        }
                        _ => {}
                    },
                    Event::Connected => {
                        dtls_up = true;
                        shared.set_state("connected");
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Audio && audio.is_none() => audio = Some(m.mid),
                    Event::MediaData(d) => {
                        if Some(d.mid) != audio || d.params.spec().codec != Codec::PCMU || d.data.len() > MAX_PAYLOAD {
                            continue;
                        }
                        decode_ulaw(&mut pcm, &d.data);
                        pending.extend_from_slice(&pcm);
                        let (frames, rest) = pending.as_chunks::<FRAME_SAMPLES>();
                        for f in frames {
                            let ep = {
                                let mut g = shared.lock();
                                let ep = g.ep.as_ref().map(|a| a.ep.clone());
                                if ep.is_some() {
                                    g.stats.up += 1;
                                }
                                ep
                            };
                            if let Some(ep) = ep {
                                ep.write_frame(f);
                            }
                        }
                        let rest = rest.len();
                        pending.drain(..pending.len() - rest);
                    }
                    Event::Closed => break 'run false, // the page hung up
                    _ => {}
                },
                Err(_) => break 'run true,
            }
        };
        if !rtc.is_alive() {
            break false;
        }
        let now = Instant::now();
        if (!dtls_up && now.duration_since(start) > CONNECT_TIMEOUT)
            || disconnected_at.is_some_and(|t| now.duration_since(t) > DISCONNECTED_TIMEOUT)
        {
            break true;
        }
        let wake = timeout.min(now + TICK);

        tokio::select! {
            _ = shared.stop.notified() => break false,
            p = net_rx.recv() => {
                let Some((data, source, destination)) = p else { break true };
                let Ok(contents) = data.as_slice().try_into() else { continue };
                let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination, contents });
                if rtc.handle_input(input).is_err() {
                    break true;
                }
            }
            Some(data) = down_rx.recv() => {
                let Some(mid) = audio.filter(|_| rtc.is_connected()) else { continue };
                // RTP time follows the frames sent, caught up after a pause
                let now = Instant::now();
                let elapsed = (now.duration_since(start).as_micros() * 8 / 1000) as u64;
                if rtp_time + 5 * FRAME_SAMPLES as u64 <= elapsed {
                    rtp_time = elapsed - elapsed % FRAME_SAMPLES as u64;
                }
                let Some(w) = rtc.writer(mid) else { continue };
                let Some(pt) = w.payload_params().find(|p| p.spec().codec == Codec::PCMU).map(|p| p.pt()) else { continue };
                if w.write(pt, now, MediaTime::new(rtp_time, Frequency::EIGHT_KHZ), data).is_ok() {
                    rtp_time += FRAME_SAMPLES as u64;
                    shared.lock().stats.down += 1;
                }
            }
            _ = tokio::time::sleep_until(wake.into()) => {
                if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                    break true;
                }
            }
        }
    };

    // tell the page (RTCP BYE, DTLS close_notify), as far as it goes out at once
    if rtc.is_alive() && rtc.close().is_ok() {
        for _ in 0..64 {
            match rtc.poll_output() {
                Ok(Output::Transmit(t)) => transmit(&socks, &t),
                Ok(Output::Event(_)) => {}
                Ok(Output::Timeout(_)) | Err(_) => break,
            }
            if !rtc.is_alive() {
                break;
            }
        }
    }
    for r in readers {
        r.abort();
    }
    shared.shut();
    shared.set_state(if failed { "failed" } else { "closed" });
    drop(socks);
    let _ = done.send(true);
}

#[cfg(test)]
mod tests;
