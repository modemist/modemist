//! One round of checks: read commands only.

use std::sync::Arc;
use std::time::Duration;

use modemist_at::guard::Level;
use modemist_profile::{Profile, QueryResult, UsbMode, WizardVerdict};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::{BoxFuture, DeviceInfo, Host, Module, ModuleState, Store, detect_host, sprint};
use crate::hostnet::{self, Nic};

/// Status of one check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Already right.
    Ok,
    /// A fix is offered.
    Suggest,
    /// Something to know; nothing Modemist can change.
    Info,
    /// Too early to tell (searching for the network).
    Wait,
    /// Does not apply here.
    Skip,
    /// The check itself failed.
    #[serde(rename = "error")]
    Failed,
}

impl Status {
    /// The JSON name: ok, suggest, info, wait, skip, error.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Suggest => "suggest",
            Status::Info => "info",
            Status::Wait => "wait",
            Status::Skip => "skip",
            Status::Failed => "error",
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What applying a suggestion would do.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    /// Empty: standard commands sent as they are.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub feature: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub variant: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reboot: bool,
    /// "warning" / "danger": the user confirms it once more.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub level: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Inputs the user has to fill in; `{name}` in `commands` is replaced
    /// with the checked value when the fix is applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<Input>,
}

/// One value a fix needs from the user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    pub name: String,
    pub label: String,
    /// Current value, as a starting point.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    /// What is accepted (a regexp).
    pub pattern: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hint: String,
}

/// One check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub status: Status,
    /// What the module has now.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    /// What to do, or why.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub advice: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
    /// "Don't show again" makes sense.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dismissible: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dismissed: bool,
}

impl Item {
    fn new(id: &str, title: &str) -> Item {
        Item {
            id: id.into(),
            title: title.into(),
            status: Status::Ok,
            value: String::new(),
            advice: String::new(),
            fix: None,
            dismissible: false,
            dismissed: false,
        }
    }

    fn set(&mut self, status: Status, advice: impl Into<String>) {
        self.status = status;
        self.advice = advice.into();
    }
}

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

/// Why this computer's network interfaces of a module could not be looked up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NicError {
    /// The module is not on USB (serial port, fake), so there is no
    /// interface to look for.
    NotUsb,
    /// Not implemented on this system (or for this kind of port) yet.
    Unsupported,
    /// The lookup failed.
    Failed(String),
}

/// Finds this computer's network interfaces of a USB device.
pub type NicLookup = Arc<dyn Fn(DeviceInfo) -> BoxFuture<'static, Result<Vec<Nic>, NicError>> + Send + Sync>;

/// The default [`NicLookup`]: by USB bus and address
/// ([`hostnet::for_usb`], macOS and Linux), or by device instance ID
/// ([`hostnet::for_instance`], Windows).
pub fn usb_nics(dev: DeviceInfo) -> BoxFuture<'static, Result<Vec<Nic>, NicError>> {
    Box::pin(async move {
        if !dev.instance.is_empty() {
            if !cfg!(windows) {
                return Err(NicError::Unsupported);
            }
            return hostnet::for_instance(&dev.instance).await.map_err(NicError::Failed);
        }
        if dev.address == 0 {
            // A port handed over by Android: hostnet cannot look a device
            // up by VID / PID alone yet.
            return Err(if dev.vid == 0 { NicError::NotUsb } else { NicError::Unsupported });
        }
        if !cfg!(any(target_os = "macos", target_os = "linux", target_os = "android")) {
            return Err(NicError::Unsupported);
        }
        hostnet::for_usb(dev.bus, dev.address, dev.vid, dev.pid).await.map_err(NicError::Failed)
    })
}

/// How long [`Runner::apply`](super::Runner::apply) waits around the restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartTiming {
    /// The module should leave USB this soon after the restart command (20 s).
    pub drop_wait: Duration,
    /// And be back (and read) within this (90 s).
    pub back_wait: Duration,
    /// A serial port stays open: wait this long before asking whether it is
    /// back (3 s).
    pub settle_wait: Duration,
    /// After it answers on a serial port again, let its status settle (2 s).
    pub after_answer: Duration,
}

impl Default for RestartTiming {
    fn default() -> RestartTiming {
        RestartTiming {
            drop_wait: Duration::from_secs(20),
            back_wait: Duration::from_secs(90),
            settle_wait: Duration::from_secs(3),
            after_answer: Duration::from_secs(2),
        }
    }
}

