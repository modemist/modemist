//! Call audio templates (the Go `voice` package): how far a module is in
//! handing out the call sound. A module profile names its template in
//! `voice.audio` and gives the template's settings in the same section.
//!
//! A template answers: how far the module is (status, read only), what to
//! send after every connect (prepare: volatile settings that need nobody's
//! OK) and the one-time changes the user approves (setup, done by the app
//! through [`Instance::audio_setup`](crate::Instance::audio_setup); not an
//! HTTP route of the capability).

use std::time::Duration;

use modemist_at::{Exec, Response};
use modemist_profile::Voice;
use serde::Serialize;
use serde_json::Value;

use crate::error::Error;
use crate::manager::{Inner, lock};
use crate::types::{EventKind, is_false};

pub const NOT_DESCRIBED: &str = "not_described";
pub const UNSUPPORTED: &str = "unsupported";
pub const NOT_BUILT: &str = "not_built";
pub const NEEDS_SETUP: &str = "needs_setup";
pub const MODULE_READY: &str = "module_ready";
pub const ERROR: &str = "error";

/// How far a module's call audio is (`GET {m}/calls/audio`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AudioStatus {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub template: String,
    /// not_described, unsupported, not_built, needs_setup, module_ready, error.
    pub state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// With needs_setup.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
}

impl AudioStatus {
    fn new(state: &str, reason: impl Into<String>) -> AudioStatus {
        AudioStatus { state: state.into(), reason: reason.into(), ..AudioStatus::default() }
    }
}

/// A one-time change the user approves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    pub id: String,
    pub title: String,
    pub commands: Vec<String>,
    /// Takes effect after the module restarts.
    #[serde(skip_serializing_if = "is_false")]
    pub restart: bool,
    /// The user must confirm it explicitly.
    #[serde(skip_serializing_if = "is_false")]
    pub risky: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// Why an audio setup was not done.
