//! One module's report: checks when the module connects, again while checks
//! wait for the network, and on demand.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::check::is_false;
use super::{
    Dismissals, Host, Item, MemStore, Module, ModuleState, Options, Progress, Status, Store, StoreError, check,
};

/// The wizard's view of one module (`GET {m}/setup`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// The module id.
    pub module: String,
    pub host: Host,
    pub items: Vec<Item>,
    /// Fixes offered and not hidden.
    pub suggestions: usize,
    /// Some checks wait; they run again by themselves.
    pub waiting: bool,
    /// A check is running now.
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "time::serde::rfc3339::option")]
    pub checked_at: Option<OffsetDateTime>,
    /// The last (or running) apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply: Option<Progress>,
    /// This connection is the module's first on this computer; the app
    /// opens the wizard for it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub first_time: bool,
}

/// The short form the module list carries, so an app can tell whether to
/// bring the wizard up without reading every item.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub checked: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub running: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub applying: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub waiting: bool,
    pub suggestions: usize,
    /// ok, wait, down, off (radio off), unknown.
    pub network: String,
    /// ok, wait, down, off, unknown.
    pub sms: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub first_time: bool,
    /// Show the wizard now (first time here, or suggestions).
    #[serde(default, skip_serializing_if = "is_false")]
    pub attention: bool,
}

/// Boils a report down.
pub fn summarize(r: &Report) -> Summary {
    let mut s = Summary {
        checked: r.checked_at.is_some(),
        running: r.running,
        applying: r.apply.as_ref().is_some_and(|a| a.running),
        waiting: r.waiting,
        suggestions: r.suggestions,
        network: "unknown".into(),
        sms: "unknown".into(),
        first_time: r.first_time,
        attention: false,
    };
    let by_id: BTreeMap<&str, Status> = r.items.iter().map(|it| (it.id.as_str(), it.status)).collect();
    let word = |st: Option<Status>| match st {
        Some(Status::Ok) => Some("ok"),
        Some(Status::Wait) => Some("wait"),
        Some(Status::Info | Status::Failed) => Some("down"),
        _ => None,
    };
    // Network: this computer's interface with an address is what counts;
    // where that cannot be checked, the module's own data connection.
    let (nic, data, radio) = (by_id.get("host_nic").copied(), by_id.get("data").copied(), by_id.get("radio").copied());
    if matches!(radio, Some(Status::Info | Status::Suggest)) {
        s.network = "off".into();
    } else if nic == Some(Status::Ok) {
        s.network = "ok".into();
    } else if data == Some(Status::Wait) {
        s.network = "wait".into();
    } else if nic == Some(Status::Info) {
        s.network = "down".into();
    } else if let Some(w) = word(data) {
        s.network = w.into();
    }
    let sms = by_id.get("sms").copied();
    if sms == Some(Status::Skip) {
        s.sms = "off".into();
    } else if let Some(w) = word(sms) {
        s.sms = w.into();
    }
    s.attention = s.checked && !s.applying && (s.first_time || s.suggestions > 0);
    s
}

/// Gets every new report (e.g. to send a "setup" event and the module list).
pub type Publish = Arc<dyn Fn(&Report) + Send + Sync>;

/// Keeps one module's report: it checks when the module connects, again
/// while checks wait for the network, and on demand; applies fixes and
/// remembers dismissed suggestions. Use it as `Arc<Runner>`.
pub struct Runner {
    pub(super) id: String,
    pub(super) module: Arc<dyn Module>,
    pub(super) opt: Options,
    store: Arc<dyn Store>,
    publish: Publish,
    /// One check (or apply) at a time.
    pub(super) check_lock: Arc<tokio::sync::Mutex<()>>,
    inner: Mutex<Inner>,
    closed: tokio::sync::watch::Sender<bool>,
}

pub(super) struct Inner {
    pub(super) rep: Report,
    pub(super) applying: bool,
    hidden: Dismissals,
    /// Worked out once per connection (`seen_conn`).
    first_time: bool,
    seen_conn: Option<Option<OffsetDateTime>>,
}

impl Runner {
    /// A runner for one module (`id`: the module id); `publish` gets every
    /// new report. Dismissed suggestions are read from `opt.store` (memory
    /// only when `None`).
    pub fn new(id: impl Into<String>, module: Arc<dyn Module>, opt: Options, publish: Option<Publish>) -> Arc<Runner> {
        let id = id.into();
        let store: Arc<dyn Store> = opt.store.clone().unwrap_or_else(|| Arc::new(MemStore::default()));
        let hidden = store.load(&id).unwrap_or_default();
        let rep = Report {
            module: id.clone(),
            host: opt.host.clone(),
            items: vec![],
            suggestions: 0,
            waiting: false,
            running: false,
            checked_at: None,
            apply: None,
            first_time: false,
        };
        Arc::new(Runner {
            id,
            module,
            opt,
            store,
            publish: publish.unwrap_or_else(|| Arc::new(|_: &Report| {})),
            check_lock: Arc::new(tokio::sync::Mutex::new(())),
            inner: Mutex::new(Inner { rep, applying: false, hidden, first_time: false, seen_conn: None }),
            closed: tokio::sync::watch::channel(false).0,
        })
    }

    /// The module id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The latest report.
    pub fn report(&self) -> Report {
        self.lock().rep.clone()
    }

