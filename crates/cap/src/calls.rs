//! Voice calls. AT+CLCC is the truth: a command answering OK only means the
//! module took it, and RING / +CLIP / NO CARRIER only make the call list be
//! read again sooner. One voice call at a time is handled; held, waiting,
//! several or multi-party calls show as `other`, where only hanging up is
//! offered. A port of the Go `device/calls.go`.

use std::time::Duration;

use modemist_at::Session;
use modemist_baseline::{self as base, ClccCall};
use modemist_store::CallRecord;
use serde::Serialize;
use time::OffsetDateTime;
use tokio::time::Instant;

use crate::audio::AudioStatus;
use crate::error::{Error, Result};
use crate::manager::{Inner, lock, scope_for};
use crate::types::{EventKind, is_zero, now, ser_opt_time};

pub const IDLE: &str = "idle";
pub const INCOMING: &str = "incoming";
pub const DIALING: &str = "dialing";
pub const ALERTING: &str = "alerting";
pub const ACTIVE: &str = "active";
pub const OTHER: &str = "other";
/// The one call is on hold (AT+CLCC stat 1).
pub const HELD: &str = "held";

/// A RING without AT+CLCC listing the call stays this long.
pub(crate) const RING_GRACE: Duration = Duration::from_secs(8);
/// A new outgoing call may take this long to show in AT+CLCC.
pub(crate) const DIAL_GRACE: Duration = Duration::from_secs(5);
/// Some modules answer ATD only once the call is up.
const DIAL_TIMEOUT: Duration = Duration::from_secs(60);
const CALL_CMD_TIME: Duration = Duration::from_secs(20);

/// The module's current call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CallState {
    /// idle, incoming, dialing, alerting, active, other.
    pub status: String,
    /// `in` or `out`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub direction: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub number: String,
    /// Ringing / dialling began; once active, when answered.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_time")]
    pub since: Option<OffsetDateTime>,
    /// The voice calls AT+CLCC reports.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<ClccCall>,
    #[serde(skip_serializing_if = "is_zero")]
    pub log_id: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl Default for CallState {
    fn default() -> CallState {
        CallState {
            status: IDLE.into(),
            direction: String::new(),
            number: String::new(),
            since: None,
            calls: vec![],
            log_id: 0,
            error: String::new(),
        }
    }
}

/// The page's sound connection (`calls.sound`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SoundInfo {
    /// A page holds a sound connection.
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<serde_json::Value>,
    /// Why the call's sound could not be connected.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Another capability carrying the sound (never set by a capability).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub module: String,
}

/// `GET {m}/calls`.
#[derive(Clone, Debug, Serialize)]
pub struct Calls {
    pub current: CallState,
    /// Newest first.
    pub log: Vec<CallRecord>,
    pub sim: String,
    pub audio: AudioStatus,
    pub sound: SoundInfo,
}

/// A call request that was not done, with the call as it is now.
#[derive(Clone, Debug)]
pub struct CallFail {
    pub state: Box<CallState>,
    pub error: Error,
}

impl CallFail {
    fn new(state: CallState, error: Error) -> CallFail {
        CallFail { state: Box::new(state), error }
    }
}

impl From<Error> for CallFail {
    fn from(error: Error) -> CallFail {
        CallFail::new(CallState::default(), error)
    }
}

#[derive(Default)]
pub(crate) struct CallTracker {
    pub st: CallState,
    /// The log entry of the current call.
    rec: Option<CallRecord>,
    scope: String,
    /// AT+CLCC empty this many times in a row.
    empties: u32,
    last_ring: Option<Instant>,
    /// When tracking began (the dial grace runs from here).
    started: Option<Instant>,
    /// The number from +CLIP before AT+CLCC lists the call.
    clip: String,
    /// Hang-up asked here (rejected / cancelled).
    hung_up: bool,
    answered: bool,
    /// AT+CLCC has shown this call (the grace periods are over).
    listed: bool,
}

impl CallTracker {
    fn busy(&self) -> bool {
        self.st.status != IDLE
    }
}

