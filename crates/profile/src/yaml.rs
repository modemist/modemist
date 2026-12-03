//! Run-time YAML loading (feature `yaml`): user profiles and test files.
//! Everything goes YAML -> JSON -> types, the same route the built-in
//! profiles take at build time.

use std::path::{Path, PathBuf};

use crate::registry::collect_decoded;
use crate::yaml_json::yaml_to_json;
use crate::{Error, Profile, Registry, TestFile, decode_json};

/// Reads one profile file (strict: unknown keys are errors). `file` names
/// it in messages and becomes [`Profile::file`].
pub fn decode_yaml(data: &[u8], file: &str) -> Result<Profile, Error> {
    let text = std::str::from_utf8(data).map_err(|e| Error::Load(format!("{file}: {e}")))?;
    let doc = yaml_to_json(text).map_err(|e| Error::Load(format!("{file}: {e}")))?;
    decode_json(doc, file)
}

/// Reads a `*.test.yaml` file (strict).
pub fn decode_test_file(data: &[u8]) -> Result<TestFile, Error> {
    let text = std::str::from_utf8(data).map_err(|e| Error::Load(e.to_string()))?;
    TestFile::from_json(yaml_to_json(text).map_err(Error::Load)?)
}

/// Reads every `*.yaml` under `dir` (not `*.test.yaml`); a missing
/// directory gives none. Every file that does not decode is reported.
pub fn load_dir(dir: &Path) -> Result<Vec<Profile>, Error> {
    match std::fs::metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::Load(format!("{}: {e}", dir.display()))),
        Ok(_) => {}
    }
    let mut files = Vec::new();
    walk(dir, &mut files)?;
    collect_decoded(files.into_iter().map(|path| {
        let name = path.to_string_lossy();
        let data = std::fs::read(&path).map_err(|e| Error::Load(format!("{name}: {e}")))?;
        decode_yaml(&data, &name)
    }))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), Error> {
    let io = |e: std::io::Error| Error::Load(format!("{}: {e}", dir.display()));
    let mut entries = std::fs::read_dir(dir).map_err(io)?.collect::<Result<Vec<_>, _>>().map_err(io)?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        if e.file_type().map_err(io)?.is_dir() {
            walk(&path, out)?;
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".yaml") && !name.ends_with(".test.yaml") {
            out.push(path);
        }
    }
    Ok(())
}

/// Where users put their own profiles: `<user config dir>/Modemist/profiles`
/// (macOS: `~/Library/Application Support/Modemist/profiles`, Windows:
/// `%APPDATA%\Modemist\profiles`, else `$XDG_CONFIG_HOME` or `~/.config`).
pub fn default_dir() -> Result<PathBuf, Error> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let config = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(any(target_os = "macos", target_os = "ios")) {
        env("HOME").map(|h| h.join("Library").join("Application Support"))
    } else {
        env("XDG_CONFIG_HOME").filter(|p| p.is_absolute()).or_else(|| env("HOME").map(|h| h.join(".config")))
    };
    config
        .map(|d| d.join("Modemist").join("profiles"))
        .ok_or_else(|| Error::Load("no user config directory (HOME / APPDATA not set)".into()))
}

impl Registry {
    /// The built-in profiles plus those in `dir` (same id replaces the
    /// built-in one).
    pub fn with_user_dir(dir: &Path) -> Result<Registry, Error> {
        Registry::with_user(load_dir(dir)?)
    }
}
