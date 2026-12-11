//! The hub: every module on this computer, each with the capability that
//! serves it (`docs/cap-api-v1.md` §7).
//!
//! For each device a scanner finds, the hub opens the AT port, reads the
//! IMEI (→ module id), and then:
//! - a capability already runs inside the module (found on the module's
//!   network interface, same id) → the module's requests go there;
//! - this app installed one before but cannot reach it → management only
//!   (no second capability: two would both read and delete SMS);
//! - otherwise → a capability instance in this process gets the AT port.
//!
//! A module that restarts or is plugged in again comes back under a new
//! USB key but the same id, and gets its instance back. Each module also
//! has a setup wizard runner.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use modemist_at::Response;
use modemist_cap::{Instance, Profiles};
use modemist_profile::{Profile, QueryResult};
use serde::Serialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, broadcast};

use crate::scan::{BoxFuture, Candidate, Opened, Scanner};
use crate::setup;

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Finds a capability running inside the module: its base URL
/// (`http://192.168.225.1:7280`) when one answers with this module's id.
pub type RemoteLookup = Arc<dyn Fn(Candidate, String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// Looks on the module itself (over its ADB interface) whether a
/// capability is installed in `dir` and switched on: `Some(secret)` (the
/// pairing secret, empty when unreadable) if so. Used for modules this
/// computer has no record of (installed from another computer, or shipped
/// with it), so that it does not start a second capability on them.
pub type InsideProbe = Arc<dyn Fn(Candidate, String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// Does what the page asks about a driver (Windows): binding WinUSB
/// (elevated), opening a page. Returns what to tell the user.
pub type DriverTool = Arc<dyn Fn(crate::windev::DriverAction) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// The default [`DriverTool`]: `windev::run_action` off the async threads.
pub fn default_driver_tool() -> DriverTool {
    Arc::new(|a| Box::pin(async move { tokio::task::spawn_blocking(move || crate::windev::run_action(&a)).await.map_err(|e| e.to_string())? }))
}

pub struct HubConfig {
    pub scanner: Arc<dyn Scanner>,
    pub profiles: Profiles,
    /// Archives of in-app instances: `<data>/modules/<id>.redb`; None = memory.
    pub data: Option<PathBuf>,
    pub setup: setup::Options,
    pub scan_every: Duration,
    pub remote: RemoteLookup,
    /// Modules this app installed a capability into (they are never given a
    /// second one here).
    pub installed: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// For modules whose profile says how the capability runs inside them
    /// and that this computer has no record of: is it in there?
    pub inside: InsideProbe,
    /// How often a module whose capability is inside but not reachable is
    /// looked for again (it starts some time after the module, and the
    /// network interface comes after a USB mode switch).
    pub recheck_every: Duration,
    /// How long the event stream of a capability inside a module may say
    /// nothing before it is opened again. The capability sends a keepalive
    /// every 15 s; after the module was unplugged and plugged in again the
    /// old connection stays open here with nobody at the other end.
    pub relay_idle: Duration,
    /// What carries call sound for in-app instances (fake modules: a loopback).
    pub sound: Option<Arc<dyn modemist_media::Source>>,
    /// Opens a module's USB sound card on this computer for in-app
    /// instances whose call audio is ready on it (`modemist_soundcard::source`
    /// on macOS); None = such modules get no call sound here.
    pub sound_card: Option<modemist_cap::CardSource>,
    pub keep_in_module: bool,
    pub poll: Duration,
    pub log: Option<Log>,
    /// The module build of `modemist-cap` (ARMv7), for installing into
    /// modules; None = installing is not offered.
    pub module_binary: Option<PathBuf>,
    /// The files the app carries for modules (`install.files` names them),
    /// e.g. a module's call-sound helper; None = none.
    pub module_kit: Option<PathBuf>,
    /// Driver fixes (Windows).
    pub drivers: DriverTool,
}

impl HubConfig {
    pub fn new(scanner: Arc<dyn Scanner>, profiles: Profiles) -> HubConfig {
        HubConfig {
            scanner,
            profiles,
            data: None,
            setup: setup::Options::default(),
            scan_every: Duration::from_secs(2),
            remote: default_remote_lookup(),
            installed: Arc::new(|_| false),
            inside: default_inside_probe(),
            recheck_every: Duration::from_secs(4),
            relay_idle: Duration::from_secs(45),
            sound: None,
            sound_card: None,
            keep_in_module: false,
            poll: Duration::from_secs(5),
            log: None,
            module_binary: None,
            module_kit: None,
            drivers: default_driver_tool(),
        }
    }
}

/// Looks on the module's network interfaces of this computer for a
/// capability at `x.y.z.1:7280` whose `info.module` is this id.
pub fn default_remote_lookup() -> RemoteLookup {
    Arc::new(|c: Candidate, id: String| {
        Box::pin(async move {
            let nics = if !c.instance.is_empty() {
                crate::hostnet::for_instance(&c.instance).await.ok()?
            } else if c.bus != 0 {
                crate::hostnet::for_usb(c.bus, c.address, c.vid, c.pid).await.ok()?
            } else {
                return None;
            };
            for nic in nics.iter().filter(|n| n.has_address()) {
                let Some(gw) = nic.gateway_guess() else { continue };
                let base = format!("http://{gw}:7280");
                if let Ok(Ok(v)) = tokio::time::timeout(Duration::from_millis(1500), crate::client::get_json(&format!("{base}/api/v1/info"))).await {
                    if v["module"] == json!(id) {
                        return Some(base);
                    }
                }
            }
            None
        })
    })
}

/// Asks the module over its ADB interface (if this USB mode has one)
/// whether `<dir>/modemist-cap` is there and not switched off.
pub fn default_inside_probe() -> InsideProbe {
    Arc::new(|c: Candidate, dir: String| {
        Box::pin(async move {
            if c.bus == 0 && c.instance.is_empty() {
                return None;
            }
            let (key, instance) = (c.key.clone(), c.instance.clone());
            let dev = tokio::task::spawn_blocking(move || crate::usb::find(&key, &instance)).await.ok()?.ok()??;
            let adb_if = crate::install::adb_interface(&dev.interfaces)?;
            let handle = dev.open().ok()?;
            let stream = crate::usb::UsbStream::open(&handle, adb_if, format!("usb {} adb", dev.key)).ok()?;
            let mut adb = tokio::time::timeout(Duration::from_secs(4), modemist_adb::Adb::connect(stream, Duration::from_secs(3)))
                .await
                .ok()?
                .ok()?;
            let out = tokio::time::timeout(Duration::from_secs(4), adb.shell(&crate::install::probe_command(&dir))).await.ok()?.ok()?;
            crate::install::parse_probe(&String::from_utf8_lossy(&out))
        })
    })
}

/// Where a module's capability was found on (re)connecting.
enum Found {
    /// Inside the module, answering at this base URL.
    Module(String),
    /// Inside the module, not reachable from here.
    Inside,
    /// Not inside: this app runs one.
    Here,
}

impl Found {
    /// Whether a module already placed at `p` can stay as it is.
    fn fits(&self, p: &Place) -> bool {
        match (self, p) {
            (Found::Module(b), Place::Module { base }) => b == base,
            (Found::Inside, Place::Unreachable) | (Found::Here, Place::App(_)) => true,
            _ => false,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Found::Module(_) => "module",
            Found::Inside => "none",
            Found::Here => "app",
        }
    }
}

/// Where a module's capability runs.
pub enum Place {
    /// In this app.
    App(Instance),
    /// Inside the module: requests are passed on to `base`.
    Module { base: String },
    /// Installed inside the module by this app but not reachable here.
    Unreachable,
}

impl Place {
    pub fn name(&self) -> &'static str {
        match self {
            Place::App(_) => "app",
            Place::Module { .. } => "module",
            Place::Unreachable => "none",
        }
    }
}

#[derive(Clone, Default)]
struct Seen {
    key: String,
    port: String,
    connected: bool,
    last_seen: Option<OffsetDateTime>,
    candidate: Candidate,
    model: String,
}

/// One module.
pub struct Module {
    pub id: String,
    pub imei: String,
    pub place: Place,
    pub runner: Arc<setup::Runner>,
    seen: Mutex<Seen>,
    /// A raw AT session on this computer's port, for the wizard when the
    /// capability runs inside the module.
    session: Mutex<Option<Arc<modemist_at::Session>>>,
    /// The latest state and message box the module's own capability sent
    /// (its events), for the wizard.
    remote_state: Mutex<Option<Value>>,
    remote_sms: Mutex<Option<Value>>,
    changed: Arc<Notify>,
}

#[derive(Clone, Debug)]
enum KeyState {
    Busy,
    Attached,
    Failed { until: Instant, wait: Duration },
}

/// A device the hub shows but cannot use.
#[derive(Clone, Debug, Serialize)]
pub struct DeviceInfo {
    #[serde(flatten)]
    pub candidate: Candidate,
    /// probing, failed, no_at
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

pub struct Hub {
    cfg: HubConfig,
    modules: Mutex<BTreeMap<String, Arc<Module>>>,
    order: Mutex<Vec<String>>,
    keys: Mutex<HashMap<String, KeyState>>,
    devices: Mutex<BTreeMap<String, DeviceInfo>>,
    events: broadcast::Sender<Value>,
    /// Pairing secrets read from modules by [`HubConfig::inside`].
    found: Mutex<HashMap<String, String>>,
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

impl Hub {
    pub fn new(cfg: HubConfig) -> Arc<Hub> {
        let (events, _) = broadcast::channel(512);
        Arc::new(Hub {
            cfg,
            modules: Mutex::new(BTreeMap::new()),
            order: Mutex::new(vec![]),
            keys: Mutex::new(HashMap::new()),
            devices: Mutex::new(BTreeMap::new()),
            events,
            found: Mutex::new(HashMap::new()),
        })
    }

    /// The pairing secret of a capability found inside a module that this
    /// computer did not install (read from the module over ADB).
    pub fn found_secret(&self, id: &str) -> Option<String> {
        self.found.lock().unwrap().get(id).filter(|s| !s.is_empty()).cloned()
    }

    fn log(&self, msg: &str) {
        if let Some(l) = &self.cfg.log {
            l(msg);
        }
    }

    pub fn profiles(&self) -> &Profiles {
        &self.cfg.profiles
    }

    /// Events for every module, as the JSON the page receives.
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    fn emit(&self, v: Value) {
        let _ = self.events.send(v);
    }

    fn emit_modules(&self) {
        let l = self.list();
        self.emit(json!({"type": "modules", "modules": l, "time": rfc3339(now())}));
    }

    pub fn module(&self, id: &str) -> Option<Arc<Module>> {
        self.modules.lock().unwrap().get(id).cloned()
    }

    /// The module `me` points to, if it is still the hub's module `id` (not
    /// replaced after its place changed).
    fn current(&self, id: &str, me: &std::sync::Weak<Module>) -> Option<Arc<Module>> {
        let m = me.upgrade()?;
        self.module(id).filter(|x| Arc::ptr_eq(x, &m))
    }

    pub fn modules(&self) -> Vec<Arc<Module>> {
        let m = self.modules.lock().unwrap();
        self.order.lock().unwrap().iter().filter_map(|id| m.get(id).cloned()).collect()
    }

    /// `GET /api/v1/modules`.
    pub fn list(&self) -> Value {
        let mut mods = vec![];
        for m in self.modules() {
            let s = m.seen.lock().unwrap().clone();
            let mut info = match &m.place {
                Place::App(inst) => inst
                    .modules()
                    .modules
                    .first()
                    .map(|i| serde_json::to_value(i).unwrap_or(Value::Null))
                    .unwrap_or_else(|| json!({"id": m.id, "connected": false})),
                _ => json!({"id": m.id, "connected": s.connected, "imei": m.imei, "model": s.model}),
            };
            let o = info.as_object_mut().unwrap();
            o.insert("id".into(), json!(m.id));
            if !s.port.is_empty() {
                o.insert("port".into(), json!(s.port));
            }
            if s.connected && s.key.contains('.') {
                o.insert("usb".into(), json!(s.key));
            }
            if !s.candidate.name.is_empty() && !o.contains_key("name") {
                o.insert("name".into(), json!(s.candidate.name));
            }
            if s.connected && !s.candidate.drivers.is_empty() {
                o.insert("drivers".into(), json!(s.candidate.drivers));
            }
            if let Some(t) = s.last_seen {
                o.insert("last_seen".into(), json!(rfc3339(t)));
            }
            o.insert("place".into(), json!(m.place.name()));
            // The capability inside the module: the same address from any
            // device the module is plugged into (the About page's QR code).
            if let Place::Module { base } = &m.place {
                o.insert("web".into(), json!(base));
            }
            o.insert("setup".into(), serde_json::to_value(m.runner.summary()).unwrap_or(Value::Null));
            mods.push(info);
        }
        let devices: Vec<DeviceInfo> = self.devices.lock().unwrap().values().cloned().collect();
        json!({"modules": mods, "devices": devices})
    }

    /// Scans until the task is dropped.
    pub async fn run(self: &Arc<Self>) {
        loop {
            self.scan_once().await;
            tokio::time::sleep(self.cfg.scan_every).await;
        }
    }

    /// One scan: new devices are opened in the background.
    pub async fn scan_once(self: &Arc<Self>) {
        let cands = match self.cfg.scanner.scan().await {
            Ok(c) => c,
            Err(e) => {
                self.log(&format!("scan: {e}"));
                return;
            }
        };
        let present: Vec<String> = cands.iter().map(|c| c.key.clone()).collect();
        let mut changed = false;
        {
            // Devices that are gone: forget their key state and listing.
            let mut keys = self.keys.lock().unwrap();
            keys.retain(|k, st| present.contains(k) || matches!(st, KeyState::Busy));
            let mut devs = self.devices.lock().unwrap();
            let before = devs.len();
            devs.retain(|k, _| present.contains(k));
            changed |= devs.len() != before;
        }
        for c in cands {
            if c.no_at {
                let mut devs = self.devices.lock().unwrap();
                if devs.get(&c.key).is_none_or(|d| d.status != "no_at" || d.candidate != c) {
                    devs.insert(c.key.clone(), DeviceInfo { candidate: c.clone(), status: "no_at".into(), error: c.reason.clone() });
                    changed = true;
                }
                continue;
            }
            // A driver fixed (or lost) while the module is attached.
            for m in self.modules() {
                let mut s = m.seen.lock().unwrap();
                if s.connected && s.key == c.key && s.candidate.drivers != c.drivers {
                    s.candidate.drivers = c.drivers.clone();
                    changed = true;
                }
            }
            let start = {
                let mut keys = self.keys.lock().unwrap();
                match keys.get(&c.key) {
                    Some(KeyState::Busy) | Some(KeyState::Attached) => false,
                    Some(KeyState::Failed { until, .. }) if Instant::now() < *until => false,
                    _ => {
                        keys.insert(c.key.clone(), KeyState::Busy);
                        true
                    }
                }
            };
            if start {
                self.devices.lock().unwrap().insert(c.key.clone(), DeviceInfo { candidate: c.clone(), status: "probing".into(), error: String::new() });
                changed = true;
                let hub = self.clone();
                tokio::spawn(async move { hub.connect(c).await });
            }
        }
        if changed {
            self.emit_modules();
        }
    }

    fn fail(&self, key: &str, msg: String) {
        let mut keys = self.keys.lock().unwrap();
        let wait = match keys.get(key) {
            Some(KeyState::Failed { wait, .. }) => (*wait * 2).min(Duration::from_secs(30)),
            _ => Duration::from_secs(2),
        };
        keys.insert(key.to_string(), KeyState::Failed { until: Instant::now() + wait, wait });
        drop(keys);
        if let Some(d) = self.devices.lock().unwrap().get_mut(key) {
            d.status = "failed".into();
            d.error = msg;
        }
        self.emit_modules();
    }

    async fn connect(self: Arc<Self>, c: Candidate) {
        let mut opened = match self.cfg.scanner.open(&c).await {
            Ok(o) => o,
            Err(e) => return self.fail(&c.key, e.to_string()),
        };
        let (imei, model) = read_identity(&mut opened).await;
        let id = match &imei {
            Some(i) => modemist_cap::module_id(&format!("imei:{i}")),
            None => modemist_cap::module_id(&format!("usb:{}", c.key)),
        };
        self.log(&format!("{}: {} id {id}", c.key, opened.port));
        self.keys.lock().unwrap().insert(c.key.clone(), KeyState::Attached);
        self.devices.lock().unwrap().remove(&c.key);

        // Where its capability is can change while the module is away: a USB
        // mode switch makes the one inside reachable (or not), an install
        // elsewhere puts one in. So look again on every (re)connection; a
        // module that stays where it was keeps its instance and state.
        let existing = self.module(&id);
        let found = self.locate(&c, &id, &model).await;
        let m = match existing {
            Some(m) if found.fits(&m.place) => m,
            other => {
                if let Some(old) = other {
                    self.log(&format!("{id}: capability moves from {} to {}", old.place.name(), found.name()));
                    self.forget(&old).await;
                }
                let place = self.place_from(found, &id);
                self.add_module(&id, imei.clone().unwrap_or_default(), place)
            }
        };
        {
            let mut s = m.seen.lock().unwrap();
            s.key = c.key.clone();
            s.port = opened.port.clone();
            s.connected = true;
            s.last_seen = Some(now());
            s.candidate = c.clone();
            if !model.is_empty() {
                s.model = model;
            }
        }
        self.emit_modules();
        m.changed.notify_one();

        let dev = modemist_cap::DeviceInfo {
            port: opened.port.clone(),
            vid: c.vid,
            pid: c.pid,
            key: if c.key.contains('.') { c.key.clone() } else { String::new() },
            name: c.name.clone(),
            mode: c.mode.clone(),
        };
        match &m.place {
            Place::App(inst) => {
                let conn = inst.attach_with(opened.stream, dev);
                conn.closed().await;
            }
            Place::Module { .. } | Place::Unreachable => {
                let s = Arc::new(modemist_at::Session::new(opened.stream));
                *m.session.lock().unwrap() = Some(s.clone());
                s.wait_closed().await;
                *m.session.lock().unwrap() = None;
            }
        }
        // The port broke: the module restarted or was unplugged.
        self.log(&format!("{}: closed", c.key));
        {
            let mut s = m.seen.lock().unwrap();
            if s.key == c.key {
                s.connected = false;
                s.last_seen = Some(now());
            }
        }
        {
            let mut keys = self.keys.lock().unwrap();
            if matches!(keys.get(&c.key), Some(KeyState::Attached)) {
                // Still listed (e.g. a serial port that stays): try again soon.
                keys.insert(c.key.clone(), KeyState::Failed { until: Instant::now() + Duration::from_secs(2), wait: Duration::from_secs(2) });
            }
        }
        m.changed.notify_one();
        self.emit_modules();
    }

    /// Where the module's capability should run: inside it (reachable or
    /// not), or here.
    async fn locate(&self, c: &Candidate, id: &str, model: &str) -> Found {
        if let Some(base) = (self.cfg.remote)(c.clone(), id.to_string()).await {
            self.log(&format!("{id}: capability inside the module at {base}"));
            return Found::Module(base);
        }
        if (self.cfg.installed)(id) {
            return Found::Inside;
        }
        // No record here: ask the module itself, when its profile says
        // where the capability would be.
        let dir = self
            .cfg
            .profiles
            .registry()
            .match_device(c.vid, c.pid, model)
            .and_then(|p| p.install.clone())
            .map(|i| crate::install::Plan::from_profile(i).dir);
        if let Some(dir) = dir
            && let Some(secret) = (self.cfg.inside)(c.clone(), dir).await
        {
            self.log(&format!("{id}: the module has the capability installed (found over ADB)"));
            self.found.lock().unwrap().insert(id.to_string(), secret);
            return Found::Inside;
        }
        Found::Here
    }

    /// Takes a module out of the hub (its place changes, or it was
    /// installed into): its instance lets go of the port, its wizard stops,
    /// its AT session closes.
    async fn forget(&self, m: &Arc<Module>) {
        {
            let mut mods = self.modules.lock().unwrap();
            if mods.get(&m.id).is_some_and(|x| Arc::ptr_eq(x, m)) {
                mods.remove(&m.id);
            }
        }
        m.runner.close();
        if let Place::App(inst) = &m.place {
            inst.detach();
        }
        let s = m.session.lock().unwrap().take();
        if let Some(s) = s {
            s.close().await;
        }
    }

    fn place_from(&self, found: Found, id: &str) -> Place {
        let store = match found {
            Found::Module(base) => return Place::Module { base },
            Found::Inside => return Place::Unreachable,
            Found::Here => match &self.cfg.data {
            Some(dir) => match modemist_store::Store::open(&dir.join("modules").join(format!("{id}.redb"))) {
                Ok(s) => s,
                Err(e) => {
                    self.log(&format!("{id}: archive: {e}; keeping messages in memory"));
                    modemist_store::Store::memory()
                }
            },
                None => modemist_store::Store::memory(),
            },
        };
        let log = self.cfg.log.clone();
        let inst = Instance::start(modemist_cap::Config {
            place: modemist_cap::Place::Host,
            store,
            profiles: self.cfg.profiles.clone(),
            sound: self.cfg.sound.clone(),
            sound_card: self.cfg.sound_card.clone(),
            keep_in_module: self.cfg.keep_in_module,
            poll: self.cfg.poll,
            log: log.map(|l| -> modemist_cap::Log { l }),
            ..Default::default()
        });
        Place::App(inst)
    }

    fn add_module(self: &Arc<Self>, id: &str, imei: String, place: Place) -> Arc<Module> {
        let changed = Arc::new(Notify::new());
        let adapter: Arc<dyn setup::Module> = match &place {
            Place::App(inst) => Arc::new(AppModule { inst: inst.clone(), profiles: self.cfg.profiles.clone() }),
            _ => Arc::new(PortModule { hub: Arc::downgrade(self), id: id.to_string() }),
        };
        let hub = Arc::downgrade(self);
        let mid = id.to_string();
        let publish: setup::Publish = Arc::new(move |rep: &setup::Report| {
            if let Some(h) = hub.upgrade() {
                h.emit(json!({"type": "setup", "module": mid, "setup": rep, "time": rfc3339(now())}));
                // The list carries each module's setup summary.
                h.emit_modules();
            }
        });
        let runner = setup::Runner::new(id.to_string(), adapter, self.cfg.setup.clone(), Some(publish));
        let m = Arc::new(Module {
            id: id.to_string(),
            imei,
            place,
            runner: runner.clone(),
            seen: Mutex::new(Seen::default()),
            session: Mutex::new(None),
            remote_state: Mutex::new(None),
            remote_sms: Mutex::new(None),
            changed: changed.clone(),
        });
        self.modules.lock().unwrap().insert(id.to_string(), m.clone());
        {
            // A module placed again keeps its position in the list.
            let mut order = self.order.lock().unwrap();
            if !order.iter().any(|x| x == id) {
                order.push(id.to_string());
            }
        }
        // The wizard re-checks when the state changes.
        let r = runner.clone();
        let n = changed.clone();
        tokio::spawn(async move { r.watch(n).await });
        // Pass the module's own events on, and wake the wizard. Each task
        // ends when this module object is replaced (its place changed).
        let me = Arc::downgrade(&m);
        match &m.place {
            Place::App(inst) => {
                let mut rx = inst.subscribe();
                let hub = Arc::downgrade(self);
                let mid = id.to_string();
                tokio::spawn(async move {
                    loop {
                        let ev = match rx.recv().await {
                            Ok(ev) => ev,
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        };
                        let Some(h) = hub.upgrade() else { return };
                        if h.current(&mid, &me).is_none() {
                            return;
                        }
                        if let modemist_cap::EventKind::Modules(_) = ev.kind {
                            // The instance connected, read its IMEI, or lost
                            // its port: the merged list changed too.
                            h.emit_modules();
                            continue;
                        }
                        if let Some(v) = event_json(&mid, &ev) {
                            if v["type"] == "state" {
                                changed.notify_one();
                            }
                            h.emit(v);
                        }
                    }
                });
            }
            Place::Module { base } => {
                let hub = Arc::downgrade(self);
                let mid = id.to_string();
                let url = format!("{base}/api/v1/events");
                let h_idle = self.cfg.relay_idle;
                tokio::spawn(async move {
                    let api = format!("{}/api/v1/modules/{mid}", url.trim_end_matches("/api/v1/events"));
                    loop {
                        // Events carry only changes: read the state and the
                        // message box once each time the stream (re)starts.
                        {
                            let Some(h) = hub.upgrade() else { return };
                            let Some(m) = h.current(&mid, &me) else { return };
                            drop(h);
                            if let Ok(v) = crate::client::get_json(&format!("{api}/state")).await {
                                *m.remote_state.lock().unwrap() = Some(v);
                            }
                            if let Ok(v) = crate::client::get_json(&format!("{api}/sms")).await {
                                *m.remote_sms.lock().unwrap() = Some(v);
                            }
                            changed.notify_one();
                        }
                        let h2 = hub.clone();
                        let me2 = me.clone();
                        let n = changed.clone();
                        let mid2 = mid.clone();
                        let _ = crate::client::sse(&url, h_idle, move |ty, mut data| {
                            let Some(h) = h2.upgrade() else { return false };
                            let Some(m) = h.current(&mid2, &me2) else { return false };
                            if ty == "modules" {
                                return true; // the hub sends its own list
                            }
                            match ty {
                                "state" => *m.remote_state.lock().unwrap() = Some(data["state"].clone()),
                                "sms" => *m.remote_sms.lock().unwrap() = Some(data["sms"].clone()),
                                _ => {}
                            }
                            if ty == "state" {
                                n.notify_one();
                            }
                            if let Some(o) = data.as_object_mut() {
                                o.insert("type".into(), json!(ty));
                                o.insert("module".into(), json!(mid2));
                            }
                            h.emit(data);
                            true
                        })
                        .await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                });
            }
            Place::Unreachable => {
                // Keep looking: the capability inside answers once the module
                // has a network interface here (after a USB mode switch) and
                // the program is up (it starts a while after the module).
                // When it does, close this port: the next scan reopens it
                // and places the module with its own capability.
                let hub = Arc::downgrade(self);
                let mid = id.to_string();
                let every = self.cfg.recheck_every;
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(every).await;
                        let Some(h) = hub.upgrade() else { return };
                        let Some(m) = h.current(&mid, &me) else { return };
                        let c = {
                            let s = m.seen.lock().unwrap();
                            if !s.connected {
                                continue;
                            }
                            s.candidate.clone()
                        };
                        if let Some(base) = (h.cfg.remote)(c, mid.clone()).await {
                            h.log(&format!("{mid}: the capability inside now answers at {base}"));
                            let s = m.session.lock().unwrap().clone();
                            if let Some(s) = s {
                                s.close().await;
                            }
                            return;
                        }
                    }
                });
            }
        }
        m
    }

    /// Installs the capability into a module through its ADB interface,
    /// records it in `installed`, and lets the module be found again: its
    /// own capability takes over (or, when this computer cannot reach it,
    /// only management is offered).
    pub async fn install(&self, id: &str, installed: &crate::install::Installed) -> Result<crate::install::Report, (u16, String)> {
        let m = self.module(id).ok_or((404, format!("no module {id}")))?;
        let bin_path = self.cfg.module_binary.clone().ok_or((501, "this build of the app has no module program to install".to_string()))?;
        let binary = tokio::fs::read(&bin_path).await.map_err(|e| (500, format!("{}: {e}", bin_path.display())))?;
        let (c, model) = {
            let seen = m.seen.lock().unwrap();
            (seen.candidate.clone(), seen.model.clone())
        };
        if c.bus == 0 {
            return Err((409, "installing needs the module on USB".into()));
        }
        // How to run inside this module comes from its profile: which AT
        // channel is free inside differs per firmware, so never guess.
        let plan = self
            .cfg
            .profiles
            .registry()
            .match_device(c.vid, c.pid, &model)
            .and_then(|p| p.install.clone())
            .map(crate::install::Plan::from_profile)
            .ok_or((409, "it is not known yet how Modemist runs inside this module (its profile has no install section)".to_string()))?;
        let (key, instance) = (c.key.clone(), c.instance.clone());
        let dev = tokio::task::spawn_blocking(move || crate::usb::find(&key, &instance))
            .await
            .map_err(|e| (500, e.to_string()))?
            .map_err(|e| (500, e.to_string()))?
            .ok_or((409, "the module is not on USB right now".to_string()))?;
        let adb_if = crate::install::adb_interface(&dev.interfaces)
            .ok_or((409, "this USB mode of the module has no ADB interface (switch to a mode with ADB, or the firmware does not allow it)".to_string()))?;
        let handle = dev.open().map_err(|e| (500, e.to_string()))?;
        let stream = crate::usb::UsbStream::open(&handle, adb_if, format!("usb {} adb", dev.key)).map_err(|e| {
            let hint = if cfg!(windows) { " (on Windows the ADB interface needs the WinUSB driver: set it up from the module's driver notice)" } else { "" };
            (409, format!("ADB: {e}{hint}"))
        })?;
        let mut adb = modemist_adb::Adb::connect(stream, Duration::from_secs(5)).await.map_err(|e| (409, e.to_string()))?;
        // Keep the pairing secret the module has (installed from here, or
        // read from the module), so other computers that know it still pair.
        let secret = installed.get(id).map(|e| e.secret).or_else(|| self.found_secret(id)).unwrap_or_else(crate::install::new_secret);
        let rep = crate::install::install(&mut adb, &plan, &binary, &secret, self.cfg.module_kit.as_deref()).await.map_err(|e| (502, e))?;
        installed
            .put(id, crate::install::Entry { secret, installed_at: rfc3339(now()) })
            .map_err(|e| (500, format!("installed, but this computer could not note it: {e}")))?;
        // Forget the module: on the next scan it is found again and placed
        // with its own capability.
        self.forget(&m).await;
        self.keys.lock().unwrap().clear();
        self.emit_modules();
        Ok(rep)
    }

    /// The driver `part` ("at", "adb") that the device or module under `key`
    /// lacks on this computer.
    fn driver_need(&self, key: &str, part: &str) -> Option<crate::windev::DriverNeed> {
        let pick = |c: &Candidate| c.drivers.iter().find(|n| n.part == part).cloned();
        if let Some(n) = self.devices.lock().unwrap().get(key).and_then(|d| pick(&d.candidate)) {
            return Some(n);
        }
        self.modules().iter().find_map(|m| {
            let s = m.seen.lock().unwrap();
            (s.connected && s.key == key).then(|| pick(&s.candidate)).flatten()
        })
    }

    /// `POST /api/v1/app/driver`: does something about a driver that a
    /// device or module lacks on this computer (Windows): `action` is one of
    /// the need's `fixes`. After WinUSB is bound the device is looked at
    /// again: its AT port can be opened now, or (ADB) the module is placed
    /// again, since ADB now tells whether Modemist runs inside it.
    pub async fn driver_fix(&self, key: &str, part: &str, action: &str) -> Result<String, (u16, String)> {
        use crate::windev::{DEVICE_MANAGER, DriverAction, OPTIONAL_UPDATES};
        let need = self.driver_need(key, part).ok_or((404, format!("{key}: no {part} driver is missing")))?;
        if !need.fixes.iter().any(|f| f == action) {
            return Err((409, format!("\"{action}\" is not offered for this driver (offered: {})", need.fixes.join(", "))));
        }
        let act = match action {
            "winusb" => DriverAction::BindWinUsb { instance: need.instance.clone(), guid: need.guid().to_string() },
            "download" => DriverAction::Open(need.url.clone()),
            "update" => DriverAction::Open(OPTIONAL_UPDATES.into()),
            "devmgmt" => DriverAction::Open(DEVICE_MANAGER.into()),
            _ => return Err((400, format!("unknown action {action}"))),
        };
        let msg = (self.cfg.drivers)(act).await.map_err(|e| (502, e))?;
        if action == "winusb" {
            self.log(&format!("{key}: {part} driver: {msg}"));
            if part == "adb" {
                let m = self.modules().into_iter().find(|m| m.seen.lock().unwrap().key == key);
                if let Some(m) = m {
                    self.forget(&m).await;
                }
            }
            self.keys.lock().unwrap().remove(key);
            self.devices.lock().unwrap().remove(key);
            self.emit_modules();
        }
        Ok(msg)
    }

    /// The current state of a module as JSON (for the page and for the
    /// wizard of a module whose capability runs inside it).
    pub async fn state_json(&self, id: &str) -> Option<Value> {
        let m = self.module(id)?;
        match &m.place {
            Place::App(inst) => serde_json::to_value(inst.state()).ok(),
            Place::Module { base } => crate::client::get_json(&format!("{base}/api/v1/modules/{id}/state")).await.ok(),
            Place::Unreachable => None,
        }
    }
}

/// Reads the IMEI and model on a freshly opened port, before the stream
/// is handed on. Answers are read raw; whatever else the module says is
/// dropped.
async fn read_identity(o: &mut Opened) -> (Option<String>, String) {
    async fn ask(o: &mut Opened, cmd: &str) -> Option<Vec<String>> {
        o.stream.write_all(format!("{cmd}\r").as_bytes()).await.ok()?;
        o.stream.flush().await.ok()?;
        let mut fr = modemist_at::Framer::default();
        let mut lines = vec![];
        let mut buf = [0u8; 512];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let n = tokio::time::timeout_at(deadline, o.stream.read(&mut buf)).await.ok()?.ok()?;
            if n == 0 {
                return None;
            }
            let mut done = false;
            fr.feed(&buf[..n], |ev| {
                if let modemist_at::Event::Line(l) = ev {
                    if l == "OK" || l.contains("ERROR") {
                        done = true;
                    } else if !l.eq_ignore_ascii_case(cmd) {
                        lines.push(l);
                    }
                }
            });
            if done {
                return Some(lines);
            }
        }
    }
    let imei = ask(o, "AT+CGSN").await.map(|l| modemist_baseline::parse_imei(&l)).filter(|s| !s.is_empty());
    let model = ask(o, "AT+CGMM").await.and_then(|l| l.into_iter().find(|s| !s.starts_with('+') && !s.is_empty())).unwrap_or_default();
    (imei, model)
}

