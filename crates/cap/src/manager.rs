//! The module manager: one connection at a time, status polling with
//! standard commands, state and events, the module list, raw AT. A port of
//! the Go `device.Manager` (without the host side: opening ports, relays).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use modemist_at::guard::{self, Finding, Level};
use modemist_at::port::Stream;
use modemist_at::{Response, Session};
use modemist_baseline as base;
use modemist_profile::Profile;
use modemist_store::Store;
use tokio::sync::{Notify, broadcast, mpsc, watch};

use crate::audio::AudioStatus;
use crate::calls::CallTracker;
use crate::error::{Error, Result};
use crate::sms::{SmsBox, SmsCtx, SmsJob};
use crate::types::*;
use crate::Profiles;

/// Status commands wait this long.
pub(crate) const CMD_TIMEOUT: Duration = Duration::from_secs(3);
/// Re-read APNs and addresses at least this often (in polls).
const PDP_EVERY: u32 = 12;
/// Every unsolicited line starting with one of these may change the state.
const STATE_URCS: &[&str] = &["+CEREG:", "+C5GREG:", "+CREG:", "+CPIN:", "+CFUN:", "+CIREGU:", "+QIND:", "+QUSIM:"];
/// A full SMS listing this often (notices messages deleted by others).
const FULL_SYNC_EVERY: Duration = Duration::from_secs(600);
/// The SMS storage count (AT+CPMS?) this often: a new message whose +CMTI
/// went to another port is still noticed.
const SMS_CHECK_EVERY: Duration = Duration::from_secs(30);
/// AT+CLCC this often while a call is going on.
pub(crate) const CALL_POLL_EVERY: Duration = Duration::from_secs(1);
/// After a change that may have put another SIM in use (a setting, a
/// command from the terminal, the SIM coming back), every poll this long
/// reads the ICCID: a module may finish switching some seconds after OK.
const SIM_WATCH: Duration = Duration::from_secs(60);

pub(crate) type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// What the runner is told by the library user.
pub(crate) enum Ctl {
    Attach(u64, Box<dyn Stream>, DeviceInfo),
    Detach,
}

/// Settings fixed at start.
pub(crate) struct Settings {
    pub place: Place,
    pub keep_in_module: bool,
    pub poll: Duration,
    pub cmd_timeout: Duration,
    pub hosts: Vec<String>,
    pub fallback_key: Option<String>,
    pub secret_file: Option<PathBuf>,
    pub https: bool,
    pub device: DeviceInfo,
    pub log: Option<LogFn>,
}

#[derive(Default)]
pub(crate) struct Conn {
    pub sess: Option<Arc<Session>>,
    pub prof: Option<Arc<Profile>>,
}

struct ModuleRec {
    id: String,
    imei: String,
    last_seen: time::OffsetDateTime,
    published: Option<ModuleList>,
}

#[derive(Default)]
struct PdpCache {
    pdp: Option<Vec<base::PdpContext>>,
    act: String,
    polls: u32,
}

pub(crate) struct Inner {
    pub set: Settings,
    pub store: Store,
    pub profiles: Profiles,
    events: broadcast::Sender<Event>,
    pub(crate) conn: Mutex<Conn>,
    state: Mutex<State>,
    module: Mutex<ModuleRec>,
    kick: Notify,
    pub(crate) call_kick: Notify,
    pub(crate) sms_tx: mpsc::Sender<SmsJob>,
    pub(crate) sms: tokio::sync::Mutex<SmsCtx>,
    pub(crate) scope: Mutex<String>,
    pub(crate) sms_box: Mutex<Arc<SmsBox>>,
    /// Received messages are removed from the module once archived.
    pub(crate) auto_clean: bool,
    /// The module refused PDU mode.
    pub(crate) sms_unsupported: AtomicBool,
    pub(crate) call: Mutex<CallTracker>,
    pub(crate) audio: Mutex<AudioStatus>,
    #[cfg(feature = "sound")]
    pub(crate) sound: crate::sound::SoundState,
    pdp: Mutex<PdpCache>,
    /// Until when polls read the ICCID (see `SIM_WATCH`).
    sim_watch: Mutex<Option<tokio::time::Instant>>,
    pub(crate) ended: watch::Sender<u64>,
    /// Itself, for tasks started from code that holds only `&Inner`.
    pub(crate) me: std::sync::OnceLock<std::sync::Weak<Inner>>,
}