/// The wizard's settings for this program.
#[derive(Clone)]
pub struct Options {
    /// This computer (default: [`detect_host`]).
    pub host: Host,
    /// The program was started for one device by VID:PID or interface
    /// number; a USB mode change may make it lose the module ("" = no).
    pub pinned: String,
    /// How long to search before suggesting band / mode resets (60 s).
    pub register_wait: Duration,
    /// How long after registering before judging IMS (30 s).
    pub ims_wait: Duration,
    /// How long after registering the module gets to connect before the
    /// wizard asks about the APN (30 s).
    pub data_wait: Duration,
    /// At or above this temperature the radio is not switched on (75 °C).
    pub hot_c: f64,
    /// Keeps "don't show again" and "first seen" per module on this
    /// computer (`None` = only while the program runs). Used by [`Runner`](super::Runner).
    pub store: Option<Arc<dyn Store>>,
    /// Finds this computer's network interfaces of a USB device
    /// (default: [`usb_nics`]).
    pub nics: NicLookup,
    /// How often waiting checks run again (10 s), and how long after the
    /// module connected the runner keeps doing so (5 min).
    pub recheck_every: Duration,
    pub give_up: Duration,
    /// Waits around the restart.
    pub restart: RestartTiming,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            host: detect_host(),
            pinned: String::new(),
            register_wait: Duration::from_secs(60),
            ims_wait: Duration::from_secs(30),
            data_wait: Duration::from_secs(30),
            hot_c: 75.0,
            store: None,
            nics: Arc::new(usb_nics),
            recheck_every: Duration::from_secs(10),
            give_up: Duration::from_secs(300),
            restart: RestartTiming::default(),
        }
    }
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("host", &self.host)
            .field("pinned", &self.pinned)
            .field("register_wait", &self.register_wait)
            .field("ims_wait", &self.ims_wait)
            .field("data_wait", &self.data_wait)
            .field("hot_c", &self.hot_c)
            .field("store", &self.store.is_some())
            .field("recheck_every", &self.recheck_every)
            .field("give_up", &self.give_up)
            .field("restart", &self.restart)
            .finish_non_exhaustive()
    }
}

/// Features with their own rule here; other `wizard:` blocks are generic items.
const KNOWN: &[&str] = &["ims", "auto_dial", "bands", "network_mode", "usb_mode"];

/// In these USB modes the module starts the data connection and hands the
/// computer an address; in QMI / MBIM the computer does.
fn module_dials(net: &str) -> bool {
    matches!(net, "ecm" | "ncm" | "rndis")
}

/// Runs every check once. It sends only read commands.
pub async fn check(module: &dyn Module, opt: &Options) -> Vec<Item> {
    let st = module.state();
    if !st.connected {
        let mut it = Item::new("module", "Module");
        it.status = Status::Info;
        it.value = "not connected".into();
        it.advice = "Plug the module in; the checks run when it is back.".into();
        return vec![it];
    }
    let mut c = Checker {
        module,
        opt,
        prof: module.profile(),
        st,
        now: OffsetDateTime::now_utc(),
        usb_target: None,
        usb_now: None,
        dial_fix: false,
        data_down: false,
    };
    if c.st.inside_unreachable {
        return c.inside_unreachable().await;
    }
    let mut items = vec![c.module_item(), c.radio().await, c.sim().await];
    items.extend(c.network().await);
    items.push(c.ims().await);
    items.push(c.usb_mode().await);
    items.push(c.auto_dial().await);
    items.push(c.data());
    if c.data_down {
        items.push(c.apn());
    }
    items.extend(c.others().await);
    items.push(c.sms());
    items.push(c.host_nic().await);
    items
}

/// One round of checks.
struct Checker<'a> {
    module: &'a dyn Module,
    opt: &'a Options,
    prof: Option<Arc<Profile>>,
    st: ModuleState,
    now: OffsetDateTime,
    /// The mode the USB check suggests, if any.
    usb_target: Option<UsbMode>,
    usb_now: Option<UsbMode>,
    /// The auto dial check suggests switching it on.
    dial_fix: bool,
    /// The module should have connected by now and has not.
    data_down: bool,
}