fn clcc_status(state: i64) -> Option<&'static str> {
    match state {
        0 => Some(ACTIVE),
        1 => Some(HELD),
        2 => Some(DIALING),
        3 => Some(ALERTING),
        4 => Some(INCOMING),
        _ => None,
    }
}

/// A number may hold digits, * and # (and a leading +), up to 40.
pub(crate) fn dialable(n: &str) -> bool {
    let digits = n.strip_prefix('+').unwrap_or(n);
    (1..=40).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit() || b == b'*' || b == b'#')
}

/// DTMF keys: 0-9, *, #, A-D, up to 32.
pub(crate) fn dtmf_keys(k: &str) -> bool {
    (1..=32).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_digit() || b"*#ABCDabcd".contains(&b))
}

impl Inner {
    pub(crate) fn call_snapshot(&self) -> CallState {
        lock(&self.call).st.clone()
    }

    pub(crate) fn call_busy(&self) -> bool {
        lock(&self.call).busy()
    }

    pub(crate) fn publish_call(&self, st: CallState) {
        self.publish(EventKind::Call(std::sync::Arc::new(st)));
        #[cfg(feature = "sound")]
        self.sync_sound_soon(); // the call's sound follows its state
    }

    /// The SIM the call log belongs to (the same as the messages').
    pub(crate) fn call_scope(&self) -> String {
        let s = self.cur_scope();
        if !s.is_empty() {
            return s;
        }
        scope_for(&self.state().identity)
    }

    /// Begins tracking a call and its log entry.
    fn start_call_locked(&self, t: &mut CallTracker, dir: &str, number: &str, status: &str, at: Instant) {
        let scope = self.call_scope();
        let wall = now();
        let mut rec = CallRecord {
            id: 0,
            direction: dir.into(),
            number: number.into(),
            started_at: wall,
            answered_at: None,
            ended_at: None,
            result: "ongoing".into(),
            new: false,
        };
        match self.store.add_call(&scope, rec.clone()) {
            Ok(id) => rec.id = id,
            Err(e) => self.log(format!("calls: store: {e}")),
        }
        let id = rec.id;
        *t = CallTracker {
            rec: Some(rec),
            scope,
            last_ring: t.last_ring,
            clip: std::mem::take(&mut t.clip),
            started: Some(at),
            st: CallState {
                status: status.into(),
                direction: dir.into(),
                number: number.into(),
                since: Some(wall),
                log_id: id,
                ..CallState::default()
            },
            ..CallTracker::default()
        };
    }

    fn save_call_locked(&self, t: &CallTracker) {
        if let Some(r) = t.rec.as_ref().filter(|r| r.id != 0)
            && let Err(e) = self.store.update_call(&t.scope, r.clone())
        {
            self.log(format!("calls: store: {e}"));
        }
    }

    /// Ends the current call; `terminal` is the line that ended it (NO
    /// CARRIER, BUSY, NO ANSWER, a failed ATD's final result) or "".
    fn finish_locked(&self, t: &mut CallTracker, terminal: &str) {
        let (answered, hung_up, number) = (t.answered, t.hung_up, t.st.number.clone());
        if let Some(r) = t.rec.as_mut() {
            r.ended_at = Some(now());
            if r.number.is_empty() {
                r.number = number;
            }
            r.result = if answered {
                "answered"
            } else if r.direction == "in" && hung_up {
                "rejected"
            } else if r.direction == "in" {
                r.new = true;
                "missed"
            } else if terminal == "BUSY" {
                "busy"
            } else if terminal == "NO ANSWER" {
                "no_answer"
            } else if hung_up {
                "cancelled"
            } else {
                "failed"
            }
            .into();
        }
        self.save_call_locked(t);
        *t = CallTracker::default();
    }