/// A capability event as the page's JSON, with the module id.
pub fn event_json(id: &str, ev: &modemist_cap::Event) -> Option<Value> {
    use modemist_cap::EventKind;
    let mut v = json!({"type": ev.type_name(), "module": id, "time": rfc3339(ev.time)});
    let o = v.as_object_mut().unwrap();
    match &ev.kind {
        EventKind::Modules(_) => return None,
        EventKind::State(s) => o.insert("state".into(), serde_json::to_value(&**s).ok()?),
        EventKind::Urc(l) => o.insert("line".into(), json!(l)),
        EventKind::Sms(b) => o.insert("sms".into(), serde_json::to_value(&**b).ok()?),
        EventKind::Call(c) => o.insert("call".into(), serde_json::to_value(&**c).ok()?),
    };
    Some(v)
}

// ------------------------------------------------------------ wizard seams

fn parse_key(key: &str) -> (u32, u8) {
    match key.split_once('.') {
        Some((b, a)) => (b.parse().unwrap_or(0), a.parse().unwrap_or(0)),
        None => (0, 0),
    }
}

/// The wizard on a module whose capability runs in this app.
struct AppModule {
    inst: Instance,
    profiles: Profiles,
}

impl setup::Module for AppModule {
    fn state(&self) -> setup::ModuleState {
        state_for_wizard(&serde_json::to_value(self.inst.state()).unwrap_or(Value::Null))
    }

