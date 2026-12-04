//! Tests: the Go `check_test.go` cases plus apply / runner / store, on a
//! scripted fake module (state set by the test, canned AT answers keyed by
//! command, a simulated restart).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use modemist_at::Response;
use modemist_baseline::{Ims, PdpContext, Registration, Storage};
use modemist_profile::{Canned, Profile, Registry};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::Notify;

use super::*;
use crate::hostnet::Nic;

// ------------------------------------------------------------------ the fake

/// How the fake restarts.
#[derive(Clone, Copy)]
enum Reboot {
    /// Leaves USB for this long and comes back as a new connection.
    Usb(Duration),
    /// The port stays open; the module does not answer for this long.
    Serial(Duration),
}

struct FakeState {
    state: ModuleState,
    profile: Option<Arc<Profile>>,
    /// Read commands and their answers (last line = final result).
    answers: BTreeMap<String, String>,
    sms: SmsStatus,
    /// Commands not in `answers` (answered OK), in order.
    writes: Vec<String>,
    boots: u32,
    reboot: Reboot,
    down_until: Option<Instant>,
    /// The SIM has VoLTE; the carrier profile turns IMS on by itself.
    volte: bool,
    carrier_ims: bool,
    refreshes: u32,
}

struct Fake(Mutex<FakeState>);

const IMS_Q: &str = r#"AT+QCFG="ims""#;
const USBNET_Q: &str = r#"AT+QCFG="usbnet""#;
const MPDN_Q: &str = r#"AT+QMAP="MPDN_rule""#;
const MODE_Q: &str = r#"AT+QNWPREFCFG="mode_pref""#;

fn reg(stat: i64) -> Option<Registration> {
    Some(Registration { stat, name: String::new() })
}

fn ago(secs: i64) -> Option<OffsetDateTime> {
    Some(OffsetDateTime::now_utc() - time::Duration::seconds(secs))
}

fn profile(id: &str) -> Arc<Profile> {
    Registry::builtin().expect("built-in profiles").get(id).expect("profile").clone()
}

/// The four QMAP data-call rules; rule 0 dials by itself when `enabled`.
fn mpdn(enabled: bool) -> String {
    let e = u8::from(enabled);
    let mut s = format!("+QMAP: \"MPDN_rule\",0,{e},0,0,{e}\n");
    for r in 1..4 {
        s += &format!("+QMAP: \"MPDN_rule\",{r},0,0,0,0\n");
    }
    s + "OK"
}

impl Fake {
    /// An RM520N as Go's `fakemodem.New()`: QMI, IMS on and registered,
    /// auto dial off, registered for two minutes.
    fn new() -> Fake {
        let answers: BTreeMap<String, String> = [
            ("AT", "OK".to_string()),
            ("AT+QUIMSLOT?", "+QUIMSLOT: 1\nOK".into()),
            (USBNET_Q, "+QCFG: \"usbnet\",0\nOK".into()),
            (IMS_Q, "+QCFG: \"ims\",1,1\nOK".into()),
            (MPDN_Q, mpdn(false)),
            (r#"AT+QURCCFG="urcport""#, "+QURCCFG: \"urcport\",\"usbat\"\nOK".into()),
            ("AT+QTEMP", "+QTEMP:\"modem-lte-sub6-pa1\",\"41\"\n+QTEMP:\"cpuss-0-usr\",\"45\"\nOK".into()),
            (MODE_Q, "+QNWPREFCFG: \"mode_pref\",AUTO\nOK".into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let state = ModuleState {
            connected: true,
            ready: true,
            connected_at: ago(120),
            device: Some(DeviceInfo { name: "Quectel RM520N-GL".into(), vid: 0x2c7c, pid: 0x0801, bus: 1, address: 4, instance: String::new() }),
            manufacturer: "Quectel".into(),
            model: "RM520N-GL".into(),
            sim: "READY".into(),
            radio: Some(1),
            radio_off_by_user: false,
            operator: "CHINA MOBILE".into(),
            act_name: "5G SA".into(),
            lte: reg(1),
            nr: reg(1),
            cs: reg(1),
            ims: Some(Ims { registered: true, ..Ims::default() }),
            data: Some(DataState {
                up: false,
                contexts: vec![
                    PdpContext { cid: 1, pdp_type: "IPV4V6".into(), apn: "cmnet".into(), ..Default::default() },
                    PdpContext {
                        cid: 2,
                        pdp_type: "IPV4V6".into(),
                        apn: "ims".into(),
                        ims: true,
                        ..Default::default()
                    },
                ],
            }),
            registered_since: ago(120),
            inside_unreachable: false,
        };
        Fake(Mutex::new(FakeState {
            state,
            profile: Some(profile("quectel-rm520n")),
            answers,
            sms: SmsStatus { off: true, ..SmsStatus::default() },
            writes: vec![],
            boots: 1,
            reboot: Reboot::Usb(Duration::from_millis(300)),
            down_until: None,
            volte: true,
            carrier_ims: true,
            refreshes: 0,
        }))
    }

    /// As it comes from the shop (Go's `NewFresh`): IMS switch on "follow
    /// the carrier profile", which leaves it off for this SIM.
    fn fresh() -> Fake {
        let f = Fake::new();
        f.with(|s| {
            s.carrier_ims = false;
            s.answers.insert(IMS_Q.into(), "+QCFG: \"ims\",0,0\nOK".into());
            s.state.ims = Some(Ims::default());
        });
        f
    }

    fn with<T>(&self, f: impl FnOnce(&mut FakeState) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    fn set(&self, cmd: &str, answer: &str) {
        self.with(|s| s.answers.insert(cmd.into(), answer.into()));
    }

    fn writes(&self) -> Vec<String> {
        self.with(|s| s.writes.clone())
    }

    /// Finishes a restart once its time is up.
    fn tick(s: &mut FakeState) {
        let Some(t) = s.down_until else { return };
        if Instant::now() < t {
            return;
        }
        s.down_until = None;
        s.boots += 1;
        if let Reboot::Usb(_) = s.reboot {
            s.state.connected = true;
            s.state.ready = true;
            s.state.connected_at = Some(OffsetDateTime::now_utc());
        }
        Fake::boot(s);
    }

    /// Settings that take effect at start-up, as an RM520N does.
    fn boot(s: &mut FakeState) {
        let mut data_up = false;
        for w in s.writes.clone() {
            if let Some(v) = w.strip_prefix(r#"AT+QCFG="ims","#) {
                let setting: i64 = v.parse().unwrap();
                let on = s.volte && (setting == 1 || (setting == 0 && s.carrier_ims));
                s.answers.insert(IMS_Q.into(), format!("+QCFG: \"ims\",{setting},{}\nOK", u8::from(on)));
                s.state.ims = Some(Ims { registered: on, ..Ims::default() });
            } else if let Some(v) = w.strip_prefix(r#"AT+QCFG="usbnet","#) {
                s.answers.insert(USBNET_Q.into(), format!("+QCFG: \"usbnet\",{v}\nOK"));
            } else if w == r#"AT+QMAP="MPDN_rule",0,1,0,0,1"# {
                s.answers.insert(MPDN_Q.into(), mpdn(true));
                data_up = true;
            } else if let Some(v) = w.strip_prefix("AT+CGDCONT=1,") {
                let apn = v.rsplit(',').next().unwrap().trim_matches('"').to_string();
                if let Some(d) = &mut s.state.data {
                    d.contexts[0].apn = apn;
                }
                data_up = true;
            }
        }
        if let Some(d) = s.state.data.as_mut().filter(|_| data_up) {
            d.contexts[0].active = true;
            d.up = true;
        }
    }
}

impl Module for Fake {
    fn state(&self) -> ModuleState {
        self.with(|s| {
            Fake::tick(s);
            s.state.clone()
        })
    }

    fn profile(&self) -> Option<Arc<Profile>> {
        self.with(|s| s.profile.clone())
    }

    fn exec<'a>(
        &'a self,
        cmd: &'a str,
        _timeout: Duration,
        _force: bool,
    ) -> BoxFuture<'a, Result<Response, ExecError>> {
        let r = self.with(|s| {
            Fake::tick(s);
            if s.down_until.is_some() {
                return Err(match s.reboot {
                    Reboot::Usb(_) => ExecError::At(modemist_at::Error::Closed(None)),
                    Reboot::Serial(_) => ExecError::At(modemist_at::Error::Timeout),
                });
            }
            if !s.state.connected {
                return Err(ExecError::Refused("module not connected".into()));
            }
            if s.answers.contains_key(cmd) {
                return Ok(Canned(s.answers.clone()).respond(cmd));
            }
            s.writes.push(cmd.to_string());
            match cmd {
                "AT+CFUN=1,1" => {
                    let d = match s.reboot {
                        Reboot::Usb(d) => {
                            s.state.connected = false;
                            s.state.ready = false;
                            s.state.connected_at = None;
                            d
                        }
                        Reboot::Serial(d) => d,
                    };
                    s.down_until = Some(Instant::now() + d);
                }
                "AT+CFUN=1" => s.state.radio = Some(1),
                _ => {}
            }
            let mut r = Response::new(cmd);
            r.fin = "OK".into();
            Ok(r)
        });
        Box::pin(async move { r })
    }

    fn sms(&self) -> SmsStatus {
        self.with(|s| s.sms.clone())
    }

    fn refresh(&self) -> BoxFuture<'_, ()> {
        self.with(|s| s.refreshes += 1);
        Box::pin(async {})
    }
}

