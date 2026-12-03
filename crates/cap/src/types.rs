//! The JSON shapes of the API (§5.7): field names and meanings are the Go
//! backend's; lists that are part of a shape are `[]` when empty.

use std::sync::Arc;

use modemist_baseline::{Cesq, Csq, Ims, Operator, PdpContext, Registration};
use modemist_profile::ProfileInfo;
use serde::{Serialize, Serializer};
use time::OffsetDateTime;

use crate::calls::CallState;
use crate::sms::SmsBox;

// ------------------------------------------------------------------ times

/// RFC 3339 (UTC here, the SMS centre's own offset for message times).
pub(crate) fn rfc3339(t: &OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

pub(crate) fn ser_time<S: Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&rfc3339(t))
}

pub(crate) fn ser_opt_time<S: Serializer>(t: &Option<OffsetDateTime>, s: S) -> Result<S::Ok, S::Error> {
    match t {
        Some(t) => s.serialize_str(&rfc3339(t)),
        None => s.serialize_none(),
    }
}

pub(crate) fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

pub(crate) fn is_zero(n: &u64) -> bool {
    *n == 0
}

// ------------------------------------------------------------------ device

/// What the AT stream is (given by whoever opened it): `{"port", "vid"?,
/// "pid"?, "key"?, "name"?, "mode"?}`. Inside a module only `port` is known.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DeviceInfo {
    pub port: String,
    #[serde(skip_serializing_if = "is_zero16")]
    pub vid: u16,
    #[serde(skip_serializing_if = "is_zero16")]
    pub pid: u16,
    /// USB BUS.ADDR.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mode: String,
}

fn is_zero16(n: &u16) -> bool {
    *n == 0
}

// ------------------------------------------------------------------ state

/// Read once per connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Identity {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub manufacturer: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub revision: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub imei: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub iccid: String,
}

/// +CSQ and +CESQ in one object.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Signal {
    #[serde(flatten)]
    pub csq: Csq,
    #[serde(flatten)]
    pub cesq: Cesq,
}

/// Registration and operator.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Network {
    pub operator: Operator,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lte: Option<Registration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr: Option<Registration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cs: Option<Registration>,
    /// AT+CIREG?; absent = not supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ims: Option<Ims>,
}

impl Network {
    /// Any of LTE, 5G or 2G/3G registered.
    pub fn registered(&self) -> bool {
        [&self.lte, &self.nr, &self.cs].iter().any(|r| r.as_ref().is_some_and(Registration::is_registered))
    }
}

/// The module's own data connection.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DataState {
    /// A data (not IMS / emergency) context is active.
    pub up: bool,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_time")]
    pub since: Option<OffsetDateTime>,
    pub contexts: Vec<PdpContext>,
}

/// Everything the page shows about the module (`GET {m}/state`). Only
/// standard commands are used; what a module does not support stays empty.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct State {
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceInfo>,
    pub identity: Identity,
    /// The module profile in use; absent = standard commands only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileInfo>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sim: String,
    /// +CFUN: 1 full, 0 / 4 off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radio: Option<i64>,
    /// Turned off on purpose (radio off, or AT+CFUN=0/4 in the terminal);
    /// cleared once the radio reads as on again.
    #[serde(skip_serializing_if = "is_false")]
    pub radio_off_by_user: bool,
    pub signal: Signal,
    pub network: Network,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Absent = the module does not answer AT+CGACT?.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<DataState>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_time")]
    pub connected_at: Option<OffsetDateTime>,
    /// The first status read of this connection is done.
    #[serde(skip_serializing_if = "is_false")]
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_time")]
    pub registered_since: Option<OffsetDateTime>,
    #[serde(serialize_with = "ser_time")]
    pub updated_at: OffsetDateTime,
}

impl Default for State {
    fn default() -> State {
        State {
            connected: false,
            device: None,
            identity: Identity::default(),
            profile: None,
            sim: String::new(),
            radio: None,
            radio_off_by_user: false,
            signal: Signal::default(),
            network: Network::default(),
            error: String::new(),
            data: None,
            connected_at: None,
            ready: false,
            registered_since: None,
            updated_at: now(),
        }
    }
}