    fn profile(&self) -> Option<Arc<Profile>> {
        let id = self.inst.state().profile.map(|p| p.id)?;
        self.profiles.registry().get(&id).cloned()
    }

    fn exec<'a>(&'a self, cmd: &'a str, timeout: Duration, force: bool) -> BoxFuture<'a, Result<Response, setup::ExecError>> {
        Box::pin(async move {
            match self.inst.exec(cmd, timeout, force, "").await {
                Ok(r) => Ok(r),
                Err(modemist_cap::Error::Timeout) => Err(setup::ExecError::At(modemist_at::Error::Timeout)),
                Err(e) => Err(setup::ExecError::Refused(e.to_string())),
            }
        })
    }

    fn sms(&self) -> setup::SmsStatus {
        let b = self.inst.sms();
        setup::SmsStatus {
            off: b.off,
            error: b.error.clone(),
            updated_at: Some(b.updated_at),
            storage: b.storage.clone(),
            auto_clean: b.auto_clean,
        }
    }

    fn query_feature<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<QueryResult, String>> {
        Box::pin(async move { self.inst.query_feature(name).await.map_err(|e| e.to_string()) })
    }
}

/// The wizard on a module whose capability runs inside it: state from the
/// module's capability, commands on this computer's AT port.
struct PortModule {
    hub: std::sync::Weak<Hub>,
    id: String,
}