    /// The latest report in short.
    pub fn summary(&self) -> Summary {
        summarize(&self.lock().rep)
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the report and publishes the result.
    pub(super) fn update(&self, f: impl FnOnce(&mut Inner)) -> Report {
        let rep = {
            let mut g = self.lock();
            f(&mut g);
            g.rep.clone()
        };
        (self.publish)(&rep);
        rep
    }

    pub(super) fn is_applying(&self) -> bool {
        self.lock().applying
    }

    /// Runs every check now and returns the new report. While changes are
    /// being applied it returns the current report instead.
    pub async fn check(&self) -> Report {
        if self.is_applying() {
            return self.report();
        }
        let _g = self.check_lock.lock().await;
        self.check_locked().await
    }

    /// [`Runner::check`] with `check_lock` held.
    pub(super) async fn check_locked(&self) -> Report {
        self.update(|i| i.rep.running = true);
        let st = self.module.state();
        let new_conn = st.connected && self.lock().seen_conn != Some(st.connected_at);
        if new_conn {
            let seen = self.store.first_seen(&self.id, OffsetDateTime::now_utc());
            let mut g = self.lock();
            g.seen_conn = Some(st.connected_at);
            g.first_time = matches!(seen, Ok((_, false)));
        }
        let items = check(&*self.module, &self.opt).await;
        self.update(|i| {
            i.rep.items = items;
            i.rep.running = false;
            i.rep.checked_at = Some(OffsetDateTime::now_utc());
            i.rep.first_time = i.first_time;
            apply_hidden(i);
        })
    }

    /// Hides an item for this module on this computer (`hide: false` shows
    /// it again), remembers that in the store and returns the new report.
    /// The report changes even when saving fails.
    pub fn dismiss(&self, item: &str, hide: bool) -> Result<Report, StoreError> {
        let saved = {
            let mut g = self.lock();
            if hide {
                g.hidden.insert(item.to_string(), OffsetDateTime::now_utc());
            } else {
                g.hidden.remove(item);
            }
            g.hidden.clone()
        };
        let res = self.store.save(&self.id, &saved);
        let rep = self.update(apply_hidden);
        res.map(|()| rep)
    }

    /// Checks automatically until [`Runner::close`]: once the module's first
    /// status read is done, when something that matters changes, and every
    /// `recheck_every` while checks wait. Call `changed.notify_one()`
    /// whenever the module's state changes. It never changes anything.
    pub async fn watch(&self, changed: Arc<Notify>) {
        let mut closed = self.closed.subscribe();
        if *closed.borrow_and_update() {
            return;
        }
        let mut last = String::new();
        let mut pending: Option<Instant> = None;
        let mut recheck: Option<Instant> = None;
        let st = self.module.state();
        if st.connected && st.ready {
            last = self.signature(&st);
            pending = Some(Instant::now());
        }
        loop {
            let next = match (pending, recheck) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            tokio::select! {
                _ = closed.changed() => return,
                _ = changed.notified() => {
                    let st = self.module.state();
                    let sig = self.signature(&st);
                    if sig != last {
                        last = sig;
                        if !st.connected {
                            pending = Some(Instant::now()); // shows "not connected"
                        } else if st.ready {
                            pending = Some(Instant::now() + Duration::from_secs(1)); // let a burst settle
                        }
                    }
                }
                _ = sleep_until(next) => {
                    let now = Instant::now();
                    if pending.is_some_and(|p| p <= now) {
                        pending = None;
                        if self.is_applying() {
                            // the apply checks at its end; look again after
                            pending = Some(now + Duration::from_secs(2));
                            continue;
                        }
                        let rep = self.check().await;
                        recheck = None;
                        let st = self.module.state();
                        let since = st.connected_at.map_or(Duration::MAX, |t| {
                            (OffsetDateTime::now_utc() - t).try_into().unwrap_or(Duration::ZERO)
                        });
                        if rep.waiting && st.connected && since < self.opt.give_up {
                            recheck = Some(Instant::now() + self.opt.recheck_every);
                        }
                    } else if recheck.is_some_and(|r| r <= now) {
                        recheck = None;
                        pending = Some(now);
                    }
                }
            }
        }
    }

    /// Stops [`Runner::watch`] and the waits of a running apply.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    pub(super) fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Sleeps, or less when the runner is closed.
    pub(super) async fn sleep(&self, d: Duration) {
        let mut closed = self.closed.subscribe();
        if *closed.borrow_and_update() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = closed.changed() => {}
        }
    }

    /// The part of the state that changes check results.
    fn signature(&self, st: &ModuleState) -> String {
        let prof = self.module.profile().map(|p| p.id.clone()).unwrap_or_default();
        format!(
            "{} {} {:?} {} {:?} {} {:?} {}",
            st.connected,
            st.ready,
            st.connected_at,
            st.sim,
            st.radio,
            st.registered(),
            st.ims.map(|i| i.registered),
            prof
        )
    }
}

/// Marks dismissed items and counts the rest.
fn apply_hidden(i: &mut Inner) {
    let rep = &mut i.rep;
    rep.suggestions = 0;
    rep.waiting = false;
    for it in &mut rep.items {
        if it.status == Status::Suggest {
            it.dismissible = true; // any suggestion can be declined for good
        }
        it.dismissed = it.dismissible && i.hidden.contains_key(&it.id);
        if it.status == Status::Suggest && !it.dismissed {
            rep.suggestions += 1;
        }
        if it.status == Status::Wait {
            rep.waiting = true;
        }
    }
}

async fn sleep_until(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}