pub(crate) struct Receivers {
    pub sms: mpsc::Receiver<SmsJob>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    pub(crate) fn new(
        set: Settings,
        store: Store,
        profiles: Profiles,
        #[cfg(feature = "sound")] sound: crate::sound::SoundState,
    ) -> (Inner, Receivers) {
        let (events, _) = broadcast::channel(64);
        let (sms_tx, sms_rx) = mpsc::channel(16);
        let auto_clean = store.persistent() && !set.keep_in_module;
        let inner = Inner {
            set,
            store,
            profiles,
            events,
            conn: Mutex::new(Conn::default()),
            state: Mutex::new(State { error: "no module attached".into(), ..State::default() }),
            module: Mutex::new(ModuleRec { id: String::new(), imei: String::new(), last_seen: now(), published: None }),
            kick: Notify::new(),
            call_kick: Notify::new(),
            sms_tx,
            sms: tokio::sync::Mutex::new(SmsCtx::default()),
            scope: Mutex::new(String::new()),
            sms_box: Mutex::new(Arc::new(SmsBox::default())),
            auto_clean,
            sms_unsupported: AtomicBool::new(false),
            call: Mutex::new(CallTracker::default()),
            audio: Mutex::new(AudioStatus::default()),
            #[cfg(feature = "sound")]
            sound,
            pdp: Mutex::new(PdpCache::default()),
            sim_watch: Mutex::new(None),
            ended: watch::channel(0).0,
            me: std::sync::OnceLock::new(),
        };
        (inner, Receivers { sms: sms_rx })
    }

    pub(crate) fn log(&self, msg: impl AsRef<str>) {
        if let Some(l) = &self.set.log {
            l(msg.as_ref());
        }
    }

    // ------------------------------------------------------------------ events

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub(crate) fn publish(&self, kind: EventKind) {
        // the module list names its modules itself
        let module = if matches!(kind, EventKind::Modules(_)) { String::new() } else { self.id() };
        let _ = self.events.send(Event { module, time: now(), kind });
    }

    /// Replaces the state and publishes it if anything visible changed.
    pub(crate) fn set_state(&self, update: impl FnOnce(&mut State)) {
        {
            let mut st = lock(&self.state);
            let old = st.clone();
            update(&mut st);
            if st.same(&old) {
                st.updated_at = old.updated_at;
                return;
            }
            st.updated_at = now();
            let snap = Arc::new(st.clone());
            // published under the lock, so state events keep their order
            let _ = self.events.send(Event { module: self.id(), time: snap.updated_at, kind: EventKind::State(snap) });
        }
        self.sync_list();
    }

    pub(crate) fn state(&self) -> State {
        lock(&self.state).clone()
    }

    // ------------------------------------------------------------------ module id and list

    /// The module id; "" until the IMEI (or a fallback key) is known.
    pub(crate) fn id(&self) -> String {
        lock(&self.module).id.clone()
    }

    fn set_identity_key(&self, imei: &str) {
        let key = if !imei.is_empty() {
            Some(format!("imei:{imei}"))
        } else {
            self.set.fallback_key.clone()
        };
        let mut m = lock(&self.module);
        if let Some(k) = key {
            m.id = module_id(&k);
        }
        if !imei.is_empty() {
            m.imei = imei.to_string();
        }
    }

    /// The module list (empty until the id is known).
    pub(crate) fn list(&self) -> ModuleList {
        let st = lock(&self.state).clone();
        let m = lock(&self.module);
        if m.id.is_empty() {
            return ModuleList::default();
        }
        let dev = st.device.clone().unwrap_or_default();
        let info = ModuleInfo {
            id: m.id.clone(),
            connected: st.connected,
            name: dev.name.clone(),
            model: st.identity.model.clone(),
            imei: m.imei.clone(),
            port: if st.connected { dev.port.clone() } else { String::new() },
            usb: if st.connected { dev.key.clone() } else { String::new() },
            profile: st.profile.as_ref().map(|p| p.id.clone()).unwrap_or_default(),
            last_seen: if st.connected { now() } else { m.last_seen },
        };
        ModuleList { modules: vec![info], devices: vec![] }
    }

