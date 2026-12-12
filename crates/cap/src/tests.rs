//! Unit tests for what the black-box suite does not reach (SMS auto-clean
//! edge cases, call tracker grace periods, guard and pairing mapping,
//! reconnects), against a small scripted module. Ports of the relevant Go
//! tests in `legacy/internal/device/*_test.go` and `server_test.go`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use modemist_baseline::ClccCall;
use modemist_sms::{DeliverOptions, encode_deliver};
use modemist_store::{Listed, Part, Store, hash_pdu};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tower::ServiceExt;

use crate::calls::{ACTIVE, DIALING, IDLE, INCOMING, OTHER};
use crate::sms::{SmsCtx, SmsJob, build_messages};
use crate::*;

// ------------------------------------------------------------------ a scripted module

#[derive(Default)]
struct ModemState {
    imei: String,
    iccid: String,
    /// The card in the other slot: AT+QUIMSLOT=<n> swaps it in.
    other_iccid: String,
    slot: i64,
    /// AT+CPIN? answers "+CME ERROR: 10".
    no_sim: bool,
    model: String,
    cfun: i64,
    /// index -> (stat, pdu)
    stored: BTreeMap<i64, (i64, String)>,
    clcc: Vec<String>,
    fail_cmgd: bool,
    /// AT+QURCCFG="urcport" (kept like the real setting).
    urcport: String,
    /// AT+QCFG="usbcfg" after the name: VID,PID,switches (kept in flash).
    usbcfg: String,
    log: Vec<String>,
}

#[derive(Clone)]
struct Modem {
    st: Arc<Mutex<ModemState>>,
    urc: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
}

fn swapped(iccid: &str) -> String {
    let mut s = iccid.to_string();
    if s.len() % 2 == 1 {
        s.push('F');
    }
    s.as_bytes().chunks(2).map(|p| format!("{}{}", p[1] as char, p[0] as char)).collect()
}

fn tpdu_len(pdu: &str) -> usize {
    let smsc = usize::from_str_radix(&pdu[..2], 16).unwrap();
    pdu.len() / 2 - 1 - smsc
}

impl Modem {
    fn new() -> Modem {
        Modem {
            st: Arc::new(Mutex::new(ModemState {
                imei: "860000000000001".into(),
                iccid: "89860012345678901234".into(),
                model: "RM520N-GL".into(),
                slot: 1,
                cfun: 1,
                ..ModemState::default()
            })),
            urc: Arc::new(Mutex::new(None)),
        }
    }

    fn with(&self, f: impl FnOnce(&mut ModemState)) {
        f(&mut self.st.lock().unwrap());
    }

    fn log(&self) -> Vec<String> {
        self.st.lock().unwrap().log.clone()
    }

    fn sent(&self, prefix: &str) -> Vec<String> {
        self.log().into_iter().filter(|c| c.starts_with(prefix)).collect()
    }

    fn stored(&self) -> Vec<i64> {
        self.st.lock().unwrap().stored.keys().copied().collect()
    }

    fn inject(&self, line: &str) {
        if let Some(tx) = self.urc.lock().unwrap().as_ref() {
            let _ = tx.send(line.to_string());
        }
    }

    /// Stores a message's parts (unread) and announces each with +CMTI.
    fn deliver(&self, sender: &str, text: &str) -> Vec<i64> {
        let pdus = encode_deliver(&DeliverOptions {
            service_center: "+8613800100500".into(),
            sender: sender.into(),
            text: text.into(),
            time: OffsetDateTime::now_utc(),
            concat_reference: 42,
        })
        .unwrap();
        let idx: Vec<i64> = pdus.iter().map(|p| self.put(0, p)).collect();
        for i in &idx {
            self.inject(&format!("+CMTI: \"ME\",{i}"));
        }
        idx
    }

    fn put(&self, stat: i64, pdu: &str) -> i64 {
        let mut st = self.st.lock().unwrap();
        let i = (0..).find(|i| !st.stored.contains_key(i)).unwrap();
        st.stored.insert(i, (stat, pdu.to_string()));
        i
    }

