//! The Modemist capability (`docs/cap-api-v1.md`): manages ONE cellular
//! module over an AT byte stream — status, SMS and their archive, calls,
//! call sound, module settings — and serves the HTTP API v1.
//!
//! It runs inside a module as the `modemist-cap` program, or inside the app
//! as a library, one [`Instance`] per module:
//!
//! ```no_run
//! # async fn demo(at_stream: tokio::net::TcpStream) {
//! use modemist_cap::{Config, Instance, Place, Profiles};
//! let inst = Instance::start(Config {
//!     place: Place::Host,
//!     store: modemist_store::Store::memory(),
//!     profiles: Profiles::builtin(),
//!     ..Config::default()
//! });
//! let conn = inst.attach(at_stream);    // again after every reconnect
//! let router = inst.router();           // the per-module API, mounted by the app
//! let mut events = inst.subscribe();    // the same events as SSE, as values
//! let r = inst.at().exec("AT+CFUN?", std::time::Duration::from_secs(5)).await;
//! conn.closed().await;                  // the stream broke or was detached
//! # }
//! ```
//!
//! The module manager does not depend on HTTP: the app can call the
//! methods of [`Instance`] directly. The module id is the first 4 bytes of
//! SHA-256 of `imei:<IMEI>` (hex); a module that gives no IMEI uses
//! [`Config::fallback_key`] instead (the app passes `usb:<key>`, the
//! program `serial:<--at path>`), and is not listed while it has neither.

mod api;
mod audio;
mod calls;
pub mod entropy;
mod error;
mod manager;
mod settings;
mod sms;
#[cfg(feature = "sound")]
mod sound;
mod types;

#[cfg(test)]
mod tests;

#[cfg(feature = "sound")]
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use modemist_at::{Exec, Response};
use modemist_profile::{FeatureList, Profile, QueryResult, Registry};
use modemist_store::Store;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, watch};

pub use audio::{AudioStatus, SetupError, Step};
pub use calls::{CallFail, CallState, Calls, SoundInfo};
pub use error::{Error, Result};
pub use settings::{ApnChange, ApnSettings, SetResult};
pub use sms::{Location, Sms, SmsBox};
pub use types::{
    Abilities, DataState, DeviceInfo, Event, EventKind, Identity, Info, ModuleInfo, ModuleList, Network, Place,
    Signal, State, module_id,
};
#[cfg(feature = "https")]
pub use api::cert_routes;
pub use modemist_store;

use manager::{Ctl, Inner, Settings};

/// The program's name in `info`.
pub const PROGRAM: &str = "modemist-cap";
/// The program's version in `info`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Module profiles: the built-in ones, plus the app's user profiles.
#[derive(Clone)]
pub struct Profiles(Arc<Registry>);

impl Profiles {
    /// The profiles compiled into the program.
    pub fn builtin() -> Profiles {
        Profiles(Arc::new(Registry::builtin().expect("the built-in profiles check out").clone()))
    }

    /// The built-in profiles plus `user` ones (the same id replaces a
    /// built-in one). Any problem fails the whole set.
    pub fn with(self, user: Vec<Profile>) -> std::result::Result<Profiles, modemist_profile::Error> {
        if user.is_empty() {
            return Ok(self);
        }
        Registry::with_user(user).map(|r| Profiles(Arc::new(r)))
    }

    /// Profiles from a registry the app built itself.
    pub fn from_registry(r: Registry) -> Profiles {
        Profiles(Arc::new(r))
    }

    pub fn registry(&self) -> &Registry {
        &self.0
    }
}

impl Default for Profiles {
    fn default() -> Profiles {
        Profiles::builtin()
    }
}

/// Logs one line (the program prints it with a timestamp).
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The module's USB sound card on this computer, by the module's USB ids
/// (VID, PID): what the app gives in-app instances so that modules whose
/// call audio template hands the sound to a USB sound card (`uac_at`) can
/// carry it.
#[cfg(feature = "sound")]
pub type CardSource = Arc<dyn Fn(u16, u16) -> Arc<dyn modemist_media::Source> + Send + Sync>;

