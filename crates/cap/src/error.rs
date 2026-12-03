//! What can go wrong, and the HTTP status each maps to (§5.1).

use std::fmt;

use modemist_at::guard::{Finding, Level};

/// Why a request was not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No module attached (503).
    NotConnected,
    /// The module did not answer in time (504).
    Timeout,
    /// The module answered with an error, or the port failed (502).
    Module(String),
    /// A risky command needs `force` (409); a blocked one is never sent (403).
    Guard(Finding),
    /// No such item (404).
    NotFound(String),
    /// Bad input (400).
    BadRequest(String),
    /// Not now: wrong state (409).
    Conflict(String),
    /// The archive failed (500).
    Store(String),
    /// `POST {m}/at` without pairing (403).
    PairingNeeded,
}

impl Error {
    /// The HTTP status.
    pub fn status(&self) -> u16 {
        match self {
            Error::NotConnected => 503,
            Error::Timeout => 504,
            Error::Module(_) => 502,
            Error::Guard(f) if f.level == Level::Block => 403,
            Error::Guard(_) => 409,
            Error::NotFound(_) => 404,
            Error::BadRequest(_) => 400,
            Error::Conflict(_) => 409,
            Error::Store(_) => 500,
            Error::PairingNeeded => 403,
        }
    }

    /// The guard finding, for refused commands.
    pub fn guard(&self) -> Option<&Finding> {
        match self {
            Error::Guard(f) => Some(f),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotConnected => f.write_str("no module connected"),
            Error::Timeout => f.write_str("timeout"),
            Error::Module(m) | Error::NotFound(m) | Error::BadRequest(m) | Error::Conflict(m) => f.write_str(m),
            Error::Store(m) => write!(f, "store: {m}"),
            Error::Guard(g) => write!(f, "{}: {}", g.level, g.reason),
            Error::PairingNeeded => f.write_str("pairing needed"),
        }
    }
}

impl std::error::Error for Error {}

impl From<modemist_at::Error> for Error {
    fn from(e: modemist_at::Error) -> Error {
        match e {
            modemist_at::Error::Timeout => Error::Timeout,
            modemist_at::Error::Closed(_) => Error::NotConnected,
            modemist_at::Error::Io(m) => Error::Module(m),
        }
    }
}

impl From<modemist_store::Error> for Error {
    fn from(e: modemist_store::Error) -> Error {
        Error::Store(e.to_string())
    }
}

impl From<modemist_profile::Error> for Error {
    fn from(e: modemist_profile::Error) -> Error {
        match e {
            modemist_profile::Error::NoFeature(n) => Error::NotFound(format!("feature not available: {n}")),
            modemist_profile::Error::UnknownProfile(_) => Error::NotFound(e.to_string()),
            other => Error::BadRequest(other.to_string()),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
