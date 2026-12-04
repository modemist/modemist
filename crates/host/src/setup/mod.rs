//! The setup wizard (app only, `docs/cap-api-v1.md` §6): it checks a module
//! for this computer with read-only commands, lists what is already right
//! and what it suggests changing, and (only after the user confirms) applies
//! the fixes with one restart at the end. What counts as right for a feature
//! comes from the module profile's `wizard:` blocks; this module decides
//! when each applies. Port of the Go `internal/setup` package.
//!
//! The wizard works on a [`Module`]: the module's live state plus raw AT.
//! The app implements it for its in-process capability instance, and for a
//! module whose capability runs inside the module (over the module's USB AT
//! port, §6.3).
//!
//! - [`check`] runs every check once (read commands only).
//! - [`Runner`] keeps one module's [`Report`]: checks when the module
//!   connects and while checks wait ([`Runner::watch`]), on demand
//!   ([`Runner::check`]), applies chosen fixes ([`Runner::apply`]) and
//!   remembers "don't show again" ([`Runner::dismiss`]) in a [`Store`].
//! - [`summarize`] boils a report down to the [`Summary`] the module list
//!   carries.

mod apply;
mod check;
mod host;
mod runner;
mod store;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use modemist_at::Response;
use modemist_baseline::{Ims, PdpContext, Registration, Storage};
use modemist_profile::{Profile, QueryResult};
use serde_json::{Map, Value};
use time::OffsetDateTime;

pub use apply::{ApplyError, ApplyRequest, ApplyResponse, Confirm, DismissRequest, NeedsInput, Progress, Step};
pub use check::{Fix, Input, Item, NicError, NicLookup, Options, RestartTiming, Status, check, pick_mode, usb_nics};
pub use host::{Host, detect_host, host_by_kind, host_kinds};
pub use runner::{Publish, Report, Runner, Summary, summarize};
pub use store::{Dismissals, FileStore, MemStore, Store, StoreError, default_store_path};

/// A boxed future that can be sent between threads (keeps [`Module`]
/// usable as `dyn Module`).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the wizard needs from a module.
///
/// Implement the four required methods; the provided ones build on them and
/// the module profile, and may be overridden. One object should stand for
/// the module across reconnects (a restart makes it leave USB and come
/// back): [`Module::state`] then says `connected: false` until it is back,
/// with a new `connected_at`.
pub trait Module: Send + Sync {
    /// The module's live state as last read (cheap; called often).
    fn state(&self) -> ModuleState;

    /// The module profile in use; `None` = standard commands only.
    fn profile(&self) -> Option<Arc<Profile>>;

    /// Sends one AT command through the module's AT queue (so status
    /// polling and the wizard never interleave inside one command) and
    /// returns the answer, OK or not. `force`: the user confirmed a risky
    /// command; an implementation that guards commands may refuse risky
    /// ones without it, and must refuse blocked ones (IMEI writes) always.
    fn exec<'a>(&'a self, cmd: &'a str, timeout: Duration, force: bool) -> BoxFuture<'a, Result<Response, ExecError>>;

    /// The message box's status (the capability's SMSBox, without the
    /// messages).
    fn sms(&self) -> SmsStatus;

    /// Runs a feature's query and parses the answers. Default: the profile's
    /// query over [`Module::exec`].
    fn query_feature<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<QueryResult, String>> {
        Box::pin(async move {
            let prof = self.profile().ok_or_else(|| "no module profile".to_string())?;
            prof.query(&AtOf(self), name).await.map_err(|e| e.to_string())
        })
    }

    /// Sends a feature change the user confirmed (risky ones allowed,
    /// blocked ones never). Default: the profile's commands over
    /// [`Module::exec`] with the feature's timeout (15 s when it gives
    /// none); a timeout counts as done for `may_not_answer` features (the
    /// module resets before answering).
    fn set_feature<'a>(
        &'a self,
        name: &'a str,
        variant: &'a str,
        params: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let prof = self.profile().ok_or_else(|| "no module profile".to_string())?;
            let plan = prof.plan_set(name, variant, params).map_err(|e| e.to_string())?;
            if plan.risk.level == modemist_at::guard::Level::Block {
                return Err(format!("blocked: {}", plan.risk.reason));
            }
            let timeout = plan.timeout.unwrap_or(Duration::from_secs(15));
            for c in &plan.commands {
                match self.exec(c, timeout, true).await {
                    Err(ExecError::At(modemist_at::Error::Timeout)) if plan.may_not_answer => continue,
                    Err(e) => return Err(e.to_string()),
                    Ok(r) if !r.ok() => return Err(format!("{c}: {}", r.fin)),
                    Ok(_) => {}
                }
            }
            Ok(())
        })
    }

    /// Asks for the state to be read again after the wizard changed
    /// something, and returns once it was (or within a few seconds).
    /// Default: nothing.
    fn refresh(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Why [`Module::exec`] gave no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// The AT layer failed: no final result in time, port gone, write failed.
    At(modemist_at::Error),
    /// The implementation did not send it (not connected, guard, …).
    Refused(String),
}

