//! Setup-wizard helpers: what a feature's `wizard:` block makes of a query
//! result, and the commands its fix would send. When the wizard looks at
//! which feature is decided by the caller, by feature name.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use crate::value::sprint;
use crate::{Error, Feature, Profile, QueryResult};

/// What a wizard block makes of a query result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WizardVerdict {
    /// Already right; nothing to write.
    Ok,
    /// The fix would change something.
    Fix,
    /// No `ok` rule, or the answer lacks the fields.
    Unknown,
}

impl WizardVerdict {
    /// "ok", "fix" or "unknown".
    pub fn as_str(self) -> &'static str {
        match self {
            WizardVerdict::Ok => "ok",
            WizardVerdict::Fix => "fix",
            WizardVerdict::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for WizardVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A list in the rule is "any of", unless the record's value is itself a
/// list (then the lists must be equal).
fn wizard_match(want: &Value, got: &Value) -> bool {
    match want {
        Value::Array(alts) if !got.is_array() => alts.iter().any(|a| sprint(a) == sprint(got)),
        _ => sprint(want) == sprint(got),
    }
}

impl Profile {
    /// The features that carry a wizard block, sorted.
    pub fn wizard_features(&self) -> Vec<&str> {
        self.features.iter().filter(|(_, f)| f.wizard.is_some()).map(|(k, _)| k.as_str()).collect()
    }

    /// Compares a feature's query result with its wizard `ok` rule.
    pub fn wizard_check(&self, name: &str, res: &QueryResult) -> WizardVerdict {
        let Some(ok) = self.features.get(name).and_then(|f| f.wizard.as_ref()).map(|w| &w.ok) else {
            return WizardVerdict::Unknown;
        };
        if ok.is_empty() {
            return WizardVerdict::Unknown;
        }
        let mut seen = false;
        for r in &res.records {
            if ok.keys().all(|k| r.contains_key(k)) {
                seen = true;
                if ok.iter().all(|(k, want)| r.get(k).is_some_and(|got| wizard_match(want, got))) {
                    return WizardVerdict::Ok;
                }
            }
        }
        if seen { WizardVerdict::Fix } else { WizardVerdict::Unknown }
    }

    /// The commands the wizard's fix for a feature would send.
    pub fn wizard_fix_commands(&self, name: &str) -> Result<Vec<String>, Error> {
        let w = self
            .features
            .get(name)
            .and_then(|f| f.wizard.as_ref())
            .filter(|w| !w.fix.is_empty())
            .ok_or_else(|| Error::BadRequest(format!("{name}: no wizard fix")))?;
        self.build_set(name, &w.fix, &w.params)
    }

    /// Checks a feature's wizard block once the feature compiled.
    pub(crate) fn check_wizard(&self, name: &str, f: &Feature) -> Vec<String> {
        let Some(w) = &f.wizard else { return Vec::new() };
        let mut bad = Vec::new();
        if w.fix.is_empty() {
            bad.push("fix is required (the set variant that makes it right)".to_string());
        } else if !f.set.contains_key(&w.fix) {
            bad.push(format!("fix {:?} is not a set variant", w.fix));
        } else if !self.is_abstract
            && let Err(e) = self.build_set(name, &w.fix, &w.params)
        {
            bad.push(e.to_string());
        }
        if !w.ok.is_empty() {
            if f.query.is_empty() {
                bad.push("ok needs a query".into());
            }
            if let Some(known) = self.field_names(name) {
                for k in w.ok.keys().filter(|k| !known.contains(k.as_str())) {
                    bad.push(format!("ok: the query gives no field {k:?}"));
                }
            }
        }
        bad.into_iter().map(|m| format!("{name}.wizard: {m}")).collect()
    }

    /// The record fields a feature's query can produce; `None` when a
    /// built-in parser is involved (its fields are not declared).
    fn field_names(&self, name: &str) -> Option<BTreeSet<&str>> {
        let cf = self.compiled.get(name)?;
        let mut out = BTreeSet::new();
        for c in &cf.query {
            if c.parser.is_some() {
                return None;
            }
            for rec in &c.fixed {
                out.extend(rec.keys().map(String::as_str));
            }
            for r in &c.rules {
                out.extend(r.fields.iter().filter(|f| !f.skip).map(|f| f.name.as_str()));
                out.extend(r.set.keys().map(String::as_str));
            }
        }
        Some(out)
    }
}
