//! The registry of resolved, checked profiles: `extends`, validation,
//! user overrides, device matching.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use modemist_at::guard::{self, Level};
use serde::Deserialize;
use serde_json::Value;

use crate::builtins::Parser;
use crate::parse::{CompiledCommand, CompiledFeature, DEFAULT_QUERY_TIMEOUT};
use crate::set::placeholder_names;
use crate::value::normalize_number;
use crate::{AUDIO_TEMPLATES, Error, Feature, Profile, Record, SCHEMA_VERSION, UsbMode, decode_json};

/// Resolved, checked profiles by id.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    by_id: BTreeMap<String, Arc<Profile>>,
}

const BUILTIN_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/profiles.json"));

#[derive(Deserialize)]
struct Embedded {
    file: String,
    doc: Value,
}

/// The profiles compiled into the program, raw (as decoded, not resolved).
/// Their `file` is the path under `profiles/`, e.g. `quectel/rm520n.yaml`.
pub fn builtin_profiles() -> Result<Vec<Profile>, Error> {
    let docs: Vec<Embedded> =
        serde_json::from_str(BUILTIN_JSON).map_err(|e| Error::Load(format!("built-in profiles: {e}")))?;
    collect_decoded(docs.into_iter().map(|d| decode_json(d.doc, &d.file)))
}

/// Gathers decoded profiles; every decode problem is reported, not just the first.
pub(crate) fn collect_decoded(items: impl Iterator<Item = Result<Profile, Error>>) -> Result<Vec<Profile>, Error> {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    for item in items {
        match item {
            Ok(p) => out.push(p),
            Err(e) => problems.extend(e.problems()),
        }
    }
    if problems.is_empty() { Ok(out) } else { Err(Error::Invalid(problems)) }
}

impl Registry {
    /// Resolves `extends`, checks and compiles. Later profiles replace
    /// earlier ones with the same id (user files over built-in ones). Any
    /// problem fails the whole registry.
    pub fn new(profiles: impl IntoIterator<Item = Profile>) -> Result<Registry, Error> {
        let (reg, problems) = Registry::new_lenient(profiles);
        if problems.is_empty() { Ok(reg) } else { Err(Error::Invalid(problems)) }
    }

    /// Like [`Registry::new`], but keeps every profile that resolved and
    /// returns the problems of the others ("file: problem", one per line).
    pub fn new_lenient(profiles: impl IntoIterator<Item = Profile>) -> (Registry, Vec<String>) {
        let raw: BTreeMap<String, Profile> = profiles.into_iter().map(|p| (p.id.clone(), p)).collect();
        let mut r = Resolver { raw: &raw, done: BTreeMap::new(), resolving: BTreeSet::new() };
        let mut problems = Vec::new();
        for id in raw.keys() {
            if let Err(e) = r.resolve(id) {
                problems.extend(e);
            }
        }
        (Registry { by_id: r.done }, problems)
    }