impl PortModule {
    fn module(&self) -> Option<Arc<Module>> {
        self.hub.upgrade()?.module(&self.id)
    }
}

impl setup::Module for PortModule {
    fn state(&self) -> setup::ModuleState {
        let Some(m) = self.module() else { return setup::ModuleState::default() };
        let s = m.seen.lock().unwrap().clone();
        let (bus, address) = parse_key(&s.key);
        // What the module's own capability reports, with this computer's
        // view of the port (its USB address, whether it is open here).
        let mut st = m.remote_state.lock().unwrap().as_ref().map(state_for_wizard).unwrap_or_default();
        st.connected = s.connected && m.session.lock().unwrap().is_some();
        st.inside_unreachable = matches!(m.place, Place::Unreachable);
        st.ready = st.ready || s.connected;
        st.connected_at = s.last_seen;
        st.device = (s.candidate.vid != 0).then(|| setup::DeviceInfo {
            name: s.candidate.name.clone(),
            vid: s.candidate.vid,
            pid: s.candidate.pid,
            bus,
            address,
            instance: s.candidate.instance.clone(),
        });
        if st.model.is_empty() {
            st.model = s.model.clone();
        }
        st
    }

    fn profile(&self) -> Option<Arc<Profile>> {
        let h = self.hub.upgrade()?;
        let m = h.module(&self.id)?;
        let s = m.seen.lock().unwrap().clone();
        let reg = h.profiles().registry();
        reg.match_device(s.candidate.vid, s.candidate.pid, &s.model).cloned()
    }

