//! Module settings: profile features (list, query, set), radio on/off, APN.
//! Ports of the Go `device/features.go`, `radio.go` and `apn.go`.

use std::time::Duration;

use modemist_at::Response;
use modemist_at::guard::{Finding, Level};
use modemist_baseline::{self as base, PdpContext};
use modemist_profile::{FeatureList, QueryResult, as_int};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};
use crate::manager::{Inner, guard_for};
use crate::types::is_false;

/// AT+CFUN can take several seconds while the module detaches.
const RADIO_TIMEOUT: Duration = Duration::from_secs(15);
/// Set commands wait this long unless the profile says otherwise.
const SET_TIMEOUT: Duration = Duration::from_secs(15);

/// What a feature change did (`POST {m}/features/{name}`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct SetResult {
    pub commands: Vec<String>,
    pub responses: Vec<Response>,
    /// Takes effect after a module reboot.
    #[serde(skip_serializing_if = "is_false")]
    pub reboot: bool,
}

/// The data context's APN and login (`GET {m}/apn`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ApnSettings {
    pub cid: i64,
    /// IP, IPV6, IPV4V6.
    #[serde(rename = "type")]
    pub pdp_type: String,
    pub apn: String,
    /// none, pap, chap, pap_chap; empty = could not be read.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub auth: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub username: String,
    /// Only when the module gives the password back.
    #[serde(skip_serializing_if = "is_false")]
    pub password_set: bool,
    /// Every defined context; IMS / emergency ones are marked and are never
    /// changed here.
    pub contexts: Vec<PdpContext>,
    /// After a change: it takes effect once the module connects again.
    #[serde(skip_serializing_if = "is_false")]
    pub restart_needed: bool,
}

/// What `POST {m}/apn` writes. `auth` "" leaves the login as it is.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApnChange {
    /// Default: the data context.
    pub cid: Option<i64>,
    /// "" lets the network choose.
    pub apn: String,
    /// Default: the context's type, else IPV4V6.
    #[serde(rename = "type")]
    pub pdp_type: String,
    /// none, pap, chap, pap_chap.
    pub auth: String,
    pub username: String,
    pub password: String,
}

fn pdp_number(t: &str) -> Option<i64> {
    match t {
        "IP" => Some(1),
        "IPV6" => Some(2),
        "IPV4V6" => Some(3),
        _ => None,
    }
}

/// `^([A-Za-z0-9][A-Za-z0-9.-]{0,62})?$`
pub(crate) fn apn_name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    b.is_empty()
        || (b.len() <= 63
            && b[0].is_ascii_alphanumeric()
            && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'.' || *c == b'-'))
}

/// Up to 64 printable ASCII characters without `"`, `\` and `;`.
pub(crate) fn login_text_ok(s: &str) -> bool {
    s.len() <= 64 && s.bytes().all(|c| (0x20..=0x7e).contains(&c) && !matches!(c, b'"' | b'\\' | b';'))
}

/// Hides a password in a message.
pub(crate) fn redact(msg: &str, secret: &str) -> String {
    if secret.is_empty() { msg.to_string() } else { msg.replace(secret, "***") }
}