#[derive(Clone, Debug)]
pub enum SetupError {
    /// The request does not match an offered step (400).
    Step(String),
    /// Risky steps were asked for without `confirm` (409).
    Confirm(Vec<Step>),
    /// Not connected, the module refused, … (status of the error).
    Other(Error),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::Step(s) => f.write_str(s),
            SetupError::Confirm(steps) => {
                write!(f, "needs confirmation: {}", steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", "))
            }
            SetupError::Other(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SetupError {}

enum Template {
    None,
    UacAt,
    NotBuilt(&'static str),
}

fn template(v: &Voice) -> Option<Template> {
    Some(match v.audio.as_str() {
        "none" => Template::None,
        "uac_at" => Template::UacAt,
        "pcm_serial_at" => Template::NotBuilt("pcm_serial_at"),
        "root_uac_route" => Template::NotBuilt("root_uac_route"),
        "root_program" => Template::NotBuilt("root_program"),
        _ => return None,
    })
}

// ------------------------------------------------------------------ uac_at

/// uac_at: the vendor's AT commands put the call sound on a USB sound card
/// (e.g. RM500Q: the usbcfg USB-audio switch once, AT+QPCMV=1,2 after every
/// boot). Settings: `usb_config` (the read command), `usb_audio_field`
/// (1-based switch after VID and PID), `each_boot` (commands sent after
/// every connect), `check` (`{command, want}` read back).
struct Uac {
    usb_config: String,
    field: usize,
    each_boot: Vec<String>,
    check: Option<(String, String)>,
}

fn at_command(c: &str) -> bool {
    let u = c.to_uppercase();
    u.starts_with("AT") && u.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b"+&$#^%*=?\",._:-".contains(&b))
}

fn parse_uac(v: &Voice) -> Result<Uac, String> {
    for k in v.params.keys() {
        if !matches!(k.as_str(), "usb_config" | "usb_audio_field" | "each_boot" | "check") {
            return Err(format!("unknown setting {k:?}"));
        }
    }
    let usb_config = match v.params.get("usb_config") {
        Some(Value::String(s)) if at_command(s) => s.clone(),
        _ => return Err("usb_config must be the AT command that reads the USB composition".into()),
    };
    let field = match v.params.get("usb_audio_field").and_then(Value::as_i64) {
        Some(n) if (1..=16).contains(&n) => n as usize,
        _ => return Err("usb_audio_field must be 1-16".into()),
    };
    let mut each_boot = Vec::new();
    if let Some(raw) = v.params.get("each_boot") {
        let Value::Array(list) = raw else { return Err("each_boot must be a list of AT commands".into()) };
        for x in list {
            match x {
                Value::String(c) if at_command(c) => each_boot.push(c.clone()),
                other => return Err(format!("each_boot: {other} is not an AT command")),
            }
        }
    }
    let mut check = None;
    if let Some(raw) = v.params.get("check") {
        let bad = || "check must be {command: <AT read command>, want: <text in the answer>}".to_string();
        let Value::Object(m) = raw else { return Err(bad()) };
        match (m.get("command"), m.get("want")) {
            (Some(Value::String(c)), Some(Value::String(w))) if m.len() == 2 && at_command(c) && !w.is_empty() => {
                check = Some((c.clone(), w.clone()));
            }
            _ => return Err(bad()),
        }
    }
    Ok(Uac { usb_config, field, each_boot, check })
}

fn check_params(t: &Template, v: &Voice) -> Result<(), String> {
    match t {
        Template::None => match v.params.keys().next() {
            Some(k) => Err(format!("unknown setting {k:?}")),
            None => Ok(()),
        },
        Template::UacAt => parse_uac(v).map(|_| ()),
        Template::NotBuilt(_) => Ok(()), // checked when the template is written
    }
}

fn hex_id(s: &str) -> bool {
    let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) else { return false };
    (1..=4).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The answer to the usb_config command: `<prefix>: "<name>",<VID>,<PID>,<0|1>,...`.
pub(crate) struct Composition {
    pub(crate) vid: String,
    pub(crate) pid: String,
    pub(crate) switches: Vec<String>,
}

pub(crate) async fn read_composition<E: Exec>(m: &E, cmd: &str) -> Result<Composition, String> {
    let r = m.exec(cmd, Duration::from_secs(5)).await.map_err(|e| e.to_string())?;
    if !r.ok() {
        return Err(format!("{cmd}: {}", r.fin));
    }
    for l in &r.lines {
        let Some(i) = l.find(':') else { continue };
        let parts: Vec<&str> = l[i + 1..].split(',').map(str::trim).collect();
        if parts.len() < 4 || !parts[0].starts_with('"') || !hex_id(parts[1]) || !hex_id(parts[2]) {
            continue;
        }
        let switches: Vec<String> = parts[3..].iter().map(|s| s.to_string()).collect();
        if switches.iter().any(|s| s != "0" && s != "1") {
            return Err(format!("unexpected USB composition {l:?}"));
        }
        return Ok(Composition { vid: parts[1].into(), pid: parts[2].into(), switches });
    }
    Err(format!("{cmd}: no USB composition in the answer"))
}

async fn uac_status<E: Exec>(m: &E, v: &Voice, send: bool) -> AudioStatus {
    let p = match parse_uac(v) {
        Ok(p) => p,
        Err(e) => return AudioStatus::new(ERROR, e),
    };
    let c = match read_composition(m, &p.usb_config).await {
        Ok(c) => c,
        Err(e) => return AudioStatus::new(ERROR, e),
    };
    if p.field > c.switches.len() {
        return AudioStatus::new(
            ERROR,
            format!("the USB composition has {} switches, the profile names switch {}", c.switches.len(), p.field),
        );
    }
    if c.switches[p.field - 1] != "1" {
        let mut next = c.switches.clone();
        next[p.field - 1] = "1".into();
        let cmd = format!("{},{},{},{}", p.usb_config, c.vid, c.pid, next.join(","));
        return AudioStatus {
            state: NEEDS_SETUP.into(),
            reason: "the module's USB sound card is off".into(),
            steps: vec![Step {
                id: "usb_audio".into(),
                title: "Turn on the module's USB sound card".into(),
                commands: vec![cmd],
                restart: true,
                risky: true,
                why: "rewrites the module's USB composition (only the sound-card switch changes); a wrong composition can hide the module from this computer".into(),
            }],
            ..AudioStatus::default()
        };
    }
    if send {
        for cmd in &p.each_boot {
            match m.exec(cmd, Duration::from_secs(5)).await {
                Err(e) => return AudioStatus::new(ERROR, format!("{cmd}: {e}")),
                Ok(r) if !r.ok() => return AudioStatus::new(ERROR, format!("{cmd}: {}", r.fin)),
                Ok(_) => {}
            }
        }
    }
    if let Some((cmd, want)) = &p.check {
        let ok = match m.exec(cmd, Duration::from_secs(5)).await {
            Ok(r) => r.ok() && r.text().replace(' ', "").contains(&want.replace(' ', "")),
            Err(_) => false,
        };
        if !ok {
            let mut why = "the module's call sound is not switched to USB yet".to_string();
            if !send {
                why.push_str(" (it is sent after every connect)");
            }
            return AudioStatus::new(ERROR, why);
        }
    }
    AudioStatus::new(MODULE_READY, ON_CARD)
}

/// uac_at's module_ready reason; [`Inner::note_card`] says who carries it.
const ON_CARD: &str = "the module hands the call sound to its USB sound card";

/// Whether a template, once module_ready, has the call sound on the
/// module's USB sound card (opened on this computer).
pub(crate) fn on_usb_card(template: &str) -> bool {
    matches!(template, "uac_at" | "root_uac_route")
}

/// The status without asking the module, when the template needs nothing
/// from it (`None` for templates that read the module).
pub(crate) fn static_status(v: Option<&Voice>) -> Option<AudioStatus> {
    run_static(v)
}

fn run_static(v: Option<&Voice>) -> Option<AudioStatus> {
    let Some(v) = v else {
        return Some(AudioStatus::new(NOT_DESCRIBED, "the module profile does not say how calls work on this module"));
    };
    let Some(t) = template(v) else {
        return Some(AudioStatus {
            template: v.audio.clone(),
            ..AudioStatus::new(ERROR, format!("no audio template {:?}", v.audio))
        });
    };
    if let Err(e) = check_params(&t, v) {
        return Some(AudioStatus { template: v.audio.clone(), ..AudioStatus::new(ERROR, format!("the profile's voice settings: {e}")) });
    }
    let st = match t {
        Template::None => AudioStatus::new(UNSUPPORTED, v.reason.clone()),
        Template::NotBuilt(name) => AudioStatus::new(NOT_BUILT, format!("the {name} audio template is not written yet")),
        Template::UacAt => return None,
    };
    Some(AudioStatus { template: v.audio.clone(), ..st })
}

/// Reads the status of a module's call audio (`send`: also the
/// per-connect commands first).
pub async fn status_of<E: Exec>(m: &E, v: Option<&Voice>, send: bool) -> AudioStatus {
    if let Some(st) = run_static(v) {
        return st;
    }
    let v = v.expect("run_static handles None");
    AudioStatus { template: v.audio.clone(), ..uac_status(m, v, send).await }
}

/// Sends the steps the user picked (all offered steps when `ids` is
/// empty). Risky steps need `confirm`. Returns whether the module must
/// restart for them to take effect.
pub async fn setup<E: Exec>(m: &E, v: Option<&Voice>, ids: &[String], confirm: bool) -> Result<bool, SetupError> {
    let st = status_of(m, v, false).await;
    if st.state != NEEDS_SETUP {
        return Err(SetupError::Step(format!("nothing to set up ({})", st.state)));
    }
    let pick: Vec<&Step> = st.steps.iter().filter(|s| ids.is_empty() || ids.contains(&s.id)).collect();
    if pick.is_empty() || (!ids.is_empty() && pick.len() != ids.len()) {
        let offered: Vec<&str> = st.steps.iter().map(|s| s.id.as_str()).collect();
        return Err(SetupError::Step(format!("unknown step; offered: {}", offered.join(", "))));
    }
    let risky: Vec<Step> = pick.iter().filter(|s| s.risky).map(|s| (*s).clone()).collect();
    if !risky.is_empty() && !confirm {
        return Err(SetupError::Confirm(risky));
    }
    let mut restart = false;
    for s in pick {
        for c in &s.commands {
            let r: Response = m.exec(c, Duration::from_secs(15)).await.map_err(|e| SetupError::Other(e.into()))?;
            if !r.ok() {
                return Err(SetupError::Other(Error::Module(format!("{c}: {}", r.fin))));
            }
        }
        restart |= s.restart;
    }
    Ok(restart)
}

impl Inner {
    pub(crate) fn audio_status(&self) -> AudioStatus {
        let a = lock(&self.audio).clone();
        if a.state.is_empty() { AudioStatus::new(NOT_DESCRIBED, "") } else { a }
    }

    pub(crate) fn set_audio(&self, st: AudioStatus) {
        let changed = {
            let mut a = lock(&self.audio);
            let changed = *a != st;
            *a = st;
            changed
        };
        if changed {
            // the calls page reloads and sees the new audio state
            self.publish(EventKind::Call(std::sync::Arc::new(self.call_snapshot())));
        }
    }

    /// Inside a module with a sound stream (`--sound-stream`, set by the
    /// start script once the module's call sound is prepared): this
    /// capability carries the call sound itself, whatever the profile's
    /// template says about doing it from a computer.
    fn inside_sound(&self) -> Option<AudioStatus> {
        #[cfg(feature = "sound")]
        if self.set.place == crate::types::Place::Module && self.sound.has_source() {
            return Some(AudioStatus {
                template: "inside".into(),
                ..AudioStatus::new(MODULE_READY, "the capability inside the module reads and plays the call sound itself")
            });
        }
        None
    }

    /// A module_ready USB sound card: whether this capability carries the
    /// sound between it and the page (the app gave it the card) or not.
    fn note_card(&self, mut st: AudioStatus) -> AudioStatus {
        #[cfg(feature = "sound")]
        let card = self.sound.has_card();
        #[cfg(not(feature = "sound"))]
        let card = false;
        if st.state == MODULE_READY && st.reason == ON_CARD {
            st.reason = if card {
                format!("{ON_CARD}; Modemist carries it between that card on this computer and the page")
            } else {
                format!("{ON_CARD}; Modemist does not carry it to the page here (no sound card support on this computer)")
            };
        }
        st
    }

    /// Once per connection: the template's per-connect commands, then its status.
    pub(crate) async fn audio_prepare(&self, s: &modemist_at::Session) {
        if let Some(st) = self.inside_sound() {
            return self.set_audio(st);
        }
        let p = self.profile();
        let v = p.as_ref().and_then(|p| p.voice.as_ref());
        let st = self.note_card(status_of(s, v, true).await);
        self.set_audio(st);
    }

    /// The status known without the module (set as soon as the profile is chosen).
    pub(crate) fn audio_early(&self) {
        if let Some(st) = self.inside_sound() {
            return self.set_audio(st);
        }
        let p = self.profile();
        if let Some(st) = static_status(p.as_ref().and_then(|p| p.voice.as_ref())) {
            self.set_audio(st);
        }
    }

    /// How far the call sound is; `refresh` reads it again from the module.
    pub(crate) async fn audio_refresh(&self, refresh: bool) -> Result<AudioStatus, Error> {
        if !refresh {
            return Ok(self.audio_status());
        }
        if let Some(st) = self.inside_sound() {
            self.set_audio(st.clone());
            return Ok(st);
        }
        let (p, s) = self.current();
        let s = s.ok_or(Error::NotConnected)?;
        let st = self.note_card(status_of(&*s, p.as_ref().and_then(|p| p.voice.as_ref()), false).await);
        self.set_audio(st.clone());
        Ok(st)
    }

    pub(crate) async fn audio_setup(&self, ids: &[String], confirm: bool) -> (AudioStatus, Result<bool, SetupError>) {
        let (p, s) = self.current();
        let Some(s) = s else { return (self.audio_status(), Err(SetupError::Other(Error::NotConnected))) };
        let v = p.as_ref().and_then(|p| p.voice.as_ref());
        let r = setup(&*s, v, ids, confirm).await;
        let st = self.note_card(status_of(&*s, v, false).await);
        self.set_audio(st.clone());
        (st, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// Answers commands from a map and remembers what was sent; a write to
    /// the composition changes what the next read returns.
    struct Script {
        answers: Mutex<BTreeMap<String, Vec<String>>>,
        sent: Mutex<Vec<String>>,
    }

    impl Script {
        fn new(a: &[(&str, &[&str])]) -> Script {
            Script {
                answers: Mutex::new(a.iter().map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect())).collect()),
                sent: Mutex::new(vec![]),
            }
        }
    }

    impl Exec for Script {
        async fn exec(&self, cmd: &str, _t: Duration) -> Result<Response, modemist_at::Error> {
            self.sent.lock().unwrap().push(cmd.into());
            let mut a = self.answers.lock().unwrap();
            let mut r = Response::new(cmd);
            if let Some(rest) = cmd.strip_prefix(r#"AT+QCFG="usbcfg","#) {
                a.insert(r#"AT+QCFG="usbcfg""#.into(), vec![format!(r#"+QCFG: "usbcfg",{rest}"#), "OK".into()]);
                r.fin = "OK".into();
                return Ok(r);
            }
            if cmd == "AT+QPCMV=1,2" {
                a.insert("AT+QPCMV?".into(), vec!["+QPCMV: 1,2".into(), "OK".into()]);
                r.fin = "OK".into();
                return Ok(r);
            }
            match a.get(cmd) {
                Some(l) => {
                    r.lines = l[..l.len() - 1].to_vec();
                    r.fin = l[l.len() - 1].clone();
                }
                None => r.fin = "ERROR".into(),
            }
            Ok(r)
        }
    }

    fn rm500q() -> Voice {
        modemist_profile::Registry::builtin().unwrap().get("quectel-rm500q").unwrap().voice.clone().unwrap()
    }

    #[tokio::test]
    async fn uac_at() {
        let v = rm500q();
        let m = Script::new(&[
            (r#"AT+QCFG="usbcfg""#, &[r#"+QCFG: "usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,0"#, "OK"]),
            ("AT+QPCMV?", &["+QPCMV: 0", "OK"]),
        ]);
        let st = status_of(&m, Some(&v), false).await;
        assert_eq!(st.state, NEEDS_SETUP);
        assert_eq!(st.steps.len(), 1);
        assert!(st.steps[0].risky && st.steps[0].restart);
        assert_eq!(st.steps[0].commands[0], r#"AT+QCFG="usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,1"#);
        assert!(!m.sent.lock().unwrap().iter().any(|c| c.contains("=1,2") || c.starts_with(r#"AT+QCFG="usbcfg","#)));
        assert!(matches!(setup(&m, Some(&v), &[], false).await, Err(SetupError::Confirm(_))));
        assert!(matches!(setup(&m, Some(&v), &["nope".into()], true).await, Err(SetupError::Step(_))));
        assert!(setup(&m, Some(&v), &["usb_audio".into()], true).await.unwrap());
        // after the restart: the switch is on; status still waits for QPCMV,
        // prepare sends it
        let st = status_of(&m, Some(&v), false).await;
        assert!(st.state == ERROR && st.reason.contains("after every connect"), "{st:?}");
        let st = status_of(&m, Some(&v), true).await;
        assert_eq!((st.state.as_str(), st.template.as_str()), (MODULE_READY, "uac_at"));
        assert!(matches!(setup(&m, Some(&v), &[], true).await, Err(SetupError::Step(_))));
    }

    #[tokio::test]
    async fn uac_at_odd_answers() {
        let v = rm500q();
        for ans in [
            &["ERROR"][..],
            &[r#"+QCFG: "usbcfg",0x2C7C,0x0800,1,1"#, "OK"],
            &[r#"+QCFG: "usbcfg",0x2C7C,0x0800,1,1,1,1,1,1,2"#, "OK"],
            &[r#"+QCFG: "usbcfg""#, "OK"],
        ] {
            let m = Script::new(&[(r#"AT+QCFG="usbcfg""#, ans)]);
            assert_eq!(status_of(&m, Some(&v), false).await.state, ERROR, "{ans:?}");
        }
    }

    #[tokio::test]
    async fn template_choice() {
        let m = Script::new(&[]);
        assert_eq!(status_of(&m, None, false).await.state, NOT_DESCRIBED);
        let none = Voice { audio: "none".into(), reason: "data only".into(), ..Voice::default() };
        let st = status_of(&m, Some(&none), false).await;
        assert_eq!((st.state.as_str(), st.reason.as_str(), st.template.as_str()), (UNSUPPORTED, "data only", "none"));
        let rp = Voice { audio: "root_program".into(), ..Voice::default() };
        assert_eq!(status_of(&m, Some(&rp), false).await.state, NOT_BUILT);
        let mut bad = Voice { audio: "uac_at".into(), ..Voice::default() };
        bad.params.insert("usb_config".into(), "AT+X".into());
        bad.params.insert("usb_audio_field".into(), 7.into());
        bad.params.insert("colour".into(), "red".into());
        assert_eq!(status_of(&m, Some(&bad), false).await.state, ERROR);
        assert!(m.sent.lock().unwrap().is_empty());
        assert!(static_status(Some(&rm500q())).is_none());
        assert_eq!(static_status(Some(&none)).unwrap().state, UNSUPPORTED);
    }

    #[test]
    fn builtin_profiles_check() {
        for p in modemist_profile::Registry::builtin().unwrap().all() {
            if let Some(v) = &p.voice {
                let t = template(v).unwrap_or_else(|| panic!("{}: no audio template {:?}", p.id, v.audio));
                check_params(&t, v).unwrap_or_else(|e| panic!("{}: voice: {e}", p.id));
            }
        }
    }
}