impl State {
    /// Equal apart from `updated_at`.
    pub(crate) fn same(&self, other: &State) -> bool {
        let mut a = self.clone();
        a.updated_at = other.updated_at;
        a == *other
    }
}

// ------------------------------------------------------------------ module list

/// One module as `GET /api/v1/modules` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModuleInfo {
    pub id: String,
    pub connected: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub imei: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub port: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub usb: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
    #[serde(serialize_with = "ser_time")]
    pub last_seen: OffsetDateTime,
}

/// `{"modules": [...], "devices": []}`: a capability lists its one module
/// once it knows its id; it never has other devices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ModuleList {
    pub modules: Vec<ModuleInfo>,
    pub devices: Vec<serde_json::Value>,
}

// ------------------------------------------------------------------ events

/// What happened (§5.6).
#[derive(Clone, Debug)]
pub enum EventKind {
    /// The module list changed (also sent first to every SSE client).
    Modules(Arc<ModuleList>),
    /// Anything in the state changed.
    State(Arc<State>),
    /// An unsolicited line from the module.
    Urc(String),
    /// The message list changed.
    Sms(Arc<SmsBox>),
    /// The current call changed (or the call audio's status).
    Call(Arc<CallState>),
}

/// One event, as `subscribe()` hands it out and SSE sends it.
#[derive(Clone, Debug)]
pub struct Event {
    /// The module id ("" before the IMEI is read, and for `modules`).
    pub module: String,
    pub time: OffsetDateTime,
    pub kind: EventKind,
}

impl Event {
    /// The SSE `event:` name: modules, state, urc, sms, call.
    pub fn type_name(&self) -> &'static str {
        match self.kind {
            EventKind::Modules(_) => "modules",
            EventKind::State(_) => "state",
            EventKind::Urc(_) => "urc",
            EventKind::Sms(_) => "sms",
            EventKind::Call(_) => "call",
        }
    }
}

/// `{"type", "module"?, <field>, "time"}`.
impl Serialize for Event {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("type", self.type_name())?;
        if !self.module.is_empty() {
            m.serialize_entry("module", &self.module)?;
        }
        match &self.kind {
            EventKind::Modules(l) => m.serialize_entry("modules", &**l)?,
            EventKind::State(st) => m.serialize_entry("state", &**st)?,
            EventKind::Urc(line) => m.serialize_entry("line", line)?,
            EventKind::Sms(b) => m.serialize_entry("sms", &**b)?,
            EventKind::Call(c) => m.serialize_entry("call", &**c)?,
        }
        m.serialize_entry("time", &rfc3339(&self.time))?;
        m.end()
    }
}

// ------------------------------------------------------------------ info

/// Where the capability runs (`info.place`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// Inside the module: the raw AT terminal needs pairing.
    #[default]
    Module,
    /// Inside the app, on loopback: everything is open.
    Host,
}

/// What `info.abilities` says.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Abilities {
    pub sms: bool,
    pub calls: bool,
    pub sound: bool,
    pub at: bool,
    pub https: bool,
}

/// `GET /api/v1/info` (§5.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Info {
    pub program: &'static str,
    pub version: &'static str,
    pub api: u32,
    pub place: Place,
    pub module: String,
    pub connected: bool,
    pub abilities: Abilities,
    pub paired: bool,
}

/// The module id: the first 4 bytes of SHA-256 of `key` (`imei:<IMEI>`),
/// as 8 hex digits.
pub fn module_id(key: &str) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(key.as_bytes());
    d[..4].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_and_signal_json() {
        assert_eq!(module_id("imei:860000000000001").len(), 8);
        let s = Signal {
            csq: Csq { rssi_dbm: Some(-65), ber: None },
            cesq: Cesq { rsrp_dbm: Some(-85.0), ss_sinr_db: Some(14.5), ..Cesq::default() },
        };
        assert_eq!(serde_json::to_string(&s).unwrap(), r#"{"rssi_dbm":-65,"rsrp_dbm":-85,"ss_sinr_db":14.5}"#);
        let st = State::default();
        let j = serde_json::to_value(&st).unwrap();
        assert_eq!(j["signal"], serde_json::json!({}));
        assert!(j["updated_at"].as_str().unwrap().ends_with('Z'));
        assert!(j.get("connected_at").is_none());
    }
}