    /// The call-related unsolicited lines.
    pub(crate) fn call_urc(&self, line: &str) {
        let u = line.trim().to_uppercase();
        if u == "RING" || u.starts_with("+CRING:") {
            self.ringing("");
        } else if u.starts_with("+CLIP:") {
            if let Some(n) = base::parse_clip(line) {
                self.ringing(&n);
            }
        } else if u == "NO CARRIER" || u == "BUSY" || u == "NO ANSWER" {
            let mut t = lock(&self.call);
            let changed = t.busy();
            if changed {
                self.finish_locked(&mut t, &u);
            }
            let st = t.st.clone();
            drop(t);
            if changed {
                self.publish_call(st);
            }
        } else if !(u.starts_with("+CCWA:") || u.starts_with("VOICE CALL:") || u.starts_with("MISSED_CALL:")) {
            return;
        }
        self.call_kick.notify_one();
    }

    /// An incoming call announced by RING (number "") or +CLIP.
    fn ringing(&self, number: &str) {
        let at = Instant::now();
        let mut t = lock(&self.call);
        t.last_ring = Some(at);
        if !number.is_empty() {
            t.clip = number.into();
        }
        let mut changed = false;
        match t.st.status.as_str() {
            IDLE => {
                let clip = t.clip.clone();
                self.start_call_locked(&mut t, "in", &clip, INCOMING, at);
                changed = true;
            }
            INCOMING if t.st.number.is_empty() && !t.clip.is_empty() => {
                let clip = t.clip.clone();
                t.st.number = clip.clone();
                if let Some(r) = t.rec.as_mut() {
                    r.number = clip;
                }
                self.save_call_locked(&t);
                changed = true;
            }
            _ => {}
        }
        let st = t.st.clone();
        drop(t);
        if changed {
            self.publish_call(st);
        }
    }

    /// Reads AT+CLCC and applies it.
    pub(crate) async fn poll_calls(&self, s: &Session) {
        let Some(r) = self.exec(s, "AT+CLCC").await else { return };
        if !r.ok() {
            let mut t = lock(&self.call);
            let changed = t.st.error.is_empty();
            t.st.error = format!("the module does not answer AT+CLCC: {}", r.fin);
            let st = t.st.clone();
            drop(t);
            if changed {
                self.publish_call(st);
            }
            return;
        }
        let calls = match base::parse_clcc(&r.lines) {
            Ok(c) => c,
            Err(e) => {
                self.log(format!("calls: {e}")); // a list read wrongly must not end or invent calls
                return;
            }
        };
        let voice: Vec<ClccCall> = calls.into_iter().filter(ClccCall::voice).collect();
        self.apply_calls(voice, Instant::now());
    }

    pub(crate) fn apply_calls(&self, voice: Vec<ClccCall>, at: Instant) {
        let mut t = lock(&self.call);
        let before = t.st.clone();
        t.st.error.clear();
        let wall = now();
        let single = voice.len() == 1 && !voice[0].multiparty && clcc_status(voice[0].state).is_some();
        if voice.is_empty() {
            let since = |x: Option<Instant>, d: Duration| x.is_some_and(|x| at.saturating_duration_since(x) < d);
            let ring_grace = t.st.status == INCOMING && !t.listed && since(t.last_ring, RING_GRACE);
            let dial_grace = t.st.status == DIALING && !t.listed && since(t.started, DIAL_GRACE);
            if t.st.status != IDLE && !ring_grace && !dial_grace {
                t.empties += 1;
                if t.empties >= 2 {
                    // twice empty: the call is over (one empty read may be a race)
                    self.finish_locked(&mut t, "");
                }
            }
        } else if single {
            let c = &voice[0];
            t.empties = 0;
            let dir = if c.incoming { "in" } else { "out" };
            let status = clcc_status(c.state).unwrap_or(OTHER);
            if t.st.status == IDLE {
                // started elsewhere (the AT terminal) or there when we connected
                self.start_call_locked(&mut t, dir, &c.number, status, at);
            }
            t.listed = true;
            if !c.number.is_empty() && t.st.number.is_empty() {
                t.st.number = c.number.clone();
                if let Some(r) = t.rec.as_mut() {
                    r.number = c.number.clone();
                }
                self.save_call_locked(&t);
            }
            if status == ACTIVE && !t.answered {
                t.answered = true;
                t.st.since = Some(wall);
                if let Some(r) = t.rec.as_mut() {
                    r.answered_at = Some(wall);
                }
                self.save_call_locked(&t);
            }
            t.st.status = status.into();
            t.st.direction = dir.into();
        } else {
            t.empties = 0;
            if t.st.status == IDLE {
                let dir = if voice[0].incoming { "in" } else { "out" };
                self.start_call_locked(&mut t, dir, &voice[0].number, OTHER, at);
            }
            t.listed = true;
            if voice.iter().any(|c| c.state == 0) && !t.answered {
                t.answered = true;
                if let Some(r) = t.rec.as_mut() {
                    r.answered_at = Some(wall);
                }
                self.save_call_locked(&t);
            }
            t.st.status = OTHER.into();
        }
        t.st.calls = if t.st.status == IDLE { vec![] } else { voice };
        let st = t.st.clone();
        drop(t);
        if st != before {
            self.publish_call(st);
        }
    }