impl ExecError {
    fn into_at(self) -> modemist_at::Error {
        match self {
            ExecError::At(e) => e,
            ExecError::Refused(r) => modemist_at::Error::Io(r),
        }
    }
}

impl From<modemist_at::Error> for ExecError {
    fn from(e: modemist_at::Error) -> ExecError {
        ExecError::At(e)
    }
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecError::At(e) => e.fmt(f),
            ExecError::Refused(r) => f.write_str(r),
        }
    }
}

impl std::error::Error for ExecError {}

/// A module as `modemist_at::Exec`, for profile queries (never forced).
struct AtOf<'a, M: ?Sized>(&'a M);

impl<M: Module + ?Sized> modemist_at::Exec for AtOf<'_, M> {
    async fn exec(&self, cmd: &str, timeout: Duration) -> Result<Response, modemist_at::Error> {
        self.0.exec(cmd, timeout, false).await.map_err(ExecError::into_at)
    }
}

/// What the wizard reads of a module's live state (a subset of the
/// capability's State, `docs/cap-api-v1.md` §5.7).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModuleState {
    /// The AT port is open.
    pub connected: bool,
    /// The first status read of this connection is done.
    pub ready: bool,
    /// When this connection started; a new value = a new connection (after a
    /// restart). `None` while not connected.
    pub connected_at: Option<OffsetDateTime>,
    /// How the module is attached here; `None` = not a USB device (no
    /// network interface to look for).
    pub device: Option<DeviceInfo>,
    /// AT+CGMI / AT+CGMM.
    pub manufacturer: String,
    pub model: String,
    /// AT+CPIN?: "READY", "SIM PIN", "NOT INSERTED", "BUSY", … ("" unknown).
    pub sim: String,
    /// AT+CFUN? (1 = on); `None` = no answer.
    pub radio: Option<i64>,
    /// The radio was turned off on purpose (airplane mode).
    pub radio_off_by_user: bool,
    /// AT+COPS?: operator name and access technology name ("5G SA").
    pub operator: String,
    pub act_name: String,
    /// AT+CEREG? / AT+C5GREG? / AT+CREG?; `None` = not answered.
    pub lte: Option<Registration>,
    pub nr: Option<Registration>,
    pub cs: Option<Registration>,
    /// AT+CIREG?; `None` = the module does not answer it.
    pub ims: Option<Ims>,
    /// The module's own data connection; `None` = it does not answer AT+CGACT?.
    pub data: Option<DataState>,
    /// When the module last became registered (`None` = not registered).
    pub registered_since: Option<OffsetDateTime>,
    /// The module's capability runs inside it and this computer cannot
    /// reach it (yet): nothing above is known here, only the AT port.
    pub inside_unreachable: bool,
}

impl ModuleState {
    /// Whether any of LTE, 5G or 2G/3G is registered.
    pub fn registered(&self) -> bool {
        [&self.lte, &self.nr, &self.cs].into_iter().flatten().any(Registration::is_registered)
    }
}

/// How a module is attached to this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    /// From the built-in table / profiles ("Quectel RM520N-GL").
    pub name: String,
    /// 0 when not known.
    pub vid: u16,
    pub pid: u16,
    /// USB bus and address; address 0 = not known (Windows, a port handed
    /// over by Android).
    pub bus: u32,
    pub address: u8,
    /// Windows: the device's instance ID (its network adapters hang under
    /// it); empty elsewhere.
    pub instance: String,
}

/// The module's data connection (the capability's `data`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataState {
    /// A data (not IMS / emergency) context is active.
    pub up: bool,
    pub contexts: Vec<PdpContext>,
}

impl DataState {
    /// The context used for data: the active non-IMS one, else the first
    /// non-IMS one.
    pub fn data_context(&self) -> Option<&PdpContext> {
        modemist_baseline::data_context(&self.contexts)
    }
}

/// The message box's status (the capability's SMSBox without messages).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmsStatus {
    /// Messages are not read in this mode.
    pub off: bool,
    /// Why messages cannot be read ("" = fine).
    pub error: String,
    /// When the box was last read; `None` = not yet.
    pub updated_at: Option<OffsetDateTime>,
    /// The module's message storage (+CPMS mem1).
    pub storage: Storage,
    /// Received messages are deleted from the module once archived.
    pub auto_clean: bool,
}

/// Prints a record value as Go's `fmt.Sprint` did: text without quotes,
/// lists as `[1 3]`, null as `<nil>`.
pub(crate) fn sprint(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => n.as_f64().unwrap_or(0.0).to_string(),
        },
        Value::String(s) => s.clone(),
        Value::Array(items) => format!("[{}]", items.iter().map(sprint).collect::<Vec<_>>().join(" ")),
        Value::Object(m) => {
            format!("map[{}]", m.iter().map(|(k, v)| format!("{k}:{}", sprint(v))).collect::<Vec<_>>().join(" "))
        }
    }
}