/// How an [`Instance`] runs.
pub struct Config {
    /// What `info.place` says; inside a module the AT terminal needs pairing.
    pub place: Place,
    /// The archive: SMS parts, sent messages, the call log. Received
    /// messages are removed from the module only with a persistent one.
    pub store: Store,
    pub profiles: Profiles,
    /// What carries the call sound (§2.2); none = no call sound, unless
    /// `sound_card` finds the module's card.
    #[cfg(feature = "sound")]
    pub sound: Option<Arc<dyn modemist_media::Source>>,
    /// Opens the module's USB sound card on this computer, used when the
    /// module's call audio is ready on a USB sound card and `sound` is none.
    #[cfg(feature = "sound")]
    pub sound_card: Option<CardSource>,
    /// Addresses WebRTC may use; none = loopback. Inside a module: its USB
    /// network address.
    #[cfg(feature = "sound")]
    pub sound_ips: Vec<IpAddr>,
    /// Do not remove archived SMS from the module.
    pub keep_in_module: bool,
    /// Status refresh interval (default 5 s).
    pub poll: Duration,
    /// Each status command waits this long (default 3 s).
    pub cmd_timeout: Duration,
    /// Hosts the router accepts besides loopback (the listening address).
    pub hosts: Vec<String>,
    /// What the AT stream is, for `state.device` and profile matching
    /// (vid / pid when known); [`Instance::attach_with`] overrides it.
    pub device: DeviceInfo,
    /// The module id's key when the module gives no IMEI (`usb:<key>`,
    /// `serial:<path>`); none = not listed until the IMEI is read.
    pub fallback_key: Option<String>,
    /// The pairing secret's file (`<data>/secret`, §5.5), read per request.
    pub secret_file: Option<PathBuf>,
    /// Served over HTTPS too (`info.abilities.https`).
    pub https: bool,
    pub log: Option<Log>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            place: Place::Host,
            store: Store::memory(),
            profiles: Profiles::builtin(),
            #[cfg(feature = "sound")]
            sound: None,
            #[cfg(feature = "sound")]
            sound_card: None,
            #[cfg(feature = "sound")]
            sound_ips: vec![],
            keep_in_module: false,
            poll: Duration::from_secs(5),
            cmd_timeout: manager::CMD_TIMEOUT,
            hosts: vec![],
            device: DeviceInfo::default(),
            fallback_key: None,
            secret_file: None,
            https: false,
            log: None,
        }
    }
}

/// One module's capability. Cheap to clone; the module is managed until
/// every clone is dropped.
#[derive(Clone)]
pub struct Instance {
    inner: Arc<Inner>,
    ctl: mpsc::UnboundedSender<Ctl>,
    seq: Arc<AtomicU64>,
}

/// One attached stream; [`Connection::closed`] resolves when it is done
/// with (broken, detached, or replaced by another).
pub struct Connection {
    seq: u64,
    ended: watch::Receiver<u64>,
}

impl Connection {
    pub async fn closed(mut self) {
        let seq = self.seq;
        let _ = self.ended.wait_for(|g| *g >= seq).await;
    }
}

impl Instance {
    /// Starts managing a module (nothing happens until a stream is
    /// attached). Must be called inside a tokio runtime.
    pub fn start(cfg: Config) -> Instance {
        let set = Settings {
            place: cfg.place,
            keep_in_module: cfg.keep_in_module,
            poll: if cfg.poll.is_zero() { Duration::from_secs(5) } else { cfg.poll },
            cmd_timeout: if cfg.cmd_timeout.is_zero() { manager::CMD_TIMEOUT } else { cfg.cmd_timeout },
            hosts: cfg.hosts,
            fallback_key: cfg.fallback_key,
            secret_file: cfg.secret_file,
            https: cfg.https,
            device: cfg.device,
            log: cfg.log,
        };
        let (inner, rx) = Inner::new(
            set,
            cfg.store,
            cfg.profiles,
            #[cfg(feature = "sound")]
            sound::SoundState::new(cfg.sound, cfg.sound_card, cfg.sound_ips),
        );
        let inner = Arc::new(inner);
        let _ = inner.me.set(Arc::downgrade(&inner));
        let (ctl, ctl_rx) = mpsc::unbounded_channel();
        tokio::spawn(manager::run(inner.clone(), ctl_rx, rx));
        Instance { inner, ctl, seq: Arc::new(AtomicU64::new(0)) }
    }