    /// Once per connection: caller ID on, then the call list (a call may
    /// already be going on).
    pub(crate) async fn call_setup(&self, s: &Session) {
        let _ = self.exec(s, "AT+CLIP=1").await; // most modules do not keep it across restarts
        self.poll_calls(s).await;
    }

    /// Ends a call when the module goes away.
    pub(crate) fn call_gone(&self) {
        *lock(&self.audio) = AudioStatus::default(); // read again on the next connect
        let mut t = lock(&self.call);
        let busy = t.busy();
        if busy {
            self.finish_locked(&mut t, "");
        }
        let st = t.st.clone();
        drop(t);
        if busy {
            self.publish_call(st);
        }
    }

    /// Calls a number: ATD<number>; (27.007). The log entry is made before
    /// the command goes out.
    pub(crate) async fn dial(&self, number: &str) -> std::result::Result<CallState, CallFail> {
        let number: String = number.trim().chars().filter(|c| *c != ' ' && *c != '-').collect();
        if !dialable(&number) {
            return Err(Error::BadRequest("a number may hold digits, * and # (and a leading +), up to 40".into()).into());
        }
        let s = self.session()?;
        let (id, st) = {
            let mut t = lock(&self.call);
            if t.busy() {
                return Err(CallFail::new(t.st.clone(), Error::Conflict("there is a call already".into())));
            }
            self.start_call_locked(&mut t, "out", &number, DIALING, Instant::now());
            (t.st.log_id, t.st.clone())
        };
        self.publish_call(st);
        match s.exec(&format!("ATD{number};"), DIAL_TIMEOUT).await {
            Err(e) => {
                self.call_kick.notify_one(); // AT+CLCC tells whether the call is up
                let error = match e {
                    modemist_at::Error::Timeout => Error::Timeout,
                    e => Error::from(e),
                };
                Err(CallFail::new(self.call_snapshot(), error))
            }
            Ok(r) if !r.ok() => {
                let st = {
                    let mut t = lock(&self.call);
                    if t.st.log_id == id && t.busy() {
                        self.finish_locked(&mut t, &r.fin);
                    }
                    t.st.clone()
                };
                self.publish_call(st.clone());
                Err(CallFail::new(st, Error::Module(format!("the call did not go through: {}", r.fin))))
            }
            Ok(_) => {
                self.call_kick.notify_one();
                Ok(self.call_snapshot())
            }
        }
    }

    /// Takes the incoming call (ATA).
    pub(crate) async fn answer(&self) -> std::result::Result<CallState, CallFail> {
        let s = self.session()?;
        let st = self.call_snapshot();
        if st.status != INCOMING {
            return Err(CallFail::new(st, Error::Conflict("no incoming call to answer".into())));
        }
        let r = s.exec("ATA", CALL_CMD_TIME).await;
        self.call_kick.notify_one();
        self.call_result(r, "the module did not answer the call")
    }

    fn call_result(
        &self,
        r: std::result::Result<modemist_at::Response, modemist_at::Error>,
        what: &str,
    ) -> std::result::Result<CallState, CallFail> {
        match r {
            Err(e) => Err(CallFail::new(self.call_snapshot(), e.into())),
            Ok(r) if !r.ok() => {
                Err(CallFail::new(self.call_snapshot(), Error::Module(format!("{what}: {}", r.fin))))
            }
            Ok(_) => Ok(self.call_snapshot()),
        }
    }

