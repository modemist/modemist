//! Applying the chosen suggestions: fresh check, confirmations and inputs,
//! the fixes, one restart at the end, check again.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Map;
use time::OffsetDateTime;
use tokio::time::Instant;

use super::{Fix, Input, Item, ModuleState, Report, Runner, Status};

/// What an apply did (or is doing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub running: bool,
    /// The items asked for.
    pub items: Vec<String>,
    pub steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "time::serde::rfc3339::option")]
    pub done_at: Option<OffsetDateTime>,
}

/// One line of progress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub item: String,
    pub title: String,
    /// running, done, skipped, failed.
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

impl Step {
    fn new(item: &str, title: &str, status: &str, detail: impl Into<String>) -> Step {
        Step { item: item.into(), title: title.into(), status: status.into(), detail: detail.into() }
    }
}

/// A risky fix the user has to confirm (apply again with force).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirm {
    pub item: String,
    pub level: String,
    pub reason: String,
}

/// A chosen fix needs a value the user did not give (or gave in a form that
/// is not accepted).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsInput {
    pub item: String,
    pub input: Input,
    pub why: String,
}

/// Why [`Runner::apply`] did not start; nothing was sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyError {
    /// Already applying changes to this module.
    Applying,
    /// None of the items has a suggested change.
    NothingToFix,
    /// The module is not connected.
    NotConnected,
    /// Some fixes are risky and force was not given.
    NeedsConfirm(Vec<Confirm>),
    /// A chosen fix needs a value.
    NeedsInput(Box<NeedsInput>),
}

impl ApplyError {
    /// The HTTP status `POST {m}/setup/apply` answers with.
    pub fn status(&self) -> u16 {
        match self {
            ApplyError::NeedsInput(_) => 422,
            ApplyError::NeedsConfirm(_) | ApplyError::Applying => 409,
            ApplyError::NotConnected => 503,
            ApplyError::NothingToFix => 400,
        }
    }
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Applying => f.write_str("already applying changes to this module"),
            ApplyError::NothingToFix => f.write_str("none of these items has a suggested change"),
            ApplyError::NotConnected => f.write_str("module not connected"),
            ApplyError::NeedsConfirm(items) => {
                let parts: Vec<String> = items.iter().map(|c| format!("{}: {}", c.item, c.reason)).collect();
                write!(f, "needs confirmation: {}", parts.join("; "))
            }
            ApplyError::NeedsInput(n) => write!(f, "{}: {} {}", n.item, n.input.label, n.why),
        }
    }
}

impl std::error::Error for ApplyError {}

/// The body of `POST {m}/setup/apply`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApplyRequest {
    pub items: Vec<String>,
    pub inputs: BTreeMap<String, String>,
    pub force: bool,
}

/// The answer of `POST {m}/setup/apply`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ApplyResponse {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirm: Vec<Confirm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<NeedsInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<Report>,
}

/// The body of `POST {m}/setup/dismiss`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissRequest {
    #[serde(default)]
    pub item: String,
    /// Default true.
    #[serde(default)]
    pub hide: Option<bool>,
}

/// The fix with `{name}` replaced by checked user values.
fn with_inputs(item: &str, f: &Fix, inputs: &BTreeMap<String, String>) -> Result<Fix, ApplyError> {
    let mut out = f.clone();
    for input in &f.inputs {
        let v = inputs.get(&input.name).map_or("", |s| s.trim());
        let why = if v.is_empty() {
            Some("is needed".to_string())
        } else if !regex_lite::Regex::new(&input.pattern).is_ok_and(|re| re.is_match(v)) {
            Some(format!("is not accepted: {v}"))
        } else {
            None
        };
        if let Some(why) = why {
            return Err(ApplyError::NeedsInput(Box::new(NeedsInput { item: item.into(), input: input.clone(), why })));
        }
        let key = format!("{{{}}}", input.name);
        for c in &mut out.commands {
            *c = c.replace(&key, v);
        }
    }
    Ok(out)
}

/// Clears the runner's `applying` flag unless the apply got going.
struct ApplyingFlag<'a> {
    runner: &'a Runner,
    armed: bool,
}

impl Drop for ApplyingFlag<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.runner.lock().applying = false;
        }
    }
}