    fn exec<'a>(&'a self, cmd: &'a str, timeout: Duration, force: bool) -> BoxFuture<'a, Result<Response, setup::ExecError>> {
        Box::pin(async move {
            let m = self.module().ok_or_else(|| setup::ExecError::Refused("no module".into()))?;
            let extra = self.profile().map(|p| p.guard_rules().to_vec()).unwrap_or_default();
            let f = modemist_at::guard::check_with(cmd, &extra);
            if f.level == modemist_at::guard::Level::Block || (f.level > modemist_at::guard::Level::None && !force) {
                return Err(setup::ExecError::Refused(format!("{}: {}", f.level, f.reason)));
            }
            let s = m.session.lock().unwrap().clone().ok_or_else(|| setup::ExecError::Refused("no module connected".into()))?;
            s.exec(cmd, timeout).await.map_err(setup::ExecError::At)
        })
    }

    fn sms(&self) -> setup::SmsStatus {
        let Some(b) = self.module().and_then(|m| m.remote_sms.lock().unwrap().clone()) else {
            return setup::SmsStatus::default();
        };
        setup::SmsStatus {
            off: b["off"] == json!(true),
            error: b["error"].as_str().unwrap_or("").to_string(),
            updated_at: b["updated_at"].as_str().and_then(|t| OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()),
            storage: serde_json::from_value(b["storage"].clone()).unwrap_or_default(),
            auto_clean: b["auto_clean"] == json!(true),
        }
    }
}

