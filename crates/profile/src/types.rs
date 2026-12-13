//! Profile data types, as read from a profile file.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Error;
use crate::de;
use crate::parse::CompiledFeature;

/// The profile format version this code understands.
pub const SCHEMA_VERSION: i64 = 1;

/// The audio templates a profile's `voice.audio` may name.
pub const AUDIO_TEMPLATES: &[&str] = &["uac_at", "pcm_serial_at", "root_uac_route", "root_program", "none"];

/// One module (or, if `is_abstract`, a shared base) or an adapter board.
///
/// Profiles from [`decode_json`] (or `decode_yaml`) are raw: `extends` is
/// not resolved and nothing is checked. Only profiles taken from a
/// [`Registry`](crate::Registry) can run queries and build commands.
#[derive(Clone, Debug, Default)]
pub struct Profile {
    /// Format version; must be 1.
    pub schema: i64,
    /// "module" (default) or "board".
    pub kind: String,
    /// Unique, lower case (`quectel-rm520n`).
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Id of the profile this one starts from.
    pub extends: String,
    /// `abstract: true`: a base for other profiles, never matched.
    pub is_abstract: bool,
    /// `match:` which devices this profile is for.
    pub matching: Match,
    /// Manuals and reports the facts come from.
    pub sources: Vec<String>,
    /// Free text for people.
    pub notes: String,
    /// Field values that mean "not available".
    pub invalid: Vec<String>,
    /// Lookup tables used by `name=enum` field specs.
    pub enums: BTreeMap<String, BTreeMap<String, Value>>,
    /// USB compositions the module can be switched to.
    pub usb_modes: Vec<UsbMode>,
    /// Host kind (macos, windows, …) -> `usb_modes` value.
    pub usb_prefer: BTreeMap<String, i64>,
    /// What the module can report or change, by name.
    pub features: BTreeMap<String, Feature>,
    /// Extra risky-command rules.
    pub guards: Vec<GuardRule>,
    /// Where Windows users get the AT-port driver.
    pub windows_driver: Option<Driver>,
    /// How the capability runs inside the module (firmwares that allow
    /// it); `None` = not described.
    pub install: Option<Install>,
    /// Calls; `None` = not described.
    pub voice: Option<Voice>,
    /// Board files: named setup steps.
    pub setup: BTreeMap<String, Feature>,
    /// Where it was loaded from.
    pub file: String,
    /// `features: {name: null}`: inherited features to drop.
    pub(crate) removed: BTreeSet<String>,
    pub(crate) compiled: BTreeMap<String, CompiledFeature>,
    pub(crate) model_re: Option<Regex>,
    pub(crate) guard_rules: Vec<modemist_at::guard::Rule>,
}

/// Which devices a profile is for.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Match {
    /// "2c7c:0801" (hex VID:PID).
    #[serde(deserialize_with = "de::strings", skip_serializing_if = "Vec::is_empty")]
    pub usb: Vec<String>,
    /// Regexp on the AT+CGMM (or ATI) answer.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub model: String,
}

/// One USB composition the module can be switched to.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct UsbMode {
    /// The number the module's USB-mode command takes.
    pub value: i64,
    /// Shown to the user (ECM, RNDIS + ADB, …).
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// qmi, ecm, ncm, mbim, rndis, none.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub net: String,
    /// Hex product ID in this mode.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub pid: String,
    /// `None` = not documented (probe).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_interface: Option<i64>,
    /// This mode has no AT port.
    #[serde(deserialize_with = "de::boolean", skip_serializing_if = "is_false")]
    pub no_at: bool,
    /// This mode opens ADB.
    #[serde(deserialize_with = "de::boolean", skip_serializing_if = "is_false")]
    pub adb: bool,
    /// "", warn, danger: switching to it needs confirmation.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub level: String,
    /// Why it is risky.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// manual, community or inferred.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// Names the other modules that use the same VID:PID (e.g. a vendor's
    /// stock ID a rebadged module can be switched to). The device is then not
    /// named from the USB ID alone; AT+CGMM decides.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub shared: String,
}