    /// Ends every call: the profile's command, else AT+CHUP (27.007), else ATH.
    pub(crate) async fn hangup(&self) -> std::result::Result<CallState, CallFail> {
        let (p, s) = self.current();
        let s = s.ok_or(Error::NotConnected)?;
        {
            let mut t = lock(&self.call);
            if !t.busy() {
                return Err(CallFail::new(t.st.clone(), Error::Conflict("no call to hang up".into())));
            }
            t.hung_up = true;
        }
        let cmd = p
            .as_ref()
            .and_then(|p| p.voice.as_ref())
            .map(|v| v.hangup.clone())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "AT+CHUP".into());
        let mut r = s.exec(&cmd, CALL_CMD_TIME).await;
        if cmd == "AT+CHUP" && matches!(&r, Ok(x) if !x.ok()) {
            r = s.exec("ATH", CALL_CMD_TIME).await;
        }
        self.call_kick.notify_one();
        self.call_result(r, "the module did not hang up")
    }

    /// Puts the one call on hold, or takes it back (`hold` false). AT+CHLD=2
    /// swaps the active and the held call (27.007), or the profile's command.
    pub(crate) async fn hold(&self, hold: bool) -> std::result::Result<CallState, CallFail> {
        let (p, s) = self.current();
        let s = s.ok_or(Error::NotConnected)?;
        let st = self.call_snapshot();
        let want = if hold { ACTIVE } else { HELD };
        if st.status != want {
            let what = if hold { "no answered call to hold" } else { "no held call to take back" };
            return Err(CallFail::new(st, Error::Conflict(what.into())));
        }
        let cmd = p
            .as_ref()
            .and_then(|p| p.voice.as_ref())
            .map(|v| v.hold.clone())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "AT+CHLD=2".into());
        let r = s.exec(&cmd, CALL_CMD_TIME).await;
        self.call_kick.notify_one();
        self.call_result(r, if hold { "the module did not hold the call" } else { "the module did not take the call back" })
    }

    /// Sends keys during an answered call, one AT+VTS each (or the
    /// profile's command).
    pub(crate) async fn send_dtmf(&self, keys: &str) -> Result<()> {
        if !dtmf_keys(keys) {
            return Err(Error::BadRequest("keys: 0-9, *, #, A-D, up to 32".into()));
        }
        let (p, s) = self.current();
        let s = s.ok_or(Error::NotConnected)?;
        if self.call_snapshot().status != ACTIVE {
            return Err(Error::Conflict("keys need an answered call".into()));
        }
        let tmpl = p
            .as_ref()
            .and_then(|p| p.voice.as_ref())
            .map(|v| v.dtmf.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "AT+VTS={digit}".into());
        for k in keys.to_uppercase().chars() {
            let cmd = tmpl.replace("{digit}", &k.to_string());
            let r = s.exec(&cmd, CALL_CMD_TIME).await?;
            if !r.ok() {
                return Err(Error::Module(format!("{cmd}: {}", r.fin)));
            }
        }
        Ok(())
    }

    /// The current call, the log (newest first), the call audio and the
    /// page's sound connection.
    pub(crate) fn calls(&self) -> Calls {
        let sim = self.call_scope();
        let mut log = self.store.calls(&sim);
        log.reverse();
        Calls { current: self.call_snapshot(), log, sim, audio: self.audio_status(), sound: self.sound_info() }
    }

    /// Removes one entry of the current SIM's call log.
    pub(crate) fn delete_call_log(&self, id: u64) -> Result<()> {
        if self.call_snapshot().log_id == id {
            return Err(Error::Conflict("that call is still going on".into()));
        }
        if !self.store.delete_call(&self.call_scope(), id)? {
            return Err(Error::NotFound("no such call in the log".into()));
        }
        Ok(())
    }

    /// Clears the "new" mark of the missed calls.
    pub(crate) fn mark_calls_seen(&self) -> Result<()> {
        Ok(self.store.mark_calls_seen(&self.call_scope())?)
    }
}