    /// Publishes the list when it changed (`last_seen` aside).
    fn sync_list(&self) {
        let l = self.list();
        let mut key = l.clone();
        for m in &mut key.modules {
            m.last_seen = time::OffsetDateTime::UNIX_EPOCH;
        }
        let changed = {
            let mut m = lock(&self.module);
            if m.published.as_ref() == Some(&key) {
                false
            } else {
                m.published = Some(key);
                true
            }
        };
        if changed {
            self.publish(EventKind::Modules(Arc::new(l)));
        }
    }

    // ------------------------------------------------------------------ connection

    pub(crate) fn current(&self) -> (Option<Arc<Profile>>, Option<Arc<Session>>) {
        let c = lock(&self.conn);
        (c.prof.clone(), c.sess.clone())
    }

    pub(crate) fn session(&self) -> Result<Arc<Session>> {
        lock(&self.conn).sess.clone().ok_or(Error::NotConnected)
    }

    pub(crate) fn profile(&self) -> Option<Arc<Profile>> {
        lock(&self.conn).prof.clone()
    }

    /// Runs a status command; `None` if it got no answer.
    pub(crate) async fn exec(&self, s: &Session, cmd: &str) -> Option<Response> {
        s.exec(cmd, self.set.cmd_timeout).await.ok()
    }

    /// Runs a status command and gives its information lines if it answered OK.
    pub(crate) async fn exec_ok(&self, s: &Session, cmd: &str) -> Option<Response> {
        self.exec(s, cmd).await.filter(Response::ok)
    }

    /// Asks for a status update soon.
    pub(crate) fn refresh(&self) {
        self.kick.notify_one();
    }

    /// Another SIM may be in use soon (a SIM slot switch, a setting, a
    /// command from the terminal): the next polls read the ICCID.
    pub(crate) fn watch_sim(&self) {
        *lock(&self.sim_watch) = Some(tokio::time::Instant::now() + SIM_WATCH);
    }

    /// While a SIM change is watched for: reads the ICCID, and when it is
    /// another card, shows it and moves messages and calls to it (the SMS
    /// listing reads it again and rebuilds the box for that card).
    async fn check_sim(&self, s: &Session) {
        {
            let mut w = lock(&self.sim_watch);
            match *w {
                Some(t) if tokio::time::Instant::now() < t => {}
                Some(_) => {
                    *w = None;
                    return;
                }
                None => return,
            }
        }
        let Some(r) = self.exec_ok(s, base::ICCID_COMMAND).await else { return };
        let iccid = base::parse_iccid(&r.lines);
        let mut id = self.state().identity;
        if iccid.is_empty() || iccid == id.iccid {
            return; // not readable yet, or still the same card: keep watching
        }
        *lock(&self.sim_watch) = None;
        let tail = &iccid[iccid.len().saturating_sub(4)..];
        self.log(format!("sim: another card is in use (ICCID …{tail})"));
        id.iccid = iccid.clone();
        self.set_state(|st| st.identity.iccid = iccid);
        let scope = scope_for(&id);
        *lock(&self.scope) = scope.clone();
        if self.sms_unsupported.load(Ordering::Relaxed) {
            self.rebuild_box(&scope, base::Storage::default(), "module does not support PDU-mode SMS");
        } else {
            let _ = self.sms_tx.try_send(SmsJob::Full);
        }
    }

    /// Runs a command for the user (AT terminal). Blocked commands are
    /// refused; risky ones need `force`. `text` answers a "> " prompt
    /// (empty cancels it).
    pub(crate) async fn exec_user(&self, cmd: &str, timeout: Duration, force: bool, text: &str) -> Result<Response> {
        let (p, s) = self.current();
        let f = guard_for(p.as_deref(), cmd);
        if f.level == Level::Block || (f.level >= Level::Warn && !force) {
            return Err(Error::Guard(f));
        }
        let s = s.ok_or(Error::NotConnected)?;
        let r = self.exec_raw(&s, cmd, timeout, text).await;
        self.watch_sim(); // e.g. AT+GTDUALSIM / AT+QUIMSLOT from the terminal
        self.refresh(); // the command may have changed something we display
        Ok(r?)
    }