/// One thing the module can report or change.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Feature {
    /// Shown to the user.
    #[serde(deserialize_with = "de::string")]
    pub doc: String,
    /// manual, community, inferred.
    #[serde(deserialize_with = "de::string")]
    pub source: String,
    /// Tried on real hardware.
    #[serde(deserialize_with = "de::boolean")]
    pub verified: bool,
    /// Commands that read the state.
    #[serde(deserialize_with = "de::or_default")]
    pub query: Vec<Command>,
    /// Variant -> commands, with `{param}` placeholders.
    #[serde(deserialize_with = "de::command_map")]
    pub set: BTreeMap<String, Vec<String>>,
    /// The values `{placeholders}` in `set` take.
    #[serde(deserialize_with = "de::or_default")]
    pub params: BTreeMap<String, Param>,
    /// Takes effect after a reboot.
    #[serde(deserialize_with = "de::boolean")]
    pub reboot: bool,
    /// Survives a reboot (`None` = unknown).
    #[serde(deserialize_with = "de::opt_boolean")]
    pub saved: Option<bool>,
    /// For set commands; `None` = the caller's default.
    #[serde(deserialize_with = "de::duration")]
    pub timeout: Option<Duration>,
    /// "", warn or danger: the UI asks before applying.
    #[serde(deserialize_with = "de::string")]
    pub level: String,
    /// Why it is risky.
    #[serde(deserialize_with = "de::string")]
    pub reason: String,
    /// The module may reset before answering (AT+CFUN=15); a timeout then
    /// counts as done.
    #[serde(deserialize_with = "de::boolean")]
    pub may_not_answer: bool,
    /// Board setup steps: module profile ids (or prefixes ending in "*").
    #[serde(deserialize_with = "de::strings")]
    pub applies_to: Vec<String>,
    /// What "already right" looks like for the setup wizard, and the fix.
    pub wizard: Option<Wizard>,
}

impl Feature {
    /// The set-command timeout, or `def` when the profile gives none.
    pub fn timeout_or(&self, def: Duration) -> Duration {
        self.timeout.unwrap_or(def)
    }

    /// The feature's own risk level (`level:`).
    pub fn risk(&self) -> modemist_at::guard::Level {
        modemist_at::guard::Level::parse(&self.level).unwrap_or_default()
    }
}

/// Calls: which audio template carries the call sound and the call-control
/// commands that differ from the standard ones.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Voice {
    /// uac_at, pcm_serial_at, root_uac_route, root_program or none.
    #[serde(deserialize_with = "de::string")]
    pub audio: String,
    /// With audio none: why calls are not offered.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// manual, community or inferred.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// Tried on real hardware.
    #[serde(deserialize_with = "de::boolean")]
    pub verified: bool,
    /// Free text for people.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// Default AT+CHUP.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub hangup: String,
    /// Hold / take back the one call; default AT+CHLD=2.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub hold: String,
    /// One key, `{digit}`; default AT+VTS={digit}.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub dtmf: String,
    /// The audio template's own settings (the section's other keys).
    #[serde(flatten)]
    pub params: BTreeMap<String, Value>,
}

/// A feature's setup-wizard rule.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Wizard {
    /// The query found a record with these values (a list = any of them,
    /// unless the field itself is a list). Empty = the wizard cannot tell.
    #[serde(deserialize_with = "de::or_default", skip_serializing_if = "Map::is_empty")]
    pub ok: Map<String, Value>,
    /// The set variant that makes it right.
    #[serde(deserialize_with = "de::string")]
    pub fix: String,
    /// Parameters for that variant.
    #[serde(deserialize_with = "de::or_default", skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
}

/// One query command and the rules that read its answer.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Command {
    /// Empty: `records` are returned as they are, nothing is sent.
    #[serde(deserialize_with = "de::string")]
    pub cmd: String,
    /// Default [`DEFAULT_QUERY_TIMEOUT`](crate::DEFAULT_QUERY_TIMEOUT).
    #[serde(deserialize_with = "de::duration")]
    pub timeout: Option<Duration>,
    /// Rules that turn answer lines into records.
    #[serde(deserialize_with = "de::or_default")]
    pub lines: Vec<LineRule>,
    /// A built-in parser instead of lines.
    #[serde(deserialize_with = "de::string")]
    pub parser: String,
    /// Fixed records (with `cmd` empty), for facts the module cannot be asked about.
    #[serde(deserialize_with = "de::or_default")]
    pub records: Vec<Map<String, Value>>,
}

/// Turns matching answer lines into records.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LineRule {
    /// e.g. "+QENG:"; matched case-insensitively and cut off before splitting.
    #[serde(deserialize_with = "de::string")]
    pub prefix: String,
    /// Alternative to prefix; capture groups become the fields.
    #[serde(deserialize_with = "de::string")]
    pub regex: String,
    /// Field index -> value ("a|b" = either), case-insensitive.
    #[serde(deserialize_with = "de::when")]
    pub when: BTreeMap<usize, String>,
    /// Default ",".
    #[serde(deserialize_with = "de::string")]
    pub split: String,
    /// Field specs (see the README).
    #[serde(deserialize_with = "de::strings")]
    pub fields: Vec<String>,
    /// Constants added to the record.
    #[serde(deserialize_with = "de::or_default")]
    pub set: Map<String, Value>,
    /// More values that mean "not available" (besides "-", "" and the profile's).
    #[serde(deserialize_with = "de::strings")]
    pub invalid: Vec<String>,
    /// After this rule matches, later rules may match the same line too.
    #[serde(rename = "continue", deserialize_with = "de::boolean")]
    pub cont: bool,
}