    /// The built-in profiles (decoded and checked once).
    pub fn builtin() -> Result<&'static Registry, Error> {
        static BUILTIN: OnceLock<Result<Registry, Error>> = OnceLock::new();
        BUILTIN.get_or_init(|| builtin_profiles().and_then(Registry::new)).as_ref().map_err(Clone::clone)
    }

    /// The built-in profiles plus `user` ones (same id replaces the built-in one).
    pub fn with_user(user: Vec<Profile>) -> Result<Registry, Error> {
        Registry::new(builtin_profiles()?.into_iter().chain(user))
    }

    /// A profile by id.
    pub fn get(&self, id: &str) -> Option<&Arc<Profile>> {
        self.by_id.get(id)
    }

    /// Every profile, sorted by id (abstract bases included).
    pub fn all(&self) -> impl Iterator<Item = &Arc<Profile>> {
        self.by_id.values()
    }

    /// Picks the module profile for a device. `vid`/`pid` are 0 when not
    /// known (a tty, or the program runs inside the module); `model` is the
    /// AT+CGMM answer ("" if unknown). A USB match scores 1, a model match 2;
    /// a profile that names a model needs it to match, and one that lists
    /// USB IDs needs them to match when `vid` is given.
    pub fn match_device(&self, vid: u16, pid: u16, model: &str) -> Option<&Arc<Profile>> {
        let mut best = None;
        let mut best_score = 0;
        for p in self.all() {
            if p.is_abstract || p.kind != "module" {
                continue;
            }
            let mut score = 0;
            if vid != 0 && !p.matching.usb.is_empty() {
                if !p.matches_usb(vid, pid) {
                    continue;
                }
                score += 1;
            }
            if !p.matching.model.is_empty() {
                match &p.model_re {
                    Some(re) if !model.is_empty() && re.is_match(model) => score += 2,
                    _ => continue,
                }
            }
            if score > best_score {
                best = Some(p);
                best_score = score;
            }
        }
        best
    }

    /// [`Registry::match_device`] with only the model (inside the module).
    pub fn match_model(&self, model: &str) -> Option<&Arc<Profile>> {
        self.match_device(0, 0, model)
    }

    /// The module profile a VID:PID belongs to and, if listed, the USB mode
    /// it stands for (its AT interface etc.).
    pub fn lookup_usb(&self, vid: u16, pid: u16) -> Option<(&Arc<Profile>, Option<&UsbMode>)> {
        let pid_hex = format!("{pid:04x}");
        self.all()
            .find(|p| !p.is_abstract && p.kind == "module" && p.matches_usb(vid, pid))
            .map(|p| (p, p.usb_modes.iter().find(|m| m.pid.eq_ignore_ascii_case(&pid_hex))))
    }

    /// The board profiles.
    pub fn boards(&self) -> Vec<&Arc<Profile>> {
        self.all().filter(|p| p.kind == "board").collect()
    }
}

struct Resolver<'a> {
    raw: &'a BTreeMap<String, Profile>,
    done: BTreeMap<String, Arc<Profile>>,
    resolving: BTreeSet<String>,
}

impl<'a> Resolver<'a> {
    fn resolve(&mut self, id: &str) -> Result<Arc<Profile>, Vec<String>> {
        if let Some(p) = self.done.get(id) {
            return Ok(p.clone());
        }
        let raw: &'a BTreeMap<String, Profile> = self.raw;
        let Some(p) = raw.get(id) else { return Err(vec![format!("unknown profile {id:?}")]) };
        if !self.resolving.insert(id.to_string()) {
            return Err(vec![format!("{}: extends loop", p.file)]);
        }
        let result = self.build(p);
        self.resolving.remove(id);
        let built = Arc::new(result?);
        self.done.insert(id.to_string(), built.clone());
        Ok(built)
    }

    fn build(&mut self, p: &Profile) -> Result<Profile, Vec<String>> {
        let mut merged = if p.extends.is_empty() {
            p.clone()
        } else {
            let parent = self
                .resolve(&p.extends)
                .map_err(|e| e.into_iter().map(|m| format!("{}: extends: {m}", p.file)).collect::<Vec<_>>())?;
            merge(&parent, p)
        };
        merged.compile().map_err(|e| e.into_iter().map(|m| format!("{}: {m}", p.file)).collect::<Vec<_>>())?;
        Ok(merged)
    }
}

/// Overlays `child` on a copy of `parent`: features, enums and usb_prefer
/// entries replace the parent's ones with the same name, guards / sources /
/// invalid values add up, `features: {name: null}` drops an inherited one.
fn merge(parent: &Profile, child: &Profile) -> Profile {
    let mut m = child.clone();
    m.sources = parent.sources.iter().chain(&child.sources).cloned().collect();
    m.invalid = parent.invalid.iter().chain(&child.invalid).cloned().collect();
    m.guards = parent.guards.iter().chain(&child.guards).cloned().collect();
    m.enums = parent.enums.clone();
    m.enums.extend(child.enums.clone());
    m.features = parent.features.clone();
    m.features.extend(child.features.clone());
    for name in &child.removed {
        m.features.remove(name);
    }
    m.removed.clear();
    m.usb_prefer = parent.usb_prefer.clone();
    m.usb_prefer.extend(child.usb_prefer.clone());
    if child.usb_modes.is_empty() {
        m.usb_modes = parent.usb_modes.clone();
    }
    if child.windows_driver.is_none() {
        m.windows_driver = parent.windows_driver.clone();
    }
    if child.install.is_none() {
        m.install = parent.install.clone();
    }
    if child.voice.is_none() {
        m.voice = parent.voice.clone();
    }
    if child.notes.is_empty() {
        m.notes = parent.notes.clone();
    }
    if child.schema == 0 {
        m.schema = parent.schema;
    }
    m
}