/// Whether connection `now` started after `before`.
fn newer(now: Option<OffsetDateTime>, before: Option<OffsetDateTime>) -> bool {
    match (now, before) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

impl Runner {
    /// Checks again, then (in the background) applies the fixes of the
    /// chosen items that are still needed, restarts the module once if any
    /// of them needs it, waits for it to come back and checks again. Values
    /// that are already right are never written. Risky fixes need `force`;
    /// fixes with inputs need their values. Progress is in
    /// [`Report::apply`] (and published). Needs a tokio runtime.
    pub async fn apply(
        self: &Arc<Self>,
        items: &[String],
        inputs: &BTreeMap<String, String>,
        force: bool,
    ) -> Result<(), ApplyError> {
        {
            let mut g = self.lock();
            if g.applying {
                return Err(ApplyError::Applying);
            }
            g.applying = true;
        }
        let mut flag = ApplyingFlag { runner: self, armed: true };
        if !self.module.state().connected {
            return Err(ApplyError::NotConnected);
        }
        let guard = self.check_lock.clone().lock_owned().await;
        let rep = self.check_locked().await; // fresh values: what is already right is not written
        let mut chosen = vec![];
        let mut confirm = vec![];
        let mut reboot = false;
        for it in rep.items {
            if !items.contains(&it.id) || it.status != Status::Suggest {
                continue;
            }
            let Some(fix) = &it.fix else { continue };
            let fix = with_inputs(&it.id, fix, inputs)?;
            if !fix.level.is_empty() {
                confirm.push(Confirm { item: it.id.clone(), level: fix.level.clone(), reason: fix.reason.clone() });
            }
            reboot |= fix.reboot;
            chosen.push(Item { fix: Some(fix), ..it });
        }
        if reboot && !self.opt.pinned.is_empty() {
            confirm.push(Confirm {
                item: "restart".into(),
                level: "warning".into(),
                reason: format!(
                    "Modemist was started with {}; the module may not match it after the restart",
                    self.opt.pinned
                ),
            });
        }
        if chosen.is_empty() {
            return Err(ApplyError::NothingToFix);
        }
        if !confirm.is_empty() && !force {
            return Err(ApplyError::NeedsConfirm(confirm));
        }
        let items = items.to_vec();
        self.update(|i| {
            i.rep.apply = Some(Progress {
                running: true,
                items,
                steps: vec![],
                error: String::new(),
                started_at: OffsetDateTime::now_utc(),
                done_at: None,
            })
        });
        flag.armed = false;
        let me = self.clone();
        tokio::spawn(async move {
            let _g = guard;
            me.run(chosen).await;
        });
        Ok(())
    }

    /// `POST {m}/setup/apply` once the body is decoded: the status code
    /// (202, 400, 409, 422, 503) and the answer, as the Go backend gave them.
    pub async fn handle_apply(self: &Arc<Self>, req: &ApplyRequest) -> (u16, ApplyResponse) {
        if req.items.is_empty() {
            return (400, ApplyResponse { error: "items is empty".into(), ..Default::default() });
        }
        match self.apply(&req.items, &req.inputs, req.force).await {
            Ok(()) => (202, ApplyResponse { report: Some(self.report()), ..Default::default() }),
            Err(e) => {
                let mut r = ApplyResponse { error: e.to_string(), ..Default::default() };
                match &e {
                    ApplyError::NeedsConfirm(c) => r.confirm = c.clone(),
                    ApplyError::NeedsInput(n) => r.input = Some((**n).clone()),
                    _ => {}
                }
                (e.status(), r)
            }
        }
    }

    /// `POST {m}/setup/dismiss` once the body is decoded: the new report
    /// (200), or a status (400, 500) and the error text.
    pub fn handle_dismiss(&self, req: &DismissRequest) -> Result<Report, (u16, String)> {
        if req.item.is_empty() || req.item.len() > 64 {
            return Err((400, "item is required".into()));
        }
        self.dismiss(&req.item, req.hide.unwrap_or(true)).map_err(|e| (500, e.to_string()))
    }

    /// Adds a progress line, or replaces the last one.
    fn step(&self, s: Step, replace_last: bool) {
        self.update(|i| {
            let Some(a) = &mut i.rep.apply else { return };
            match a.steps.last_mut() {
                Some(last) if replace_last => *last = s,
                _ => a.steps.push(s),
            }
        });
    }

    fn finish(&self, error: String) {
        self.update(|i| {
            i.applying = false;
            if let Some(a) = &mut i.rep.apply {
                a.running = false;
                a.error = error;
                a.done_at = Some(OffsetDateTime::now_utc());
            }
        });
    }

    /// Sends the fixes, restarts once and checks again. `check_lock` is held.
    async fn run(&self, chosen: Vec<Item>) {
        let (mut reboot, mut failed) = (false, vec![]);
        for it in &chosen {
            let Some(fix) = &it.fix else { continue };
            let mut st = Step::new(&it.id, &it.title, "running", fix.commands.join(" ; "));
            self.step(st.clone(), false);
            let res = if fix.feature.is_empty() {
                self.send_commands(&fix.commands).await
            } else {
                self.module.set_feature(&fix.feature, &fix.variant, &fix.params).await
            };
            match res {
                Err(e) => {
                    (st.status, st.detail) = ("failed".into(), e);
                    failed.push(it.title.clone());
                }
                Ok(()) => {
                    st.status = "done".into();
                    reboot |= fix.reboot;
                }
            }
            self.step(st, true);
        }
        let mut error = if failed.is_empty() { String::new() } else { format!("failed: {}", failed.join(", ")) };
        let add = |error: &mut String, e: &str| {
            if !error.is_empty() {
                error.push_str("; ");
            }
            error.push_str(e);
        };
        if reboot {
            if let Err(e) = self.restart().await {
                add(&mut error, &e);
                self.finish(error);
                return;
            }
        } else {
            self.module.refresh().await;
        }
        if self.is_closed() {
            add(&mut error, "stopped");
            self.finish(error);
            return;
        }
        self.step(Step::new("", "Check again", "running", ""), false);
        self.check_locked().await;
        self.step(Step::new("", "Check again", "done", ""), true);
        self.finish(error);
    }

    /// Sends standard commands as they are (never a blocked one).
    async fn send_commands(&self, commands: &[String]) -> Result<(), String> {
        let prof = self.module.profile();
        let rules = prof.as_deref().map_or(&[][..], |p| p.guard_rules());
        for c in commands {
            let g = modemist_at::guard::check_with(c, rules);
            if g.level == modemist_at::guard::Level::Block {
                return Err(format!("{c}: blocked: {}", g.reason));
            }
            match self.module.exec(c, Duration::from_secs(15), true).await {
                Err(e) => return Err(e.to_string()),
                Ok(r) if !r.ok() => return Err(format!("{c}: {}", r.fin)),
                Ok(_) => {}
            }
        }
        Ok(())
    }

    /// Sends the profile's restart command and waits for the module to leave
    /// and come back (the app gives the same [`Module`](super::Module) back
    /// to this runner, by IMEI), or, on a port that stays open, to answer
    /// again.
    async fn restart(&self) -> Result<(), String> {
        let mut st = Step::new("", "Restart the module", "running", "");
        self.step(st.clone(), false);
        if !self.module.profile().is_some_and(|p| p.features.contains_key("reboot")) {
            (st.status, st.detail) = (
                "failed".into(),
                "the module profile has no restart command; unplug the module and plug it in again".into(),
            );
            self.step(st, true);
            return Err("restart needed".into());
        }
        let before = self.module.state().connected_at;
        let sent = Instant::now();
        if let Err(e) = self.module.set_feature("reboot", "", &Map::new()).await {
            // The module may reset before its OK gets out.
            st.detail = format!("no answer to the restart command ({e}); waiting anyway");
        }
        st.detail = format!("{} waiting for the module to come back", st.detail).trim().to_string();
        self.step(st.clone(), true);

        let t = self.opt.restart;
        let gone = |s: &ModuleState| !s.connected || newer(s.connected_at, before);
        let mut dropped = false;
        while sent.elapsed() < t.drop_wait && !self.is_closed() {
            if gone(&self.module.state()) {
                dropped = true;
                break;
            }
            self.sleep(Duration::from_millis(100)).await;
        }
        if !dropped {
            // A serial port may stay open through a restart: wait until the
            // module answers again.
            self.sleep(t.settle_wait).await;
            while sent.elapsed() < t.back_wait && !self.is_closed() {
                if self.module.exec("AT", Duration::from_secs(2), false).await.is_ok_and(|r| r.ok()) {
                    (st.status, st.detail) = ("done".into(), "the module answers again".into());
                    self.step(st, true);
                    self.sleep(t.after_answer).await; // let its status settle
                    return Ok(());
                }
                self.sleep(Duration::from_millis(500)).await;
            }
            (st.status, st.detail) = ("failed".into(), "the module did not answer after the restart".into());
            self.step(st, true);
            return Err("module did not come back".into());
        }
        while sent.elapsed() < t.back_wait && !self.is_closed() {
            let s = self.module.state();
            if s.connected && s.ready && newer(s.connected_at, before) {
                (st.status, st.detail) = ("done".into(), format!("back after {} s", sent.elapsed().as_secs()));
                self.step(st, true);
                return Ok(());
            }
            self.sleep(Duration::from_millis(200)).await;
        }
        (st.status, st.detail) = (
            "failed".into(),
            format!("not back after {} s; check the cable, or unplug and plug it in again", t.back_wait.as_secs()),
        );
        self.step(st, true);
        Err("module did not come back".into())
    }
}