    /// A command through the same session as polling, without the guard
    /// (the app's wizard); the state follows it like the terminal's.
    pub(crate) async fn exec_raw(
        &self,
        s: &Session,
        cmd: &str,
        timeout: Duration,
        text: &str,
    ) -> std::result::Result<Response, modemist_at::Error> {
        let mut answer = || if text.is_empty() { None } else { Some(text.to_string()) };
        let r = s.exec_prompt(cmd, timeout, Some(&mut answer)).await?;
        if r.ok() {
            let c = cmd.replace(' ', "").to_uppercase();
            if c == "AT+CFUN=0" || c == "AT+CFUN=4" {
                self.set_state(|st| st.radio_off_by_user = true);
            }
            if c.starts_with("ATD") || c == "ATA" || c == "ATH" || c == "AT+CHUP" {
                self.call_kick.notify_one(); // the call list follows AT+CLCC
            }
        }
        Ok(r)
    }

    // ------------------------------------------------------------------ one connection

    /// Runs one connection until the port goes away, the user detaches, or
    /// a new stream is attached (returned, to be served next).
    pub(crate) async fn serve(
        self: &Arc<Self>,
        stream: Box<dyn Stream>,
        dev: DeviceInfo,
        ctl: &mut mpsc::UnboundedReceiver<Ctl>,
        rx: &mut Receivers,
    ) -> Option<(u64, Box<dyn Stream>, DeviceInfo)> {
        let sess = Arc::new(Session::new(stream));
        {
            let mut c = lock(&self.conn);
            c.sess = Some(sess.clone());
            c.prof = None;
        }
        *lock(&self.pdp) = PdpCache::default();
        self.log(format!("connected: {}", dev.port));
        self.set_state(|st| {
            *st = State { connected: true, device: Some(dev.clone()), connected_at: Some(now()), ..State::default() }
        });
        self.sms.lock().await.reclaim_tried.clear(); // one try per part per connection

        let urcs = tokio::spawn(urc_loop(self.clone(), sess.clone()));
        let next = self.serve_session(&sess, &dev, ctl, rx).await;
        urcs.abort();
        sess.close().await;

        {
            let mut c = lock(&self.conn);
            c.sess = None;
            c.prof = None;
        }
        *lock(&self.pdp) = PdpCache::default();
        self.call_gone();
        lock(&self.module).last_seen = now();
        self.set_state(|st| *st = State { error: "module disconnected".into(), ..State::default() });
        // The archive stays visible (and archive-only messages deletable).
        let scope = lock(&self.scope).clone();
        self.rebuild_box(&scope, base::Storage::default(), "module disconnected");
        self.log(format!("disconnected: {}", dev.port));
        next
    }