fn valid_level(l: &str) -> bool {
    matches!(l, "" | "warn" | "danger" | "block")
}

fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_usb(u: &str) -> bool {
    let b = u.as_bytes();
    b.len() == 9
        && b[4] == b':'
        && b.iter().enumerate().all(|(i, c)| i == 4 || c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

fn valid_pid(pid: &str) -> bool {
    !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_hexdigit()) && u16::from_str_radix(pid, 16).is_ok()
}

/// A `records:` entry as parsing would give it: whole numbers as integers,
/// lists of whole numbers as integer lists.
fn fixed_record(r: &Record) -> Record {
    r.iter()
        .map(|(k, v)| {
            let v = match v {
                Value::Array(items) => {
                    let nums: Vec<Value> = items.iter().map(normalize_number).collect();
                    if nums.iter().all(Value::is_i64) { Value::Array(nums) } else { v.clone() }
                }
                _ => normalize_number(v),
            };
            (k.clone(), v)
        })
        .collect()
}

impl Profile {
    /// Checks the profile and prepares its rules.
    pub(crate) fn compile(&mut self) -> Result<(), Vec<String>> {
        let mut bad = Vec::new();
        if self.schema != SCHEMA_VERSION {
            bad.push(format!("schema must be {SCHEMA_VERSION}"));
        }
        if !valid_id(&self.id) {
            bad.push(format!("bad id {:?}", self.id));
        }
        if self.kind != "module" && self.kind != "board" {
            bad.push("kind must be module or board".into());
        }
        for u in &self.matching.usb {
            if !valid_usb(&u.to_lowercase()) {
                bad.push(format!("match.usb {u:?}: want vvvv:pppp in hex"));
            }
        }
        self.model_re = None;
        if !self.matching.model.is_empty() {
            match regex_lite::Regex::new(&self.matching.model) {
                Ok(re) => self.model_re = Some(re),
                Err(e) => bad.push(format!("match.model: {e}")),
            }
        }
        let mut seen = BTreeSet::new();
        for m in &self.usb_modes {
            if !seen.insert(m.value) {
                bad.push(format!("usb_modes: value {} twice", m.value));
            }
            if !m.pid.is_empty() && !valid_pid(&m.pid) {
                bad.push(format!("usb_modes {}: bad pid {:?}", m.value, m.pid));
            }
            if !valid_level(&m.level) {
                bad.push(format!("usb_modes {}: bad level {:?}", m.value, m.level));
            }
        }
        for (host, v) in &self.usb_prefer {
            if !seen.contains(v) {
                bad.push(format!("usb_prefer.{host}: {v} is not in usb_modes"));
            }
        }
        if let Some(i) = &self.install {
            if i.at.is_empty() {
                bad.push("install.at: the AT device inside the module is required".into());
            }
            for f in &i.files {
                let rel = |p: &str| !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|c| c == ".." || c.is_empty());
                if !rel(&f.kit) || !rel(&f.to) {
                    bad.push(format!("install.files: {:?} -> {:?}: both must be plain relative paths", f.kit, f.to));
                }
                if !f.mode.is_empty() && u32::from_str_radix(&f.mode, 8).map_or(true, |m| m > 0o777) {
                    bad.push(format!("install.files {:?}: bad mode {:?}", f.to, f.mode));
                }
                if !f.sha256.is_empty() && (f.sha256.len() != 64 || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit())) {
                    bad.push(format!("install.files {:?}: bad sha256", f.to));
                }
            }
            if let Some(snd) = &i.sound {
                if snd.helper.is_empty() {
                    bad.push("install.sound.helper: the helper's command line is required".into());
                }
                if !snd.stream.starts_with("tcp://") {
                    bad.push(format!("install.sound.stream: {:?} (want tcp://HOST:PORT)", snd.stream));
                }
            }
            if let Some(u) = &i.usb_audio_off {
                let at = u.command.to_ascii_uppercase();
                if !at.starts_with("AT+") || at.contains(',') || at.ends_with('?') {
                    bad.push(format!("install.usb_audio_off.command: {:?} (want the AT command that reads the USB composition)", u.command));
                }
                if !(1..=16).contains(&u.field) {
                    bad.push(format!("install.usb_audio_off.field: {} (want 1-16)", u.field));
                }
            }
            if !i.urc_port.is_empty() && !self.features.get("urc_port").is_some_and(|f| f.set.contains_key(&i.urc_port)) {
                bad.push(format!("install.urc_port: {:?} is not a variant of this profile's urc_port feature", i.urc_port));
            }
        }
        self.guard_rules.clear();
        for g in &self.guards {
            let pattern = match regex_lite::Regex::new(&g.pattern) {
                Ok(re) => re,
                Err(e) => {
                    bad.push(format!("guard {:?}: {e}", g.pattern));
                    continue;
                }
            };
            match Level::parse(&g.level) {
                Some(level) if level != Level::None => {
                    self.guard_rules.push(guard::Rule { pattern, level, reason: g.reason.clone() })
                }
                _ => bad.push(format!("guard {:?}: level must be warn, danger or block", g.pattern)),
            }
        }
        if let Some(v) = &self.voice {
            if !AUDIO_TEMPLATES.contains(&v.audio.as_str()) {
                bad.push(format!("voice.audio {:?}: must be one of {}", v.audio, AUDIO_TEMPLATES.join(", ")));
            }
            if !v.hangup.is_empty() && !v.hangup.to_uppercase().starts_with("AT") {
                bad.push("voice.hangup must start with AT".into());
            }
            if !v.hold.is_empty() && !v.hold.to_uppercase().starts_with("AT") {
                bad.push("voice.hold must start with AT".into());
            }
            if !v.dtmf.is_empty() && (!v.dtmf.to_uppercase().starts_with("AT") || !v.dtmf.contains("{digit}")) {
                bad.push("voice.dtmf must start with AT and contain {digit}".into());
            }
        }
        let mut compiled = BTreeMap::new();
        for (name, f) in &self.features {
            compiled.insert(name.clone(), self.compile_feature(name, f, &mut bad));
        }
        for (name, f) in &self.setup {
            let name = format!("setup.{name}");
            let cf = self.compile_feature(&name, f, &mut bad);
            compiled.insert(name, cf);
        }
        self.compiled = compiled;
        for (name, f) in &self.features {
            bad.extend(self.check_wizard(name, f));
        }
        if bad.is_empty() { Ok(()) } else { Err(bad) }
    }

    fn compile_feature(&self, name: &str, f: &Feature, bad: &mut Vec<String>) -> CompiledFeature {
        let mut cf = CompiledFeature::default();
        for c in &f.query {
            let mut cc = CompiledCommand {
                cmd: c.cmd.clone(),
                timeout: c.timeout.unwrap_or(DEFAULT_QUERY_TIMEOUT),
                rules: Vec::new(),
                parser: None,
                fixed: Vec::new(),
            };
            if c.cmd.is_empty() {
                if c.records.is_empty() || !c.lines.is_empty() || !c.parser.is_empty() {
                    bad.push(format!("{name}: a query without cmd takes records only"));
                }
                cc.fixed = c.records.iter().map(fixed_record).collect();
                cf.query.push(cc);
                continue;
            }
            if !c.records.is_empty() {
                bad.push(format!("{name}: records go in a query without cmd"));
            }
            if !c.cmd.to_uppercase().starts_with("AT") {
                bad.push(format!("{name}: query {:?} must start with AT", c.cmd));
            }
            if !c.parser.is_empty() {
                match Parser::by_name(&c.parser) {
                    Some(p) => cc.parser = Some(p),
                    None => bad.push(format!("{name}: unknown parser {:?}", c.parser)),
                }
            }
            for r in &c.lines {
                match self.compile_rule(r) {
                    Ok(cr) => cc.rules.push(cr),
                    Err(e) => bad.push(format!("{name}: {e}")),
                }
            }
            cf.query.push(cc);
        }
        for (variant, cmds) in &f.set {
            for t in cmds {
                if !t.to_uppercase().starts_with("AT") {
                    bad.push(format!("{name}.set.{variant}: {t:?} must start with AT"));
                }
                for ph in placeholder_names(t) {
                    if !f.params.contains_key(ph) {
                        bad.push(format!("{name}.set.{variant}: {{{ph}}} has no params entry"));
                    }
                }
            }
        }
        for (k, p) in &f.params {
            if !matches!(p.kind.as_str(), "int" | "enum" | "string" | "text" | "list") {
                bad.push(format!("{name}.params.{k}: type must be int, enum, string, text or list"));
            }
            if p.from == "usb_modes" && self.usb_modes.is_empty() && !self.is_abstract {
                bad.push(format!("{name}.params.{k}: from usb_modes but the profile has none"));
            }
        }
        if !valid_level(&f.level) {
            bad.push(format!("{name}: bad level {:?}", f.level));
        }
        if !matches!(f.source.as_str(), "" | "manual" | "community" | "inferred") {
            bad.push(format!("{name}: source must be manual, community or inferred"));
        }
        cf
    }

    /// Whether vid:pid is one of the profile's devices: listed in
    /// `match.usb`, or a `usb_modes` PID of a vendor listed there.
    pub fn matches_usb(&self, vid: u16, pid: u16) -> bool {
        let key = format!("{vid:04x}:{pid:04x}");
        let vendor = format!("{vid:04x}:");
        let mut vendor_ok = false;
        for u in &self.matching.usb {
            let u = u.to_lowercase();
            if u == key {
                return true;
            }
            vendor_ok |= u.starts_with(&vendor);
        }
        let pid_hex = format!("{pid:04x}");
        vendor_ok && self.usb_modes.iter().any(|m| m.pid.eq_ignore_ascii_case(&pid_hex))
    }

    /// A feature by name; board setup steps as `setup.<name>`.
    pub fn feature(&self, name: &str) -> Option<&Feature> {
        if let Some(step) = name.strip_prefix("setup.")
            && let Some(f) = self.setup.get(step)
        {
            return Some(f);
        }
        self.features.get(name)
    }

    /// The feature names, sorted.
    pub fn feature_names(&self) -> Vec<&str> {
        self.features.keys().map(String::as_str).collect()
    }

    /// The board's setup steps that apply to a module profile.
    pub fn setup_for(&self, module_id: &str) -> BTreeMap<&str, &Feature> {
        self.setup
            .iter()
            .filter(|(_, f)| {
                f.applies_to.is_empty()
                    || f.applies_to.iter().any(|a| match a.strip_suffix('*') {
                        Some(prefix) => module_id.starts_with(prefix),
                        None => a == module_id,
                    })
            })
            .map(|(k, f)| (k.as_str(), f))
            .collect()
    }

    /// The profile's extra risk rules, for `modemist_at::guard::check_with`.
    pub fn guard_rules(&self) -> &[guard::Rule] {
        &self.guard_rules
    }

    /// The built-in guard rules plus the profile's for one command.
    pub fn check(&self, cmd: &str) -> guard::Finding {
        guard::check_with(cmd, &self.guard_rules)
    }

    /// Finds a `usb_modes` entry by its value (any number type, or text).
    pub fn usb_mode_by_value(&self, v: &Value) -> Option<&UsbMode> {
        let want = crate::value::sprint(v);
        self.usb_modes.iter().find(|m| m.value.to_string() == want)
    }
}