    /// Hands over the AT stream (any full-duplex byte stream); call again
    /// after every reconnect. A stream already attached is closed.
    pub fn attach<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(&self, stream: S) -> Connection {
        let dev = self.inner.set.device.clone();
        self.attach_with(stream, dev)
    }

    /// [`Instance::attach`] with what the stream is (port, USB ids).
    pub fn attach_with<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(&self, stream: S, device: DeviceInfo) -> Connection {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ended = self.inner.ended.subscribe();
        if self.ctl.send(Ctl::Attach(seq, Box::new(stream), device)).is_err() {
            self.inner.ended.send_modify(|g| *g = (*g).max(seq));
        }
        Connection { seq, ended }
    }

    /// The module is gone: closes the stream; `connected` turns false.
    pub fn detach(&self) {
        let _ = self.ctl.send(Ctl::Detach);
    }

    /// The API (§5) for this module, with the local-only checks of §5.1
    /// (loopback and [`Config::hosts`]).
    pub fn router(&self) -> axum::Router {
        modemist_http::guarded(self.routes(), modemist_http::Hosts::new(self.inner.set.hosts.clone()))
    }

    /// The API without the local-only checks, for an app that applies its
    /// own (or merges more routes before guarding).
    pub fn routes(&self) -> axum::Router {
        api::routes(self.inner.clone())
    }

    /// The same events as `/api/v1/events`, as values. Slow receivers lose
    /// events (`Lagged`) rather than holding up the module.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.subscribe()
    }

    /// Raw AT through the same session (and queue) as status polling, for
    /// the app's setup wizard: no guard, no pairing.
    pub fn at(&self) -> At {
        At { inner: self.inner.clone() }
    }

    pub fn state(&self) -> State {
        self.inner.state()
    }

    /// The module id ("" until the IMEI is read).
    pub fn id(&self) -> String {
        self.inner.id()
    }

    /// The module list (`GET /api/v1/modules`).
    pub fn modules(&self) -> ModuleList {
        self.inner.list()
    }

    /// `GET /api/v1/info` for a request that did (not) carry the secret.
    pub fn info(&self, paired: bool) -> Info {
        self.inner.info(paired)
    }

    /// Runs a user's command with the guard (`POST {m}/at`).
    pub async fn exec(&self, cmd: &str, timeout: Duration, force: bool, text: &str) -> Result<Response> {
        self.inner.exec_user(cmd, timeout, force, text).await
    }

    pub fn sms(&self) -> Arc<SmsBox> {
        self.inner.sms_box()
    }

    pub async fn send_sms(&self, to: &str, text: &str) -> Result<Sms> {
        self.inner.send_sms(to, text).await
    }

    pub async fn delete_sms(&self, id: &str) -> Result<()> {
        self.inner.delete_sms(id).await
    }

    pub fn mark_sms_read(&self, id: &str) -> Result<()> {
        self.inner.mark_sms_read(id)
    }

    pub fn features(&self) -> FeatureList {
        self.inner.features()
    }

    pub async fn query_feature(&self, name: &str) -> Result<QueryResult> {
        self.inner.query_feature(name).await
    }

    pub async fn set_feature(
        &self,
        name: &str,
        variant: &str,
        params: &Map<String, Value>,
        force: bool,
    ) -> std::result::Result<SetResult, (SetResult, Error)> {
        self.inner.set_feature(name, variant, params, force).await
    }

    pub async fn set_radio(&self, on: bool) -> Result<i64> {
        self.inner.set_radio(on).await
    }

    pub async fn apn(&self) -> Result<ApnSettings> {
        self.inner.apn().await
    }

    pub async fn set_apn(&self, ch: ApnChange) -> Result<ApnSettings> {
        self.inner.set_apn(ch).await
    }

    pub fn calls(&self) -> Calls {
        self.inner.calls()
    }

    pub async fn dial(&self, number: &str) -> std::result::Result<CallState, CallFail> {
        self.inner.dial(number).await
    }

    pub async fn answer(&self) -> std::result::Result<CallState, CallFail> {
        self.inner.answer().await
    }

    pub async fn hangup(&self) -> std::result::Result<CallState, CallFail> {
        self.inner.hangup().await
    }

    pub async fn hold(&self, hold: bool) -> std::result::Result<CallState, CallFail> {
        self.inner.hold(hold).await
    }

    pub async fn send_dtmf(&self, keys: &str) -> Result<()> {
        self.inner.send_dtmf(keys).await
    }

    /// How far the call sound is; `refresh` reads it again from the module.
    pub async fn audio_status(&self, refresh: bool) -> Result<AudioStatus> {
        self.inner.audio_refresh(refresh).await
    }

    /// Sends the one-time call-audio steps the user approved (all offered
    /// steps when `ids` is empty; risky ones need `confirm`). Returns the
    /// status afterwards and whether the module must restart. Not an HTTP
    /// route of the capability: the app serves `calls/audio/setup`.
    pub async fn audio_setup(&self, ids: &[String], confirm: bool) -> (AudioStatus, std::result::Result<bool, SetupError>) {
        self.inner.audio_setup(ids, confirm).await
    }
}