    async fn serve_session(
        self: &Arc<Self>,
        s: &Arc<Session>,
        dev: &DeviceInfo,
        ctl: &mut mpsc::UnboundedReceiver<Ctl>,
        rx: &mut Receivers,
    ) -> Option<(u64, Box<dyn Stream>, DeviceInfo)> {
        // Sync with the module, then read the identity once.
        let _ = self.exec(s, "AT").await;
        let id = self.read_identity(s).await;
        let prof = self.profiles.registry().match_device(dev.vid, dev.pid, &id.model).cloned();
        match &prof {
            Some(p) => self.log(format!("profile: {} ({})", p.id, p.file)),
            None => self.log(format!("profile: none for {:?}; standard commands only", id.model)),
        }
        lock(&self.conn).prof = prof.clone();
        self.set_identity_key(&id.imei);
        self.audio_early();
        let pinfo = prof.as_ref().map(|p| p.info());
        self.set_state(|st| {
            st.identity = id.clone();
            st.profile = pinfo;
        });
        // events from now on carry the id; the list may have appeared
        self.sync_list();
        self.poll(s).await;

        let sms_ok = self.sms_setup(s).await;
        self.sms_unsupported.store(!sms_ok, Ordering::Relaxed);
        if sms_ok {
            self.full_sync(s, "").await;
        } else {
            self.rebuild_box(&scope_for(&id), base::Storage::default(), "module does not support PDU-mode SMS");
        }
        self.call_setup(s).await;
        self.urc_port_setup(s, prof.as_deref()).await;
        self.usb_audio_off(s, prof.as_deref()).await;
        self.audio_prepare(s).await;
        // Ready once the first round is done: status, messages, calls, audio.
        self.set_state(|st| st.ready = true);

        let start = tokio::time::Instant::now();
        let mut tick = tokio::time::interval_at(start + self.set.poll, self.set.poll);
        let mut call_tick = tokio::time::interval_at(start + CALL_POLL_EVERY, CALL_POLL_EVERY);
        let mut full = tokio::time::interval_at(start + FULL_SYNC_EVERY, FULL_SYNC_EVERY);
        let mut sms_tick = tokio::time::interval_at(start + SMS_CHECK_EVERY, SMS_CHECK_EVERY);
        for t in [&mut tick, &mut call_tick, &mut full, &mut sms_tick] {
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        }
        loop {
            tokio::select! {
                _ = s.wait_closed() => return None,
                c = ctl.recv() => match c {
                    Some(Ctl::Attach(seq, st, d)) => return Some((seq, st, d)),
                    Some(Ctl::Detach) | None => return None,
                },
                _ = tick.tick() => self.poll(s).await,
                _ = call_tick.tick() => {
                    if self.call_busy() {
                        self.poll_calls(s).await;
                    }
                }
                _ = self.call_kick.notified() => self.poll_calls(s).await,
                _ = self.kick.notified() => self.poll(s).await,
                Some(job) = rx.sms.recv() => {
                    if sms_ok {
                        match job {
                            SmsJob::Full => self.full_sync(s, "").await,
                            SmsJob::One(mem, index) => self.read_one(s, &mem, index).await,
                        }
                    }
                }
                _ = full.tick() => {
                    if sms_ok {
                        self.full_sync(s, "").await;
                    }
                }
                _ = sms_tick.tick() => {
                    if sms_ok {
                        self.sms_check(s).await;
                    }
                }
            }
        }
    }

    /// Inside a module: makes the module send unsolicited lines to the AT
    /// channel this capability uses, with the profile's `urc_port` feature
    /// and the variant `install.urc_port` names (nothing here knows a vendor
    /// command). Written only when the port differs (it is kept in flash).
    async fn urc_port_setup(&self, s: &Session, prof: Option<&Profile>) {
        if self.set.place != Place::Module {
            return;
        }
        let Some(p) = prof else { return };
        let Some(want) = p.install.as_ref().map(|i| i.urc_port.clone()).filter(|w| !w.is_empty()) else {
            return;
        };
        let have = match p.query(s, "urc_port").await {
            Ok(r) => r.records.first().and_then(|rec| rec.values().find_map(|v| v.as_str().map(str::to_string))).unwrap_or_default(),
            Err(e) => return self.log(format!("urc port: reading it failed ({e}); new messages are noticed by the storage check only")),
        };
        if have.eq_ignore_ascii_case(&want) {
            return;
        }
        let plan = match p.plan_set("urc_port", &want, &serde_json::Map::new()) {
            Ok(plan) => plan,
            Err(e) => return self.log(format!("urc port: {e}")),
        };
        for c in &plan.commands {
            if self.exec_ok(s, c).await.is_none() {
                return self.log(format!("urc port: could not set {want:?} (was {have:?}); new messages are noticed by the storage check only"));
            }
        }
        self.log(format!("urc port: {have:?} -> {want:?} so new messages and calls reach this AT channel"));
    }

