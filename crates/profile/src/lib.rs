//! Module profiles: files that describe, for one module (or a family),
//! which AT commands give which information, how to read the answers, how
//! to change settings, its USB modes and its risks. A port of the Go
//! `internal/profile` package; `profiles/README.md` describes the format.
//!
//! Built-in profiles are converted from YAML to JSON at build time and
//! embedded, so the program carries no YAML parser ([`Registry::builtin`]).
//! The `yaml` feature adds run-time YAML loading for the desktop app
//! (`load_dir`, `decode_yaml`, `decode_test_file`, `default_dir`,
//! `Registry::with_user_dir`).
//!
//! ```no_run
//! # async fn demo(session: &impl modemist_at::Exec) -> Result<(), modemist_profile::Error> {
//! use modemist_profile::Registry;
//! let reg = Registry::builtin()?;
//! let p = reg.match_device(0x2c7c, 0x0801, "RM520N-GL").expect("known module");
//! let cell = p.query(session, "serving_cell").await?;
//! let cmds = p.build_set("bands", "lte", serde_json::json!({"bands": [1, 3]}).as_object().unwrap())?;
//! # Ok(()) }
//! ```

#![warn(missing_docs)]

mod builtins;
mod de;
mod fieldspec;
mod info;
mod parse;
mod registry;
mod set;
mod testcases;
mod types;
mod value;
mod wizard;
#[cfg(feature = "yaml")]
mod yaml;
#[cfg(any(test, feature = "yaml"))]
mod yaml_json;

#[cfg(test)]
mod tests;

pub use builtins::{fibocom_band_code, fibocom_band_name, lte_bitmask};
pub use info::{FeatureInfo, FeatureList, ProfileInfo};
pub use parse::DEFAULT_QUERY_TIMEOUT;
pub use registry::{Registry, builtin_profiles};
pub use set::SetPlan;
pub use testcases::{Canned, CaseResult, TestCase, TestFile};
pub use types::{
    AUDIO_TEMPLATES, Command, Driver, Feature, GuardRule, Install, InstallFile, UsbAudioOff, LineRule, Match, Param, Profile, QueryResult,
    Record, SCHEMA_VERSION, Sound, UsbMode, Voice, Wizard, decode_json,
};
pub use value::as_int;
pub use wizard::WizardVerdict;
#[cfg(feature = "yaml")]
pub use yaml::{decode_test_file, decode_yaml, default_dir, load_dir};

/// What can go wrong with profiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The profile does not offer that feature (or not that part of it).
    NoFeature(String),
    /// A bad variant or parameter for a set command.
    BadRequest(String),
    /// A file or document that could not be read or decoded.
    Load(String),
    /// Profiles that do not check out: one "file: problem" per entry.
    Invalid(Vec<String>),
    /// No profile with that id.
    UnknownProfile(String),
}

impl Error {
    /// The messages, one per problem.
    pub fn problems(&self) -> Vec<String> {
        match self {
            Error::Invalid(list) => list.clone(),
            other => vec![other.to_string()],
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoFeature(name) => write!(f, "feature not available: {name}"),
            Error::BadRequest(m) | Error::Load(m) => f.write_str(m),
            Error::Invalid(list) => f.write_str(&list.join("\n")),
            Error::UnknownProfile(id) => write!(f, "no profile {id:?}"),
        }
    }
}

impl std::error::Error for Error {}
