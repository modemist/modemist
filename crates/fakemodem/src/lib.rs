//! A scripted stand-in for a cellular module's AT port, used by tests and by
//! the `modemist-fake` program to develop without hardware (a port of the Go
//! `fakemodem` package).
//!
//! The default answers imitate a Quectel RM520N-GL. They are synthetic: the
//! formats follow the vendor AT manual, the values are made up.
//!
//! The modem is transport-agnostic: [`Modem::serve`] answers commands over
//! any `AsyncRead + AsyncWrite` (a pseudo-terminal master, one half of a
//! `tokio::io::duplex`, a TCP stream…). Unsolicited lines ([`Modem::inject`])
//! go to the client served last. Methods that start timers (calls, restarts)
//! must be called inside a Tokio runtime.
//!
//! [`fakeusb`] puts modems on a fake USB bus for host tests.

pub mod fakeusb;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep};

/// The size of the fake "ME" storage.
const SMS_CAPACITY: usize = 50;
/// How long the modem stays silent after a restart command by default.
const DEFAULT_QUIET: Duration = Duration::from_secs(5);
/// How often an incoming call rings by default.
const DEFAULT_RING_EVERY: Duration = Duration::from_secs(3);
/// Quectel's vendor ID and the RM520N's product ID, which does not change
/// with the USB network mode (profiles/quectel/rm520n.yaml).
pub const QUECTEL_VID: u16 = 0x2C7C;
pub const RM520N_PID: u16 = 0x0801;

const IMS_KEY: &str = r#"AT+QCFG="IMS""#;
const USBNET_KEY: &str = r#"AT+QCFG="USBNET""#;
const MPDN_KEY: &str = r#"AT+QMAP="MPDN_RULE""#;

type Out = mpsc::UnboundedSender<Vec<u8>>;
type Hook = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Debug)]
struct Stored {
    index: u32,
    stat: u8, // 0 unread, 1 read, 2 unsent, 3 sent
    pdu: String,
}

#[derive(Clone, Debug)]
struct FakeCall {
    index: u32,
    incoming: bool,
    state: u8, // +CLCC <stat>
    number: String,
}

struct Client {
    id: u64,
    tx: Out,
}

struct State {
    client: Option<Client>,
    echo: bool,
    answers: HashMap<String, Vec<String>>,
    in_sms_text: bool,
    sms_ref: u32,

    pdu_mode: bool,
    mem1: String,
    store: Vec<Stored>, // the "ME" storage; "SM" is always empty
    next_idx: u32,
    sent: Vec<String>, // PDUs (or text) received with AT+CMGS

    // IMS: whether the SIM has VoLTE, whether the carrier profile turns IMS
    // on by itself (switch 0), and whether IMS registered at boot.
    sim_volte: bool,
    carrier_ims: bool,
    ims_reg: bool,
    on_reboot: Option<Hook>,
    down_until: Option<Instant>, // silent while "rebooting"
    boots: u32,
    log: Vec<String>, // every command received, upper-cased
    quiet: Duration,

    // Data: the USB network mode in effect since boot (usbnet), and the APN
    // the SIM needs ("" = any APN works, as for normal consumer SIMs).
    boot_net: i64,
    apn_required: String,

    // Radio: AT+CFUN=0 / 4 turn it off until AT+CFUN=1 or a restart; while
    // off the module is not registered and has no signal.
    radio_off: bool,
    cfun_off: u8,

    // Login per context, as raw `<prot>,"<user>","<pass>"` (AT+CGAUTH and
    // Quectel AT+QICSGP both land here).
    auth: BTreeMap<String, String>,

    // Calls: the module's call list, how often an incoming call rings, how
    // long the far end takes to answer an outgoing call (0 = never), and a
    // final result for the next ATD instead of OK.
    calls: Vec<FakeCall>,
    ring_every: Duration,
    auto_answer: Duration,
    dial_result: String,

    // Call audio: the USB composition (AT+QCFG="usbcfg", kept across
    // restarts) and AT+QPCMV (forgotten at restart).
    usbcfg: String,
    pcmv: String,

    // USB product ID per usbnet mode, for the fake bus (default RM520N_PID).
    usb_pids: BTreeMap<i64, u16>,

    // Commands that take this long to answer (upper-cased; kept across
    // restarts), like a real module just after it started.
    slow: HashMap<String, Duration>,
}

struct Inner {
    st: Mutex<State>,
    next_client: AtomicU64,
}

/// A fake module. Clones share the same module.
#[derive(Clone)]
pub struct Modem {
    inner: Arc<Inner>,
}

impl Default for Modem {
    fn default() -> Self {
        Modem::new()
    }
}

impl std::fmt::Debug for Modem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Modem")
            .field("boots", &self.boots())
            .finish_non_exhaustive()
    }
}

fn atoi(s: &str) -> i64 {
    s.parse().unwrap_or(0)
}

/// `raw[n..]`, or "" when `n` is not a character boundary of `raw`.
fn tail(raw: &str, n: usize) -> &str {
    raw.get(n..).unwrap_or("")
}

fn reply(tx: &Out, lines: &[&str]) {
    let mut b = Vec::new();
    for l in lines {
        b.extend_from_slice(b"\r\n");
        b.extend_from_slice(l.as_bytes());
        b.extend_from_slice(b"\r\n");
    }
    if !b.is_empty() {
        let _ = tx.send(b);
    }
}

