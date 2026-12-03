//! `*.test.yaml` files: recorded answers and what the profile should make of
//! them, or set calls and the commands they should produce.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use modemist_at::{Exec, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::value::{same, sprint_opt};
use crate::{Error, Profile, QueryResult, Registry, de};

/// A test file: the profile id and its cases.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TestFile {
    /// Id of the profile the cases are for.
    #[serde(deserialize_with = "de::string")]
    pub profile: String,
    /// The checks.
    #[serde(deserialize_with = "de::or_default")]
    pub cases: Vec<TestCase>,
}

/// One check.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TestCase {
    /// Shown in reports.
    #[serde(deserialize_with = "de::string")]
    pub name: String,
    /// The feature under test.
    #[serde(deserialize_with = "de::string")]
    pub feature: String,
    /// Command -> answer text (last line = final result).
    #[serde(deserialize_with = "de::opt_text_map")]
    pub answers: Option<BTreeMap<String, String>>,
    /// Expected records (only the keys given are compared).
    #[serde(deserialize_with = "de::or_default")]
    pub records: Vec<Map<String, Value>>,
    /// Expected derived values.
    #[serde(deserialize_with = "de::or_default")]
    pub derived: Map<String, Value>,
    /// Expected number of failed commands.
    #[serde(deserialize_with = "de::or_default")]
    pub errors: usize,
    /// Set: variant.
    #[serde(deserialize_with = "de::string")]
    pub variant: String,
    /// Set: parameters.
    pub params: Option<Map<String, Value>>,
    /// Set (or wizard fix): expected commands.
    #[serde(deserialize_with = "de::opt_strings")]
    pub commands: Option<Vec<String>>,
    /// Set: expected to be refused.
    #[serde(deserialize_with = "de::boolean")]
    pub error: bool,
    /// What the feature's wizard block makes of the answers: "ok", "fix"
    /// or "unknown". With `commands`, they are compared with the fix.
    #[serde(deserialize_with = "de::string")]
    pub wizard: String,
}

impl TestFile {
    /// Reads a test file from its JSON form (strict: unknown keys are errors).
    pub fn from_json(doc: Value) -> Result<TestFile, Error> {
        if doc.is_null() {
            return Err(Error::Load("empty test file".into()));
        }
        serde_json::from_value(doc).map_err(|e| Error::Load(e.to_string()))
    }
}

/// The outcome of one case; `problems` is empty when it passed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CaseResult {
    /// The case name.
    pub name: String,
    /// What did not match; empty = passed.
    pub problems: Vec<String>,
}

