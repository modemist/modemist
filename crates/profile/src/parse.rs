//! Reading answers: compiled line rules, and running a feature's queries.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use modemist_at::Exec;
use regex_lite::Regex;
use serde_json::{Map, Value};

use crate::builtins::{self, Parser};
use crate::fieldspec::FieldSpec;
use crate::value::normalize_number;
use crate::{Error, LineRule, Profile, QueryResult, Record};

/// Query commands wait this long unless the profile says otherwise.
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub(crate) struct CompiledRule {
    cont: bool,
    prefix: String,
    re: Option<Regex>,
    when: Vec<(usize, Vec<String>)>,
    split: String,
    pub fields: Vec<FieldSpec>,
    pub set: Map<String, Value>,
    invalid: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledCommand {
    pub cmd: String,
    pub timeout: Duration,
    pub rules: Vec<CompiledRule>,
    pub parser: Option<Parser>,
    /// `cmd` empty: fixed records, nothing is sent.
    pub fixed: Vec<Record>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CompiledFeature {
    pub query: Vec<CompiledCommand>,
}

impl Profile {
    pub(crate) fn compile_rule(&self, r: &LineRule) -> Result<CompiledRule, String> {
        if r.prefix.is_empty() && r.regex.is_empty() && r.when.is_empty() {
            return Err("line rule needs prefix, regex, or when (to pick bare data lines)".into());
        }
        let re = if r.regex.is_empty() {
            None
        } else {
            Some(Regex::new(&r.regex).map_err(|e| format!("regex {:?}: {e}", r.regex))?)
        };
        let when =
            r.when.iter().map(|(i, v)| (*i, v.split('|').map(|alt| alt.trim().to_lowercase()).collect())).collect();
        let mut fields = Vec::new();
        for s in &r.fields {
            let f = FieldSpec::parse(s)?;
            if !f.enum_name.is_empty() && !self.enums.contains_key(&f.enum_name) {
                return Err(format!("field {s:?}: no enum {:?} in this profile", f.enum_name));
            }
            fields.push(f);
        }
        let invalid = ["-", ""]
            .into_iter()
            .map(String::from)
            .chain(self.invalid.iter().cloned())
            .chain(r.invalid.iter().cloned())
            .collect();
        Ok(CompiledRule {
            cont: r.cont,
            prefix: r.prefix.clone(),
            re,
            when,
            split: if r.split.is_empty() { ",".into() } else { r.split.clone() },
            fields,
            set: r.set.clone(),
            invalid,
        })
    }
}

/// Splits on `sep` outside double quotes; quotes are dropped and each part
/// trimmed.
pub(crate) fn split_fields(s: &str, sep: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && !sep.is_empty() && rest.starts_with(sep) {
            out.push(cur.trim().to_string());
            cur.clear();
            rest = &rest[sep.len()..];
            continue;
        } else {
            cur.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out.push(cur.trim().to_string());
    out
}

/// Case-insensitive "line starts with prefix"; returns the rest.
fn strip_prefix_fold<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let head = line.get(..prefix.len())?;
    (head.eq_ignore_ascii_case(prefix) || head.to_lowercase() == prefix.to_lowercase()).then(|| &line[prefix.len()..])
}

impl CompiledRule {
    /// The record for `line` if the rule matches it, and the errors of the
    /// fields that could not be read: a bad field is left out on its own,
    /// the fields after it are still read.
    fn apply(&self, line: &str, enums: &BTreeMap<String, BTreeMap<String, Value>>) -> Option<(Record, Vec<String>)> {
        let parts: Vec<String> = match &self.re {
            Some(re) => {
                let caps = re.captures(line)?;
                (1..caps.len()).map(|i| caps.get(i).map_or("", |m| m.as_str()).to_string()).collect()
            }
            None => split_fields(strip_prefix_fold(line, &self.prefix)?.trim(), &self.split),
        };
        for (i, want) in &self.when {
            let got = parts.get(*i)?.to_lowercase();
            if !want.contains(&got) {
                return None;
            }
        }
        let mut rec: Record = self.set.iter().map(|(k, v)| (k.clone(), normalize_number(v))).collect();
        let mut errs = Vec::new();
        for (f, raw) in self.fields.iter().zip(&parts) {
            let raw = raw.trim();
            if f.skip || self.invalid.contains(raw) {
                continue;
            }
            match f.value(raw, enums) {
                Ok(v) => {
                    rec.insert(f.name.clone(), v);
                }
                Err(e) => errs.push(e),
            }
        }
        Some((rec, errs))
    }
}

impl Profile {
    /// Applies a command's rules to answer lines.
    pub(crate) fn parse_answer(&self, c: &CompiledCommand, lines: &[String]) -> (Vec<Record>, Vec<String>) {
        if let Some(parser) = c.parser {
            return match parser.parse(lines) {
                Ok(recs) => (recs, vec![]),
                Err(e) => (vec![], vec![format!("{}: {e}", c.cmd)]),
            };
        }
        let mut recs = Vec::new();
        let mut errs = Vec::new();
        for line in lines {
            for rule in &c.rules {
                let Some((rec, err)) = rule.apply(line, &self.enums) else { continue };
                for e in err {
                    errs.push(format!("{}: {e} (line {line:?})", c.cmd));
                }
                recs.push(rec);
                if !rule.cont {
                    break;
                }
            }
        }
        (recs, errs)
    }

    /// Runs a feature's query commands and parses the answers. A command
    /// that fails (no answer, or not OK) is reported in `errors`; the others
    /// still count. Board setup steps are named `setup.<name>`.
    pub async fn query<E: Exec>(&self, ex: &E, name: &str) -> Result<QueryResult, Error> {
        let cf = self.compiled.get(name).filter(|cf| !cf.query.is_empty());
        let Some(cf) = cf else { return Err(Error::NoFeature(name.to_string())) };
        let mut res = QueryResult { feature: name.to_string(), ..Default::default() };
        for c in &cf.query {
            if c.cmd.is_empty() {
                res.records.extend(c.fixed.iter().cloned());
                continue;
            }
            match ex.exec(&c.cmd, c.timeout).await {
                Err(e) => res.errors.push(format!("{}: {e}", c.cmd)),
                Ok(r) if !r.ok() => res.errors.push(format!("{}: {}", c.cmd, r.fin)),
                Ok(r) => {
                    let (recs, errs) = self.parse_answer(c, &r.lines);
                    res.records.extend(recs);
                    res.errors.extend(errs);
                }
            }
        }
        res.derived = builtins::derive(name, &res.records);
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split() {
        assert_eq!(split_fields(r#""servingcell","NOCONN", 460,01"#, ","), ["servingcell", "NOCONN", "460", "01"]);
        assert_eq!(split_fields(r#""a,b",c"#, ","), ["a,b", "c"]);
        assert_eq!(split_fields("a; b", "; "), ["a", "b"]);
        assert_eq!(split_fields("", ","), [""]);
        assert_eq!(split_fields("温度,41", ","), ["温度", "41"]);
    }
}
