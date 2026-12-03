//! Building set commands from a variant and checked parameters.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex_lite::{Captures, Regex};
use serde_json::{Map, Value};

use crate::builtins::{fibocom_band_code, lte_bitmask};
use crate::value::{as_int, in_list, sprint};
use crate::{Error, Param, Profile};

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{([a-z][a-z0-9_]*)\}").expect("placeholder regex"))
}

/// The `{name}` placeholders of a command template.
pub(crate) fn placeholder_names(t: &str) -> Vec<&str> {
    placeholder_re().captures_iter(t).filter_map(|c| c.get(1).map(|m| m.as_str())).collect()
}

/// What a string parameter may contain: no quotes, no line breaks, nothing
/// that could end the command and start another.
fn safe_text(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '+' | '.' | '_' | '-'))
}

/// What a "text" parameter (APN login names and passwords) may contain:
/// printable ASCII without '"', '\\' and ';', so it stays inside the quotes
/// of one command.
fn loose_text(s: &str) -> bool {
    s.chars().all(|c| matches!(c, ' '..='~') && !matches!(c, '"' | '\\' | ';'))
}

impl Profile {
    /// The set variants of a feature, sorted.
    pub fn variants(&self, name: &str) -> Vec<&str> {
        if !self.compiled.contains_key(name) {
            return Vec::new();
        }
        self.feature(name).map(|f| f.set.keys().map(String::as_str).collect()).unwrap_or_default()
    }

    /// Renders the commands of a set variant with checked parameters. An
    /// empty variant picks the only one there is. Parameters the feature
    /// does not take are ignored; `null` counts as not given.
    pub fn build_set(&self, name: &str, variant: &str, params: &Map<String, Value>) -> Result<Vec<String>, Error> {
        let f = self
            .compiled
            .contains_key(name)
            .then(|| self.feature(name))
            .flatten()
            .filter(|f| !f.set.is_empty())
            .ok_or_else(|| Error::NoFeature(name.to_string()))?;
        let have = || f.set.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
        let variant = match variant {
            "" if f.set.len() == 1 => f.set.keys().next().map_or("", String::as_str),
            "" => return Err(Error::BadRequest(format!("{name}: choose a variant: {}", have()))),
            v => v,
        };
        let Some(templates) = f.set.get(variant) else {
            return Err(Error::BadRequest(format!("{name}: no variant {variant:?} (have {})", have())));
        };
        let mut values = BTreeMap::new();
        for (k, spec) in &f.params {
            let Some(raw) = params.get(k).filter(|v| !v.is_null()) else { continue };
            let s = self.render_param(k, spec, raw).map_err(|e| Error::BadRequest(format!("{name}: {e}")))?;
            values.insert(k.as_str(), s);
        }
        let mut out = Vec::new();
        for t in templates {
            let mut missing = Vec::new();
            let cmd = placeholder_re().replace_all(t, |c: &Captures| {
                let k = c.get(1).map_or("", |m| m.as_str());
                values.get(k).cloned().unwrap_or_else(|| {
                    missing.push(k.to_string());
                    String::new()
                })
            });
            if !missing.is_empty() {
                return Err(Error::BadRequest(format!("{name}: missing parameter {}", missing.join(", "))));
            }
            out.push(cmd.into_owned());
        }
        Ok(out)
    }

    /// The values a parameter allows (from the usb_modes table or `values`).
    fn allowed(&self, spec: &Param) -> Vec<Value> {
        if spec.from == "usb_modes" {
            return self.usb_modes.iter().map(|m| Value::from(m.value)).collect();
        }
        spec.values.clone()
    }

    fn render_param(&self, name: &str, spec: &Param, raw: &Value) -> Result<String, String> {
        match spec.kind.as_str() {
            "int" => {
                let n = as_int(raw).ok_or_else(|| format!("{name} must be an integer"))?;
                if spec.min.is_some_and(|m| n < m) || spec.max.is_some_and(|m| n > m) {
                    return Err(format!("{name} out of range"));
                }
                let vals = self.allowed(spec);
                if !vals.is_empty() && !in_list(&Value::from(n), &vals) {
                    return Err(format!("{name} must be one of {}", sprint(&Value::Array(vals))));
                }
                Ok((n + spec.offset).to_string())
            }
            "text" => {
                let s = sprint(raw);
                if !loose_text(&s) {
                    return Err(format!("{name} may only hold printable ASCII without \" \\ ;"));
                }
                if let Some(max) = spec.max.filter(|m| s.len() as i64 > *m) {
                    return Err(format!("{name} is longer than {max} characters"));
                }
                Ok(s)
            }
            "enum" | "string" => {
                let s = sprint(raw);
                if !safe_text(&s) {
                    return Err(format!("{name} contains characters that are not allowed"));
                }
                let vals = self.allowed(spec);
                if spec.kind == "enum" && !in_list(&Value::from(s.as_str()), &vals) {
                    return Err(format!("{name} must be one of {}", sprint(&Value::Array(vals))));
                }
                Ok(s)
            }
            "list" => self.render_list(name, spec, raw),
            other => Err(format!("{name}: unknown parameter type {other:?}")),
        }
    }