/// One value a set command takes.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Param {
    /// int, enum, string, text or list.
    #[serde(rename = "type", deserialize_with = "de::string")]
    pub kind: String,
    /// Allowed values (enum / int).
    #[serde(deserialize_with = "de::or_default", skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<Value>,
    /// int: lowest value; list: lowest item; text: unused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    /// int: highest value; list: highest item; text: longest length.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    /// List item type: int or string.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub item: String,
    /// List separator in the command (default ":").
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub join: String,
    /// "usb_modes": allowed values come from the table.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub from: String,
    /// List items: "fibocom_bands" (B3 / n78 -> 103 / 5078) or
    /// "lte_bitmask" ([1, 3] -> 0x5).
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub encode: String,
    /// int: added before sending (slot 1/2 -> 0/1).
    #[serde(skip_serializing_if = "is_zero")]
    pub offset: i64,
}

/// A module-specific risk added to the built-in guard list.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct GuardRule {
    /// Regexp on the command, spaces removed, upper-cased.
    #[serde(rename = "match", deserialize_with = "de::string")]
    pub pattern: String,
    /// warn, danger or block.
    #[serde(deserialize_with = "de::string")]
    pub level: String,
    /// Shown when the rule matches.
    #[serde(deserialize_with = "de::string")]
    pub reason: String,
}

/// How the capability runs inside a module (`install:` in a profile),
/// found on a real module: which AT channel is free inside, what holds it
/// otherwise, where to write, how to start at boot.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Install {
    /// A writable directory that survives restarts (default /data/modemist).
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub dir: String,
    /// The AT device inside the module (e.g. /dev/smd9).
    #[serde(deserialize_with = "de::string")]
    pub at: String,
    /// The interface with the module's USB network address (default
    /// bridge0); several separated by spaces are tried in order, for
    /// firmware that moves it with the USB mode.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub iface: String,
    /// Shell commands run before the capability starts (e.g. stopping a
    /// vendor daemon that holds the AT channel).
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub prepare: String,
    /// Shell commands that make it start at boot; empty = not known yet.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub autostart: String,
    /// While the capability runs inside the module, the variant of this
    /// profile's `urc_port` feature it applies (when the port differs), so
    /// that unsolicited lines (+CMTI, RING) reach the AT channel inside
    /// (QDC507: "all"; "uart1" does not reach /dev/smd9). Empty = leave it.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub urc_port: String,
    /// While the capability runs inside the module, the module's USB sound
    /// card is kept off: the capability carries the call sound itself, and
    /// a sound card on USB only takes the sound of the iPad, phone or
    /// computer it is plugged into (they route their speaker and microphone
    /// to it). Turned off when found on; it changes at the module's next
    /// restart. None = left as it is (modules whose capability cannot run
    /// inside keep their card: it is how the app gets their call sound).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_audio_off: Option<UsbAudioOff>,
    /// How the capability inside restarts the module (a shell command)
    /// instead of the profile's `reboot` AT command; empty = the AT command.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub reboot: String,
    /// Files copied into the module with the capability, from the files the
    /// app carries for modules (its module kit).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<InstallFile>,
    /// The call sound from inside the module; None = no call sound inside.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound: Option<Sound>,
    /// Where these facts come from.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub source: String,
}

/// The module's USB sound-card switch (`install.usb_audio_off`): `command`
/// reads the USB composition (`<prefix>: "<name>",<VID>,<PID>,<0|1>,...`),
/// which is written back as `<command>,<VID>,<PID>,<switches>` with only
/// switch `field` (1-based, after VID and PID) changed.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct UsbAudioOff {
    /// The AT command that reads the USB composition.
    #[serde(deserialize_with = "de::string")]
    pub command: String,
    /// The sound card's switch, 1-based after VID and PID.
    pub field: u32,
}

/// A file the app copies into a module (`install.files`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct InstallFile {
    /// Its name in the app's module kit, e.g. `qdc507/prepare.sh`.
    #[serde(deserialize_with = "de::string")]
    pub kit: String,
    /// Where it goes, relative to the install dir, e.g. `voice/prepare.sh`.
    #[serde(deserialize_with = "de::string")]
    pub to: String,
    /// Octal file mode; default 644.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// The SHA-256 (hex) the kit file must have; empty = not checked.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub sha256: String,
}