    fn answer(&self, cmd: &str) -> Vec<String> {
        let mut st = self.st.lock().unwrap();
        let u = cmd.to_uppercase();
        st.log.push(u.clone());
        let ok = |mut l: Vec<String>| {
            l.push("OK".into());
            l
        };
        let used = st.stored.len();
        match u.as_str() {
            "AT" | "AT+CMGF=0" | "AT+CLIP=1" => ok(vec![]),
            "AT+CGMI" => ok(vec!["Quectel".into()]),
            "AT+CGMM" => ok(vec![st.model.clone()]),
            "AT+CGMR" => ok(vec!["RM520NGLAAR01A07M4G".into()]),
            "AT+CGSN" if st.imei.is_empty() => vec!["ERROR".into()],
            "AT+CGSN" => ok(vec![st.imei.clone()]),
            "AT+CRSM=176,12258,0,0,10" => ok(vec![format!("+CRSM: 144,0,\"{}\"", swapped(&st.iccid))]),
            "AT+CPIN?" if st.no_sim => vec!["+CME ERROR: 10".into()],
            "AT+CPIN?" => ok(vec!["+CPIN: READY".into()]),
            "AT+CFUN?" => ok(vec![format!("+CFUN: {}", st.cfun)]),
            "AT+CSQ" => ok(vec!["+CSQ: 24,99".into()]),
            "AT+CGACT?" => ok(vec!["+CGACT: 1,1".into(), "+CGACT: 2,1".into()]),
            "AT+CGDCONT?" => ok(vec![r#"+CGDCONT: 1,"IPV4V6","cmnet""#.into(), r#"+CGDCONT: 2,"IPV4V6","ims""#.into()]),
            "AT+CNMI?" => ok(vec!["+CNMI: 2,1,0,0,0".into()]),
            "AT+CPMS?" => ok(vec![format!("+CPMS: \"ME\",{used},50,\"ME\",{used},50,\"ME\",{used},50")]),
            "AT+CMGL=4" => ok(st
                .stored
                .iter()
                .flat_map(|(i, (stat, pdu))| [format!("+CMGL: {i},{stat},,{}", tpdu_len(pdu)), pdu.clone()])
                .collect()),
            "AT+CLCC" => ok(st.clcc.clone()),
            r#"AT+QURCCFG="URCPORT""# => ok(vec![format!(r#"+QURCCFG: "urcport","{}""#, st.urcport)]),
            r#"AT+QCFG="USBCFG""# if !st.usbcfg.is_empty() => ok(vec![format!(r#"+QCFG: "usbcfg",{}"#, st.usbcfg)]),
            _ => {
                if u.starts_with(r#"AT+QCFG="USBCFG","#) && !st.usbcfg.is_empty() {
                    st.usbcfg = cmd[r#"AT+QCFG="USBCFG","#.len()..].to_string();
                } else if let Some(v) = u.strip_prefix(r#"AT+QURCCFG="URCPORT","#) {
                    st.urcport = v.trim_matches('"').to_lowercase();
                } else if let Some(n) = u.strip_prefix("AT+QUIMSLOT=") {
                    let n: i64 = n.parse().unwrap_or(0);
                    if n != st.slot && !st.other_iccid.is_empty() {
                        let st = &mut *st;
                        std::mem::swap(&mut st.iccid, &mut st.other_iccid);
                        st.slot = n;
                    }
                } else if let Some(n) = u.strip_prefix("AT+CFUN=") {
                    st.cfun = n.parse().unwrap_or(1);
                } else if u.starts_with("AT+CPMS=") {
                    return ok(vec![format!("+CPMS: {used},50,{used},50,{used},50")]);
                } else if let Some(n) = u.strip_prefix("AT+CMGR=") {
                    return match st.stored.get(&n.parse().unwrap_or(-1)) {
                        Some((stat, pdu)) => ok(vec![format!("+CMGR: {stat},,{}", tpdu_len(pdu)), pdu.clone()]),
                        None => vec!["+CMS ERROR: 321".into()],
                    };
                } else if let Some(n) = u.strip_prefix("AT+CMGD=") {
                    if st.fail_cmgd {
                        return vec!["+CMS ERROR: 500".into()];
                    }
                    let i: i64 = n.split(',').next().unwrap().parse().unwrap_or(-1);
                    st.stored.remove(&i);
                }
                ok(vec![])
            }
        }
    }

    /// One end of a new connection; the module answers on the other.
    fn connect(&self) -> DuplexStream {
        let (a, mut b) = tokio::io::duplex(1 << 16);
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        *self.urc.lock().unwrap() = Some(tx);
        let me = self.clone();
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                tokio::select! {
                    n = b.read(&mut chunk) => {
                        let n = match n { Ok(0) | Err(_) => return, Ok(n) => n };
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = buf.iter().position(|&c| c == b'\r') {
                            let cmd: Vec<u8> = buf.drain(..=end).collect();
                            let cmd = String::from_utf8_lossy(&cmd).trim().to_string();
                            if cmd.is_empty() {
                                continue;
                            }
                            let mut out = String::new();
                            for l in me.answer(&cmd) {
                                out.push_str(&format!("\r\n{l}\r\n"));
                            }
                            if b.write_all(out.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                    line = rx.recv() => {
                        let Some(line) = line else { return };
                        if b.write_all(format!("\r\n{line}\r\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        a
    }
}

async fn wait<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn config(store: Store) -> Config {
    Config { store, poll: Duration::from_secs(60), ..Config::default() }
}

async fn ready(inst: &Instance) {
    wait("ready", || inst.state().ready.then_some(())).await;
}

/// An instance connected to a scripted module.
async fn connected(cfg: Config) -> (Instance, Modem) {
    let modem = Modem::new();
    let inst = Instance::start(cfg);
    inst.attach(modem.connect());
    ready(&inst).await;
    (inst, modem)
}

fn file_store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("modemist.redb")).unwrap(), dir)
}

const LONG: &str = "尊敬的客户，您本月套餐内通用流量已使用 80%。尊敬的客户，您本月套餐内通用流量已使用 80%。尊敬的客户，您本月套餐内通用流量已使用 80%。";

// ------------------------------------------------------------------ SMS

#[tokio::test]
async fn auto_clean_removes_each_archived_part_once() {
    let (store, _dir) = file_store();
    let (inst, modem) = connected(config(store)).await;
    let idx = modem.deliver("10086", LONG);
    assert!(idx.len() >= 2);
    let b = wait("archived and removed", || {
        let b = inst.sms();
        let m = b.messages.first()?;
        (m.have == m.parts && !m.in_module).then_some(b)
    })
    .await;
    assert_eq!(b.messages[0].text, LONG);
    assert!(b.messages[0].unread && b.auto_clean);
    wait("module empty", || modem.stored().is_empty().then_some(())).await;
    let deletes = modem.sent("AT+CMGD=");
    assert!(deletes.iter().all(|c| c.ends_with(",0")), "{deletes:?}");
    assert_eq!(deletes.len(), idx.len(), "one delete per part: {deletes:?}");
}

/// A message whose +CMTI went to another port (the module's URC port is
/// the USB AT port while this runs on an AT channel inside the module) is
/// still picked up by the storage check, within SMS_CHECK_EVERY.
#[tokio::test(start_paused = true)]
async fn a_message_without_cmti_is_noticed() {
    let (inst, modem) = connected(config(Store::memory())).await;
    let pdu = encode_deliver(&DeliverOptions {
        service_center: "+8613800100500".into(),
        sender: "10086".into(),
        text: "no +CMTI for this one".into(),
        time: OffsetDateTime::now_utc(),
        concat_reference: 7,
    })
    .unwrap();
    let t0 = tokio::time::Instant::now();
    modem.put(0, &pdu[0]);
    let b = wait("listed by the storage check", || inst.sms().messages.first().cloned()).await;
    assert_eq!(b.text, "no +CMTI for this one");
    assert!(t0.elapsed() <= Duration::from_secs(31), "the storage check, not the 10-minute listing: {:?}", t0.elapsed());
}

/// AT+CNMI that is already right is set again, unchanged, on the
/// capability's own channel: Fibocom's atrouter announces +CMTI only on the
/// port that set it last (FM650, 2026-12-11).
#[tokio::test]
async fn cnmi_is_set_again_on_its_own_channel() {
    let (_inst, modem) = connected(config(Store::memory())).await;
    wait("CNMI set again", || (!modem.sent("AT+CNMI=").is_empty()).then_some(())).await;
    assert_eq!(modem.sent("AT+CNMI="), vec!["AT+CNMI=2,1,0,0,0".to_string()]);
}

#[test]
fn cnmi_values_are_plain_numbers_only() {
    assert_eq!(crate::sms::cnmi_values(&["+CNMI: 2,1,0,0,0"]).as_deref(), Some("2,1,0,0,0"));
    assert_eq!(crate::sms::cnmi_values(&["+cnmi:1,1"]).as_deref(), Some("1,1"));
    assert_eq!(crate::sms::cnmi_values(&["+CNMI: 2,1,\"x\""]), None);
    assert_eq!(crate::sms::cnmi_values(&["+CNMI: 2,,0"]), None);
    assert_eq!(crate::sms::cnmi_values(&["OK"]), None);
}

/// Inside a module, the capability makes the module send URCs to every port
/// when its profile says so (QDC507: "all"), and only when it differs; in
/// the app it leaves the setting alone.
#[tokio::test]
async fn urc_port_inside_a_module() {
    for (place, start, writes) in [(Place::Module, "usbat", 1), (Place::Module, "all", 0), (Place::Host, "usbat", 0)] {
        let modem = Modem::new();
        modem.with(|s| {
            s.model = "QDC507".into();
            s.urcport = start.into();
        });
        let inst = Instance::start(Config { place, ..config(Store::memory()) });
        inst.attach(modem.connect());
        ready(&inst).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sent = modem.sent(r#"AT+QURCCFG="URCPORT","#);
        assert_eq!(sent.len(), writes, "{place:?} from {start}: {sent:?}");
        if writes > 0 {
            assert_eq!(sent[0], r#"AT+QURCCFG="URCPORT","ALL""#);
            modem.with(|s| assert_eq!(s.urcport, "all"));
        }
    }
}

/// Inside a module, the capability turns the module's USB sound card off
/// when its profile says so (QDC507: install.usb_audio_off, switch 7), only
/// that switch and only when on; in the app it leaves the card alone.
#[tokio::test]
async fn usb_sound_card_off_inside_a_module() {
    for (place, start, want) in [
        (Place::Module, "0x2C7C,0x125,1,1,1,1,1,1,1", Some("0x2C7C,0x125,1,1,1,1,1,1,0")),
        (Place::Module, "0x2C7C,0x125,1,1,1,1,1,1,0", None),
        (Place::Host, "0x2C7C,0x125,1,1,1,1,1,1,1", None),
    ] {
        let modem = Modem::new();
        modem.with(|s| {
            s.model = "QDC507".into();
            s.usbcfg = start.into();
        });
        let inst = Instance::start(Config { place, ..config(Store::memory()) });
        inst.attach(modem.connect());
        ready(&inst).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sent = modem.sent(r#"AT+QCFG="USBCFG","#);
        match want {
            Some(w) => {
                assert_eq!(sent.len(), 1, "{place:?} from {start}: {sent:?}"); // the log is upper case
                modem.with(|s| assert_eq!(s.usbcfg, w));
            }
            None => {
                assert!(sent.is_empty(), "{place:?} from {start}: {sent:?}");
                modem.with(|s| assert_eq!(s.usbcfg, start));
            }
        }
    }
}

#[tokio::test]
async fn without_a_durable_archive_or_with_keep_messages_stay() {
    let (file, dir) = file_store();
    for (store, keep) in [(Store::memory(), false), (file, true)] {
        let (inst, modem) = connected(Config { keep_in_module: keep, ..config(store) }).await;
        modem.deliver("10086", "keep me");
        let b = wait("received", || (!inst.sms().messages.is_empty()).then(|| inst.sms())).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!b.auto_clean);
        assert!(b.messages[0].in_module);
        assert_eq!(modem.stored().len(), 1);
        assert!(modem.sent("AT+CMGD").is_empty());
    }
    drop(dir);
}

#[tokio::test]
async fn reclaim_reads_the_slot_again_and_leaves_drafts() {
    let (store, _dir) = file_store();
    let modem = Modem::new();
    // no manager on this session: reclaim is driven by hand
    let inst = Instance::start(config(store));
    let s = modemist_at::Session::new(modem.connect());
    let scope = "iccid:1";
    let mk = |text: &str| {
        encode_deliver(&DeliverOptions { sender: "10086".into(), text: text.into(), ..DeliverOptions::default() })
            .unwrap()
            .remove(0)
    };
    let (p, q) = (mk("archived one"), mk("something else"));
    // the archive says P is in slot 3, but slot 3 now holds Q
    modem.with(|st| {
        st.stored.insert(3, (1, q.clone()));
    });
    inst.inner
        .store
        .sync_parts(scope, &[], &[Listed { storage: "ME".into(), index: 3, stat: 1, pdu: p.clone() }])
        .unwrap();
    let mut ctx = SmsCtx::default();
    assert!(!inst.inner.reclaim(&s, scope, &mut ctx).await);
    assert!(modem.sent("AT+CMGR=3").len() == 1 && modem.sent("AT+CMGD").is_empty());
    assert_eq!(inst.inner.store.parts(scope)[0].storage, "ME", "still marked in the module");
    // one try per part per connection
    assert!(!inst.inner.reclaim(&s, scope, &mut ctx).await);
    assert_eq!(modem.sent("AT+CMGR=3").len(), 1);

    // the slot holds P again: deleted with delflag 0, location cleared
    modem.with(|st| {
        st.stored.insert(3, (1, p.clone()));
    });
    let mut ctx = SmsCtx::default();
    assert!(inst.inner.reclaim(&s, scope, &mut ctx).await);
    assert_eq!(modem.sent("AT+CMGD="), vec!["AT+CMGD=3,0".to_string()]);
    assert_eq!(inst.inner.store.parts(scope)[0].storage, "");

    // drafts and sent messages in the module are not ours to remove
    let draft = mk("a draft");
    modem.with(|st| {
        st.stored.insert(5, (2, draft.clone()));
    });
    inst.inner
        .store
        .sync_parts(scope, &[], &[Listed { storage: "ME".into(), index: 5, stat: 2, pdu: draft }])
        .unwrap();
    assert!(!inst.inner.reclaim(&s, scope, &mut ctx).await);
    assert_eq!(modem.stored(), vec![5]);
}

#[tokio::test]
async fn a_failed_delete_is_tried_once_per_connection() {
    let (store, _dir) = file_store();
    let modem = Modem::new();
    modem.with(|st| st.fail_cmgd = true);
    let inst = Instance::start(config(store));
    inst.attach(modem.connect());
    ready(&inst).await;
    modem.deliver("10086", "stuck");
    wait("received", || inst.sms().messages.first().map(|m| m.in_module).filter(|x| *x)).await;
    wait("one try", || (modem.sent("AT+CMGD=").len() == 1).then_some(())).await;
    inst.inner.sms_tx.try_send(SmsJob::Full).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(modem.sent("AT+CMGD=").len(), 1, "not again on this connection");
    assert!(inst.sms().messages[0].in_module);

    // a new connection tries again
    modem.with(|st| st.fail_cmgd = false);
    let next = inst.attach(modem.connect());
    drop(next);
    wait("deleted on the new connection", || modem.stored().is_empty().then_some(())).await;
    wait("archived", || inst.sms().messages.first().filter(|m| !m.in_module).map(|_| ())).await;
}

#[tokio::test]
async fn messages_follow_the_sim() {
    let (inst, modem) = connected(config(Store::memory())).await;
    modem.deliver("10086", "message for SIM A");
    wait("A message", || (inst.sms().messages.len() == 1).then_some(())).await;
    modem.with(|st| st.iccid = "89860099999999999999".into());
    inst.inner.sms_tx.try_send(SmsJob::Full).unwrap();
    // the module's own storage keeps A's message, but it belongs to A
    wait("SIM B sees nothing of A", || {
        let b = inst.sms();
        (b.sim == "iccid:89860099999999999999" && b.messages.is_empty()).then_some(())
    })
    .await;
    modem.with(|st| st.iccid = "89860012345678901234".into());
    inst.inner.sms_tx.try_send(SmsJob::Full).unwrap();
    wait("back to A", || {
        let b = inst.sms();
        (b.sim == "iccid:89860012345678901234" && b.messages.len() == 1).then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_sim_slot_switch_shows_the_other_card() {
    let (inst, modem) = connected(config(Store::memory())).await;
    modem.with(|st| st.other_iccid = "89860099999999999999".into());
    modem.deliver("10086", "message for SIM A");
    wait("A message", || (inst.sms().messages.len() == 1).then_some(())).await;
    let mut p = serde_json::Map::new();
    p.insert("slot".into(), json!(2));
    inst.set_feature("sim_slot", "default", &p, true).await.unwrap();
    // no AT+CPMS count change and no +CMTI: the poll after the switch notices it
    wait("the other card's ICCID", || (inst.state().identity.iccid == "89860099999999999999").then_some(())).await;
    wait("its own messages", || {
        let b = inst.sms();
        (b.sim == "iccid:89860099999999999999" && b.messages.is_empty()).then_some(())
    })
    .await;
    // and back, from the AT terminal this time
    inst.exec("AT+QUIMSLOT=1", Duration::from_secs(3), true, "").await.unwrap();
    wait("back to A", || {
        let b = inst.sms();
        (inst.state().identity.iccid == "89860012345678901234" && b.sim == "iccid:89860012345678901234" && b.messages.len() == 1).then_some(())
    })
    .await;
}

#[tokio::test]
async fn another_card_put_in_is_noticed() {
    let (inst, modem) = connected(config(Store::memory())).await;
    modem.with(|st| st.no_sim = true);
    inst.inner.refresh();
    wait("no SIM", || (inst.state().sim == "NOT INSERTED").then_some(())).await;
    modem.with(|st| {
        st.no_sim = false;
        st.iccid = "89860099999999999999".into();
    });
    inst.inner.refresh();
    wait("the new card", || {
        (inst.state().sim == "READY" && inst.state().identity.iccid == "89860099999999999999" && inst.sms().sim == "iccid:89860099999999999999")
            .then_some(())
    })
    .await;
}

#[test]
fn build_messages_partial() {
    let day = time::Date::from_calendar_date(2026, time::Month::December, 2).unwrap();
    let when = OffsetDateTime::new_utc(day, time::Time::MIDNIGHT).to_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap());
    let pdus = encode_deliver(&DeliverOptions {
        sender: "95588".into(),
        text: "账户变动提醒".repeat(30),
        time: when,
        concat_reference: 9,
        ..DeliverOptions::default()
    })
    .unwrap();
    assert!(pdus.len() >= 3);
    let t0 = OffsetDateTime::now_utc();
    let part = |pdu: &str, index: i32, unread: bool, seen: OffsetDateTime| Part {
        hash: hash_pdu(pdu),
        pdu: pdu.to_uppercase(),
        stat: 1,
        unread,
        storage: "ME".into(),
        index,
        first_seen: seen,
    };
    let parts = vec![
        part(&pdus[2], 7, true, t0),
        part(&pdus[0], 5, false, t0 + time::Duration::minutes(1)),
        Part { hash: hash_pdu("00ZZ"), pdu: "00ZZ".into(), stat: 1, unread: false, storage: "ME".into(), index: 9, first_seen: t0 },
    ];
    let got = build_messages(&parts);
    assert_eq!(got.len(), 2);
    let long = got.iter().find(|m| m.error.is_empty()).unwrap();
    let bad = got.iter().find(|m| !m.error.is_empty()).unwrap();
    assert_eq!(long.id, format!("m-{}", &hash_pdu(&pdus[2])[..12]), "id from the part seen first");
    assert_eq!((long.have, long.parts as usize), (2, pdus.len()));
    assert!(long.unread && long.text.contains("[…]") && long.locations.len() == 2);
    assert_eq!(long.peer, "95588");
    assert_eq!(serde_json::to_value(long).unwrap()["time"], json!("2026-12-02T08:00:00+08:00"));
    assert!(bad.error.starts_with("cannot decode") && bad.locations[0].index == 9);
}

// ------------------------------------------------------------------ calls

fn clcc(index: i64, incoming: bool, state: i64, number: &str) -> ClccCall {
    ClccCall { index, incoming, state, mode: 0, multiparty: false, number: number.into() }
}

#[tokio::test]
async fn ring_grace_then_missed() {
    let inst = Instance::start(config(Store::memory()));
    let i = &inst.inner;
    i.call_urc("RING");
    assert_eq!(i.call_snapshot().status, INCOMING);
    i.call_urc(r#"+CLIP: "13800000001",129"#);
    assert_eq!(i.call_snapshot().number, "13800000001");
    let t = Instant::now();
    // the list does not show the call yet: it stays while the ring is fresh
    for _ in 0..3 {
        i.apply_calls(vec![], t + Duration::from_secs(1));
    }
    assert_eq!(i.call_snapshot().status, INCOMING);
    // past the grace: one empty read may be a race, two end it
    i.apply_calls(vec![], t + Duration::from_secs(9));
    assert_eq!(i.call_snapshot().status, INCOMING);
    i.apply_calls(vec![], t + Duration::from_secs(10));
    assert_eq!(i.call_snapshot().status, IDLE);
    let c = inst.calls();
    assert_eq!(c.log.len(), 1);
    let r = &c.log[0];
    assert_eq!((r.result.as_str(), r.new, r.number.as_str()), ("missed", true, "13800000001"));
    assert!(r.ended_at.is_some() && r.answered_at.is_none());
    inst.inner.mark_calls_seen().unwrap();
    assert!(!inst.calls().log[0].new);
}

#[tokio::test]
async fn listed_calls_end_after_two_empty_reads_and_answers_count() {
    let inst = Instance::start(config(Store::memory()));
    let i = &inst.inner;
    let t = Instant::now();
    // a call started elsewhere (the AT terminal): out, alerting, then active
    i.apply_calls(vec![clcc(1, false, 3, "10086")], t);
    let st = i.call_snapshot();
    assert_eq!((st.status.as_str(), st.direction.as_str(), st.number.as_str()), ("alerting", "out", "10086"));
    assert_eq!(st.calls.len(), 1);
    i.apply_calls(vec![clcc(1, false, 0, "10086")], t);
    assert_eq!(i.call_snapshot().status, ACTIVE);
    // listed: no grace; two empty reads end it
    i.apply_calls(vec![], t);
    assert_eq!(i.call_snapshot().status, ACTIVE);
    i.apply_calls(vec![], t);
    let st = i.call_snapshot();
    assert_eq!(st.status, IDLE);
    assert!(st.calls.is_empty());
    let r = &inst.calls().log[0];
    assert_eq!((r.result.as_str(), r.direction.as_str()), ("answered", "out"));
    assert!(r.answered_at.is_some());

    // two calls at once: "other", answered if any is active
    i.apply_calls(vec![clcc(1, true, 0, "1"), clcc(2, true, 5, "2")], t);
    assert_eq!(i.call_snapshot().status, OTHER);
    i.call_urc("NO CARRIER");
    assert_eq!(i.call_snapshot().status, IDLE);
    assert_eq!(inst.calls().log[0].result, "answered");
}

#[tokio::test]
async fn dial_grace_busy_reject_and_validation() {
    let (inst, modem) = connected(config(Store::memory())).await;
    let i = &inst.inner;
    for bad in ["", "10086;AT+CFUN=0", "abc", &"1".repeat(41)] {
        let e = inst.dial(bad).await.unwrap_err();
        assert_eq!(e.error.status(), 400, "{bad:?}");
    }
    assert!(modem.sent("ATD").is_empty());
    assert_eq!(inst.send_dtmf("1;").await.unwrap_err().status(), 400);
    assert_eq!(inst.send_dtmf("1").await.unwrap_err().status(), 409, "keys need an answered call");
    assert_eq!(inst.answer().await.unwrap_err().error.status(), 409);
    assert_eq!(inst.hangup().await.unwrap_err().error.status(), 409);

    let st = inst.dial("100 86").await.unwrap();
    assert_eq!((st.status.as_str(), st.number.as_str()), (DIALING, "10086"));
    assert_eq!(modem.sent("ATD10086;").len(), 1);
    assert_eq!(inst.dial("10010").await.unwrap_err().error.status(), 409, "one call at a time");
    // a new outgoing call may take a while to show in AT+CLCC
    let t = Instant::now();
    i.apply_calls(vec![], t + Duration::from_secs(1));
    i.apply_calls(vec![], t + Duration::from_secs(2));
    assert_eq!(i.call_snapshot().status, DIALING);
    i.call_urc("BUSY");
    assert_eq!(i.call_snapshot().status, IDLE);
    assert_eq!(inst.calls().log[0].result, "busy");

    // incoming, listed, hung up here: rejected
    i.apply_calls(vec![clcc(1, true, 4, "13800000003")], Instant::now());
    assert_eq!(i.call_snapshot().status, INCOMING);
    inst.hangup().await.unwrap();
    assert_eq!(modem.sent("AT+CHUP").len(), 1);
    i.apply_calls(vec![], Instant::now());
    i.apply_calls(vec![], Instant::now());
    let log = inst.calls().log;
    assert_eq!((log[0].result.as_str(), log[0].new), ("rejected", false));
    assert_eq!(log.len(), 2);
    // the log entry of a finished call can be deleted, once
    inst.inner.delete_call_log(log[0].id).unwrap();
    assert_eq!(inst.inner.delete_call_log(log[0].id).unwrap_err().status(), 404);

    // keys during an answered call: the RM520N profile quotes the key
    i.apply_calls(vec![clcc(1, false, 0, "10086")], Instant::now());
    inst.send_dtmf("1#").await.unwrap();
    assert_eq!(modem.sent("AT+VTS="), vec![r##"AT+VTS="1""##.to_string(), r##"AT+VTS="#""##.to_string()]);
    assert_eq!(inst.inner.delete_call_log(i.call_snapshot().log_id).unwrap_err().status(), 409, "the current call");
}

#[test]
fn numbers_and_keys() {
    use crate::calls::{dialable, dtmf_keys};
    assert!(dialable("+8613800138000") && dialable("*#06#") && !dialable("+") && !dialable("1+2"));
    assert!(dtmf_keys("0123456789*#ABCDabcd") && !dtmf_keys("") && !dtmf_keys("E") && !dtmf_keys(&"1".repeat(33)));
}

// ------------------------------------------------------------------ AT, guard, pairing, reconnects

#[tokio::test]
async fn the_guard_maps_to_status_codes() {
    let (inst, modem) = connected(config(Store::memory())).await;
    let e = inst.exec(r#"AT+QCFG="usbnet",1"#, Duration::from_secs(2), false, "").await.unwrap_err();
    assert_eq!((e.status(), e.guard().unwrap().level.name()), (409, "warning"));
    let e = inst.exec("AT+GTUSBMODE=28", Duration::from_secs(2), false, "").await.unwrap_err();
    assert_eq!((e.status(), e.guard().unwrap().level.name()), (409, "danger"));
    let e = inst.exec(r#"AT+EGMR=1,7,"1""#, Duration::from_secs(2), true, "").await.unwrap_err();
    assert_eq!((e.status(), e.guard().unwrap().level.name()), (403, "blocked"));
    assert!(modem.sent("AT+QCFG").is_empty() && modem.sent("AT+GTUSBMODE").is_empty() && modem.sent("AT+EGMR").is_empty());
    let r = inst.exec(r#"AT+QCFG="usbnet",1"#, Duration::from_secs(2), true, "").await.unwrap();
    assert!(r.ok());
    // a feature's own level needs force too (bands: warn)
    let params = json!({"bands": [1, 3]});
    let (_, e) = inst.set_feature("bands", "lte", params.as_object().unwrap(), false).await.unwrap_err();
    assert_eq!(e.status(), 409);
    let (_, e) = inst.set_feature("no_such", "", &serde_json::Map::new(), true).await.unwrap_err();
    assert_eq!(e.status(), 404);
    // the terminal turning the radio off is the user's choice
    inst.exec("AT+CFUN=4", Duration::from_secs(2), false, "").await.unwrap();
    assert!(inst.state().radio_off_by_user);
}

async fn call(router: &axum::Router, method: &str, path: &str, auth: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let mut req = Request::builder().method(method).uri(path).header("host", "127.0.0.1:7280");
    if let Some(a) = auth {
        req = req.header("authorization", format!("Bearer {a}"));
    }
    let req = match body {
        Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())).unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn pairing_inside_a_module() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret");
    let (inst, _modem) =
        connected(Config { place: Place::Module, secret_file: Some(secret.clone()), ..config(Store::memory()) }).await;
    let r = inst.router();
    let at = format!("/api/v1/modules/{}/at", inst.id());
    let cmd = json!({"cmd": "AT+CSQ"});

    // no secret written yet: nobody is paired
    let (s, v) = call(&r, "POST", &at, Some("anything"), Some(cmd.clone())).await;
    assert_eq!((s, v["error"].as_str()), (403, Some("pairing needed")));
    let good = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    std::fs::write(&secret, format!("{good}\n")).unwrap();
    let (s, _) = call(&r, "POST", &at, None, Some(cmd.clone())).await;
    assert_eq!(s, 403);
    let (s, _) = call(&r, "POST", &at, Some("0011"), Some(cmd.clone())).await;
    assert_eq!(s, 403);
    let (s, v) = call(&r, "POST", &at, Some(good), Some(cmd.clone())).await;
    assert_eq!((s, v["ok"].clone()), (200, json!(true)), "{v}");

    let (_, v) = call(&r, "GET", "/api/v1/info", None, None).await;
    assert_eq!((v["place"].clone(), v["abilities"]["at"].clone(), v["paired"].clone()), (json!("module"), json!(false), json!(false)));
    let (_, v) = call(&r, "GET", "/api/v1/info", Some(good), None).await;
    assert_eq!((v["abilities"]["at"].clone(), v["paired"].clone()), (json!(true), json!(true)));
    // everything else is open to the page on the module's address
    let (s, _) = call(&r, "GET", &format!("/api/v1/modules/{}/sms", inst.id()), None, None).await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn routes_and_status_codes() {
    let (inst, _modem) = connected(config(Store::memory())).await;
    let r = inst.router();
    let m = |p: &str| format!("/api/v1/modules/{}{p}", inst.id());
    for (method, path, body, want) in [
        ("GET", "/api/v1/modules/00000000/state".to_string(), None, 404),
        ("GET", "/nothing/here".to_string(), None, 404),
        ("POST", m("/at"), Some(json!({"cmd": "ATI\r\nAT+CFUN=0"})), 400),
        ("POST", m("/radio"), Some(json!({})), 400),
        ("POST", m("/calls"), Some(json!({"number": "bad"})), 400),
        ("POST", m("/calls/answer"), Some(json!({})), 409),
        ("POST", m("/calls/seen"), Some(json!({})), 200),
        ("DELETE", m("/calls/log/x"), None, 400),
        ("DELETE", m("/calls/log/7"), None, 404),
        ("GET", m("/calls/audio?refresh=1"), None, 200),
        ("POST", m("/calls/sound"), Some(json!({"type": "answer", "sdp": "v=0"})), 400),
        ("POST", m("/calls/sound"), Some(json!({"type": "offer", "sdp": "v=0"})), 400),
        ("DELETE", m("/calls/sound"), None, 200),
        ("POST", m("/sms/m-nothing/read"), Some(json!({})), 404),
        ("DELETE", m("/sms/s-9"), None, 404),
        ("GET", m("/features/serving_cell"), None, 200),
        ("GET", m("/features/setup.usb"), None, 404),
        ("POST", m("/apn"), Some(json!({"apn": "bad apn"})), 400),
    ] {
        let (s, v) = call(&r, method, &path, None, body).await;
        assert_eq!(s, want, "{method} {path}: {v}");
    }
    // the page
    let get = |host: &'static str, uri: &'static str| Request::builder().uri(uri).header("host", host).body(Body::empty()).unwrap();
    let res = r.clone().oneshot(get("localhost", "/")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    // a module address that was not given is a foreign host
    let res = r.clone().oneshot(get("192.168.225.1:7280", "/api/v1/modules")).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let with_host = Instance::start(Config { hosts: vec!["192.168.225.1".into()], ..config(Store::memory()) }).router();
    let res = with_host.clone().oneshot(get("192.168.225.1:7280", "/api/v1/modules")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = with_host.oneshot(get("192.168.1.9:7280", "/api/v1/modules")).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn reconnects_keep_the_id_and_detach_disconnects() {
    let modem = Modem::new();
    let inst = Instance::start(config(Store::memory()));
    assert!(inst.modules().modules.is_empty() && inst.id().is_empty());
    assert!(matches!(inst.at().exec("AT", Duration::from_secs(1)).await, Err(modemist_at::Error::Closed(_))));
    let conn = inst.attach(modem.connect());
    ready(&inst).await;
    let id = inst.id();
    assert_eq!(id, module_id("imei:860000000000001"));
    let mut ev = inst.subscribe();
    // raw AT for the wizard: no guard
    let r = inst.at().exec(r#"AT+QCFG="usbnet",1"#, Duration::from_secs(2)).await.unwrap();
    assert!(r.ok());

    // a stream that ends at once replaces the first one
    let (a, b) = tokio::io::duplex(64);
    drop(b);
    let conn2 = inst.attach(a);
    conn.closed().await;
    conn2.closed().await;
    wait("disconnected", || (!inst.state().connected).then_some(())).await;
    let l = inst.modules();
    assert_eq!((l.modules[0].id.as_str(), l.modules[0].connected), (id.as_str(), false));
    let mut saw = false;
    while let Ok(e) = ev.try_recv() {
        if let EventKind::Modules(l) = &e.kind {
            saw |= !l.modules[0].connected;
        }
    }
    assert!(saw, "a modules event says the module is gone");

    inst.attach(modem.connect());
    ready(&inst).await;
    assert_eq!(inst.id(), id);
    inst.detach();
    wait("detached", || (!inst.state().connected).then_some(())).await;
}

#[tokio::test]
async fn without_an_imei_the_fallback_key_names_the_module() {
    for fallback in [None, Some("serial:/dev/smd8".to_string())] {
        let modem = Modem::new();
        modem.with(|st| st.imei.clear());
        let inst = Instance::start(Config { fallback_key: fallback.clone(), ..config(Store::memory()) });
        inst.attach(modem.connect());
        ready(&inst).await;
        match &fallback {
            None => assert!(inst.id().is_empty() && inst.modules().modules.is_empty()),
            Some(k) => assert_eq!(inst.id(), module_id(k)),
        }
    }
}

#[tokio::test]
async fn info_and_events_as_values() {
    let (inst, modem) = connected(config(Store::memory())).await;
    let info = inst.info(false);
    assert_eq!((info.program, info.api, info.place, info.connected), ("modemist-cap", 1, Place::Host, true));
    assert!(info.abilities.at && info.abilities.sms && !info.abilities.sound && !info.abilities.https);
    let mut ev = inst.subscribe();
    modem.inject("+QIND: \"FOTA\",\"START\"");
    let e = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let e = ev.recv().await.unwrap();
            if matches!(&e.kind, EventKind::Urc(l) if l.starts_with("+QIND")) {
                return e;
            }
        }
    })
    .await
    .unwrap();
    let j = serde_json::to_value(&e).unwrap();
    assert_eq!((j["type"].clone(), j["module"].clone()), (json!("urc"), json!(inst.id())));
    assert!(j["time"].is_string());
}

// ------------------------------------------------------------------ call sound

#[cfg(feature = "sound")]
async fn page_offer() -> String {
    use str0m::media::{Direction, MediaKind};
    use str0m::{Candidate, RtcConfig};
    let mut rtc = RtcConfig::new().clear_codecs().enable_pcmu(true, false).build(std::time::Instant::now());
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    rtc.add_local_candidate(Candidate::host(sock.local_addr().unwrap(), "udp").unwrap());
    let mut api = rtc.sdp_api();
    api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let (offer, _pending) = api.apply().unwrap();
    offer.to_sdp_string()
}

#[cfg(feature = "sound")]
#[tokio::test]
async fn call_sound_follows_the_call() {
    let source: Arc<dyn modemist_media::Source> = Arc::new(modemist_media::Loopback::default());
    let (inst, _modem) = connected(Config { sound: Some(source), ..config(Store::memory()) }).await;
    assert!(inst.info(false).abilities.sound);
    let i = &inst.inner;
    let answer = i.open_sound(&page_offer().await).await.unwrap();
    assert!(answer.contains("m=audio") && answer.contains("PCMU"), "{answer}");
    let attached = || inst.calls().sound.stats.as_ref().and_then(|s| s["attached"].as_bool()).unwrap_or(false);
    assert!(inst.calls().sound.connected && !attached());
    // answered: the source is attached; over: detached
    i.apply_calls(vec![clcc(1, true, 0, "10086")], Instant::now());
    wait("attached", || attached().then_some(())).await;
    i.call_urc("NO CARRIER");
    wait("detached", || (!attached()).then_some(())).await;
    // a second offer replaces the first connection; closing ends it
    i.open_sound(&page_offer().await).await.unwrap();
    i.close_sound();
    assert!(!inst.calls().sound.connected);
}

#[cfg(feature = "sound")]
#[tokio::test]
async fn call_sound_without_a_source_says_why() {
    let (inst, _modem) = connected(config(Store::memory())).await;
    let i = &inst.inner;
    i.open_sound(&page_offer().await).await.unwrap();
    i.apply_calls(vec![clcc(1, false, 0, "10086")], Instant::now());
    wait("an error", || (!inst.calls().sound.error.is_empty()).then_some(())).await;
    assert!(inst.calls().sound.error.contains("no call sound source"), "{:?}", inst.calls().sound);
    let e = i.open_sound("v=0\r\n").await.unwrap_err();
    assert_eq!(e.status(), 400);
}

/// Inside a module with a sound stream, the capability carries the call
/// sound itself: its audio state is module_ready whatever the profile's
/// template (the QDC507's root_uac_route is for a computer). In the app, or
/// without a stream, the template decides.
#[cfg(feature = "sound")]
#[tokio::test]
async fn call_sound_inside_a_module() {
    for (place, with_source, want) in [
        (Place::Module, true, crate::audio::MODULE_READY),
        (Place::Module, false, crate::audio::NOT_BUILT),
        (Place::Host, true, crate::audio::NOT_BUILT),
    ] {
        let modem = Modem::new();
        modem.with(|s| s.model = "QDC507".into());
        let source: Option<Arc<dyn modemist_media::Source>> =
            with_source.then(|| Arc::new(modemist_media::Loopback::default()) as Arc<dyn modemist_media::Source>);
        let inst = Instance::start(Config { place, sound: source, ..config(Store::memory()) });
        inst.attach(modem.connect());
        ready(&inst).await;
        let st = inst.audio_status(false).await.unwrap();
        assert_eq!(st.state, want, "{place:?} source={with_source}: {st:?}");
    }
}

/// A loopback that counts how often it is opened and closed.
#[cfg(feature = "sound")]
#[derive(Clone, Default)]
struct Counted {
    opens: Arc<std::sync::atomic::AtomicUsize>,
    closes: Arc<std::sync::atomic::AtomicUsize>,
    /// The USB ids it was made for (the card path).
    ids: Option<(u16, u16)>,
}

#[cfg(feature = "sound")]
struct CountedEp {
    ep: modemist_media::LoopEndpoint,
    closes: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(feature = "sound")]
impl modemist_media::Endpoint for CountedEp {
    fn read_frame<'a>(
        &'a self,
        buf: &'a mut modemist_media::Frame,
    ) -> modemist_media::BoxFuture<'a, std::result::Result<(), modemist_media::Error>> {
        self.ep.read_frame(buf)
    }
    fn write_frame(&self, frame: &modemist_media::Frame) {
        self.ep.write_frame(frame)
    }
    fn close(&self) {
        self.closes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.ep.close()
    }
}

#[cfg(feature = "sound")]
impl modemist_media::Source for Counted {
    fn name(&self) -> String {
        match self.ids {
            Some((v, p)) => format!("card {v:04x}:{p:04x}"),
            None => "counted".into(),
        }
    }
    fn open(&self) -> modemist_media::BoxFuture<'_, std::result::Result<Box<dyn modemist_media::Endpoint>, modemist_media::Error>> {
        self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ep = CountedEp { ep: modemist_media::Loopback::default().endpoint(), closes: self.closes.clone() };
        Box::pin(async move { Ok(Box::new(ep) as Box<dyn modemist_media::Endpoint>) })
    }
}

#[cfg(feature = "sound")]
impl Counted {
    fn opens(&self) -> usize {
        self.opens.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn closes(&self) -> usize {
        self.closes.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The source opens at the ring (the module routes the call's sound before
/// it is answered), stays open while the page reconnects, and closes once
/// the call is over; a missed call opens and closes it too.
#[cfg(feature = "sound")]
#[tokio::test]
async fn call_sound_opens_at_the_ring() {
    let src = Counted::default();
    let (inst, _modem) = connected(Config { sound: Some(Arc::new(src.clone())), ..config(Store::memory()) }).await;
    let i = &inst.inner;
    let attached = || inst.calls().sound.stats.as_ref().and_then(|s| s["attached"].as_bool()).unwrap_or(false);

    // ringing, no page yet: opened
    i.apply_calls(vec![clcc(1, true, 4, "10086")], Instant::now());
    wait("opened at the ring", || (src.opens() == 1).then_some(())).await;
    i.open_sound(&page_offer().await).await.unwrap();
    assert!(!attached(), "not answered yet");
    // answered: the same endpoint is attached
    i.apply_calls(vec![clcc(1, true, 0, "10086")], Instant::now());
    wait("attached", || attached().then_some(())).await;
    // the page goes and comes back: the endpoint stays open
    i.close_sound();
    i.open_sound(&page_offer().await).await.unwrap();
    wait("attached again", || attached().then_some(())).await;
    assert_eq!((src.opens(), src.closes()), (1, 0));
    // over: closed
    i.call_urc("NO CARRIER");
    wait("closed", || (src.closes() == 1).then_some(())).await;
    assert!(!attached());

    // a missed call (rings, then gone)
    i.apply_calls(vec![clcc(1, true, 4, "10010")], Instant::now());
    wait("opened again", || (src.opens() == 2).then_some(())).await;
    i.apply_calls(vec![], Instant::now());
    wait("closed again", || (src.closes() == 2).then_some(())).await;
    assert!(inst.calls().sound.error.is_empty(), "{:?}", inst.calls().sound);
}

/// In the app: a module whose call audio is ready on its USB sound card gets
/// the card the app finds by the module's USB ids; not ready, it says why.
#[cfg(feature = "sound")]
#[tokio::test]
async fn call_sound_on_the_modules_card() {
    let made = Arc::new(Mutex::new(Vec::<(u16, u16)>::new()));
    let m = made.clone();
    let card: CardSource = Arc::new(move |vid, pid| {
        m.lock().unwrap().push((vid, pid));
        Arc::new(Counted { ids: Some((vid, pid)), ..Counted::default() }) as Arc<dyn modemist_media::Source>
    });
    let device = DeviceInfo { port: "test".into(), vid: 0x2c7c, pid: 0x0800, ..DeviceInfo::default() };
    let (inst, _modem) = connected(Config { sound_card: Some(card), device, ..config(Store::memory()) }).await;
    assert!(inst.info(false).abilities.sound);
    let i = &inst.inner;

    // not ready: no card, the reason is given
    i.set_audio(crate::audio::AudioStatus {
        template: "uac_at".into(),
        state: crate::audio::NEEDS_SETUP.into(),
        reason: "the module's USB sound card is off".into(),
        steps: vec![],
    });
    i.open_sound(&page_offer().await).await.unwrap();
    i.apply_calls(vec![clcc(1, true, 4, "10086")], Instant::now());
    wait("why", || (!inst.calls().sound.error.is_empty()).then_some(())).await;
    assert!(inst.calls().sound.error.contains("sound card is off"), "{:?}", inst.calls().sound);
    assert!(made.lock().unwrap().is_empty());
    i.apply_calls(vec![], Instant::now());

    // ready: the card by the module's ids, attached once answered
    i.set_audio(crate::audio::AudioStatus {
        template: "uac_at".into(),
        state: crate::audio::MODULE_READY.into(),
        ..Default::default()
    });
    i.apply_calls(vec![clcc(1, true, 0, "10086")], Instant::now());
    let attached = || inst.calls().sound.stats.as_ref().and_then(|s| s["attached"].as_bool()).unwrap_or(false);
    wait("attached", || attached().then_some(())).await;
    assert_eq!(made.lock().unwrap().as_slice(), &[(0x2c7c, 0x0800)]);
    let st = inst.calls().sound.stats.unwrap();
    assert_eq!(st["source"], json!("card 2c7c:0800"));
    assert!(inst.calls().sound.error.is_empty());
}
