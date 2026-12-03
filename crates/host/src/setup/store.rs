//! "Don't show again" and "first seen" per module on this computer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The suggestions hidden ("don't show again") for one module on this
/// computer: item id -> when.
pub type Dismissals = BTreeMap<String, OffsetDateTime>;

/// Why the store could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> StoreError {
        StoreError(e.to_string())
    }
}

/// Keeps, per module (by module id, a hash of the IMEI) on this computer:
/// the dismissed suggestions, and when the module was first seen here.
pub trait Store: Send + Sync {
    /// The module's dismissed suggestions (empty when none).
    fn load(&self, module: &str) -> Result<Dismissals, StoreError>;
    /// Replaces the module's dismissed suggestions.
    fn save(&self, module: &str, d: &Dismissals) -> Result<(), StoreError>;
    /// When the module was first set up on this computer, and whether that
    /// was before (`false`: never, `now` is recorded).
    fn first_seen(&self, module: &str, now: OffsetDateTime) -> Result<(OffsetDateTime, bool), StoreError>;
}

/// Keeps everything in memory (tests, development mode).
#[derive(Debug, Default)]
pub struct MemStore {
    inner: Mutex<(BTreeMap<String, Dismissals>, BTreeMap<String, OffsetDateTime>)>,
}

impl Store for MemStore {
    fn load(&self, module: &str) -> Result<Dismissals, StoreError> {
        Ok(lock(&self.inner).0.get(module).cloned().unwrap_or_default())
    }

    fn save(&self, module: &str, d: &Dismissals) -> Result<(), StoreError> {
        lock(&self.inner).0.insert(module.to_string(), d.clone());
        Ok(())
    }

    fn first_seen(&self, module: &str, now: OffsetDateTime) -> Result<(OffsetDateTime, bool), StoreError> {
        let mut g = lock(&self.inner);
        if let Some(t) = g.1.get(module) {
            return Ok((*t, true));
        }
        g.1.insert(module.to_string(), now);
        Ok((now, false))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps every module's entry in one JSON file (the Go backend's format):
/// `{"modules": {"<id>": {"first_seen": t, "dismissed": {"<item>": t}}}}`.
#[derive(Debug)]
pub struct FileStore {
    path: PathBuf,
    mu: Mutex<()>,
}

/// `<user config dir>/Modemist/setup.json` (macOS:
/// `~/Library/Application Support`, Windows: `%APPDATA%`, else
/// `$XDG_CONFIG_HOME` or `~/.config`).
pub fn default_store_path() -> Result<PathBuf, StoreError> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let config = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(any(target_os = "macos", target_os = "ios")) {
        env("HOME").map(|h| h.join("Library").join("Application Support"))
    } else {
        env("XDG_CONFIG_HOME").filter(|p| p.is_absolute()).or_else(|| env("HOME").map(|h| h.join(".config")))
    };
    config
        .map(|d| d.join("Modemist").join("setup.json"))
        .ok_or_else(|| StoreError("no user config directory (HOME / APPDATA not set)".into()))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileData {
    #[serde(default, deserialize_with = "null_default")]
    modules: BTreeMap<String, FileModule>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FileModule {
    #[serde(default, skip_serializing_if = "Option::is_none", with = "time::serde::rfc3339::option")]
    first_seen: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", with = "time_map")]
    dismissed: Dismissals,
}

fn null_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// A map of RFC 3339 times (Go's `map[string]time.Time`); `null` reads as empty.
pub(crate) mod time_map {
    use super::*;

    pub fn serialize<S: Serializer>(m: &Dismissals, s: S) -> Result<S::Ok, S::Error> {
        let mut out = BTreeMap::new();
        for (k, t) in m {
            out.insert(k, t.format(&Rfc3339).map_err(serde::ser::Error::custom)?);
        }
        out.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Dismissals, D::Error> {
        let raw = Option::<BTreeMap<String, String>>::deserialize(d)?.unwrap_or_default();
        raw.into_iter()
            .map(|(k, v)| OffsetDateTime::parse(&v, &Rfc3339).map(|t| (k, t)).map_err(serde::de::Error::custom))
            .collect()
    }
}

impl FileStore {
    /// Uses `path` (created on first save).
    pub fn new(path: impl Into<PathBuf>) -> FileStore {
        FileStore { path: path.into(), mu: Mutex::new(()) }
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<FileData, StoreError> {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| StoreError(format!("{}: {e}", self.path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileData::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Edits one module's entry and writes the file (atomically: a temporary
    /// file renamed over it). Called with `mu` held.
    fn change(&self, module: &str, f: impl FnOnce(&mut FileModule)) -> Result<(), StoreError> {
        let mut fd = self.read()?;
        let mut e = fd.modules.remove(module).unwrap_or_default();
        f(&mut e);
        if e.first_seen.is_some() || !e.dismissed.is_empty() {
            fd.modules.insert(module.to_string(), e);
        }
        let b = serde_json::to_vec_pretty(&fd).map_err(|e| StoreError(e.to_string()))?;
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            create_private_dir(dir)?;
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        write_private(&tmp, &b)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

impl Store for FileStore {
    fn load(&self, module: &str) -> Result<Dismissals, StoreError> {
        let _g = lock(&self.mu);
        Ok(self.read()?.modules.remove(module).map(|m| m.dismissed).unwrap_or_default())
    }

    fn save(&self, module: &str, d: &Dismissals) -> Result<(), StoreError> {
        let _g = lock(&self.mu);
        self.change(module, |e| e.dismissed = d.clone())
    }

    fn first_seen(&self, module: &str, now: OffsetDateTime) -> Result<(OffsetDateTime, bool), StoreError> {
        let _g = lock(&self.mu);
        if let Some(t) = self.read()?.modules.get(module).and_then(|m| m.first_seen) {
            return Ok((t, true));
        }
        self.change(module, |e| e.first_seen = Some(now))?;
        Ok((now, false))
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn write_private(path: &Path, b: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(b)
}

#[cfg(not(unix))]
fn write_private(path: &Path, b: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, b)
}