// ------------------------------------------------------------------ helpers

fn host(kind: &str) -> Host {
    host_by_kind(kind).expect("host kind")
}

fn no_nics() -> NicLookup {
    Arc::new(|_| Box::pin(async { Err(NicError::Unsupported) }))
}

/// No waiting for the network or IMS; short restarts; no NIC lookup.
fn quick(kind: &str) -> Options {
    Options {
        host: host(kind),
        register_wait: Duration::from_nanos(1),
        ims_wait: Duration::from_nanos(1),
        nics: no_nics(),
        restart: RestartTiming {
            drop_wait: Duration::from_millis(300),
            back_wait: Duration::from_secs(5),
            settle_wait: Duration::from_millis(100),
            after_answer: Duration::from_millis(50),
        },
        ..Options::default()
    }
}

fn by_id(items: &[Item]) -> BTreeMap<&str, &Item> {
    items.iter().map(|it| (it.id.as_str(), it)).collect()
}

#[track_caller]
fn expect<'a>(items: &'a [Item], id: &str, want: Status, cmds: Option<&[&str]>) -> &'a Item {
    let it = *by_id(items).get(id).unwrap_or_else(|| panic!("no item {id} in {items:#?}"));
    assert_eq!(it.status, want, "{id}: {} / {}", it.value, it.advice);
    if let Some(cmds) = cmds {
        let fix = it.fix.as_ref().unwrap_or_else(|| panic!("{id}: no fix, want {cmds:?}"));
        assert_eq!(fix.commands, cmds, "{id}");
    }
    it
}