fn reply_owned(tx: &Out, lines: &[String]) {
    let v: Vec<&str> = lines.iter().map(String::as_str).collect();
    reply(tx, &v);
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    s.as_bytes()
        .chunks(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect()
}

/// The `<length>` of +CMGL / +CMGR: octets after the SMSC part.
fn tpdu_len(pdu: &str) -> i64 {
    match hex_decode(pdu) {
        Some(b) if !b.is_empty() => b.len() as i64 - 1 - i64::from(b[0]),
        _ => 0,
    }
}

fn default_answers() -> HashMap<String, Vec<String>> {
    let table: &[(&str, &[&str])] = &[
        ("AT", &["OK"]),
        (
            "ATI",
            &[
                "Quectel",
                "RM520N-GL",
                "Revision: RM520NGLAAR01A08M4G",
                "OK",
            ],
        ),
        ("AT+CGMR", &["RM520NGLAAR01A08M4G", "OK"]),
        ("AT+CGMI", &["Quectel", "OK"]),
        ("AT+CGMM", &["RM520N-GL", "OK"]),
        ("AT+CESQ", &["+CESQ: 99,99,255,255,20,56,62,72,75", "OK"]),
        ("AT+CREG?", &["+CREG: 0,1", "OK"]),
        (
            "AT+CRSM=176,12258,0,0,10",
            &[r#"+CRSM: 144,0,"98680021436587092143""#, "OK"],
        ),
        ("AT+CGSN", &["860000000000001", "OK"]),
        ("AT+CPIN?", &["+CPIN: READY", "OK"]),
        ("AT+CSQ", &["+CSQ: 24,99", "OK"]),
        ("AT+COPS?", &[r#"+COPS: 0,0,"CHINA MOBILE",12"#, "OK"]),
        ("AT+CEREG?", &["+CEREG: 0,1", "OK"]),
        ("AT+C5GREG?", &["+C5GREG: 0,1", "OK"]),
        ("AT+CFUN?", &["+CFUN: 1", "OK"]),
        ("AT+CIREG?", &["+CIREG: 0,1", "OK"]),
        ("AT+QSIMDET?", &["+QSIMDET: 0,0", "OK"]),
        (
            r#"AT+QURCCFG="URCPORT""#,
            &[r#"+QURCCFG: "urcport","usbat""#, "OK"],
        ),
        (r#"AT+QCFG="USBNET""#, &[r#"+QCFG: "usbnet",0"#, "OK"]),
        (
            r#"AT+QENG="SERVINGCELL""#,
            &[
                r#"+QENG: "servingcell","NOCONN","NR5G-SA","TDD",460,00,2A1B3C4D5,123,6A0B,627264,78,12,-85,-11,15,1,-"#,
                "OK",
            ],
        ),
        ("AT+QRSRP", &["+QRSRP: -85,-88,-91,-95,NR5G", "OK"]),
        ("AT+QRSRQ", &["+QRSRQ: -11,-12,-13,-14,NR5G", "OK"]),
        ("AT+QSINR", &["+QSINR: 15,14,12,9,NR5G", "OK"]),
        (
            r#"AT+QNWPREFCFG="LTE_BAND""#,
            &[r#"+QNWPREFCFG: "lte_band",1:3:5:8:34:38:39:40:41"#, "OK"],
        ),
        (
            r#"AT+QNWPREFCFG="NSA_NR5G_BAND""#,
            &[r#"+QNWPREFCFG: "nsa_nr5g_band",1:28:41:78:79"#, "OK"],
        ),
        (
            r#"AT+QNWPREFCFG="NR5G_BAND""#,
            &[r#"+QNWPREFCFG: "nr5g_band",1:28:41:78:79"#, "OK"],
        ),
        (
            r#"AT+QNWPREFCFG="UE_CAPABILITY_BAND""#,
            &[
                r#"+QNWPREFCFG: "gw_band",1:8"#,
                r#"+QNWPREFCFG: "lte_band",1:3:5:8:34:38:39:40:41"#,
                r#"+QNWPREFCFG: "nsa_nr5g_band",1:28:41:78:79"#,
                r#"+QNWPREFCFG: "nr5g_band",1:28:41:78:79"#,
                "OK",
            ],
        ),
        (
            r#"AT+QNWPREFCFG="MODE_PREF""#,
            &[r#"+QNWPREFCFG: "mode_pref",AUTO"#, "OK"],
        ),
        (
            r#"AT+QNWPREFCFG="NR5G_DISABLE_MODE""#,
            &[r#"+QNWPREFCFG: "nr5g_disable_mode",0"#, "OK"],
        ),
        ("AT+QUIMSLOT?", &["+QUIMSLOT: 1", "OK"]),
        (r#"AT+QCFG="IMS""#, &[r#"+QCFG: "ims",1,1"#, "OK"]),
        (
            r#"AT+QMAP="AUTO_CONNECT""#,
            &[r#"+QMAP: "auto_connect",0,0"#, "OK"],
        ),
        (
            r#"AT+QMAP="MPDN_RULE""#,
            &[
                r#"+QMAP: "MPDN_rule",0,0,0,0,0"#,
                r#"+QMAP: "MPDN_rule",1,0,0,0,0"#,
                r#"+QMAP: "MPDN_rule",2,0,0,0,0"#,
                r#"+QMAP: "MPDN_rule",3,0,0,0,0"#,
                "OK",
            ],
        ),
        (
            "AT+CGDCONT?",
            &[
                r#"+CGDCONT: 1,"IPV4V6","cmnet","0.0.0.0",0,0"#,
                r#"+CGDCONT: 2,"IPV4V6","ims","0.0.0.0",0,0"#,
                "OK",
            ],
        ),
        (
            "AT+QTEMP",
            &[
                r#"+QTEMP:"modem-lte-sub6-pa1","41""#,
                r#"+QTEMP:"cpuss-0-usr","45""#,
                "OK",
            ],
        ),
        ("AT+CME", &["+CME ERROR: 10"]),
    ];
    table
        .iter()
        .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
        .collect()
}

/// Unregisters a client from `inject` when its `serve` ends (or is dropped).
struct ClientGuard<'a> {
    modem: &'a Modem,
    id: u64,
}

impl Drop for ClientGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.modem.lock();
        if st.client.as_ref().is_some_and(|c| c.id == self.id) {
            st.client = None;
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut w: W,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
) -> io::Result<()> {
    while let Some(mut buf) = rx.recv().await {
        while let Ok(more) = rx.try_recv() {
            buf.extend_from_slice(&more);
        }
        w.write_all(&buf).await?;
        w.flush().await?;
    }
    Ok(())
}

impl Modem {
    /// A modem with echo on (the default of real modules), IMS on and
    /// registered, QMI, auto dial off.
    pub fn new() -> Modem {
        let st = State {
            client: None,
            echo: true,
            answers: default_answers(),
            in_sms_text: false,
            sms_ref: 11,
            pdu_mode: false,
            mem1: "ME".into(),
            store: Vec::new(),
            next_idx: 0,
            sent: Vec::new(),
            sim_volte: true,
            carrier_ims: true,
            ims_reg: false,
            on_reboot: None,
            down_until: None,
            boots: 0,
            log: Vec::new(),
            quiet: Duration::ZERO,
            boot_net: 0,
            apn_required: String::new(),
            radio_off: false,
            cfun_off: 0,
            auth: BTreeMap::new(),
            calls: Vec::new(),
            ring_every: Duration::ZERO,
            auto_answer: Duration::ZERO,
            dial_result: String::new(),
            usbcfg: String::new(),
            pcmv: String::new(),
            usb_pids: BTreeMap::new(),
            slow: HashMap::new(),
        };
        let m = Modem {
            inner: Arc::new(Inner {
                st: Mutex::new(st),
                next_client: AtomicU64::new(1),
            }),
        };
        m.boot();
        m
    }

    /// An RM520N as it comes from the shop: QMI, IMS switch on "follow the
    /// carrier profile" (which leaves it off for this SIM), auto dial off.
    /// The SIM has VoLTE, so IMS registers once it is forced on.
    pub fn new_fresh() -> Modem {
        let m = Modem::new();
        m.lock().carrier_ims = false;
        m.set(r#"AT+QCFG="ims""#, [r#"+QCFG: "ims",0,0"#, "OK"]);
        m.set(r#"AT+QCFG="usbnet""#, [r#"+QCFG: "usbnet",0"#, "OK"]);
        m.set(
            r#"AT+QMAP="auto_connect""#,
            [r#"+QMAP: "auto_connect",0,0"#, "OK"],
        );
        m.boot();
        m.lock().boots = 1; // one start-up, as from new
        m
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether both handles are the same module.
    pub fn same(&self, other: &Modem) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn downgrade(&self) -> std::sync::Weak<Inner> {
        Arc::downgrade(&self.inner)
    }

    pub(crate) fn upgrade(w: &std::sync::Weak<Inner>) -> Option<Modem> {
        w.upgrade().map(|inner| Modem { inner })
    }

    // ------------------------------------------------------------ settings

    /// Makes data come up only with this APN on the data context (an IoT
    /// SIM); "" accepts any.
    pub fn require_apn(&self, apn: &str) {
        self.lock().apn_required = apn.to_string();
    }

    /// The login last set for a context: `<prot>,"<user>","<pass>"` ("" if
    /// none).
    pub fn auth(&self, cid: i64) -> String {
        self.lock()
            .auth
            .get(&cid.to_string())
            .cloned()
            .unwrap_or_default()
    }

    /// How long the modem stays silent after a restart command when nothing
    /// handles [`on_reboot`](Self::on_reboot) (zero = the default, 5 s).
    pub fn set_reboot_quiet(&self, d: Duration) {
        self.lock().quiet = d;
    }

    /// Every command received so far (upper-cased; the oldest 1000 are
    /// dropped once there are more than 2000).
    pub fn received(&self) -> Vec<String> {
        self.lock().log.clone()
    }

    /// Says whether the SIM has VoLTE (IMS can register at all). Applies at
    /// once, as the same start-up with another SIM.
    pub fn set_sim(&self, volte: bool) {
        self.lock().sim_volte = volte;
        self.boot();
        self.lock().boots -= 1; // the same start-up, with another SIM
    }

    /// Called after the modem answered a restart command (AT+CFUN=1,1 or
    /// AT+CFUN=15); without it the modem goes silent for a few seconds and
    /// then says RDY.
    pub fn on_reboot<F: Fn() + Send + Sync + 'static>(&self, f: F) {
        self.lock().on_reboot = Some(Arc::new(f));
    }

    /// Removes the restart hook again.
    pub fn clear_on_reboot(&self) {
        self.lock().on_reboot = None;
    }

    /// Applies the settings that take effect at start-up (IMS, USB network
    /// mode) and counts a start-up.
    pub fn boot(&self) {
        let mut st = self.lock();
        st.boots += 1;
        st.radio_off = false;
        st.pcmv.clear();
        let setting = st
            .answers
            .get(IMS_KEY)
            .and_then(|l| l.first())
            .and_then(|l| l.split_once(r#""ims","#))
            .map(|(_, v)| atoi(v.split(',').next().unwrap_or("")))
            .unwrap_or(0);
        st.ims_reg = match setting {
            1 => st.sim_volte,
            0 => st.sim_volte && st.carrier_ims,
            _ => false,
        };
        let reg = u8::from(st.ims_reg);
        st.answers.insert(
            "AT+CIREG?".into(),
            vec![format!("+CIREG: 0,{reg}"), "OK".into()],
        );
        st.boot_net = st
            .answers
            .get(USBNET_KEY)
            .and_then(|l| l.first())
            .and_then(|l| l.split_once(r#""usbnet","#))
            .map(|(_, v)| atoi(v.trim()))
            .unwrap_or(0);
        st.answers.insert(
            IMS_KEY.into(),
            vec![format!(r#"+QCFG: "ims",{setting},{reg}"#), "OK".into()],
        );
    }

    /// Counts start-ups (1 after `new`).
    pub fn boots(&self) -> u32 {
        self.lock().boots
    }

    /// Replaces (or adds) the answer for a command. Keys are upper-cased.
    pub fn set<I, S>(&self, cmd: &str, lines: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let lines = lines.into_iter().map(Into::into).collect();
        self.lock().answers.insert(cmd.to_uppercase(), lines);
    }

    /// Makes `cmd` take `d` to answer (zero: answer at once again), like a
    /// real module just after it started.
    pub fn set_slow(&self, cmd: &str, d: Duration) {
        let mut st = self.lock();
        if d.is_zero() {
            st.slow.remove(&cmd.to_uppercase());
        } else {
            st.slow.insert(cmd.to_uppercase(), d);
        }
    }

    /// Changes the ICCID the SIM reports (a SIM swap). The storage is left
    /// as is.
    pub fn set_iccid(&self, iccid: &str) {
        let b = iccid.as_bytes();
        let mut s = String::new();
        let mut i = 0;
        while i + 1 < b.len() {
            s.push(b[i + 1] as char);
            s.push(b[i] as char);
            i += 2;
        }
        if !b.len().is_multiple_of(2) {
            s.push('F');
            s.push(b[b.len() - 1] as char);
        }
        self.set(
            "AT+CRSM=176,12258,0,0,10",
            [format!(r#"+CRSM: 144,0,"{s}""#), "OK".into()],
        );
    }

    /// Turns the radio off as if something other than Modemist did it
    /// (AT+CFUN=4 from another program).
    pub fn set_radio_off(&self) {
        let mut st = self.lock();
        st.radio_off = true;
        st.cfun_off = 4;
    }

    /// The USB composition as last written with AT+QCFG="usbcfg" ("" =
    /// factory).
    pub fn usb_config(&self) -> String {
        self.lock().usbcfg.clone()
    }

    /// Makes the module enumerate with this product ID in a usbnet mode
    /// (the RM520N keeps 0x0801 in every mode, the default).
    pub fn set_usb_pid(&self, usbnet: i64, pid: u16) {
        self.lock().usb_pids.insert(usbnet, pid);
    }

    /// The USB vendor and product ID the module enumerates with, for the
    /// USB network mode in effect since the last start-up.
    pub fn usb_id(&self) -> (u16, u16) {
        let st = self.lock();
        (
            QUECTEL_VID,
            st.usb_pids.get(&st.boot_net).copied().unwrap_or(RM520N_PID),
        )
    }

    // ----------------------------------------------------------------- SMS

    /// Stores an incoming message (split into parts if long) and announces
    /// each part with +CMTI, like a module receiving it from the network.
    pub fn deliver_sms(&self, sender: &str, text: &str) -> Result<(), modemist_sms::Error> {
        let reference = (self.lock().next_idx % 256) as u16;
        let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
        let now = now.replace_nanosecond(0).unwrap_or(now);
        let pdus = modemist_sms::encode_deliver(&modemist_sms::DeliverOptions {
            service_center: "+8613800100500".into(),
            sender: sender.into(),
            text: text.into(),
            time: now,
            concat_reference: reference,
        })?;
        for p in pdus {
            let idx = {
                let mut st = self.lock();
                let idx = st.next_idx;
                st.next_idx += 1;
                st.store.push(Stored {
                    index: idx,
                    stat: 0,
                    pdu: p,
                });
                idx
            };
            self.inject(&format!(r#"+CMTI: "ME",{idx}"#));
        }
        Ok(())
    }

    /// Deletes a stored message behind Modemist's back, as another program
    /// or the module itself might.
    pub fn remove_stored(&self, index: u32) {
        let mut st = self.lock();
        if let Some(i) = st.store.iter().position(|e| e.index == index) {
            st.store.remove(i);
        }
    }

    /// The indices currently in the "ME" storage.
    pub fn stored(&self) -> Vec<u32> {
        self.lock().store.iter().map(|e| e.index).collect()
    }

    /// What was submitted with AT+CMGS (hex PDUs in PDU mode).
    pub fn sent(&self) -> Vec<String> {
        self.lock().sent.clone()
    }

    // --------------------------------------------------------------- calls

    /// Makes a call ring: RING and +CLIP now and every ring interval
    /// ([`set_ring_every`](Self::set_ring_every), default 3 s) until it is
    /// answered or ended.
    pub fn incoming_call(&self, number: &str) {
        let (idx, every) = {
            let mut st = self.lock();
            let idx = next_call_index(&st);
            st.calls.push(FakeCall {
                index: idx,
                incoming: true,
                state: 4,
                number: number.to_string(),
            });
            let every = if st.ring_every.is_zero() {
                DEFAULT_RING_EVERY
            } else {
                st.ring_every
            };
            (idx, every)
        };
        let m = self.clone();
        let clip = format!(r#"+CLIP: "{number}",129,"",0,"",0"#);
        tokio::spawn(async move {
            loop {
                let ringing = m
                    .lock()
                    .calls
                    .iter()
                    .any(|c| c.index == idx && c.state == 4);
                if !ringing {
                    return;
                }
                m.inject("RING");
                m.inject(&clip);
                sleep(every).await;
            }
        });
    }

    /// How often an incoming call rings (zero = the default, 3 s).
    pub fn set_ring_every(&self, d: Duration) {
        self.lock().ring_every = d;
    }

    /// Makes the far end answer outgoing calls after `d` (zero = it never
    /// does; the call stays alerting).
    pub fn set_auto_answer(&self, d: Duration) {
        self.lock().auto_answer = d;
    }

    /// Makes the next ATD answer this final result (BUSY, ERROR, …) instead
    /// of OK.
    pub fn set_dial_result(&self, final_result: &str) {
        self.lock().dial_result = final_result.to_string();
    }

    /// The far end hangs up (or an incoming caller gives up): NO CARRIER.
    pub fn remote_hangup(&self) {
        self.end_calls("NO CARRIER");
    }

    /// The called number is busy: BUSY.
    pub fn remote_busy(&self) {
        self.end_calls("BUSY");
    }

    fn end_calls(&self, urc: &str) {
        let had = {
            let mut st = self.lock();
            let had = !st.calls.is_empty();
            st.calls.clear();
            had
        };
        if had {
            self.inject(urc);
        }
    }

    fn set_call_state(&self, idx: u32, from: u8, to: u8) {
        for c in self.lock().calls.iter_mut() {
            if c.index == idx && c.state == from {
                c.state = to;
            }
        }
    }

    // ------------------------------------------------------------- serving

    /// Sends an unsolicited line, as a real module does for +CMTI, RING…, to
    /// the client served last (dropped when there is none).
    pub fn inject(&self, line: &str) {
        let st = self.lock();
        if let Some(c) = &st.client {
            let _ = c.tx.send(format!("\r\n{line}\r\n").into_bytes());
        }
    }

    /// Reads commands from `stream` and answers them until it ends (Ok) or
    /// fails. The stream becomes the target of [`inject`](Self::inject)
    /// until another `serve` starts or this one ends.
    pub async fn serve<S: AsyncRead + AsyncWrite>(&self, stream: S) -> io::Result<()> {
        let (mut rd, wr) = tokio::io::split(stream);
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.inner.next_client.fetch_add(1, Ordering::Relaxed);
        self.lock().client = Some(Client { id, tx: tx.clone() });
        let _guard = ClientGuard { modem: self, id };
        let reader = async {
            let mut line = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = rd.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                for &b in &buf[..n] {
                    self.byte(&tx, &mut line, b).await;
                }
            }
        };
        tokio::select! {
            r = reader => r,
            r = write_loop(wr, rx) => r,
        }
    }

    async fn byte(&self, tx: &Out, line: &mut Vec<u8>, b: u8) {
        let (sms, echo) = {
            let st = self.lock();
            (st.in_sms_text, st.echo)
        };
        if sms {
            match b {
                0x1A => {
                    // Ctrl-Z: send
                    let text = String::from_utf8_lossy(line).into_owned();
                    line.clear();
                    self.finish_sms(tx, true, &text);
                }
                0x1B => {
                    // ESC: cancel
                    line.clear();
                    self.finish_sms(tx, false, "");
                }
                _ => line.push(b),
            }
            if echo && b != 0x1A && b != 0x1B {
                let _ = tx.send(vec![b]);
            }
            return;
        }
        if echo {
            let _ = tx.send(vec![b]);
        }
        match b {
            b'\r' => {
                let cmd = String::from_utf8_lossy(line).trim().to_string();
                line.clear();
                self.handle(tx, &cmd).await;
            }
            b'\n' => {}
            _ => line.push(b),
        }
    }

    fn finish_sms(&self, tx: &Out, send: bool, text: &str) {
        let r = {
            let mut st = self.lock();
            st.in_sms_text = false;
            st.sms_ref += 1;
            if send && !text.is_empty() {
                st.sent.push(text.to_string());
            }
            st.sms_ref
        };
        if send && !text.is_empty() {
            reply(tx, &[&format!("+CMGS: {r}"), "OK"]);
            return;
        }
        reply(tx, &["OK"]);
    }

    async fn handle(&self, tx: &Out, cmd: &str) {
        if cmd.is_empty() {
            return;
        }
        let u = cmd.to_uppercase();
        let (down, slow) = {
            let mut st = self.lock();
            let down = st.down_until.is_some_and(|t| Instant::now() < t);
            st.log.push(u.clone());
            if st.log.len() > 2000 {
                st.log.drain(..1000);
            }
            (down, st.slow.get(&u).copied())
        };
        if down {
            return; // "rebooting": no answer
        }
        if let Some(d) = slow {
            sleep(d).await;
        }
        if u == "AT+CFUN=1,1" || u == "AT+CFUN=15" {
            reply(tx, &["OK"]);
            let (hook, quiet) = {
                let mut st = self.lock();
                let quiet = if st.quiet.is_zero() {
                    DEFAULT_QUIET
                } else {
                    st.quiet
                };
                if st.on_reboot.is_none() {
                    st.down_until = Some(Instant::now() + quiet);
                }
                (st.on_reboot.clone(), quiet)
            };
            if let Some(f) = hook {
                f();
                return;
            }
            let m = self.clone();
            tokio::spawn(async move {
                sleep(quiet).await;
                m.boot();
                m.inject("RDY");
            });
            return;
        }
        if self.radio_command(tx, &u)
            || self.call_command(tx, &u, cmd)
            || self.audio_command(tx, &u, cmd)
            || self.sms_command(tx, &u)
            || self.data_command(tx, &u, cmd)
            || self.setting_command(tx, &u)
        {
            return;
        }
        match u.as_str() {
            "ATE0" | "ATE1" => {
                self.lock().echo = u == "ATE1";
                reply(tx, &["OK"]);
                return;
            }
            _ if u.starts_with("AT+CMGS=") || u.starts_with("AT+CMGW=") => {
                self.lock().in_sms_text = true;
                let _ = tx.send(b"\r\n> ".to_vec());
                return;
            }
            _ if u.starts_with(r#"AT+FAKESMS=""#) => {
                // fake modules only: a message arrives (development, screenshots)
                let parts = cmd["AT+FAKESMS=".len()..]
                    .strip_prefix('"')
                    .and_then(|r| r.strip_suffix('"'))
                    .and_then(|r| r.split_once(r#"",""#));
                match parts {
                    Some((sender, text)) if !sender.is_empty() && !text.is_empty() => {
                        let (sender, text) = (sender.to_string(), text.to_string());
                        reply(tx, &["OK"]);
                        let _ = self.deliver_sms(&sender, &text);
                    }
                    _ => reply(tx, &["ERROR"]),
                }
                return;
            }
            _ if u.starts_with(r#"AT+FAKESLOW=""#) => {
                // fake modules only: AT+FAKESLOW="AT+CGMR",3000 makes that
                // command answer 3 s late (0: at once again), also after a
                // restart (development: a module that is slow to identify)
                let parsed =
                    tail(cmd, "AT+FAKESLOW=".len())
                        .rsplit_once(',')
                        .and_then(|(c, ms)| {
                            Some((
                                c.strip_prefix('"')?.strip_suffix('"')?,
                                ms.trim().parse::<u64>().ok()?,
                            ))
                        });
                match parsed {
                    Some((c, ms)) if !c.is_empty() => {
                        self.set_slow(c, Duration::from_millis(ms));
                        reply(tx, &["OK"]);
                    }
                    _ => reply(tx, &["ERROR"]),
                }
                return;
            }
            _ if u.starts_with("AT+FAKESIG=") => {
                // fake modules only: the serving cell's RSRP, RSRQ and SINR
                // change (development: watching the page follow them)
                let v: Vec<i64> = tail(&u, "AT+FAKESIG=".len())
                    .split(',')
                    .map(|x| x.trim().parse::<i64>())
                    .collect::<Result<_, _>>()
                    .unwrap_or_default();
                let [rsrp, rsrq, sinr] = v[..] else {
                    reply(tx, &["ERROR"]);
                    return;
                };
                self.set(
                    r#"AT+QENG="SERVINGCELL""#,
                    [
                        format!(r#"+QENG: "servingcell","NOCONN","NR5G-SA","TDD",460,00,2A1B3C4D5,123,6A0B,627264,78,12,{rsrp},{rsrq},{sinr},1,-"#),
                        "OK".into(),
                    ],
                );
                self.set(
                    "AT+QRSRP",
                    [
                        format!(
                            "+QRSRP: {rsrp},{},{},{},NR5G",
                            rsrp - 3,
                            rsrp - 6,
                            rsrp - 10
                        ),
                        "OK".into(),
                    ],
                );
                self.set(
                    "AT+QRSRQ",
                    [
                        format!("+QRSRQ: {rsrq},{},{},{},NR5G", rsrq - 1, rsrq - 2, rsrq - 3),
                        "OK".into(),
                    ],
                );
                self.set(
                    "AT+QSINR",
                    [
                        format!("+QSINR: {sinr},{},{},{},NR5G", sinr - 1, sinr - 3, sinr - 6),
                        "OK".into(),
                    ],
                );
                reply(tx, &["OK"]);
                return;
            }
            "AT+TESTSLOW" => {
                sleep(Duration::from_millis(1500)).await;
                reply(tx, &["OK"]);
                return;
            }
            "AT+TESTURC" => {
                reply(tx, &["OK"]);
                self.inject(r#"+CMTI: "ME",3"#);
                return;
            }
            "AT+TESTURCMID" => {
                // A URC that arrives in the middle of a response.
                reply(tx, &["+CSQ: 20,99"]);
                self.inject("RING");
                reply(tx, &["OK"]);
                return;
            }
            _ => {}
        }
        let lines = self.lock().answers.get(&u).cloned();
        match lines {
            Some(l) => reply_owned(tx, &l),
            None => reply(tx, &["ERROR"]),
        }
    }

    // ------------------------------------------------------- command groups

    /// AT+CFUN=0/1/4 and, while the radio is off, the registration and
    /// signal queries.
    fn radio_command(&self, tx: &Out, u: &str) -> bool {
        match u {
            "AT+CFUN=0" | "AT+CFUN=4" => {
                let mut st = self.lock();
                st.radio_off = true;
                st.cfun_off = u.as_bytes()[u.len() - 1] - b'0';
                drop(st);
                reply(tx, &["OK"]);
                return true;
            }
            "AT+CFUN=1" => {
                self.lock().radio_off = false;
                reply(tx, &["OK"]);
                return true;
            }
            _ => {}
        }
        let (off, mode) = {
            let st = self.lock();
            (st.radio_off, st.cfun_off)
        };
        if !off {
            return false;
        }
        match u {
            "AT+CFUN?" => reply(tx, &[&format!("+CFUN: {mode}"), "OK"]),
            "AT+CEREG?" | "AT+C5GREG?" | "AT+CREG?" => {
                let name = u.trim_start_matches("AT+").trim_end_matches('?');
                reply(tx, &[&format!("+{name}: 0,0"), "OK"]);
            }
            "AT+COPS?" => reply(tx, &["+COPS: 0", "OK"]),
            "AT+CSQ" => reply(tx, &["+CSQ: 99,99", "OK"]),
            _ => return false,
        }
        true
    }

    /// ATD / ATA / ATH / AT+CHUP / AT+CLCC / AT+CLIP / AT+VTS / AT+CHLD=2, and
    /// AT+FAKERING for development.
    fn call_command(&self, tx: &Out, u: &str, raw: &str) -> bool {
        if u.starts_with("ATD") && u.ends_with(';') {
            let number = tail(raw, 3).trim();
            let number = number.strip_suffix(';').unwrap_or(number).to_string();
            let mut st = self.lock();
            if !st.dial_result.is_empty() {
                let r = std::mem::take(&mut st.dial_result);
                drop(st);
                reply(tx, &[&r]);
                return true;
            }
            let idx = next_call_index(&st);
            st.calls.push(FakeCall {
                index: idx,
                incoming: false,
                state: 2,
                number,
            });
            let answer = st.auto_answer;
            drop(st);
            reply(tx, &["OK"]);
            let m = self.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(100)).await;
                m.set_call_state(idx, 2, 3);
            });
            if !answer.is_zero() {
                let m = self.clone();
                tokio::spawn(async move {
                    sleep(answer).await;
                    m.set_call_state(idx, 3, 0);
                });
            }
            return true;
        }
        match u {
            "ATA" => {
                let found = {
                    let mut st = self.lock();
                    match st.calls.iter_mut().find(|c| c.incoming && c.state == 4) {
                        Some(c) => {
                            c.state = 0;
                            true
                        }
                        None => false,
                    }
                };
                reply(tx, &[if found { "OK" } else { "NO CARRIER" }]);
            }
            "ATH" | "AT+CHUP" => {
                self.lock().calls.clear();
                reply(tx, &["OK"]);
            }
            "AT+CLCC" => {
                let mut lines: Vec<String> = self
                    .lock()
                    .calls
                    .iter()
                    .map(|c| {
                        format!(
                            r#"+CLCC: {},{},{},0,0,"{}",129"#,
                            c.index,
                            u8::from(c.incoming),
                            c.state,
                            c.number
                        )
                    })
                    .collect();
                lines.push("OK".into());
                reply_owned(tx, &lines);
            }
            "AT+CLIP=1" | "AT+CLIP=0" => reply(tx, &["OK"]),
            "AT+CHLD=2" => {
                // swaps active and held calls (27.007): one call goes on hold and back
                let ok = {
                    let mut st = self.lock();
                    let any = st.calls.iter().any(|c| c.state <= 1);
                    for c in st.calls.iter_mut().filter(|c| c.state <= 1) {
                        c.state ^= 1;
                    }
                    any
                };
                reply(tx, &[if ok { "OK" } else { "+CME ERROR: 3" }]);
            }
            _ if u.starts_with(r#"AT+FAKERING=""#) && u.ends_with('"') => {
                // fake modules only: let an incoming call ring (development)
                reply(tx, &["OK"]);
                let number = tail(u, "AT+FAKERING=".len()).trim_matches('"');
                self.incoming_call(number);
            }
            _ if u.starts_with("AT+VTS=") => {
                let active = self.lock().calls.iter().any(|c| c.state == 0);
                reply(tx, &[if active { "OK" } else { "ERROR" }]);
            }
            _ => return false,
        }
        true
    }

    /// Quectel's USB composition and AT+QPCMV.
    fn audio_command(&self, tx: &Out, u: &str, raw: &str) -> bool {
        const USBCFG_W: &str = r#"AT+QCFG="USBCFG","#;
        match u {
            r#"AT+QCFG="USBCFG""# => {
                let mut v = self.lock().usbcfg.clone();
                if v.is_empty() {
                    v = "0x2C7C,0x0800,1,1,1,1,1,1,0".into(); // RM5xxQ: DIAG NMEA AT modem NET ADB, no UAC
                }
                reply(tx, &[&format!(r#"+QCFG: "usbcfg",{v}"#), "OK"]);
            }
            _ if u.starts_with(USBCFG_W) => {
                let v = tail(raw, USBCFG_W.len());
                if v.matches(',').count() != 8 {
                    reply(tx, &["ERROR"]);
                    return true;
                }
                self.lock().usbcfg = v.to_string();
                reply(tx, &["OK"]);
            }
            "AT+QPCMV=1,2" | "AT+QPCMV=0" => {
                self.lock().pcmv = u["AT+QPCMV=".len()..].to_string();
                reply(tx, &["OK"]);
            }
            "AT+QPCMV?" => {
                let mut v = self.lock().pcmv.clone();
                if v.is_empty() {
                    v = "0".into();
                }
                reply(tx, &[&format!("+QPCMV: {v}"), "OK"]);
            }
            _ => return false,
        }
        true
    }

    /// The 27.005 commands; false means "not an SMS command".
    fn sms_command(&self, tx: &Out, u: &str) -> bool {
        let mut st = self.lock();
        match u {
            "AT+CMGF=0" | "AT+CMGF=1" => {
                st.pdu_mode = u == "AT+CMGF=0";
                drop(st);
                reply(tx, &["OK"]);
            }
            "AT+CMGF?" => {
                let mode = if st.pdu_mode { 0 } else { 1 };
                drop(st);
                reply(tx, &[&format!("+CMGF: {mode}"), "OK"]);
            }
            "AT+CNMI?" => {
                drop(st);
                reply(tx, &["+CNMI: 2,1,0,0,0", "OK"]);
            }
            _ if u.starts_with("AT+CNMI=") => {
                drop(st);
                reply(tx, &["OK"]);
            }
            "AT+CPMS?" => {
                let n = if st.mem1 == "ME" { st.store.len() } else { 0 };
                let t = format!(r#""{}",{n},{SMS_CAPACITY}"#, st.mem1);
                drop(st);
                reply(tx, &[&format!("+CPMS: {t},{t},{t}"), "OK"]);
            }
            _ if u.starts_with("AT+CPMS=") => {
                let mem = tail(u, "AT+CPMS=".len())
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
                if mem != "ME" && mem != "SM" {
                    drop(st);
                    reply(tx, &["+CMS ERROR: 302"]);
                    return true;
                }
                let n = if mem == "ME" { st.store.len() } else { 0 };
                st.mem1 = mem;
                drop(st);
                let t = format!("{n},{SMS_CAPACITY}");
                reply(tx, &[&format!("+CPMS: {t},{t},{t}"), "OK"]);
            }
            "AT+CMGL=4" => {
                if !st.pdu_mode {
                    drop(st);
                    reply(tx, &["+CMS ERROR: 302"]);
                    return true;
                }
                let mut lines = Vec::new();
                if st.mem1 == "ME" {
                    for e in st.store.iter_mut() {
                        lines.push(format!(
                            "+CMGL: {},{},,{}",
                            e.index,
                            e.stat,
                            tpdu_len(&e.pdu)
                        ));
                        lines.push(e.pdu.clone());
                        if e.stat == 0 {
                            e.stat = 1; // listing marks received messages read
                        }
                    }
                }
                drop(st);
                lines.push("OK".into());
                reply_owned(tx, &lines);
            }
            _ if u.starts_with("AT+CMGR=") => {
                let idx = atoi(tail(u, "AT+CMGR=".len()));
                let mut found = None;
                if st.pdu_mode && st.mem1 == "ME" {
                    for e in st.store.iter_mut() {
                        if i64::from(e.index) == idx {
                            found = Some((
                                format!("+CMGR: {},,{}", e.stat, tpdu_len(&e.pdu)),
                                e.pdu.clone(),
                            ));
                            if e.stat == 0 {
                                e.stat = 1;
                            }
                        }
                    }
                }
                drop(st);
                match found {
                    Some((line, pdu)) => reply(tx, &[&line, &pdu, "OK"]),
                    None => reply(tx, &["+CMS ERROR: 321"]),
                }
            }
            _ if u.starts_with("AT+CMGD=") => {
                let idx = atoi(tail(u, "AT+CMGD=".len()).split(',').next().unwrap_or(""));
                let mut found = false;
                if st.mem1 == "ME"
                    && let Some(i) = st.store.iter().position(|e| i64::from(e.index) == idx)
                {
                    st.store.remove(i);
                    found = true;
                }
                drop(st);
                reply(tx, &[if found { "OK" } else { "+CMS ERROR: 321" }]);
            }
            _ => return false,
        }
        true
    }

    /// The PDP context commands, answered from the modem's state.
    fn data_command(&self, tx: &Out, u: &str, raw: &str) -> bool {
        let b = |v: bool| if v { "1" } else { "0" };
        if u == "AT+CGACT?" {
            let (d, ims) = {
                let st = self.lock();
                (data_up(&st), st.ims_reg)
            };
            reply(
                tx,
                &[
                    &format!("+CGACT: 1,{}", b(d)),
                    &format!("+CGACT: 2,{}", b(ims)),
                    "OK",
                ],
            );
        } else if u == "AT+CGCONTRDP" {
            let (d, ims, apn) = {
                let st = self.lock();
                (data_up(&st), st.ims_reg, apn_of(&st, 1))
            };
            let mut lines = Vec::new();
            if d {
                lines.push(format!(
                    r#"+CGCONTRDP: 1,5,"{apn}","10.12.34.56.255.255.255.0","10.12.34.1","211.136.17.107","211.136.20.203""#
                ));
            }
            if ims {
                lines.push(r#"+CGCONTRDP: 2,6,"ims","2409:8000::1 ffff::","","","""#.to_string());
            }
            lines.push("OK".into());
            reply_owned(tx, &lines);
        } else if u.starts_with("AT+CGDCONT=") && !u.ends_with('?') {
            // AT+CGDCONT=<cid>,"<type>","<apn>": keep the original case of the APN
            let v = tail(raw, "AT+CGDCONT=".len());
            let p: Vec<&str> = v.splitn(3, ',').collect();
            if p.len() < 3 {
                reply(tx, &["ERROR"]);
                return true;
            }
            let cid = p[0].trim();
            let line = format!(r#"+CGDCONT: {cid},{},{},"0.0.0.0",0,0"#, p[1], p[2]);
            let prefix = format!("+CGDCONT: {cid},");
            let mut st = self.lock();
            let mut out = Vec::new();
            let mut done = false;
            for l in st.answers.get("AT+CGDCONT?").cloned().unwrap_or_default() {
                let l = if l.starts_with(&prefix) {
                    done = true;
                    line.clone()
                } else {
                    l
                };
                if l != "OK" {
                    out.push(l);
                }
            }
            if !done {
                out.push(line);
            }
            out.push("OK".into());
            st.answers.insert("AT+CGDCONT?".into(), out);
            drop(st);
            reply(tx, &["OK"]);
        } else if u.starts_with("AT+CGAUTH=") && u != "AT+CGAUTH=?" {
            // AT+CGAUTH=<cid>,<prot>[,"<user>","<pass>"]
            let p: Vec<&str> = tail(raw, "AT+CGAUTH=".len()).splitn(2, ',').collect();
            if p.len() < 2 {
                reply(tx, &["ERROR"]);
                return true;
            }
            self.set_auth(p[0].trim(), p[1]);
            reply(tx, &["OK"]);
        } else if u == "AT+CGAUTH?" {
            let mut lines: Vec<String> = self
                .lock()
                .auth
                .iter()
                .map(|(cid, a)| {
                    let f: Vec<&str> = a.split(',').collect();
                    format!("+CGAUTH: {cid},{}", f[..f.len().min(2)].join(","))
                })
                .collect();
            lines.push("OK".into());
            reply_owned(tx, &lines);
        } else if u.starts_with("AT+QICSGP=") && u.matches(',').count() >= 5 {
            // AT+QICSGP=<cid>,<pdp>,"<apn>","<user>","<pass>",<auth>
            let p: Vec<&str> = tail(raw, "AT+QICSGP=".len()).split(',').collect();
            if p.len() != 6 {
                reply(tx, &["ERROR"]);
                return true;
            }
            self.set_auth(p[0].trim(), &format!("{},{},{}", p[5], p[3], p[4]));
            reply(tx, &["OK"]);
        } else {
            return false;
        }
        true
    }

    fn set_auth(&self, cid: &str, rest: &str) {
        self.lock().auth.insert(cid.to_string(), rest.to_string());
    }

    /// Writes that change what a query answers, so the fake remembers
    /// settings: AT+QCFG="usbnet",1 changes what AT+QCFG="usbnet" answers.
    fn setting_command(&self, tx: &Out, u: &str) -> bool {
        if u.starts_with("AT+QUIMSLOT=") && u != "AT+QUIMSLOT=?" {
            let slot = tail(u, "AT+QUIMSLOT=".len());
            if slot != "1" && slot != "2" {
                reply(tx, &["ERROR"]);
                return true;
            }
            self.set("AT+QUIMSLOT?", [format!("+QUIMSLOT: {slot}"), "OK".into()]);
            reply(tx, &["OK"]);
            return true;
        }
        if let Some(v) = u.strip_prefix("AT+QSIMDET=")
            && v != "?"
        {
            self.set("AT+QSIMDET?", [format!("+QSIMDET: {v}"), "OK".into()]);
            reply(tx, &["OK"]);
            return true;
        }
        let Some((query, key, value)) = setting_write(u) else {
            return false;
        };
        let prefix = &query[2..query.find('=').unwrap_or(query.len())]; // "+QCFG"
        let key = key.to_lowercase();
        let mut value = value.to_string();
        if key == "ims" {
            // The second number is the registration state, which changes
            // only at the next boot.
            let reg = u8::from(self.lock().ims_reg);
            value = format!("{value},{reg}");
        }
        if key == "mpdn_rule" {
            // one line per rule: replace the line of this rule only
            let rule = value.split(',').next().unwrap_or("").to_string();
            let want = format!(r#"+qmap: "mpdn_rule",{rule},"#);
            let new = format!(r#"+QMAP: "MPDN_rule",{value}"#);
            let mut st = self.lock();
            let mut lines = st.answers.get(query).cloned().unwrap_or_default();
            let mut found = false;
            for l in lines.iter_mut() {
                if l.to_lowercase().starts_with(&want) {
                    *l = new.clone();
                    found = true;
                }
            }
            if !found {
                lines.insert(0, new);
            }
            st.answers.insert(query.to_string(), lines);
            drop(st);
            reply(tx, &["OK"]);
            return true;
        }
        if key == "auto_connect" {
            // AT+QMAP="auto_connect",<rule>,<on>
            let on = value
                .split_once(',')
                .map_or(value.as_str(), |(_, b)| b)
                .to_string();
            value = format!("0,{on}");
        }
        self.set(
            query,
            [format!(r#"{prefix}: "{key}",{value}"#), "OK".into()],
        );
        reply(tx, &["OK"]);
        true
    }
}

/// Matches `^(AT\+(?:QCFG|QNWPREFCFG|QMAP)="([A-Z0-9_]+)"),(.+)$` and
/// returns (query, key, value).
fn setting_write(u: &str) -> Option<(&str, &str, &str)> {
    for p in [r#"AT+QCFG=""#, r#"AT+QNWPREFCFG=""#, r#"AT+QMAP=""#] {
        let Some(rest) = u.strip_prefix(p) else {
            continue;
        };
        let end = rest.find('"')?;
        let key = &rest[..end];
        if key.is_empty()
            || !key
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        {
            return None;
        }
        let value = rest[end + 1..].strip_prefix(',')?;
        if value.is_empty() || value.contains('\n') {
            return None;
        }
        let query = &u[..p.len() + end + 1];
        return Some((query, key, value));
    }
    None
}

fn next_call_index(st: &State) -> u32 {
    st.calls
        .iter()
        .map(|c| c.index + 1)
        .max()
        .unwrap_or(1)
        .max(1)
}

/// The APN of a context from the AT+CGDCONT? answer.
fn apn_of(st: &State, cid: u32) -> String {
    let cid = cid.to_string();
    for l in st
        .answers
        .get("AT+CGDCONT?")
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let p: Vec<&str> = l
            .strip_prefix("+CGDCONT: ")
            .unwrap_or(l)
            .split(',')
            .collect();
        if p.len() >= 3 && p[0].trim() == cid {
            return p[2].trim_matches('"').to_string();
        }
    }
    String::new()
}

/// Data is up when the module dials by itself (ECM / RNDIS since boot,
/// rule 0 of AT+QMAP="MPDN_rule" with auto connect on), is registered, and
/// the APN fits.
fn data_up(st: &State) -> bool {
    if st.radio_off || (st.boot_net != 1 && st.boot_net != 3) {
        return false;
    }
    let reg = st
        .answers
        .get("AT+CEREG?")
        .is_some_and(|ls| ls.iter().any(|l| l.ends_with(",1") || l.ends_with(",5")));
    let auto = st.answers.get(MPDN_KEY).is_some_and(|ls| {
        ls.iter().any(|l| {
            let p: Vec<&str> = l.split(',').collect();
            p.len() >= 6 && p[1].trim() == "0" && p[5].trim() == "1"
        })
    });
    reg && auto
        && (st.apn_required.is_empty()
            || st.apn_required.to_lowercase() == apn_of(st, 1).to_lowercase())
}

#[cfg(test)]
mod tests;