/// The checks of an APN change that need no module: the normalized change
/// and the login protocol (None = leave the login).
pub(crate) fn check_apn_change(mut ch: ApnChange) -> Result<(ApnChange, Option<i64>)> {
    ch.pdp_type = ch.pdp_type.trim().to_uppercase();
    ch.apn = ch.apn.trim().to_string();
    if !apn_name_ok(&ch.apn) {
        return Err(Error::BadRequest("the APN may hold letters, digits, dots and dashes only (up to 63)".into()));
    }
    if !ch.pdp_type.is_empty() && pdp_number(&ch.pdp_type).is_none() {
        return Err(Error::BadRequest("type must be IP, IPV6 or IPV4V6".into()));
    }
    if !login_text_ok(&ch.username) || !login_text_ok(&ch.password) {
        return Err(Error::BadRequest(r#"username and password: up to 64 printable ASCII characters, without " \ ;"#.into()));
    }
    let mut prot = None;
    if !ch.auth.is_empty() {
        let n = base::auth_number(&ch.auth)
            .ok_or_else(|| Error::BadRequest("auth must be none, pap, chap or pap_chap".into()))?;
        prot = Some(n);
        if n == 0 {
            ch.username.clear();
            ch.password.clear();
        }
    }
    if let Some(cid) = ch.cid
        && !(1..=24).contains(&cid)
    {
        return Err(Error::BadRequest("cid must be 1-24".into()));
    }
    if base::is_ims_apn(&ch.apn) {
        return Err(Error::BadRequest("that is an IMS / emergency APN, not one for data".into()));
    }
    Ok((ch, prot))
}

impl Inner {
    // ------------------------------------------------------------------ features

    /// What the module's profile offers (`{"features": []}` without one).
    pub(crate) fn features(&self) -> FeatureList {
        self.profile().map(|p| p.feature_list()).unwrap_or_default()
    }

    /// Runs a feature's query commands and returns parsed records.
    pub(crate) async fn query_feature(&self, name: &str) -> Result<QueryResult> {
        let (p, s) = self.current();
        let s = s.ok_or(Error::NotConnected)?;
        let p = p.ok_or_else(no_profile)?;
        if name.starts_with("setup.") {
            return Err(Error::NotFound(format!("feature not available: {name}")));
        }
        Ok(p.query(&*s, name).await?)
    }

    /// Changes a setting through the profile. Risky changes need `force`;
    /// blocked commands are never sent.
    pub(crate) async fn set_feature(
        &self,
        name: &str,
        variant: &str,
        params: &Map<String, Value>,
        force: bool,
    ) -> std::result::Result<SetResult, (SetResult, Error)> {
        let fail = |e: Error| (SetResult::default(), e);
        let (p, s) = self.current();
        let s = s.ok_or_else(|| fail(Error::NotConnected))?;
        let p = p.ok_or_else(|| fail(no_profile()))?;
        if name.starts_with("setup.") || !p.features.contains_key(name) {
            return Err(fail(Error::NotFound(format!("feature not available: {name}"))));
        }
        // Inside the module, a profile may restart Linux instead of sending
        // the AT reset (the QDC507's modem hangs on AT+CFUN=1,1 while its
        // voice kernel modules are loaded).
        if name == "reboot"
            && self.set.place == crate::types::Place::Module
            && let Some(cmd) = p.install.as_ref().map(|i| i.reboot.clone()).filter(|c| !c.is_empty())
        {
            return self.reboot_linux(&cmd).map_err(fail);
        }
        let plan = p.plan_set(name, variant, params).map_err(|e| fail(e.into()))?;
        let mut res = SetResult { commands: plan.commands.clone(), responses: vec![], reboot: false };
        let worst = plan.risk;
        if worst.level == Level::Block || (worst.level >= Level::Warn && !force) {
            return Err((res, Error::Guard(worst)));
        }
        res.reboot = plan.reboot;
        let timeout = plan.timeout.unwrap_or(SET_TIMEOUT);
        // A SIM slot switch may end in another card even when the answer
        // times out; the polls after it read the ICCID.
        self.watch_sim();
        for c in &plan.commands {
            match s.exec(c, timeout).await {
                Err(modemist_at::Error::Timeout) if plan.may_not_answer => {
                    // e.g. AT+CFUN=15 resets before answering
                    let mut r = Response::new(c);
                    r.elapsed = timeout;
                    res.responses.push(r);
                }
                Err(e) => return Err((res, e.into())),
                Ok(r) => {
                    let ok = r.ok();
                    let fin = r.fin.clone();
                    res.responses.push(r);
                    if !ok {
                        return Err((res, Error::Module(format!("{c}: {fin}"))));
                    }
                }
            }
        }
        self.refresh();
        Ok(res)
    }

    /// Runs the profile's restart command in the module a second from now
    /// (the answer goes out first), detached from this program.
    fn reboot_linux(&self, cmd: &str) -> Result<SetResult> {
        self.log(format!("reboot: {cmd}"));
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("(sleep 1; {cmd}) </dev/null >/dev/null 2>&1 &"))
            .status()
            .map_err(|e| Error::Module(format!("reboot: {e}")))?;
        let mut r = Response::new(cmd);
        r.fin = "OK".into();
        Ok(SetResult { commands: vec![cmd.to_string()], responses: vec![r], reboot: false })
    }

    // ------------------------------------------------------------------ radio

    /// Turns the radio on (AT+CFUN=1) or off (AT+CFUN=4, airplane mode: the
    /// SIM, stored messages and AT keep working). Turning it off is
    /// remembered as the user's choice. Returns +CFUN read back.
    pub(crate) async fn set_radio(&self, on: bool) -> Result<i64> {
        let s = self.session()?;
        let cmd = if on { "AT+CFUN=1" } else { "AT+CFUN=4" };
        let r = s.exec(cmd, RADIO_TIMEOUT).await?;
        if !r.ok() {
            return Err(Error::Module(format!("{cmd}: {}", r.fin)));
        }
        let mut n = if on { 1 } else { 4 };
        if let Some(r) = self.exec_ok(&s, "AT+CFUN?").await
            && let Ok(v) = base::parse_cfun(&r.lines)
        {
            n = v;
        }
        self.set_state(|st| {
            st.radio = Some(n);
            st.radio_off_by_user = !on;
        });
        self.refresh();
        Ok(n)
    }

    // ------------------------------------------------------------------ APN

    /// Reads the data context and its login. The login comes from the
    /// profile's `apn_auth` feature when it has a query, else AT+CGAUTH?.
    pub(crate) async fn apn(&self) -> Result<ApnSettings> {
        let s = self.session()?;
        let r = s.exec("AT+CGDCONT?", RADIO_TIMEOUT).await?;
        if !r.ok() {
            return Err(Error::Module(format!("AT+CGDCONT?: {}", r.fin)));
        }
        let mut contexts = base::parse_cgdcont(&r.lines);
        if let Some(r) = self.exec_ok(&s, "AT+CGACT?").await {
            let act = base::parse_cgact(&r.lines);
            for c in &mut contexts {
                c.active = act.get(&c.cid).copied().unwrap_or(false);
            }
        }
        let mut out = ApnSettings { cid: 1, pdp_type: "IPV4V6".into(), ..ApnSettings::default() };
        if let Some(c) = base::data_context(&contexts) {
            out.cid = c.cid;
            out.pdp_type = c.pdp_type.clone();
            out.apn = c.apn.clone();
        }
        out.contexts = contexts;
        if let Some(a) = self.read_auth(out.cid).await {
            out.auth = base::auth_name(a.protocol).unwrap_or_default().to_string();
            out.username = a.username;
            out.password_set = !a.password.is_empty();
        }
        Ok(out)
    }

    /// One context's login.
    async fn read_auth(&self, cid: i64) -> Option<base::Auth> {
        let (p, s) = self.current();
        if let Some(p) = &p
            && p.features.get("apn_auth").is_some_and(|f| !f.query.is_empty())
        {
            let s = s?;
            let res = p.query(&*s, "apn_auth").await.ok()?;
            let rec = res.records.iter().find(|r| r.get("cid").and_then(as_int) == Some(cid))?;
            let text = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            return Some(base::Auth {
                cid,
                protocol: rec.get("auth").and_then(as_int).unwrap_or(0),
                username: text("username"),
                password: text("password"),
            });
        }
        let s = s?;
        let r = self.exec_ok(&s, "AT+CGAUTH?").await?;
        // No line for the context: no login set.
        Some(base::parse_cgauth(&r.lines).remove(&cid).unwrap_or(base::Auth { cid, ..base::Auth::default() }))
    }

    /// Writes the APN (standard AT+CGDCONT) and, when `auth` is given, the
    /// login: the profile's `apn_auth` feature (e.g. Quectel AT+QICSGP),
    /// else the standard AT+CGAUTH. IMS and emergency contexts are refused.
    /// The password never appears in errors.
    pub(crate) async fn set_apn(&self, ch: ApnChange) -> Result<ApnSettings> {
        let (p, s) = self.current();
        let s = s.ok_or(Error::NotConnected)?;
        let (ch, prot) = check_apn_change(ch)?;
        let cur = self.apn().await?;
        let (cid, mut typ) = match ch.cid {
            Some(cid) => (cid, cur.contexts.iter().find(|c| c.cid == cid).map(|c| c.pdp_type.clone()).unwrap_or_default()),
            None => (cur.cid, cur.pdp_type.clone()),
        };
        if let Some(c) = cur.contexts.iter().find(|c| c.cid == cid && c.ims) {
            return Err(Error::BadRequest(format!(
                "context {cid} carries IMS / emergency calls ({}); it is not changed here",
                c.apn
            )));
        }
        if !ch.pdp_type.is_empty() {
            typ = ch.pdp_type.clone();
        }
        if pdp_number(&typ).is_none() {
            typ = "IPV4V6".into();
        }
        let mut cmds = vec![format!(r#"AT+CGDCONT={cid},"{typ}","{}""#, ch.apn)];
        let mut secret = "";
        if let Some(prot) = prot {
            secret = &ch.password;
            let profile_login = p.as_ref().filter(|p| p.features.get("apn_auth").is_some_and(|f| f.set.contains_key("default")));
            if let Some(p) = profile_login {
                let params = json!({
                    "cid": cid, "pdp": pdp_number(&typ), "apn": ch.apn,
                    "username": ch.username, "password": ch.password, "auth": prot,
                });
                let built = p
                    .build_set("apn_auth", "default", params.as_object().expect("object"))
                    .map_err(|e| Error::BadRequest(redact(&e.to_string(), secret)))?;
                cmds.extend(built);
            } else if prot == 0 {
                cmds.push(format!("AT+CGAUTH={cid},0"));
            } else {
                cmds.push(format!(r#"AT+CGAUTH={cid},{prot},"{}","{}""#, ch.username, ch.password));
            }
        }
        for c in &cmds {
            let f: Finding = guard_for(p.as_deref(), c);
            if f.level >= Level::Warn {
                return Err(Error::BadRequest(format!("refused by the safety rules: {}", f.reason)));
            }
        }
        for c in &cmds {
            match s.exec(c, RADIO_TIMEOUT).await {
                Err(modemist_at::Error::Timeout) => return Err(Error::Timeout),
                Err(e) => return Err(Error::Module(redact(&format!("{c}: {e}"), secret))),
                Ok(r) if !r.ok() => return Err(Error::Module(redact(&format!("{c}: {}", r.fin), secret))),
                Ok(_) => {}
            }
        }
        self.refresh();
        let mut out = self.apn().await?;
        out.restart_needed = true;
        Ok(out)
    }
}

fn no_profile() -> Error {
    Error::NotFound("no profile for this module (only standard commands are available)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(apn: &str) -> ApnChange {
        ApnChange { apn: apn.into(), ..ApnChange::default() }
    }

    #[test]
    fn apn_checks() {
        let (ch, prot) = check_apn_change(ApnChange {
            apn: " cmiot ".into(),
            pdp_type: "ip".into(),
            auth: "pap".into(),
            username: "user".into(),
            password: "p@ss w0rd".into(),
            ..ApnChange::default()
        })
        .unwrap();
        assert_eq!((ch.apn.as_str(), ch.pdp_type.as_str(), prot), ("cmiot", "IP", Some(1)));
        let (ch, prot) =
            check_apn_change(ApnChange { auth: "none".into(), username: "u".into(), ..change("") }).unwrap();
        assert_eq!((ch.username.as_str(), prot), ("", Some(0)));
        assert_eq!(check_apn_change(change("x")).unwrap().1, None);
        for bad in [
            change(r#"cm"iot"#),
            change("bad apn!"),
            change("ims"),
            change("ims.example"),
            change(&"a".repeat(64)),
            ApnChange { auth: "pap".into(), password: r#"a"b"#.into(), ..change("cmiot") },
            ApnChange { auth: "pap".into(), username: "a;b".into(), ..change("cmiot") },
            ApnChange { auth: "kerberos".into(), ..change("cmiot") },
            ApnChange { pdp_type: "PPP".into(), ..change("cmiot") },
            ApnChange { cid: Some(0), ..change("cmiot") },
            ApnChange { cid: Some(25), ..change("cmiot") },
        ] {
            let what = format!("{bad:?}");
            assert!(matches!(check_apn_change(bad), Err(Error::BadRequest(_))), "{what}");
        }
        assert!(apn_name_ok("") && apn_name_ok("corp.example-1") && !apn_name_ok("-x"));
        assert!(login_text_ok(&"x".repeat(64)) && !login_text_ok(&"x".repeat(65)) && !login_text_ok("tab\t"));
    }

    #[test]
    fn redacts() {
        assert!(!redact(r#"AT+CGAUTH=1,1,"u","hunter2": ERROR"#, "hunter2").contains("hunter2"));
        assert_eq!(redact("no secret", ""), "no secret");
    }
}