async fn run(f: &Fake, opt: &Options) -> Vec<Item> {
    check(f, opt).await
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits for the running apply to end and returns its progress.
async fn applied(r: &Runner) -> Progress {
    wait_for("the apply to finish", || r.report().apply.is_some_and(|a| !a.running)).await;
    r.report().apply.unwrap()
}

fn items(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

// ------------------------------------------------------------------ checks (check_test.go)

#[tokio::test]
async fn check_rm520n_on_mac() {
    let f = Fake::new(); // QMI, IMS on and registered, auto dial off
    let items = run(&f, &quick("macos")).await;
    expect(&items, "module", Status::Ok, None);
    assert_eq!(by_id(&items)["module"].value, "Quectel RM520N-GL · profile quectel-rm520n");
    expect(&items, "radio", Status::Ok, None);
    expect(&items, "sim", Status::Ok, None);
    assert_eq!(by_id(&items)["sim"].value, "ready (slot 1)");
    assert_eq!(expect(&items, "network", Status::Ok, None).value, "CHINA MOBILE · 5G SA");
    expect(&items, "ims", Status::Ok, None);
    let usb = expect(&items, "usb_mode", Status::Suggest, Some(&[r#"AT+QCFG="usbnet",1"#]));
    let fix = usb.fix.as_ref().unwrap();
    assert!(fix.reboot && fix.level == "warning", "usb fix {fix:?}: wants a reboot and a confirmation");
    // Auto dial is judged for the mode the module is about to get (ECM).
    expect(&items, "auto_dial", Status::Suggest, Some(&[r#"AT+QMAP="MPDN_rule",0,1,0,0,1"#]));
    expect(&items, "data", Status::Skip, None);
    expect(&items, "other.urc_port", Status::Ok, None);
    expect(&items, "host_nic", Status::Skip, None);
    assert!(!by_id(&items).contains_key("bands"), "band reset offered while registered");
    assert!(!by_id(&items).contains_key("apn"));
    let ids: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "module",
            "radio",
            "sim",
            "network",
            "ims",
            "usb_mode",
            "auto_dial",
            "data",
            "other.urc_port",
            "sms",
            "host_nic"
        ]
    );
    assert!(f.writes().is_empty(), "a check wrote {:?}", f.writes());
}

#[tokio::test]
async fn check_rm520n_on_linux() {
    let items = run(&Fake::new(), &quick("linux")).await;
    expect(&items, "usb_mode", Status::Ok, None); // QMI is fine here
    assert_eq!(by_id(&items)["usb_mode"].value, "QMI (0) · Linux can use it");
    expect(&items, "auto_dial", Status::Skip, None);
    expect(&items, "data", Status::Skip, None); // this computer dials
}

#[tokio::test]
async fn check_fresh_module_ims() {
    let items = run(&Fake::fresh(), &quick("macos")).await;
    let ims = expect(&items, "ims", Status::Suggest, Some(&[r#"AT+QCFG="ims",1"#]));
    assert!(ims.fix.as_ref().unwrap().reboot && ims.dismissible, "{ims:?}");
    assert_eq!(ims.value, "not registered · switch 0");

    // Forced on already, SIM without VoLTE: nothing to fix, only to know.
    let f = Fake::fresh();
    f.set(IMS_Q, "+QCFG: \"ims\",1,0\nOK");
    expect(&run(&f, &quick("macos")).await, "ims", Status::Info, None);
}

#[tokio::test]
async fn check_waits() {
    let f = Fake::fresh();
    let opt = Options { ims_wait: Duration::from_secs(3600), ..quick("macos") };
    f.with(|s| s.state.registered_since = ago(5));
    expect(&run(&f, &opt).await, "ims", Status::Wait, None);

    let f = Fake::new();
    f.with(|s| {
        (s.state.lte, s.state.nr, s.state.cs) = (reg(2), reg(2), reg(2));
        s.state.registered_since = None;
    });
    let items = run(&f, &Options { register_wait: Duration::from_secs(3600), ..quick("macos") }).await;
    assert_eq!(expect(&items, "network", Status::Wait, None).value, "searching");
    expect(&items, "ims", Status::Skip, None);
    expect(&items, "data", Status::Skip, None);
}

#[tokio::test]
async fn check_no_service() {
    let f = Fake::new();
    f.with(|s| {
        (s.state.lte, s.state.nr, s.state.cs) = (reg(0), reg(0), reg(0));
        s.state.registered_since = None;
    });
    f.set(MODE_Q, "+QNWPREFCFG: \"mode_pref\",LTE\nOK");
    let items = run(&f, &quick("macos")).await;
    expect(&items, "network", Status::Info, None);
    let it = expect(&items, "network_mode", Status::Suggest, Some(&[r#"AT+QNWPREFCFG="mode_pref",AUTO"#]));
    assert_eq!(it.value, "mode LTE");
    assert!(!by_id(&items).contains_key("bands"), "RM520N has no band reset; none should be offered");

    // Already AUTO: nothing to undo.
    f.set(MODE_Q, "+QNWPREFCFG: \"mode_pref\",AUTO\nOK");
    expect(&run(&f, &quick("macos")).await, "network_mode", Status::Ok, None);
}

#[tokio::test]
async fn check_radio_and_sim() {
    let f = Fake::new();
    f.with(|s| s.state.radio = Some(4));
    let items = run(&f, &quick("macos")).await;
    expect(&items, "radio", Status::Suggest, Some(&["AT+CFUN=1"]));
    assert_eq!(by_id(&items)["radio"].value, "off (CFUN 4)");

    let f = Fake::new();
    f.with(|s| s.state.radio = Some(4));
    f.set("AT+QTEMP", "+QTEMP:\"modem-lte-sub6-pa1\",\"88\"\nOK");
    let it = expect(&run(&f, &quick("macos")).await, "radio", Status::Info, None).clone(); // hot: leave it
    assert!(it.advice.contains("88 °C"), "{}", it.advice);

    let f = Fake::new();
    f.with(|s| (s.state.radio, s.state.radio_off_by_user) = (Some(4), true));
    expect(&run(&f, &quick("macos")).await, "radio", Status::Info, None); // airplane mode on purpose

    let f = Fake::new();
    f.with(|s| s.state.sim = "NOT INSERTED".into());
    let items = run(&f, &quick("macos")).await;
    let sim = expect(&items, "sim", Status::Info, None);
    assert!(sim.advice.contains("slot 1"), "SIM advice should mention the slot: {:?}", sim.advice);
    expect(&items, "ims", Status::Skip, None);
    expect(&items, "data", Status::Skip, None);

    let f = Fake::new();
    f.with(|s| s.state.sim = "SIM PIN".into());
    let it = expect(&run(&f, &quick("macos")).await, "sim", Status::Info, None).clone();
    assert!(it.advice.contains("asks for a PIN"), "{}", it.advice);
    f.with(|s| s.state.sim = "BUSY".into());
    expect(&run(&f, &quick("macos")).await, "sim", Status::Wait, None);
}

#[tokio::test]
async fn check_no_profile() {
    let f = Fake::new();
    f.with(|s| {
        s.profile = None;
        s.state.model = "XYZ-1".into();
    });
    let items = run(&f, &quick("macos")).await;
    expect(&items, "module", Status::Info, None);
    expect(&items, "ims", Status::Ok, None); // the standard query still works
    expect(&items, "usb_mode", Status::Skip, None);
    expect(&items, "auto_dial", Status::Skip, None);
    assert!(!items.iter().any(|it| it.id.starts_with("other.")));
}

#[tokio::test]
async fn check_not_connected() {
    let f = Fake::new();
    f.with(|s| s.state = ModuleState::default());
    let items = run(&f, &quick("macos")).await;
    assert_eq!(items.len(), 1);
    assert_eq!(expect(&items, "module", Status::Info, None).value, "not connected");
}

#[test]
fn pick_mode_falls_back_to_usable() {
    // FM650 on Windows 11: usb_prefer.windows is RNDIS (38), which Windows
    // 11 does not list; NCM (36) is the first usable mode with an AT port.
    let p = profile("fibocom-fm650");
    assert_eq!(pick_mode(&p, &host("windows11")).map(|m| m.value), Some(36));
    assert_eq!(pick_mode(&p, &host("windows10")).map(|m| m.value), Some(38));
    // RM500Q on OpenWrt: its preferred QMI.
    assert_eq!(pick_mode(&profile("quectel-rm500q"), &host("openwrt")).map(|m| m.value), Some(0));
}

#[tokio::test]
async fn host_nic() {
    let f = Fake::new(); // QMI on a Mac: the USB check suggests ECM
    let nics = |list: Vec<Nic>| -> NicLookup {
        Arc::new(move |dev: DeviceInfo| {
            assert_eq!((dev.bus, dev.address), (1, 4), "looked up {dev:?}");
            let list = list.clone();
            Box::pin(async move { Ok(list) })
        })
    };
    let mut opt = quick("macos");
    opt.nics = nics(vec![]);
    expect(&run(&f, &opt).await, "host_nic", Status::Skip, None); // appears after the switch

    let f = Fake::new();
    f.set(USBNET_Q, "+QCFG: \"usbnet\",1\nOK"); // ECM already
    let it = expect(&run(&f, &opt).await, "host_nic", Status::Info, None).clone(); // none: look in System Settings
    assert!(it.advice.contains("System Settings"), "{}", it.advice);
    opt.nics = nics(vec![Nic { name: "en7".into(), up: true, ..Nic::default() }]);
    let it = expect(&run(&f, &opt).await, "host_nic", Status::Info, None).clone(); // there, no address yet
    assert_eq!(it.value, "en7 · no address");
    opt.nics = nics(vec![Nic { name: "en7".into(), up: true, ipv4: vec!["192.168.225.20".into()], ipv6: vec![] }]);
    let it = expect(&run(&f, &opt).await, "host_nic", Status::Ok, None).clone();
    assert_eq!(it.value, "en7 · 192.168.225.20");
    opt.nics = Arc::new(|_| Box::pin(async { Err(NicError::Failed("ioreg broke".into())) }));
    expect(&run(&f, &opt).await, "host_nic", Status::Failed, None);
    opt.nics = no_nics();
    expect(&run(&f, &opt).await, "host_nic", Status::Skip, None);
    f.with(|s| s.state.device = None);
    expect(&run(&f, &opt).await, "host_nic", Status::Skip, None);

    // The default lookup: no USB address and no VID = not USB.
    assert_eq!(usb_nics(DeviceInfo::default()).await, Err(NicError::NotUsb));
    assert_eq!(usb_nics(DeviceInfo { vid: 0x2c7c, ..DeviceInfo::default() }).await, Err(NicError::Unsupported));
}

#[tokio::test]
async fn rm500q_has_no_auto_dial() {
    let f = Fake::new();
    f.with(|s| {
        s.profile = Some(profile("quectel-rm500q"));
        s.state.model = "RM500Q-GL".into();
    });
    f.set(USBNET_Q, "+QCFG: \"usbnet\",1\nOK"); // ECM already
    let items = run(&f, &quick("macos")).await;
    let it = expect(&items, "auto_dial", Status::Info, None);
    assert!(it.advice.contains("by hand"), "advice {:?}", it.advice);
    expect(&items, "usb_mode", Status::Ok, None);
}

// ------------------------------------------------------------------ capability inside, not reachable (QDC507)

#[tokio::test]
async fn capability_inside_but_not_reachable() {
    // Modemist runs inside the module; in RmNet (QMI) a Mac gets no network
    // interface from it, so it cannot reach it. The wizard must not claim
    // "no SIM" (it cannot know) and must point at the USB mode.
    let f = Fake::new();
    f.with(|s| {
        s.profile = Some(profile("dji-qdc507"));
        s.state = ModuleState {
            connected: true,
            ready: true,
            connected_at: ago(30),
            device: s.state.device.clone(),
            model: "QDC507".into(),
            inside_unreachable: true,
            ..ModuleState::default()
        };
    });
    let items = run(&f, &quick("macos")).await;
    let ids: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
    assert_eq!(ids, ["module", "capability", "radio", "sim", "network", "data", "sms", "usb_mode", "host_nic"]);
    let cap = expect(&items, "capability", Status::Info, None);
    assert!(cap.advice.contains("switch the USB mode"), "{}", cap.advice);
    for id in ["radio", "sim", "network", "data"] {
        expect(&items, id, Status::Skip, None);
    }
    expect(&items, "sms", Status::Info, None);
    expect(&items, "usb_mode", Status::Suggest, Some(&[r#"AT+QCFG="usbnet",1"#]));
    let sum = summarize(&Report {
        module: "m".into(),
        host: host("macos"),
        items: items.clone(),
        suggestions: 1,
        waiting: false,
        running: false,
        checked_at: Some(OffsetDateTime::now_utc()),
        apply: None,
        first_time: false,
    });
    assert_eq!((sum.network.as_str(), sum.sms.as_str()), ("unknown", "down"), "{sum:?}");

    // In ECM with its data connection up, the QDC507 (no auto dial command
    // in its profile) needs nothing: no "may have to be started by hand".
    let g = Fake::new();
    g.with(|s| {
        s.profile = Some(profile("dji-qdc507"));
        s.state.data.as_mut().unwrap().up = true;
    });
    g.set(USBNET_Q, "+QCFG: \"usbnet\",1\nOK");
    let items = run(&g, &quick("macos")).await;
    assert_eq!(expect(&items, "auto_dial", Status::Ok, None).value, "connected by itself");
    g.with(|s| s.state.data.as_mut().unwrap().up = false);
    expect(&run(&g, &quick("macos")).await, "auto_dial", Status::Info, None);

    // Already ECM: waiting for it to come up (no suggestion).
    f.set(USBNET_Q, "+QCFG: \"usbnet\",1\nOK");
    let items = run(&f, &quick("macos")).await;
    expect(&items, "usb_mode", Status::Ok, None);
    let cap = expect(&items, "capability", Status::Wait, None);
    assert!(cap.advice.contains("network interface"), "{}", cap.advice);
    expect(&items, "sms", Status::Wait, None);
    assert!(f.writes().is_empty(), "a check wrote {:?}", f.writes());
}

// ------------------------------------------------------------------ IMS without AT+CIREG? (QDC507)

#[tokio::test]
async fn ims_from_the_profile_when_cireg_is_missing() {
    // The QDC507's firmware answers ERROR to AT+CIREG?: the second number
    // of AT+QCFG="ims" says whether IMS is up.
    let f = Fake::new();
    f.with(|s| {
        s.profile = Some(profile("dji-qdc507"));
        s.state.ims = None;
    });
    f.set(IMS_Q, "+QCFG: \"ims\",1,1\nOK");
    let items = run(&f, &quick("macos")).await;
    assert_eq!(expect(&items, "ims", Status::Ok, None).value, "registered");
    // Its USB network modes are AT+QCFG="usbnet" values: RmNet (QMI) here,
    // which a Mac cannot use; ECM is offered.
    let usb = expect(&items, "usb_mode", Status::Suggest, Some(&[r#"AT+QCFG="usbnet",1"#]));
    assert!(usb.fix.as_ref().unwrap().reboot, "{usb:?}");

    f.set(IMS_Q, "+QCFG: \"ims\",0,0\nOK");
    let items = run(&f, &quick("macos")).await;
    let it = expect(&items, "ims", Status::Suggest, Some(&[r#"AT+QCFG="ims",1"#]));
    assert_eq!(it.value, "not registered · switch 0");

    // Registered a moment ago: IMS gets its time.
    f.with(|s| s.state.registered_since = ago(1));
    let opt = Options { ims_wait: Duration::from_secs(30), ..quick("macos") };
    expect(&run(&f, &opt).await, "ims", Status::Wait, None);

    // Neither AT+CIREG? nor a "registered" field: say so, do not wait.
    let f = Fake::new();
    f.with(|s| {
        s.profile = Some(profile("quectel-rm500u"));
        s.state.ims = None;
        s.state.registered_since = ago(1);
    });
    f.set(IMS_Q, "+QCFG: \"ims\",0\nOK");
    let items = run(&f, &opt).await;
    let it = expect(&items, "ims", Status::Skip, None);
    assert!(it.advice.contains("does not report"), "{}", it.advice);
    assert_eq!(it.value, "switch: setting 0");
}

// ------------------------------------------------------------------ data and APN

/// ECM with automatic connection on, so the module dials.
fn ecm() -> Fake {
    let f = Fake::new();
    f.set(USBNET_Q, "+QCFG: \"usbnet\",1\nOK");
    f.set(MPDN_Q, &mpdn(true));
    f
}

#[tokio::test]
async fn apn_only_when_data_does_not_come_up() {
    let f = ecm();
    f.with(|s| {
        let d = s.state.data.as_mut().unwrap();
        d.up = true;
        d.contexts[0].active = true;
        d.contexts[0].addrs = vec!["10.12.34.56".into()];
    });
    let items = run(&f, &quick("macos")).await;
    expect(&items, "auto_dial", Status::Ok, None);
    assert_eq!(expect(&items, "data", Status::Ok, None).value, "connected · APN cmnet · 10.12.34.56");
    assert!(!by_id(&items).contains_key("apn"));

    // Registered a moment ago: give it time.
    let f = ecm();
    f.with(|s| s.state.registered_since = ago(5));
    let items = run(&f, &quick("macos")).await;
    expect(&items, "data", Status::Wait, None);
    assert!(!by_id(&items).contains_key("apn"));

    // Should be up by now and is not: ask for the APN.
    let items = run(&ecm(), &quick("macos")).await;
    assert_eq!(expect(&items, "data", Status::Info, None).value, "not connected · APN cmnet");
    let apn = expect(&items, "apn", Status::Suggest, Some(&[r#"AT+CGDCONT=1,"IPV4V6","{apn}""#]));
    assert!(apn.dismissible && apn.fix.as_ref().unwrap().reboot);
    assert_eq!(apn.fix.as_ref().unwrap().inputs[0].value, "cmnet");
    assert_eq!(apn.value, "cmnet");
    let ids: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
    assert_eq!(&ids[7..9], ["data", "apn"]);

    // Auto dial about to be switched on: data waits for it.
    let f = ecm();
    f.set(MPDN_Q, &mpdn(false));
    let items = run(&f, &quick("macos")).await;
    expect(&items, "data", Status::Skip, None);
    assert!(!by_id(&items).contains_key("apn"));

    // QMI on Linux: this computer dials, the module's data is not judged.
    let items = run(&Fake::new(), &quick("linux")).await;
    expect(&items, "data", Status::Skip, None);
    assert!(!by_id(&items).contains_key("apn"));
}

#[tokio::test]
async fn apn_needs_a_good_value() {
    let f = Arc::new(ecm());
    let r = Runner::new("m", f.clone(), quick("macos"), None);
    let req = |apn: Option<&str>| ApplyRequest {
        items: items(&["apn"]),
        inputs: apn.map(|a| [("apn".to_string(), a.to_string())].into()).unwrap_or_default(),
        force: false,
    };

    let (code, body) = r.handle_apply(&req(None)).await;
    assert_eq!(code, 422);
    assert_eq!(body.error, "apn: APN is needed");
    assert_eq!(body.input.as_ref().unwrap().input.name, "apn");
    let (code, body) = r.handle_apply(&req(Some(r#"x",1;AT+CFUN=0"#))).await;
    assert_eq!(code, 422, "{body:?}");
    assert!(body.error.contains("is not accepted"), "{}", body.error);
    assert!(f.writes().is_empty());

    let (code, body) = r.handle_apply(&req(Some(" cmiot "))).await;
    assert_eq!(code, 202, "{body:?}");
    assert!(body.report.unwrap().apply.unwrap().running);
    let p = applied(&r).await;
    assert_eq!(p.error, "", "{p:?}");
    assert_eq!(f.writes(), [r#"AT+CGDCONT=1,"IPV4V6","cmiot""#, "AT+CFUN=1,1"]);
    assert_eq!(expect(&r.report().items, "data", Status::Ok, None).value, "connected · APN cmiot");
}

// ------------------------------------------------------------------ apply

#[tokio::test]
async fn apply_fixes_then_one_restart() {
    let f = Arc::new(Fake::fresh());
    let r = Runner::new("m", f.clone(), quick("macos"), None);
    let rep = r.check().await;
    assert_eq!(rep.suggestions, 3, "{:#?}", rep.items);
    let chosen = items(&["ims", "usb_mode", "auto_dial", "radio"]);

    // usb_mode and auto_dial are risky: nothing is sent without force.
    match r.apply(&chosen, &BTreeMap::new(), false).await {
        Err(ApplyError::NeedsConfirm(c)) => {
            let ids: Vec<&str> = c.iter().map(|c| c.item.as_str()).collect();
            assert_eq!(ids, ["usb_mode", "auto_dial"]);
            assert!(c.iter().all(|c| c.level == "warning" && !c.reason.is_empty()));
        }
        other => panic!("{other:?}"),
    }
    let (code, body) = r.handle_apply(&ApplyRequest { items: chosen.clone(), ..Default::default() }).await;
    assert_eq!((code, body.confirm.len()), (409, 2));
    assert!(body.error.starts_with("needs confirmation: usb_mode: "), "{}", body.error);
    assert!(f.writes().is_empty());

    r.apply(&chosen, &BTreeMap::new(), true).await.unwrap();
    assert_eq!(r.apply(&chosen, &BTreeMap::new(), true).await, Err(ApplyError::Applying));
    let p = applied(&r).await;
    assert_eq!(p.error, "", "{p:#?}");
    // The fixes first, then the module restarts once.
    assert_eq!(
        f.writes(),
        [r#"AT+QCFG="ims",1"#, r#"AT+QCFG="usbnet",1"#, r#"AT+QMAP="MPDN_rule",0,1,0,0,1"#, "AT+CFUN=1,1"]
    );
    assert_eq!(f.with(|s| s.boots), 2);
    let steps: Vec<(&str, &str)> = p.steps.iter().map(|s| (s.title.as_str(), s.status.as_str())).collect();
    assert_eq!(
        steps,
        [
            ("IMS (VoLTE, SMS on 5G SA)", "done"),
            ("USB network mode", "done"),
            ("Automatic connection", "done"),
            ("Restart the module", "done"),
            ("Check again", "done"),
        ]
    );
    assert_eq!(p.steps[0].detail, r#"AT+QCFG="ims",1"#);
    assert!(p.steps[3].detail.starts_with("back after"), "{:?}", p.steps[3]);
    assert_eq!(p.items, chosen);
    assert!(p.done_at.is_some());

    let rep = r.report();
    for id in ["ims", "usb_mode", "auto_dial", "data"] {
        expect(&rep.items, id, Status::Ok, None);
    }
    assert_eq!(rep.suggestions, 0, "{:#?}", rep.items);
    assert!(!r.is_applying());
}

#[tokio::test]
async fn apply_writes_only_what_is_still_needed() {
    let f = Arc::new(Fake::fresh());
    let r = Runner::new("m", f.clone(), quick("linux"), None);
    // Already right on Linux: nothing to do, nothing sent.
    let right = items(&["usb_mode", "other.urc_port", "radio", "nope"]);
    assert_eq!(r.apply(&right, &BTreeMap::new(), true).await, Err(ApplyError::NothingToFix));
    let (code, body) = r.handle_apply(&ApplyRequest { items: right, ..Default::default() }).await;
    assert_eq!((code, body.error.as_str()), (400, "none of these items has a suggested change"));
    let (code, body) = r.handle_apply(&ApplyRequest::default()).await;
    assert_eq!((code, body.error.as_str()), (400, "items is empty"));

    // IMS was switched on elsewhere since the last check: apply checks again
    // and writes nothing.
    r.check().await;
    f.with(|s| {
        s.answers.insert(IMS_Q.into(), "+QCFG: \"ims\",1,1\nOK".into());
        s.state.ims = Some(Ims { registered: true, ..Ims::default() });
    });
    assert_eq!(r.apply(&items(&["ims"]), &BTreeMap::new(), false).await, Err(ApplyError::NothingToFix));
    assert!(f.writes().is_empty(), "{:?}", f.writes());

    // A fix without a restart: sent, state read again, checked again.
    f.with(|s| s.state.radio = Some(0));
    r.apply(&items(&["radio", "ims"]), &BTreeMap::new(), false).await.unwrap();
    let p = applied(&r).await;
    assert_eq!(p.error, "");
    assert_eq!(f.writes(), ["AT+CFUN=1"]);
    assert_eq!(f.with(|s| (s.boots, s.refreshes)), (1, 1));
    expect(&r.report().items, "radio", Status::Ok, None);

    // Not connected.
    f.with(|s| s.state.connected = false);
    let (code, _) = r.handle_apply(&ApplyRequest { items: items(&["ims"]), ..Default::default() }).await;
    assert_eq!(code, 503);
    assert!(!r.is_applying());
}

#[tokio::test]
async fn apply_on_serial_port() {
    // A module on a serial port: the port stays open through the restart,
    // the module just goes quiet for a while.
    let f = Arc::new(Fake::fresh());
    f.with(|s| s.reboot = Reboot::Serial(Duration::from_millis(500)));
    let r = Runner::new("m", f.clone(), quick("linux"), None); // Linux: QMI is fine, only IMS is left
    let changed = Arc::new(Notify::new());
    let w = {
        let (r, changed) = (r.clone(), changed.clone());
        tokio::spawn(async move { r.watch(changed).await })
    };
    wait_for("one suggestion", || r.report().suggestions == 1).await;
    r.apply(&items(&["ims"]), &BTreeMap::new(), false).await.unwrap();
    let p = applied(&r).await;
    assert_eq!(p.error, "", "{p:#?}");
    assert_eq!(p.steps[1].detail, "the module answers again");
    assert_eq!(f.with(|s| s.boots), 2);
    expect(&r.report().items, "ims", Status::Ok, None);
    r.close();
    tokio::time::timeout(Duration::from_secs(2), w).await.expect("watch ends on close").unwrap();
}

#[tokio::test]
async fn restart_that_never_comes_back() {
    let f = Arc::new(Fake::fresh());
    f.with(|s| s.reboot = Reboot::Usb(Duration::from_secs(3600)));
    let mut opt = quick("linux");
    opt.restart.back_wait = Duration::from_millis(600);
    let r = Runner::new("m", f.clone(), opt, None);
    r.apply(&items(&["ims"]), &BTreeMap::new(), false).await.unwrap();
    let p = applied(&r).await;
    assert_eq!(p.error, "module did not come back");
    assert_eq!(p.steps.last().unwrap().status, "failed");
    assert!(!r.is_applying());
}

#[tokio::test]
async fn pinned_device_asks_before_a_restart() {
    let f = Arc::new(Fake::fresh());
    let opt = Options { pinned: "--dev 2c7c:0801".into(), ..quick("linux") };
    let r = Runner::new("m", f.clone(), opt, None);
    match r.apply(&items(&["ims"]), &BTreeMap::new(), false).await {
        Err(ApplyError::NeedsConfirm(c)) => assert_eq!(c[0].item, "restart"),
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------------ runner, store

#[tokio::test]
async fn dismiss_is_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Modemist").join("setup.json");
    let store: Arc<dyn Store> = Arc::new(FileStore::new(&path));
    let f: Arc<dyn Module> = Arc::new(Fake::fresh());
    let opt = Options { store: Some(store.clone()), ..quick("macos") };
    let published = Arc::new(Mutex::new(0));
    let count = published.clone();
    let r =
        Runner::new("abcd1234", f.clone(), opt.clone(), Some(Arc::new(move |_: &Report| *count.lock().unwrap() += 1)));
    let rep = r.check().await;
    assert!(rep.suggestions == 3 && rep.first_time && summarize(&rep).attention, "{rep:#?}");
    assert!(*published.lock().unwrap() >= 2); // running, then done
    let rep = r.dismiss("ims", true).unwrap();
    assert_eq!(rep.suggestions, 2);
    assert!(by_id(&rep.items)["ims"].dismissed);

    // Another runner (the program started again) for the same module reads
    // it, and the module is no longer new here.
    let again = Runner::new("abcd1234", f.clone(), opt.clone(), None);
    let rep = again.check().await;
    assert!(rep.suggestions == 2 && by_id(&rep.items)["ims"].dismissed && !rep.first_time, "{rep:#?}");
    // Other modules are not affected.
    let other = Runner::new("ffff0000", f.clone(), opt.clone(), None);
    assert_eq!(other.check().await.suggestions, 3);
    again.dismiss("ims", false).unwrap();
    assert!(store.load("abcd1234").unwrap().is_empty());

    // The HTTP form.
    assert_eq!(
        again.handle_dismiss(&DismissRequest { item: String::new(), hide: None }),
        Err((400, "item is required".into()))
    );
    let rep = again.handle_dismiss(&DismissRequest { item: "usb_mode".into(), hide: None }).unwrap();
    assert!(by_id(&rep.items)["usb_mode"].dismissed);
    let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let m = &file["modules"]["abcd1234"];
    assert!(m["first_seen"].is_string() && m["dismissed"]["usb_mode"].is_string(), "{file}");
    assert!(file["modules"]["ffff0000"]["first_seen"].is_string());
    assert!(file["modules"]["ffff0000"].get("dismissed").is_none(), "{file}"); // omitted when empty
}

#[test]
fn file_store_reads_the_go_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.json");
    std::fs::write(
        &path,
        r#"{"modules": {"1a2b3c4d": {"first_seen": "2026-12-03T18:09:00.123456789+08:00",
            "dismissed": {"ims": "2026-12-03T18:10:00+08:00"}}}}"#,
    )
    .unwrap();
    let s = FileStore::new(&path);
    let d = s.load("1a2b3c4d").unwrap();
    assert_eq!(d.keys().collect::<Vec<_>>(), ["ims"]);
    let (t, seen) = s.first_seen("1a2b3c4d", OffsetDateTime::now_utc()).unwrap();
    assert!(seen && t.year() == 2026);
    assert!(!s.first_seen("new", OffsetDateTime::now_utc()).unwrap().1);
    assert!(s.first_seen("new", OffsetDateTime::now_utc()).unwrap().1);
    // The other module's entry survived the write.
    assert_eq!(s.load("1a2b3c4d").unwrap().len(), 1);

    std::fs::write(&path, r#"{"modules": null}"#).unwrap();
    assert!(s.load("1a2b3c4d").unwrap().is_empty());
    assert!(FileStore::new(dir.path().join("missing.json")).load("x").unwrap().is_empty());
    std::fs::write(&path, "{").unwrap();
    assert!(s.load("x").is_err());
    assert!(default_store_path().unwrap().ends_with("Modemist/setup.json"));

    let m = MemStore::default();
    assert!(!m.first_seen("a", OffsetDateTime::now_utc()).unwrap().1);
    assert!(m.first_seen("a", OffsetDateTime::now_utc()).unwrap().1);
}

#[tokio::test]
async fn watch_checks_when_the_state_changes() {
    let f = Arc::new(Fake::new());
    let plugged = f.with(|s| std::mem::take(&mut s.state));
    let r = Runner::new("m", f.clone(), quick("linux"), None);
    let changed = Arc::new(Notify::new());
    let w = {
        let (r, changed) = (r.clone(), changed.clone());
        tokio::spawn(async move { r.watch(changed).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(r.report().checked_at.is_none(), "checked before the module was there");

    // Connects without service: checked once its first status read is done.
    f.with(|s| {
        s.state = plugged;
        (s.state.lte, s.state.nr, s.state.cs, s.state.registered_since) = (reg(0), reg(0), reg(0), None);
    });
    changed.notify_one();
    wait_for("a check", || r.report().checked_at.is_some()).await;
    expect(&r.report().items, "network", Status::Info, None);

    // Registers: the state change brings a new check.
    f.with(|s| (s.state.lte, s.state.registered_since) = (reg(1), ago(0)));
    changed.notify_one();
    wait_for("the network to show", || r.report().items.iter().any(|it| it.id == "network" && it.status == Status::Ok))
        .await;

    // Unplugged: "not connected" at once.
    f.with(|s| s.state.connected = false);
    changed.notify_one();
    wait_for("not connected", || r.report().items.len() == 1).await;
    r.close();
    tokio::time::timeout(Duration::from_secs(2), w).await.expect("watch ends").unwrap();
}

#[tokio::test]
async fn watch_rechecks_while_waiting() {
    let f = Arc::new(Fake::new());
    f.with(|s| s.sms = SmsStatus::default()); // read, but not yet
    let opt = Options { recheck_every: Duration::from_millis(100), ..quick("linux") };
    let r = Runner::new("m", f.clone(), opt, None);
    let w = {
        let r = r.clone();
        tokio::spawn(async move { r.watch(Arc::new(Notify::new())).await })
    };
    wait_for("a waiting report", || r.report().waiting).await;
    expect(&r.report().items, "sms", Status::Wait, None);
    // Messages read: the next round picks it up without a state event.
    f.with(|s| {
        s.sms.updated_at = Some(OffsetDateTime::now_utc());
        s.sms.storage = Storage { name: "ME".into(), used: 3, total: 180 };
        s.sms.auto_clean = true;
    });
    wait_for("the recheck", || !r.report().waiting).await;
    let rep = r.report();
    let it = expect(&rep.items, "sms", Status::Ok, None);
    assert_eq!(it.value, "ready · module storage ME 3/180 · removed from the module once archived");
    r.close();
    tokio::time::timeout(Duration::from_secs(2), w).await.unwrap().unwrap();
}

#[tokio::test]
async fn sms_item() {
    let f = Fake::new();
    let opt = quick("linux");
    expect(&run(&f, &opt).await, "sms", Status::Skip, None); // not read here
    f.with(|s| {
        s.sms = SmsStatus {
            updated_at: Some(OffsetDateTime::now_utc()),
            storage: Storage { name: "ME".into(), used: 176, total: 180 },
            ..SmsStatus::default()
        }
    });
    let it = expect(&run(&f, &opt).await, "sms", Status::Info, None).clone();
    assert!(it.value.ends_with("kept in the module") && it.advice.contains("almost full"), "{it:?}");
    f.with(|s| s.sms.error = "AT+CPMS? failed".into());
    assert_eq!(expect(&run(&f, &opt).await, "sms", Status::Info, None).value, "not available");
}

// ------------------------------------------------------------------ summary, JSON, host

#[test]
fn summarize_cases() {
    let now = Some(OffsetDateTime::now_utc());
    let it = |id: &str, s: Status| Item {
        id: id.into(),
        title: id.into(),
        status: s,
        value: String::new(),
        advice: String::new(),
        fix: None,
        dismissible: false,
        dismissed: false,
    };
    let rep = |first: bool, sugg: usize, items: Vec<Item>| Report {
        module: "m".into(),
        host: host("macos"),
        items,
        suggestions: sugg,
        waiting: false,
        running: false,
        checked_at: now,
        apply: None,
        first_time: first,
    };
    use Status::*;
    let cases = [
        (rep(false, 0, vec![it("data", Ok), it("host_nic", Ok), it("sms", Ok)]), "ok", "ok", false),
        (rep(true, 0, vec![it("data", Ok), it("host_nic", Ok), it("sms", Ok)]), "ok", "ok", true), // first time here
        (rep(false, 0, vec![it("data", Wait), it("host_nic", Info), it("sms", Wait)]), "wait", "wait", false),
        (rep(false, 1, vec![it("data", Info), it("host_nic", Info), it("sms", Ok)]), "down", "ok", true),
        (rep(false, 0, vec![it("data", Ok), it("host_nic", Skip), it("sms", Skip)]), "ok", "off", false), // no interface check here
        (rep(false, 0, vec![it("data", Skip), it("host_nic", Ok), it("sms", Info)]), "ok", "down", false), // QMI on Linux: host dials
        (rep(false, 0, vec![it("radio", Suggest), it("host_nic", Ok)]), "off", "unknown", false),
        (Report { checked_at: None, ..rep(false, 0, vec![]) }, "unknown", "unknown", false),
    ];
    for (i, (r, network, sms, attention)) in cases.into_iter().enumerate() {
        let s = summarize(&r);
        assert_eq!((s.network.as_str(), s.sms.as_str(), s.attention), (network, sms, attention), "{i}: {s:?}");
    }
}

#[tokio::test]
async fn json_shapes() {
    let f: Arc<dyn Module> = Arc::new(Fake::fresh());
    let r = Runner::new("1a2b3c4d", f, quick("macos"), None);
    assert_eq!(
        serde_json::to_value(r.report()).unwrap(),
        json!({"module": "1a2b3c4d", "host": {"kind": "macos", "name": "macOS", "prefer": "macos", "nets": ["ecm", "ncm"]},
               "items": [], "suggestions": 0, "waiting": false, "running": false})
    );
    let rep = r.check().await;
    let v = serde_json::to_value(&rep).unwrap();
    assert!(v["checked_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(v["first_time"], true);
    assert!(v.get("apply").is_none());
    let items = v["items"].as_array().unwrap();
    let ims = items.iter().find(|i| i["id"] == "ims").unwrap();
    assert_eq!(
        *ims,
        json!({"id": "ims", "title": "IMS (VoLTE, SMS on 5G SA)", "status": "suggest", "value": "not registered · switch 0",
               "advice": "Switch IMS on (after a restart). Needed for calls, and for SMS on 5G SA. If the SIM has no VoLTE it will still not register; then hide this.",
               "fix": {"feature": "ims", "variant": "enable", "commands": ["AT+QCFG=\"ims\",1"], "reboot": true},
               "dismissible": true})
    );
    let skip = items.iter().find(|i| i["id"] == "data").unwrap();
    assert_eq!(skip["status"], "skip");
    assert!(skip.get("value").is_none() && skip.get("fix").is_none() && skip.get("dismissible").is_none());
    let usb = items.iter().find(|i| i["id"] == "usb_mode").unwrap();
    assert_eq!(usb["fix"]["params"], json!({"value": 1}));
    assert_eq!(usb["fix"]["level"], "warning");
    assert_eq!(serde_json::to_value(Status::Failed).unwrap(), "error");
    // Round trip (a capability-side or CLI reader).
    assert_eq!(serde_json::from_value::<Report>(v.clone()).unwrap(), rep);

    assert_eq!(
        serde_json::to_value(summarize(&rep)).unwrap(),
        json!({"checked": true, "suggestions": 3, "network": "unknown", "sms": "off", "first_time": true, "attention": true})
    );

    let p = Progress {
        running: true,
        items: vec![],
        steps: vec![Step { title: "Check again".into(), status: "running".into(), ..Step::default() }],
        error: String::new(),
        started_at: OffsetDateTime::UNIX_EPOCH,
        done_at: None,
    };
    assert_eq!(
        serde_json::to_value(p).unwrap(),
        json!({"running": true, "items": [], "steps": [{"title": "Check again", "status": "running"}],
               "started_at": "1970-01-01T00:00:00Z"})
    );
    let resp = ApplyResponse {
        error: "x".into(),
        confirm: vec![Confirm { item: "usb_mode".into(), level: "warning".into(), reason: "r".into() }],
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(resp).unwrap(),
        json!({"error": "x", "confirm": [{"item": "usb_mode", "level": "warning", "reason": "r"}]})
    );
    let req: ApplyRequest = serde_json::from_value(json!({"items": ["apn"], "inputs": {"apn": "cmiot"}})).unwrap();
    assert!(!req.force && req.inputs["apn"] == "cmiot");
    let d: DismissRequest = serde_json::from_value(json!({"item": "ims"})).unwrap();
    assert_eq!(d.hide, None);
}

#[test]
fn hosts() {
    assert_eq!(host_kinds(), ["android", "linux", "macos", "openwrt", "windows10", "windows11"]);
    let h = host("windows11");
    assert_eq!((h.name.as_str(), h.prefer.as_str()), ("Windows 11", "windows"));
    assert!(h.usable("ncm") && !h.usable("ecm"));
    assert!(host_by_kind("beos").is_none());
    let d = detect_host();
    if cfg!(target_os = "macos") {
        assert_eq!(d, host("macos"));
    }
    assert!(!d.kind.is_empty());
}