/// The wizard's view of a capability `State` (JSON, so the same code reads
/// a module's own capability over HTTP).
pub fn state_for_wizard(st: &Value) -> setup::ModuleState {
    let reg = |v: &Value| serde_json::from_value::<modemist_baseline::Registration>(v.clone()).ok();
    let time = |v: &Value| v.as_str().and_then(|s| OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok());
    let dev = &st["device"];
    let (bus, address) = parse_key(dev["key"].as_str().unwrap_or(""));
    setup::ModuleState {
        connected: st["connected"] == json!(true),
        ready: st["ready"] == json!(true),
        connected_at: time(&st["connected_at"]),
        device: dev.is_object().then(|| setup::DeviceInfo {
            name: dev["name"].as_str().unwrap_or("").to_string(),
            vid: dev["vid"].as_u64().unwrap_or(0) as u16,
            pid: dev["pid"].as_u64().unwrap_or(0) as u16,
            bus,
            address,
            instance: String::new(),
        }),
        manufacturer: st["identity"]["manufacturer"].as_str().unwrap_or("").to_string(),
        model: st["identity"]["model"].as_str().unwrap_or("").to_string(),
        sim: st["sim"].as_str().unwrap_or("").to_string(),
        radio: st["radio"].as_i64(),
        radio_off_by_user: st["radio_off_by_user"] == json!(true),
        operator: st["network"]["operator"]["name"].as_str().unwrap_or("").to_string(),
        act_name: st["network"]["operator"]["act_name"].as_str().unwrap_or("").to_string(),
        lte: reg(&st["network"]["lte"]),
        nr: reg(&st["network"]["nr"]),
        cs: reg(&st["network"]["cs"]),
        ims: serde_json::from_value(st["network"]["ims"].clone()).ok(),
        data: st["data"].is_object().then(|| setup::DataState {
            up: st["data"]["up"] == json!(true),
            contexts: serde_json::from_value(st["data"]["contexts"].clone()).unwrap_or_default(),
        }),
        registered_since: time(&st["registered_since"]),
        inside_unreachable: false,
    }
}