impl Checker<'_> {
    /// The USB mode the module has, or is about to get.
    fn mode(&self) -> Option<&UsbMode> {
        self.usb_target.as_ref().or(self.usb_now.as_ref())
    }

    /// Time since `t`; an unknown time counts as long ago.
    fn since(&self, t: Option<OffsetDateTime>) -> Duration {
        t.map_or(Duration::MAX, |t| (self.now - t).try_into().unwrap_or(Duration::ZERO))
    }

    fn feature(&self, name: &str) -> Option<&modemist_profile::Feature> {
        self.prof.as_deref().and_then(|p| p.features.get(name))
    }

    fn has_wizard(&self, name: &str) -> bool {
        self.feature(name).is_some_and(|f| f.wizard.is_some())
    }

    /// The feature's query result when the profile has one and it gave records.
    async fn query(&self, name: &str) -> Option<QueryResult> {
        if !self.feature(name).is_some_and(|f| !f.query.is_empty()) {
            return None;
        }
        self.module.query_feature(name).await.ok().filter(|r| !r.records.is_empty())
    }

    /// The feature's query result, empty when it failed.
    async fn query_any(&self, name: &str) -> QueryResult {
        self.module.query_feature(name).await.unwrap_or_default()
    }

    fn wizard_check(&self, name: &str, res: &QueryResult) -> WizardVerdict {
        self.prof.as_deref().map_or(WizardVerdict::Unknown, |p| p.wizard_check(name, res))
    }

    /// Builds the wizard fix of a feature and judges its risk. (Items with a
    /// fix can always be hidden; see the runner.)
    fn fix_for(&self, name: &str, variant: &str, params: Map<String, Value>) -> Result<Fix, String> {
        let prof = self.prof.as_deref().ok_or_else(|| "no module profile".to_string())?;
        let plan = prof.plan_set(name, variant, &params).map_err(|e| e.to_string())?;
        if plan.risk.level == Level::Block {
            return Err(format!("{name}: {}", plan.risk.reason));
        }
        let mut f = Fix {
            feature: name.into(),
            variant: variant.into(),
            params,
            commands: plan.commands,
            reboot: plan.reboot,
            ..Fix::default()
        };
        if plan.risk.level >= Level::Warn {
            f.level = plan.risk.level.name().into();
            f.reason = plan.risk.reason;
        }
        Ok(f)
    }

    fn wizard_fix(&self, name: &str) -> Result<Fix, String> {
        let w = self.feature(name).and_then(|f| f.wizard.clone()).unwrap_or_default();
        self.fix_for(name, &w.fix, w.params)
    }

    fn sim_ready(&self) -> bool {
        self.st.sim.eq_ignore_ascii_case("READY")
    }

    // 1. Which module, which profile.
    fn module_item(&self) -> Item {
        let mut it = Item::new("module", "Module");
        let mut name = format!("{} {}", self.st.manufacturer, self.st.model).trim().to_string();
        if name.is_empty()
            && let Some(d) = &self.st.device
        {
            name = d.name.clone();
        }
        match &self.prof {
            None => {
                it.status = Status::Info;
                it.value = name;
                it.advice =
                    "No module profile matches this model, so only the standard checks run (SIM, radio, network, IMS)."
                        .into();
            }
            Some(p) => it.value = format!("{name} · profile {}", p.id),
        }
        it
    }

    /// The capability runs inside the module and this computer cannot reach
    /// it: what keeps it from reaching it (the USB mode, the network
    /// interface, the program still starting) is all that can be checked.
    async fn inside_unreachable(&mut self) -> Vec<Item> {
        let module = self.module_item();
        let usb = self.usb_mode().await;
        let nic = self.host_nic().await;
        let mut it = Item::new("capability", "Modemist in the module");
        it.value = "not reachable".into();
        let wait = if self.usb_target.is_some() {
            it.set(
                Status::Info,
                format!(
                    "Modemist runs inside this module. {} reaches it over the module's USB network interface, which the module's current USB mode does not give here: switch the USB mode (below).",
                    self.opt.host.name
                ),
            );
            false
        } else if nic.status == Status::Ok {
            it.value = "starting".into();
            it.set(
                Status::Wait,
                "Modemist runs inside this module and does not answer yet. It starts about 1-2 minutes after the module powers on.",
            );
            true
        } else {
            let mut advice = "Modemist runs inside this module; this computer reaches it over the module's USB network interface, which is not up here yet.".to_string();
            if self.opt.host.kind == "macos" {
                advice += " macOS does not bring up a USB network interface that appears while the screen is locked: unplug the module and plug it in again.";
            }
            it.set(Status::Wait, advice);
            true
        };
        let reason = "Read by Modemist inside the module, which this computer cannot reach yet.";
        let mut items = vec![module, it];
        for (id, title) in [("radio", "Radio"), ("sim", "SIM card"), ("network", "Network"), ("data", "Data connection (module)")] {
            let mut x = Item::new(id, title);
            x.set(Status::Skip, reason);
            items.push(x);
        }
        let mut sms = Item::new("sms", "SMS");
        sms.value = "kept in the module".into();
        sms.set(
            if wait { Status::Wait } else { Status::Info },
            "Modemist inside the module receives and keeps the messages; they show here once this computer reaches it.",
        );
        items.push(sms);
        items.push(usb);
        items.push(nic);
        items
    }

    // 2. Radio on (AT+CFUN).
    async fn radio(&self) -> Item {
        let mut it = Item::new("radio", "Radio");
        match self.st.radio {
            None => it.set(Status::Skip, "The module did not answer AT+CFUN?."),
            Some(1) => {
                it.status = Status::Ok;
                it.value = "on".into();
            }
            Some(_) if self.st.radio_off_by_user => {
                it.value = "off (airplane mode)".into();
                it.set(Status::Info, "Turned off on purpose. Turn the radio on again for service.");
            }
            Some(n) => {
                it.value = format!("off (CFUN {n})");
                if let Some(t) = self.hottest().await.filter(|t| *t >= self.opt.hot_c) {
                    it.set(
                        Status::Info,
                        format!(
                            "The module is at {t:.0} °C; the radio may be off to protect it. Let it cool down first."
                        ),
                    );
                    return it;
                }
                it.set(Status::Suggest, "Turn the radio on (airplane mode off).");
                it.fix = Some(Fix { commands: vec!["AT+CFUN=1".into()], ..Fix::default() });
            }
        }
        it
    }

    async fn hottest(&self) -> Option<f64> {
        let res = self.query("temperature").await?;
        res.records
            .iter()
            .filter_map(|r| r.get("celsius").filter(|v| v.is_number()).and_then(Value::as_f64))
            .reduce(f64::max)
    }

    // 3. SIM card.
    async fn sim(&self) -> Item {
        let mut it = Item::new("sim", "SIM card");
        it.value = self.st.sim.clone();
        let slot = match self.query("sim_slot").await {
            Some(res) => res.records[0].get("slot").map(sprint).unwrap_or_default(),
            None => String::new(),
        };
        let u = self.st.sim.to_uppercase();
        if u == "READY" {
            it.status = Status::Ok;
            it.value = "ready".into();
            if !slot.is_empty() {
                it.value += &format!(" (slot {slot})");
            }
        } else if u.contains("PIN") || u.contains("PUK") {
            let what = if u.contains("PUK") { "PUK" } else { "PIN" };
            it.set(
                Status::Info,
                format!("The SIM asks for a {what}. Turn the PIN lock off in a phone, then put the card back."),
            );
        } else if u == "BUSY" || u == "NOT READY" {
            it.set(Status::Wait, "The SIM is starting.");
        } else {
            if it.value.is_empty() {
                it.value = "not found".into();
            }
            let mut advice = "No usable SIM card. Check that it sits properly in the socket.".to_string();
            if !slot.is_empty() {
                advice += &format!(
                    " This module has two slots and uses slot {slot} now; the card may be in the other one (change sim_slot in the settings)."
                );
            }
            it.set(Status::Info, advice);
        }
        it
    }

    // 4. Registration, and band / mode resets when there is no service.
    async fn network(&self) -> Vec<Item> {
        let mut it = Item::new("network", "Network");
        if self.st.registered() {
            it.status = Status::Ok;
            let v = format!("{} · {}", self.st.operator, self.st.act_name);
            it.value = v.trim().trim_matches(|c| c == ' ' || c == '·').to_string();
            if it.value.is_empty() {
                it.value = "registered".into();
            }
            return vec![it];
        }
        if self.st.radio.is_some_and(|r| r != 1) {
            it.set(Status::Skip, "The radio is off.");
            return vec![it];
        }
        if !self.sim_ready() {
            it.set(Status::Skip, "Needs a SIM card.");
            return vec![it];
        }
        if self.since(self.st.connected_at) < self.opt.register_wait {
            it.value = "searching".into();
            it.set(Status::Wait, format!("Looking for the network (up to {} s).", self.opt.register_wait.as_secs()));
            return vec![it];
        }
        it.value = "not registered".into();
        it.set(
            Status::Info,
            "No service after a minute. Check the antennas and that the SIM has service here. If bands or the network type were locked before, the suggestions below undo that.",
        );
        let mut out = vec![it];
        for name in ["network_mode", "bands"] {
            if self.has_wizard(name) {
                out.push(self.reset_item(name).await);
            }
        }
        out
    }

    async fn reset_item(&self, name: &str) -> Item {
        let title = if name == "network_mode" { "Network type" } else { "Band lock" };
        let mut it = Item::new(name, title);
        let res = self.query_any(name).await;
        it.value = summarize_result(&res);
        if self.wizard_check(name, &res) == WizardVerdict::Ok {
            it.status = Status::Ok;
            return it;
        }
        match self.wizard_fix(name) {
            Err(e) => it.set(Status::Failed, e),
            Ok(fix) => {
                it.fix = Some(fix);
                let advice = if name == "network_mode" {
                    "Let the module search every network type again."
                } else {
                    "Unlock all bands again."
                };
                it.set(Status::Suggest, advice);
            }
        }
        it
    }

    // 5. IMS: judged by whether it registered, not by the switch.
    async fn ims(&self) -> Item {
        let mut it = Item::new("ims", "IMS (VoLTE, SMS on 5G SA)");
        if !self.sim_ready() {
            it.set(Status::Skip, "Needs a SIM card.");
            return it;
        }
        if !self.st.registered() {
            it.set(Status::Skip, "Waits for the network.");
            return it;
        }
        // Where does registration come from: the standard AT+CIREG?, else a
        // "registered" field in the profile's ims query (QDC507: its
        // firmware does not answer AT+CIREG?). Neither: say so now instead
        // of waiting for nothing.
        let (mut registered, mut known, mut switch_val) = (false, false, String::new());
        if let Some(ims) = &self.st.ims {
            (registered, known) = (ims.registered, true);
            if registered {
                let mut svc = vec![];
                if ims.voice {
                    svc.push("voice");
                }
                if ims.sms {
                    svc.push("SMS");
                }
                it.value = "registered".into();
                if !svc.is_empty() {
                    it.value += &format!(" ({})", svc.join(", "));
                }
            }
        } else if let Some(res) = self.query("ims").await {
            switch_val = summarize_result(&res);
            if let Some(v) = res.records[0].get("registered") {
                (registered, known) = (sprint(v) == "1", true);
                if registered {
                    it.value = "registered".into();
                }
            }
        }
        if !known {
            it.set(
                Status::Skip,
                "This module does not report whether IMS registered (no AT+CIREG?), so the wizard leaves IMS alone.",
            );
            if !switch_val.is_empty() {
                it.value = format!("switch: {switch_val}");
            }
            return it;
        }
        if !registered && self.st.registered_since.is_some() && self.since(self.st.registered_since) < self.opt.ims_wait
        {
            it.value = "registering".into();
            it.set(Status::Wait, "IMS registers some seconds after the network.");
            return it;
        }
        if registered {
            it.status = Status::Ok;
            return it;
        }
        it.value = "not registered".into();
        it.dismissible = true;
        if !self.has_wizard("ims") {
            it.set(
                Status::Info,
                "IMS did not register, and this module's IMS switch cannot be changed from here. Without IMS there are no calls, and on 5G SA often no SMS.",
            );
            return it;
        }
        let res = self.query_any("ims").await;
        match self.wizard_check("ims", &res) {
            WizardVerdict::Ok => it.set(
                Status::Info,
                "IMS is already switched on but did not register. The SIM probably has no VoLTE (common for IoT and data-only cards); ask the carrier. Without it there are no calls, and on 5G SA often no SMS.",
            ),
            WizardVerdict::Fix => match self.wizard_fix("ims") {
                Err(e) => it.set(Status::Failed, e),
                Ok(fix) => {
                    it.fix = Some(fix);
                    if let Some(v) = res.records.first().and_then(|r| r.get("setting")) {
                        it.value = format!("not registered · switch {}", sprint(v));
                    }
                    it.set(
                        Status::Suggest,
                        "Switch IMS on (after a restart). Needed for calls, and for SMS on 5G SA. If the SIM has no VoLTE it will still not register; then hide this.",
                    );
                }
            },
            WizardVerdict::Unknown => it.set(Status::Info, "IMS did not register, and the IMS switch could not be read."),
        }
        it
    }

    // 6. USB network mode for this computer.
    async fn usb_mode(&mut self) -> Item {
        let mut it = Item::new("usb_mode", "USB network mode");
        let Some(prof) = self.prof.clone().filter(|p| p.features.contains_key("usb_mode") && !p.usb_modes.is_empty())
        else {
            it.set(Status::Skip, "The module profile cannot read the USB mode.");
            return it;
        };
        let Some(res) = self.query("usb_mode").await else {
            it.set(Status::Failed, "Reading the USB mode failed.");
            return it;
        };
        let raw = res.records[0].get("value").cloned().unwrap_or(Value::Null);
        let Some(cur) = prof.usb_mode_by_value(&raw).cloned() else {
            it.value = sprint(&raw);
            it.set(Status::Info, "This USB mode is not in the module profile.");
            return it;
        };
        self.usb_now = Some(cur.clone());
        let h = &self.opt.host;
        it.value = format!("{} ({})", cur.name, cur.value);
        if h.usable(&cur.net) {
            it.status = Status::Ok;
            it.value += &format!(" · {} can use it", h.name);
            return it;
        }
        let Some(target) = pick_mode(&prof, h).cloned() else {
            it.set(
                Status::Info,
                format!(
                    "{} cannot use {} without extra drivers, and this module has no mode it can use ({}).",
                    h.name,
                    cur.net.to_uppercase(),
                    h.nets.join(", ").to_uppercase()
                ),
            );
            return it;
        };
        let mut params = Map::new();
        params.insert("value".into(), Value::from(target.value));
        let mut fix = match self.fix_for("usb_mode", "", params) {
            Ok(f) => f,
            Err(e) => {
                it.set(Status::Failed, e);
                return it;
            }
        };
        let mut advice = format!(
            "{} cannot use {} without extra drivers. Switch to {} ({}); the module restarts for it.",
            h.name,
            cur.net.to_uppercase(),
            target.name,
            target.value
        );
        if !self.opt.pinned.is_empty() {
            advice += &format!(
                " Modemist was started for {} only; after the switch the module may not match that any more, so restart Modemist without --dev / --if.",
                self.opt.pinned
            );
            if fix.level.is_empty() {
                fix.level = Level::Warn.name().into();
                fix.reason = format!("Modemist was started with {}", self.opt.pinned);
            }
        }
        self.usb_target = Some(target);
        it.fix = Some(fix);
        it.set(Status::Suggest, advice);
        it
    }

    // 7. Auto dial, when the module (not the computer) dials.
    async fn auto_dial(&mut self) -> Item {
        let mut it = Item::new("auto_dial", "Automatic connection");
        let Some(net) = self.mode().map(|m| m.net.clone()) else {
            it.set(Status::Skip, "The USB mode is not known.");
            return it;
        };
        if !module_dials(&net) {
            it.set(Status::Skip, format!("In {} mode the computer dials, not the module.", net.to_uppercase()));
            return it;
        }
        if !self.has_wizard("auto_dial") {
            // e.g. RM500Q, QDC507: no command that makes it dial by itself.
            // When it is connected already (the QDC507 in ECM is), that is
            // all that matters here.
            if self.usb_target.is_none() && self.st.data.as_ref().is_some_and(|d| d.up) {
                it.status = Status::Ok;
                it.value = "connected by itself".into();
                return it;
            }
            it.set(
                Status::Info,
                format!(
                    "In {} mode the module should start the connection, but its profile knows no command to make it do so by itself. If no address arrives, the connection may have to be started by hand. Not tested yet.",
                    net.to_uppercase()
                ),
            );
            return it;
        }
        let res = self.query_any("auto_dial").await;
        it.value = summarize_result(&res);
        match self.wizard_check("auto_dial", &res) {
            WizardVerdict::Ok => {
                it.status = Status::Ok;
                it.value = "on".into();
            }
            WizardVerdict::Fix => match self.wizard_fix("auto_dial") {
                Err(e) => it.set(Status::Failed, e),
                Ok(fix) => {
                    it.fix = Some(fix);
                    it.value = "off".into();
                    it.set(
                        Status::Suggest,
                        format!(
                            "In {} mode the module connects by itself and gives this computer an address; switch that on.",
                            net.to_uppercase()
                        ),
                    );
                    self.dial_fix = true;
                }
            },
            WizardVerdict::Unknown => it.set(Status::Failed, "Reading the automatic connection setting failed."),
        }
        it
    }

    // 8. The module's own data connection (when the module dials).
    fn data(&mut self) -> Item {
        let mut it = Item::new("data", "Data connection (module)");
        let mode_net = self.mode().map(|m| m.net.clone());
        if !self.sim_ready() {
            it.set(Status::Skip, "Needs a SIM card.");
            return it;
        }
        if !self.st.registered() {
            it.set(Status::Skip, "Waits for the network.");
            return it;
        }
        let Some(d) = &self.st.data else {
            it.set(Status::Skip, "The module does not report its data connection (AT+CGACT?).");
            return it;
        };
        if self.usb_target.is_some() {
            it.set(Status::Skip, "Checked after the USB mode change.");
            return it;
        }
        if let Some(net) = mode_net.as_deref().filter(|n| !module_dials(n)) {
            it.set(
                Status::Skip,
                format!("In {} mode this computer starts the connection, not the module.", net.to_uppercase()),
            );
            return it;
        }
        let dc = d.data_context();
        if d.up {
            it.status = Status::Ok;
            it.value = "connected".into();
            if let Some(dc) = dc {
                let mut parts = vec![];
                if !dc.apn.is_empty() {
                    parts.push(format!("APN {}", dc.apn));
                }
                parts.extend(dc.addrs.iter().cloned());
                if !parts.is_empty() {
                    it.value += &format!(" · {}", parts.join(" · "));
                }
            }
            return it;
        }
        it.value = "not connected".into();
        if let Some(dc) = dc.filter(|dc| !dc.apn.is_empty()) {
            it.value += &format!(" · APN {}", dc.apn);
        }
        if mode_net.is_none() {
            it.set(
                Status::Skip,
                "The USB network mode is not known, so the wizard cannot tell whether the module or this computer should connect.",
            );
        } else if self.dial_fix {
            it.set(Status::Skip, "Comes up once automatic connection is on.");
        } else if self.st.registered_since.is_some() && self.since(self.st.registered_since) < self.opt.data_wait {
            it.set(Status::Wait, "The module connects some seconds after it registers.");
        } else {
            it.set(
                Status::Info,
                "The module is registered but did not connect. Data-only and IoT SIMs often need their own APN (below); otherwise check that the SIM has data.",
            );
            self.data_down = true;
        }
        it
    }

    // 8b. APN, only when the module should have connected and has not.
    fn apn(&self) -> Item {
        let mut it = Item::new("apn", "APN");
        it.dismissible = true;
        let (mut cid, mut typ, mut cur) = (1, "IPV4V6".to_string(), String::new());
        if let Some(dc) = self.st.data.as_ref().and_then(|d| d.data_context()) {
            (cid, cur) = (dc.cid, dc.apn.clone());
            if !dc.pdp_type.is_empty() {
                typ = dc.pdp_type.clone();
            }
        }
        it.value = if cur.is_empty() { "(empty)".into() } else { cur.clone() };
        it.set(
            Status::Suggest,
            "Enter the APN your carrier gives for this SIM (data-only and IoT cards often need one). The module restarts to use it.",
        );
        it.fix = Some(Fix {
            commands: vec![format!(r#"AT+CGDCONT={cid},"{typ}","{{apn}}""#)],
            reboot: true,
            inputs: vec![Input {
                name: "apn".into(),
                label: "APN".into(),
                value: cur,
                pattern: APN_PATTERN.into(),
                hint: "From the carrier or the SIM's papers, e.g. cmiot, 3gnet, ctnet".into(),
            }],
            ..Fix::default()
        });
        it
    }

    // 9. Messages: can they be read, and is the module's storage kept free.
    fn sms(&self) -> Item {
        let mut it = Item::new("sms", "SMS");
        let b = self.module.sms();
        if b.off {
            it.set(Status::Skip, "Messages are not read here; `modemist serve` reads them.");
            return it;
        }
        if !self.sim_ready() {
            it.set(Status::Skip, "Needs a SIM card.");
            return it;
        }
        if !b.error.is_empty() {
            it.value = "not available".into();
            it.set(Status::Info, b.error);
            return it;
        }
        if b.updated_at.is_none() || b.storage.name.is_empty() {
            it.set(Status::Wait, "Reading the messages.");
            return it;
        }
        let st = &b.storage;
        it.status = Status::Ok;
        it.value = format!("ready · module storage {} {}/{}", st.name, st.used, st.total);
        if b.auto_clean {
            it.value += " · removed from the module once archived";
            return it;
        }
        it.value += " · kept in the module";
        if st.total > 0 && st.used >= st.total - 5 {
            it.set(
                Status::Info,
                "The module's message storage is almost full; new messages are lost until some are deleted. Delete some in the message list, or let Modemist remove archived ones from the module.",
            );
        }
        it
    }

    // 10. Wizard blocks on features this module has no rule for.
    async fn others(&self) -> Vec<Item> {
        let Some(prof) = self.prof.clone() else { return vec![] };
        let mut out = vec![];
        for name in prof.wizard_features() {
            if KNOWN.contains(&name) {
                continue;
            }
            let doc = prof.features.get(name).map(|f| f.doc.as_str()).unwrap_or_default();
            let mut it = Item::new(&format!("other.{name}"), if doc.is_empty() { name } else { doc });
            let res = self.query_any(name).await;
            it.value = summarize_result(&res);
            if prof.wizard_check(name, &res) == WizardVerdict::Ok {
                it.status = Status::Ok;
            } else {
                match self.wizard_fix(name) {
                    Err(e) => it.set(Status::Failed, e),
                    Ok(fix) => {
                        it.status = Status::Suggest;
                        it.fix = Some(fix);
                        it.dismissible = true;
                    }
                }
            }
            out.push(it);
        }
        out
    }

    // 11. Did this computer get a network interface from the module?
    async fn host_nic(&self) -> Item {
        let mut it = Item::new("host_nic", "Network interface on this computer");
        let Some(dev) = self.st.device.clone() else {
            it.set(Status::Skip, "Not a USB device.");
            return it;
        };
        let host = &self.opt.host;
        let nics = match (self.opt.nics)(dev).await {
            Ok(n) => n,
            Err(NicError::NotUsb) => {
                it.set(Status::Skip, "Not a USB device.");
                return it;
            }
            Err(NicError::Unsupported) => {
                it.set(Status::Skip, format!("Not checked on {} yet.", host.name));
                return it;
            }
            Err(NicError::Failed(e)) => {
                it.set(Status::Failed, format!("Looking for the interface failed: {e}"));
                return it;
            }
        };
        if let Some(n) = nics.iter().find(|n| n.has_address()) {
            it.status = Status::Ok;
            it.value = format!("{} · {}", n.name, n.ipv4.iter().chain(&n.ipv6).cloned().collect::<Vec<_>>().join(", "));
            return it;
        }
        if !nics.is_empty() {
            let names: Vec<&str> = nics.iter().map(|n| n.name.as_str()).collect();
            it.value = format!("{} · no address", names.join(", "));
            let mut advice = "The interface is there but has no address yet.".to_string();
            match self.usb_now.as_ref().map(|m| m.net.as_str()) {
                Some(net @ ("qmi" | "mbim")) => {
                    advice += &format!(
                        " In {} mode this computer has to start the connection (a dialer).",
                        net.to_uppercase()
                    )
                }
                _ => {
                    advice += " The module connects by itself once it has service; if it stays like this, check the APN in the module."
                }
            }
            it.set(Status::Info, advice);
            return it;
        }
        if self.usb_target.is_some() {
            it.set(Status::Skip, "Appears after the USB mode change.");
        } else if let Some(now) = self.usb_now.as_ref().filter(|m| !host.usable(&m.net)) {
            it.set(Status::Info, format!("None: {} cannot use {} by itself.", host.name, now.net.to_uppercase()));
        } else if self.usb_now.is_none() {
            it.value = "none".into();
            it.set(
                Status::Info,
                "No network interface from this module. Its USB network mode is not in the module profile, so the wizard cannot tell whether this computer could use it.",
            );
        } else {
            it.value = "none".into();
            let mut advice = "No network interface from this module.".to_string();
            if host.kind == "macos" {
                advice += " Look in System Settings > Network; macOS may ask to allow the new device.";
            }
            it.set(Status::Info, advice);
        }
        it
    }
}

/// Letters, digits, dots and dashes (27.007 APN network identifier);
/// nothing that could end the command.
pub(crate) const APN_PATTERN: &str = r"^[A-Za-z0-9][A-Za-z0-9.-]{0,62}$";

/// The profile's `usb_prefer` for this host if this host can use it, else
/// the first usable mode that keeps an AT port, needs no extra confirmation
/// and has no ADB (one with ADB if that is all there is).
pub fn pick_mode<'p>(prof: &'p Profile, host: &Host) -> Option<&'p UsbMode> {
    if let Some(m) = prof
        .usb_prefer
        .get(&host.prefer)
        .and_then(|v| prof.usb_mode_by_value(&Value::from(*v)))
        .filter(|m| host.usable(&m.net) && !m.no_at)
    {
        return Some(m);
    }
    let mut fallback = None;
    for m in prof.usb_modes.iter().filter(|m| host.usable(&m.net) && !m.no_at && m.level.is_empty()) {
        if !m.adb {
            return Some(m);
        }
        fallback.get_or_insert(m);
    }
    fallback
}

/// Prints a query result briefly: "mode AUTO", "setting 0".
pub(crate) fn summarize_result(res: &QueryResult) -> String {
    res.records
        .iter()
        .map(|r| {
            let mut kv: Vec<String> = r
                .iter()
                .filter(|(k, _)| *k != "rat" && *k != "role")
                .map(|(k, v)| format!("{k} {}", sprint(v)))
                .collect();
            kv.sort();
            let prefix = r.get("rat").map(|v| format!("{}: ", sprint(v))).unwrap_or_default();
            prefix + &kv.join(", ")
        })
        .collect::<Vec<_>>()
        .join("; ")
}