    /// Inside a module: keeps its USB sound card off (`install.usb_audio_off`).
    /// This capability carries the call sound itself; a sound card on USB
    /// only takes the speaker and microphone of the iPad, phone or computer
    /// the module is plugged into. Written only when on (kept in flash); it
    /// changes at the module's next restart (every unplugging is one).
    async fn usb_audio_off(&self, s: &Session, prof: Option<&Profile>) {
        if self.set.place != Place::Module {
            return;
        }
        let Some(u) = prof.and_then(|p| p.install.as_ref()).and_then(|i| i.usb_audio_off.clone()) else { return };
        let c = match crate::audio::read_composition(s, &u.command).await {
            Ok(c) => c,
            Err(e) => return self.log(format!("usb sound card: reading the USB composition failed ({e})")),
        };
        let i = u.field as usize;
        if i == 0 || i > c.switches.len() {
            return self.log(format!("usb sound card: the USB composition has {} switches, the profile names switch {i}", c.switches.len()));
        }
        if c.switches[i - 1] == "0" {
            return;
        }
        let mut next = c.switches.clone();
        next[i - 1] = "0".into();
        let cmd = format!("{},{},{},{}", u.command, c.vid, c.pid, next.join(","));
        // written directly (not through the AT guard): only the profile's switch changes
        if self.exec_ok(s, &cmd).await.is_none() {
            return self.log(format!("usb sound card: {cmd} failed; it stays on"));
        }
        match crate::audio::read_composition(s, &u.command).await {
            Ok(after) if after.switches == next && after.vid == c.vid && after.pid == c.pid => {
                self.log(format!("usb sound card: turned off ({cmd}); it goes away at the module's next restart"))
            }
            Ok(after) => self.log(format!("usb sound card: wrote {cmd} but the module reads back {},{},{}", after.vid, after.pid, after.switches.join(","))),
            Err(e) => self.log(format!("usb sound card: wrote {cmd}, reading it back failed ({e})")),
        }
    }

    async fn read_identity(&self, s: &Session) -> Identity {
        let mut id = Identity::default();
        if let Some(r) = self.exec_ok(s, "AT+CGMI").await {
            id.manufacturer = base::text(&r.lines, "+CGMI:");
        }
        if let Some(r) = self.exec_ok(s, "AT+CGMM").await {
            id.model = base::text(&r.lines, "+CGMM:");
        }
        if let Some(r) = self.exec_ok(s, "AT+CGMR").await {
            id.revision = base::text(&r.lines, "+CGMR:");
        }
        if let Some(r) = self.exec_ok(s, "AT+CGSN").await {
            id.imei = base::parse_imei(&r.lines);
        }
        if let Some(r) = self.exec_ok(s, base::ICCID_COMMAND).await {
            id.iccid = base::parse_iccid(&r.lines);
        }
        id
    }

    /// Refreshes SIM, radio, signal, network and data with standard commands.
    pub(crate) async fn poll(&self, s: &Session) {
        let mut sim = String::new();
        let mut radio = None;
        let mut sig = Signal::default();
        let mut netw = Network::default();
        if let Some(r) = self.exec(s, "AT+CPIN?").await {
            sim = base::sim_state(&r.lines, &r.fin);
        }
        if sim == "READY" {
            let before = self.state().sim;
            if !before.is_empty() && before != "READY" {
                self.watch_sim(); // the SIM came (back): maybe another card
            }
            self.check_sim(s).await;
        }
        if let Some(r) = self.exec_ok(s, "AT+CFUN?").await {
            radio = base::parse_cfun(&r.lines).ok();
        }
        if let Some(r) = self.exec_ok(s, "AT+CSQ").await {
            sig.csq = base::parse_csq(&r.lines).unwrap_or_default();
        }
        if let Some(r) = self.exec_ok(s, "AT+CESQ").await {
            sig.cesq = base::parse_cesq(&r.lines).unwrap_or_default();
        }
        if let Some(r) = self.exec_ok(s, "AT+COPS?").await {
            netw.operator = base::parse_cops(&r.lines).unwrap_or_default();
        }
        if let Some(r) = self.exec_ok(s, "AT+CEREG?").await {
            netw.lte = base::parse_reg(&r.lines, "+CEREG:").ok();
        }
        if let Some(r) = self.exec_ok(s, "AT+C5GREG?").await {
            netw.nr = base::parse_reg(&r.lines, "+C5GREG:").ok();
        }
        if let Some(r) = self.exec_ok(s, "AT+CREG?").await {
            netw.cs = base::parse_reg(&r.lines, "+CREG:").ok();
        }
        if let Some(r) = self.exec_ok(s, "AT+CIREG?").await {
            netw.ims = base::parse_cireg(&r.lines).ok();
        }
        let data = self.poll_data(s).await;
        let registered = netw.registered();
        self.set_state(|st| {
            st.sim = sim;
            st.radio = radio;
            st.signal = sig;
            st.network = netw;
            st.error.clear();
            if radio == Some(1) {
                st.radio_off_by_user = false;
            }
            let mut data = data;
            if let Some(d) = data.as_mut().filter(|d| d.up) {
                d.since = match &st.data {
                    Some(old) if old.up && old.since.is_some() => old.since,
                    _ => Some(now()),
                };
            }
            st.data = data;
            if !registered {
                st.registered_since = None;
            } else if st.registered_since.is_none() {
                st.registered_since = Some(now());
            }
        });
    }