    fn render_list(&self, name: &str, spec: &Param, raw: &Value) -> Result<String, String> {
        let Value::Array(items) = raw else { return Err(format!("{name} must be a list")) };
        let join = if spec.join.is_empty() { ":" } else { spec.join.as_str() };
        // min / max limit each item of a list.
        let in_range = |n: i64| match (spec.min, spec.max) {
            (Some(min), _) if n < min => Err(format!("{name}: {n} is below {min}")),
            (_, Some(max)) if n > max => Err(format!("{name}: {n} is above {max}, which this module cannot take")),
            _ => Ok(()),
        };
        if spec.encode == "lte_bitmask" {
            let mut bands = Vec::new();
            for it in items {
                let n = as_int(it)
                    .filter(|n| (1..=256).contains(n))
                    .ok_or_else(|| format!("{name}: {} is not an LTE band number", sprint(it)))?;
                in_range(n)?;
                bands.push(n as u32);
            }
            if bands.is_empty() {
                return Err(format!("{name} is empty"));
            }
            return Ok(lte_bitmask(&bands));
        }
        let mut parts = Vec::new();
        for it in items {
            if spec.encode == "fibocom_bands" {
                let code = fibocom_band_code(&sprint(it))
                    .ok_or_else(|| format!("{name}: {} is not a band like B3 or n78", sprint(it)))?;
                parts.push(code.to_string());
            } else if spec.item == "int" {
                let n = as_int(it)
                    .filter(|n| *n >= 0)
                    .ok_or_else(|| format!("{name}: {} is not a positive integer", sprint(it)))?;
                in_range(n)?;
                parts.push(n.to_string());
            } else {
                let s = sprint(it);
                if s.is_empty() || !safe_text(&s) {
                    return Err(format!("{name}: {s:?} is not allowed"));
                }
                parts.push(s);
            }
        }
        if parts.is_empty() {
            return Err(format!("{name} is empty"));
        }
        Ok(parts.join(join))
    }
}

/// What a feature change would send and how risky it is.
#[derive(Clone, Debug)]
pub struct SetPlan {
    /// The commands, in order.
    pub commands: Vec<String>,
    /// The worst of: the feature's own level, the target USB mode's (no AT
    /// port = danger), and each command against the guard rules.
    pub risk: modemist_at::guard::Finding,
    /// Takes effect after a module reboot.
    pub reboot: bool,
    /// The feature's set timeout, if it gives one.
    pub timeout: Option<std::time::Duration>,
    /// A timeout counts as done (the module resets before answering).
    pub may_not_answer: bool,
}

impl Profile {
    /// Renders a feature change and judges its risk without sending
    /// anything (the Go backend's `planSet`).
    pub fn plan_set(&self, name: &str, variant: &str, params: &Map<String, Value>) -> Result<SetPlan, Error> {
        use modemist_at::guard::{Finding, Level};
        let f = self.feature(name).ok_or_else(|| Error::NoFeature(name.to_string()))?;
        let commands = self.build_set(name, variant, params)?;
        let mut worst = Finding::default();
        let mut raise = |level: Level, reason: &str| {
            if level > worst.level {
                worst = Finding { level, reason: reason.to_string() };
            }
        };
        raise(f.risk(), &f.reason);
        if name == "usb_mode"
            && let Some(v) = params.get("value")
        {
            let want = sprint(v);
            for mode in self.usb_modes.iter().filter(|m| m.value.to_string() == want) {
                if mode.no_at {
                    let reason = format!(
                        "USB mode {} has no AT port; you may not be able to switch back from this computer",
                        mode.name
                    );
                    raise(Level::Danger, &reason);
                }
                raise(Level::parse(&mode.level).unwrap_or_default(), &mode.reason);
            }
        }
        for c in &commands {
            let g = self.check(c);
            raise(g.level, &g.reason);
        }
        Ok(SetPlan { commands, risk: worst, reboot: f.reboot, timeout: f.timeout, may_not_answer: f.may_not_answer })
    }
}