/// The call sound when the capability runs inside the module
/// (`install.sound`): a helper program serves the call's sound as raw
/// 8 kHz / 16-bit PCM, which the capability reads as its sound stream. How
/// the helper reaches the call sound differs per chip and firmware, so all
/// of it is in the profile: what to prepare, the helper's whole command
/// line, where it serves.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Sound {
    /// Shell commands run at every start (in the install dir) before the
    /// helper, e.g. loading kernel modules; the sound is offered only when
    /// they succeed. `{dir}` = the install dir.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub prepare: String,
    /// The helper's command line (`{dir}` = the install dir); restarted
    /// when it stops.
    #[serde(deserialize_with = "de::strings")]
    pub helper: Vec<String>,
    /// Where the capability reads the sound: `tcp://127.0.0.1:PORT`.
    #[serde(deserialize_with = "de::string")]
    pub stream: String,
}

/// Where Windows users get the AT-port driver.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Driver {
    /// Download page.
    #[serde(deserialize_with = "de::string")]
    pub url: String,
    /// vendor, microsoft, thirdparty.
    #[serde(deserialize_with = "de::string")]
    pub source: String,
    /// Shown next to the link.
    #[serde(deserialize_with = "de::string", skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// One parsed answer line: field name -> value (text, integer, float,
/// list of band numbers …).
pub type Record = Map<String, Value>;

/// What a feature query returns (`GET {m}/features/{name}`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct QueryResult {
    /// The feature name.
    pub feature: String,
    /// Always a list, possibly empty.
    pub records: Vec<Record>,
    /// Values computed from the records (serving_cell: `mode`, `state`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived: Option<Map<String, Value>>,
    /// Commands that failed (or answers that did not parse).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// A profile file as written (null features mean "drop the inherited one").
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawProfile {
    schema: i64,
    #[serde(deserialize_with = "de::string")]
    kind: String,
    #[serde(deserialize_with = "de::string")]
    id: String,
    #[serde(deserialize_with = "de::string")]
    name: String,
    #[serde(deserialize_with = "de::string")]
    extends: String,
    #[serde(rename = "abstract", deserialize_with = "de::boolean")]
    is_abstract: bool,
    #[serde(rename = "match", deserialize_with = "de::or_default")]
    matching: Match,
    #[serde(deserialize_with = "de::strings")]
    sources: Vec<String>,
    #[serde(deserialize_with = "de::string")]
    notes: String,
    #[serde(deserialize_with = "de::strings")]
    invalid: Vec<String>,
    #[serde(deserialize_with = "de::or_default")]
    enums: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(deserialize_with = "de::or_default")]
    usb_modes: Vec<UsbMode>,
    #[serde(deserialize_with = "de::or_default")]
    usb_prefer: BTreeMap<String, i64>,
    #[serde(deserialize_with = "de::or_default")]
    features: BTreeMap<String, Option<Feature>>,
    #[serde(deserialize_with = "de::or_default")]
    guards: Vec<GuardRule>,
    windows_driver: Option<Driver>,
    install: Option<Install>,
    voice: Option<Voice>,
    #[serde(deserialize_with = "de::or_default")]
    setup: BTreeMap<String, Option<Feature>>,
}

/// Reads one profile from its JSON form (strict: unknown keys are errors,
/// so typos do not go unnoticed). `file` names it in messages.
pub fn decode_json(doc: Value, file: &str) -> Result<Profile, Error> {
    if doc.is_null() {
        return Err(Error::Load(format!("{file}: empty document")));
    }
    let raw: RawProfile = serde_json::from_value(doc).map_err(|e| Error::Load(format!("{file}: {e}")))?;
    let mut removed = BTreeSet::new();
    let mut features = BTreeMap::new();
    for (name, f) in raw.features {
        match f {
            Some(f) => {
                features.insert(name, f);
            }
            None => {
                removed.insert(name);
            }
        }
    }
    Ok(Profile {
        schema: raw.schema,
        kind: if raw.kind.is_empty() { "module".into() } else { raw.kind },
        id: raw.id,
        name: raw.name,
        extends: raw.extends,
        is_abstract: raw.is_abstract,
        matching: raw.matching,
        sources: raw.sources,
        notes: raw.notes,
        invalid: raw.invalid,
        enums: raw.enums,
        usb_modes: raw.usb_modes,
        usb_prefer: raw.usb_prefer,
        features,
        guards: raw.guards,
        windows_driver: raw.windows_driver,
        install: raw.install,
        voice: raw.voice,
        setup: raw.setup.into_iter().filter_map(|(k, f)| Some((k, f?))).collect(),
        file: file.to_string(),
        removed,
        ..Default::default()
    })
}