/// Raw AT on the module's session (see [`Instance::at`]).
#[derive(Clone)]
pub struct At {
    inner: Arc<Inner>,
}

impl At {
    /// Runs one command; [`modemist_at::Error::Closed`] when no module is
    /// attached. A "> " prompt is cancelled.
    pub async fn exec(&self, cmd: &str, timeout: Duration) -> std::result::Result<Response, modemist_at::Error> {
        self.exec_prompt(cmd, timeout, "").await
    }

    /// Like [`At::exec`]; `text` answers a "> " prompt (empty cancels).
    pub async fn exec_prompt(&self, cmd: &str, timeout: Duration, text: &str) -> std::result::Result<Response, modemist_at::Error> {
        let s = self.inner.session().map_err(|_| modemist_at::Error::Closed(Some("no module connected".into())))?;
        let r = self.inner.exec_raw(&s, cmd, timeout, text).await;
        self.inner.refresh();
        r
    }
}

impl Exec for At {
    async fn exec(&self, cmd: &str, timeout: Duration) -> std::result::Result<Response, modemist_at::Error> {
        At::exec(self, cmd, timeout).await
    }
}

impl Inner {
    pub(crate) fn info(&self, paired: bool) -> Info {
        let st = self.state();
        #[cfg(feature = "sound")]
        let sound = self.sound.can_carry();
        #[cfg(not(feature = "sound"))]
        let sound = false;
        Info {
            program: PROGRAM,
            version: VERSION,
            api: 1,
            place: self.set.place,
            module: self.id(),
            connected: st.connected,
            abilities: Abilities {
                sms: !self.sms_unsupported.load(Ordering::Relaxed),
                calls: true,
                sound,
                at: self.set.place == Place::Host || paired,
                https: self.set.https,
            },
            paired,
        }
    }
}

#[cfg(not(feature = "sound"))]
impl Inner {
    pub(crate) async fn open_sound(self: &Arc<Self>, _offer: &str) -> Result<String> {
        Err(Error::Conflict("call sound is not built into this program".into()))
    }

    pub(crate) fn close_sound(&self) {}

    pub(crate) fn sound_info(&self) -> SoundInfo {
        SoundInfo::default()
    }
}