    /// Which contexts are active (+CGACT?, every poll) and, when that
    /// changed or now and then, their APNs (+CGDCONT?) and addresses
    /// (+CGCONTRDP). `None` when the module does not answer +CGACT?.
    async fn poll_data(&self, s: &Session) -> Option<DataState> {
        let r = self.exec_ok(s, "AT+CGACT?").await?;
        let act = base::parse_cgact(&r.lines);
        let key = format!("{act:?}");
        let need = {
            let mut c = lock(&self.pdp);
            c.polls += 1;
            key != c.act || c.polls >= PDP_EVERY || c.pdp.is_none()
        };
        if need {
            let mut ctxs = match self.exec_ok(s, "AT+CGDCONT?").await {
                Some(r) => base::parse_cgdcont(&r.lines),
                None => vec![],
            };
            let mut addrs = BTreeMap::new();
            if act.values().any(|on| *on)
                && let Some(r) = self.exec_ok(s, "AT+CGCONTRDP").await
            {
                addrs = base::parse_cgcontrdp(&r.lines);
            }
            for c in &mut ctxs {
                if let Some(a) = addrs.get(&c.cid) {
                    c.addrs = a.addrs.clone();
                    c.dns = a.dns.clone();
                }
            }
            let mut c = lock(&self.pdp);
            c.act = key;
            c.polls = 0;
            c.pdp = Some(ctxs);
        }
        let mut d = DataState { contexts: lock(&self.pdp).pdp.clone().unwrap_or_default(), ..DataState::default() };
        for c in &mut d.contexts {
            c.active = act.get(&c.cid).copied().unwrap_or(false);
            if !c.active {
                c.addrs.clear();
                c.dns.clear();
            }
            if c.active && !c.ims {
                d.up = true;
            }
        }
        if d.contexts.is_empty() {
            // +CGDCONT? unanswered: judge by cid 1
            d.up = act.get(&1).copied().unwrap_or(false);
        }
        Some(d)
    }
}

/// Unsolicited lines: forwarded as events; some of them mean the status
/// changed, a message arrived or a call rings.
async fn urc_loop(inner: Arc<Inner>, s: Arc<Session>) {
    while let Some(line) = s.urc().await {
        inner.publish(EventKind::Urc(line.clone()));
        if let Some((mem, idx)) = base::parse_cmti(&line) {
            let _ = inner.sms_tx.try_send(SmsJob::One(mem, idx));
        }
        inner.call_urc(&line);
        let u = line.to_uppercase();
        if STATE_URCS.iter().any(|p| u.starts_with(p)) {
            inner.refresh();
        }
    }
}

/// The built-in guard rules plus the profile's, for one command.
pub(crate) fn guard_for(p: Option<&Profile>, cmd: &str) -> Finding {
    match p {
        Some(p) => p.check(cmd),
        None => guard::check(cmd),
    }
}

/// The SIM the messages and calls belong to.
pub(crate) fn scope_for(id: &Identity) -> String {
    if !id.iccid.is_empty() {
        format!("iccid:{}", id.iccid)
    } else if !id.imei.is_empty() {
        format!("imei:{}", id.imei)
    } else {
        "unknown".into()
    }
}

/// The runner: serves one attached stream at a time.
pub(crate) async fn run(inner: Arc<Inner>, mut ctl: mpsc::UnboundedReceiver<Ctl>, mut rx: Receivers) {
    let mut next: Option<(u64, Box<dyn Stream>, DeviceInfo)> = None;
    loop {
        let (seq, stream, dev) = match next.take() {
            Some(x) => x,
            None => match ctl.recv().await {
                Some(Ctl::Attach(g, s, d)) => (g, s, d),
                Some(Ctl::Detach) => continue,
                None => return,
            },
        };
        next = inner.serve(stream, dev, &mut ctl, &mut rx).await;
        inner.ended.send_modify(|g| *g = (*g).max(seq));
    }
}
