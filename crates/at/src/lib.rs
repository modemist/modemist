//! AT command sessions over a byte stream (a port of the Go `at` package),
//! and the list of risky commands (`guard`).
//!
//! Written for many different modules, so it is tolerant about framing:
//! lines may end in CRLF, LF or CR; the module may or may not echo; text may
//! be non-ASCII. Only the 3GPP 27.007 / 27.005 basics are assumed.

#[cfg(windows)]
pub mod com;
pub mod guard;
pub mod port;
mod framer;
mod session;

use std::future::Future;
use std::time::Duration;

pub use framer::{Event, Framer};
pub use session::{PromptFn, Session};

/// The outcome of one command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    pub command: String,
    /// Information text, without echo and final result.
    pub lines: Vec<String>,
    /// "OK", "ERROR", "+CME ERROR: 10", …; empty on timeout.
    pub fin: String,
    /// The module asked for text with "> ".
    pub prompted: bool,
    pub elapsed: Duration,
}

impl Response {
    pub fn new(command: &str) -> Response {
        Response { command: command.to_string(), ..Default::default() }
    }

    /// Whether the final result code was OK.
    pub fn ok(&self) -> bool {
        self.fin == "OK"
    }

    /// The information lines joined by newlines.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// JSON form used by the API (`POST {m}/at`, setting results):
/// `{"command", "lines", "final", "ok", "prompted"?, "elapsed_ms"}`.
impl serde::Serialize for Response {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("command", &self.command)?;
        m.serialize_entry("lines", &self.lines)?;
        if !self.fin.is_empty() {
            m.serialize_entry("final", &self.fin)?;
        }
        m.serialize_entry("ok", &self.ok())?;
        if self.prompted {
            m.serialize_entry("prompted", &true)?;
        }
        m.serialize_entry("elapsed_ms", &(self.elapsed.as_millis() as u64))?;
        m.end()
    }
}

/// Why a command did not complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// No final result code arrived in time.
    Timeout,
    /// The session (or the port under it) is gone; the reason if known.
    Closed(Option<String>),
    /// Writing to the port failed.
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Timeout => f.write_str("at: timeout waiting for final result"),
            Error::Closed(None) => f.write_str("at: session closed"),
            Error::Closed(Some(r)) => write!(f, "at: session closed: {r}"),
            Error::Io(e) => write!(f, "at: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// Something that runs AT commands: a session, a recording, a test double.
pub trait Exec: Send + Sync {
    fn exec(&self, cmd: &str, timeout: Duration) -> impl Future<Output = Result<Response, Error>> + Send;
}

impl<T: Exec> Exec for &T {
    fn exec(&self, cmd: &str, timeout: Duration) -> impl Future<Output = Result<Response, Error>> + Send {
        (**self).exec(cmd, timeout)
    }
}

impl<T: Exec> Exec for std::sync::Arc<T> {
    fn exec(&self, cmd: &str, timeout: Duration) -> impl Future<Output = Result<Response, Error>> + Send {
        (**self).exec(cmd, timeout)
    }
}

/// Whether `line` is a final result code (V.250 / 27.007 / 27.005).
pub fn is_final(line: &str) -> bool {
    matches!(line, "OK" | "ERROR" | "NO CARRIER" | "BUSY" | "NO ANSWER" | "NO DIALTONE" | "ABORTED" | "CONNECT")
        || line.starts_with("+CME ERROR")
        || line.starts_with("+CMS ERROR")
        || line.starts_with("CONNECT ")
}