impl CaseResult {
    /// Whether the case passed.
    pub fn passed(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Answers AT commands from a map; unknown commands get ERROR. The answer
/// text's last line is the final result.
#[derive(Clone, Debug, Default)]
pub struct Canned(pub BTreeMap<String, String>);

impl Canned {
    /// The response `cmd` gets.
    pub fn respond(&self, cmd: &str) -> Response {
        let mut r = Response::new(cmd);
        let Some(text) = self.0.get(cmd) else {
            r.fin = "ERROR".into();
            return r;
        };
        let mut lines: Vec<String> = text
            .trim()
            .split('\n')
            .map(|l| l.trim_end_matches('\r'))
            .filter(|l| !l.trim().is_empty())
            .map(String::from)
            .collect();
        r.fin = lines.pop().unwrap_or_else(|| "OK".into());
        r.lines = lines;
        r
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Canned {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Canned {
        Canned(iter.into_iter().map(|(k, v)| (k.into(), v.into())).collect())
    }
}

impl Exec for Canned {
    fn exec(&self, cmd: &str, _timeout: Duration) -> impl Future<Output = Result<Response, modemist_at::Error>> + Send {
        std::future::ready(Ok(self.respond(cmd)))
    }
}

/// Runs a query against canned answers. Canned answers are ready at once,
/// so one poll finishes it; no async runtime is needed.
fn query_canned(p: &Profile, answers: &BTreeMap<String, String>, feature: &str) -> Result<QueryResult, Error> {
    let canned = Canned(answers.clone());
    let fut = pin!(p.query(&canned, feature));
    let mut cx = Context::from_waker(Waker::noop());
    match fut.poll(&mut cx) {
        Poll::Ready(r) => r,
        Poll::Pending => Err(Error::Load("canned query did not finish at once".into())),
    }
}

fn q(v: &impl std::fmt::Debug) -> String {
    format!("{v:?}")
}

impl Profile {
    /// Checks one case against this profile.
    pub fn run_case(&self, c: &TestCase) -> CaseResult {
        let mut res = CaseResult { name: c.name.clone(), problems: Vec::new() };
        let mut fail = |m: String| res.problems.push(m);
        let no_answers = BTreeMap::new();
        let answers = c.answers.as_ref().unwrap_or(&no_answers);
        let no_params = Map::new();
        if !c.wizard.is_empty() {
            match query_canned(self, answers, &c.feature) {
                Err(e) => fail(e.to_string()),
                Ok(out) => {
                    let got = self.wizard_check(&c.feature, &out);
                    if got.as_str() != c.wizard {
                        fail(format!("wizard: got {got}, want {} (records {})", c.wizard, json(&out.records)));
                    }
                    if let Some(want) = &c.commands {
                        match self.wizard_fix_commands(&c.feature) {
                            Err(e) => fail(e.to_string()),
                            Ok(cmds) if &cmds != want => {
                                fail(format!("fix commands: got {}, want {}", q(&cmds), q(want)))
                            }
                            Ok(_) => {}
                        }
                    }
                }
            }
            return res;
        }
        if c.commands.is_some() || c.params.is_some() || !c.variant.is_empty() || (c.error && c.answers.is_none()) {
            let params = c.params.as_ref().unwrap_or(&no_params);
            match self.build_set(&c.feature, &c.variant, params) {
                Ok(cmds) if c.error => fail(format!("expected the parameters to be refused, got {}", q(&cmds))),
                Err(e) if !c.error => fail(e.to_string()),
                Ok(cmds) if c.commands.as_deref().unwrap_or_default() != cmds.as_slice() => {
                    fail(format!("commands: got {}, want {}", q(&cmds), q(&c.commands.clone().unwrap_or_default())))
                }
                _ => {}
            }
            return res;
        }
        let out = match query_canned(self, answers, &c.feature) {
            Ok(out) => out,
            Err(e) => {
                fail(e.to_string());
                return res;
            }
        };
        if out.errors.len() != c.errors {
            fail(format!("failed commands: got {} {}, want {}", out.errors.len(), q(&out.errors), c.errors));
        }
        if out.records.len() != c.records.len() {
            fail(format!("records: got {}, want {}; got {}", out.records.len(), c.records.len(), json(&out.records)));
            return res;
        }
        for (i, (want, got)) in c.records.iter().zip(&out.records).enumerate() {
            for (k, v) in want {
                if !same(v, got.get(k)) {
                    fail(format!(
                        "record {i} {k}: got {}, want {} (record {})",
                        sprint_opt(got.get(k)),
                        sprint_opt(Some(v)),
                        json(got)
                    ));
                }
            }
        }
        let no_derived = Map::new();
        let derived = out.derived.as_ref().unwrap_or(&no_derived);
        for (k, v) in &c.derived {
            if !same(v, derived.get(k)) {
                fail(format!("derived {k}: got {}, want {}", sprint_opt(derived.get(k)), sprint_opt(Some(v))));
            }
        }
        res
    }
}

fn json(v: &impl Serialize) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

impl Registry {
    /// Runs every case of a test file against the profile it names.
    pub fn run_test_file(&self, tf: &TestFile) -> Result<Vec<CaseResult>, Error> {
        let p = self.get(&tf.profile).ok_or_else(|| Error::UnknownProfile(tf.profile.clone()))?;
        Ok(tf.cases.iter().map(|c| p.run_case(c)).collect())
    }
}
