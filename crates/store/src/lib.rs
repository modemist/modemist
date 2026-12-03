//! Modemist's own data: an archive of SMS parts read from the module, the
//! messages sent from Modemist, read marks, and the call log. Everything is
//! kept per SIM (`scope`, e.g. `iccid:…`), so swapping SIM cards shows each
//! card's own messages. Port of the Go `store` package (bbolt → redb).
//!
//! The whole archive is small (hundreds of messages), so it is held in
//! memory and written through to the file record by record. Nothing is
//! written when nothing changed: inside a module every write wears flash.
//!
//! File layout (redb, schema 1): table `meta` (`schema` → "1"), and tables
//! `parts` (`(scope, sha256 of PDU)` → JSON Part), `sent` (`(scope, id)` →
//! JSON Sent), `calls` (`(scope, id)` → JSON CallRecord), `seq` (`(scope,
//! kind)` → last id).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

const SCHEMA: &str = "1";
const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
const PARTS: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("parts");
const SENT: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("sent");
const CALLS: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("calls");
const SEQ: TableDefinition<(&str, &str), u64> = TableDefinition::new("seq");

/// Something went wrong with the archive file.
#[derive(Debug)]
pub enum Error {
    /// Another process has the file open.
    InUse(PathBuf),
    /// The file was written by a newer Modemist.
    Schema(String),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::InUse(p) => write!(f, "store: database is in use by another process: {}", p.display()),
            Error::Schema(s) => write!(f, "store: unknown schema {s:?} (newer Modemist?)"),
            Error::Other(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for Error {}

fn other(e: impl std::fmt::Display) -> Error {
    Error::Other(e.to_string())
}

pub type Result<T> = std::result::Result<T, Error>;

/// One stored SMS PDU.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    #[serde(skip)]
    pub hash: String,
    pub pdu: String,
    /// 27.005 `<stat>` when first seen.
    pub stat: i32,
    /// Not yet opened in the UI.
    pub unread: bool,
    /// Where it is in the module now; "" = only in the archive.
    pub storage: String,
    pub index: i32,
    #[serde(with = "time::serde::rfc3339")]
    pub first_seen: OffsetDateTime,
}

/// One PDU just read from the module's storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub storage: String,
    pub index: i32,
    pub stat: i32,
    pub pdu: String,
}

/// A message sent from Modemist (modules do not keep those).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    #[serde(skip)]
    pub id: u64,
    pub peer: String,
    pub text: String,
    pub parts: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
}

/// One call in the log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallRecord {
    pub id: u64,
    /// "in" or "out".
    pub direction: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub number: String,
    /// Ringing or dialling began.
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "time::serde::rfc3339::option")]
    pub answered_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
    /// ongoing, answered, missed, rejected (incoming, hung up here),
    /// cancelled (outgoing, hung up before answer), busy, no_answer, failed.
    pub result: String,
    /// A missed call nobody looked at yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new: bool,
}

/// The key of a part: the same PDU read twice is the same part.
pub fn hash_pdu(pdu: &str) -> String {
    let d = Sha256::digest(pdu.trim().to_uppercase().as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Default)]
struct Sim {
    parts: BTreeMap<String, Part>,
    sent: BTreeMap<u64, Sent>,
    calls: BTreeMap<u64, CallRecord>,
    sent_seq: u64,
    call_seq: u64,
}

/// One change to write to the file.
enum Write {
    Part(String, Option<Part>),
    Sent(u64, Option<Sent>),
    Call(u64, Option<CallRecord>),
    Seq(&'static str, u64),
}

/// The archive: in memory only, or backed by a file.
pub struct Store {
    sims: Mutex<BTreeMap<String, Sim>>,
    db: Option<Database>,
    path: Option<PathBuf>,
}

impl Store {
    /// An archive that keeps nothing on disk.
    pub fn memory() -> Store {
        Store { sims: Mutex::new(BTreeMap::new()), db: None, path: None }
    }

    /// Opens (creating if needed) the archive file. The file holds message
    /// text, so it is created readable by the owner only.
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(other)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        let db = match Database::create(path) {
            Ok(db) => db,
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Err(Error::InUse(path.to_path_buf())),
            Err(e) => return Err(other(e)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let mut sims: BTreeMap<String, Sim> = BTreeMap::new();
        let schema_ok = {
            let r = db.begin_read().map_err(other)?;
            match r.open_table(META) {
                Ok(t) => match t.get("schema").map_err(other)? {
                    Some(v) if v.value() != SCHEMA => return Err(Error::Schema(v.value().to_string())),
                    Some(_) => true,
                    None => false,
                },
                Err(redb::TableError::TableDoesNotExist(_)) => false,
                Err(e) => return Err(other(e)),
            }
        };
        if !schema_ok {
            let w = db.begin_write().map_err(other)?;
            {
                w.open_table(META).map_err(other)?.insert("schema", SCHEMA).map_err(other)?;
                w.open_table(PARTS).map_err(other)?;
                w.open_table(SENT).map_err(other)?;
                w.open_table(CALLS).map_err(other)?;
                w.open_table(SEQ).map_err(other)?;
            }
            w.commit().map_err(other)?;
        }
        {
            let r = db.begin_read().map_err(other)?;
            for row in r.open_table(PARTS).map_err(other)?.iter().map_err(other)? {
                let (k, v) = row.map_err(other)?;
                let (scope, hash) = k.value();
                let mut p: Part = serde_json::from_slice(v.value()).map_err(other)?;
                p.hash = hash.to_string();
                sims.entry(scope.to_string()).or_default().parts.insert(hash.to_string(), p);
            }
            for row in r.open_table(SENT).map_err(other)?.iter().map_err(other)? {
                let (k, v) = row.map_err(other)?;
                let (scope, id) = k.value();
                let mut m: Sent = serde_json::from_slice(v.value()).map_err(other)?;
                m.id = id;
                sims.entry(scope.to_string()).or_default().sent.insert(id, m);
            }
            for row in r.open_table(CALLS).map_err(other)?.iter().map_err(other)? {
                let (k, v) = row.map_err(other)?;
                let (scope, id) = k.value();
                let mut c: CallRecord = serde_json::from_slice(v.value()).map_err(other)?;
                c.id = id;
                sims.entry(scope.to_string()).or_default().calls.insert(id, c);
            }
            for row in r.open_table(SEQ).map_err(other)?.iter().map_err(other)? {
                let (k, v) = row.map_err(other)?;
                let (scope, kind) = k.value();
                let sim = sims.entry(scope.to_string()).or_default();
                match kind {
                    "sent" => sim.sent_seq = v.value(),
                    "calls" => sim.call_seq = v.value(),
                    _ => {}
                }
            }
        }
        Ok(Store { sims: Mutex::new(sims), db: Some(db), path: Some(path.to_path_buf()) })
    }

    /// Whether the archive is kept on disk (received messages are only
    /// removed from the module when it is).
    pub fn persistent(&self) -> bool {
        self.db.is_some()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn write(&self, scope: &str, changes: Vec<Write>) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        if changes.is_empty() {
            return Ok(());
        }
        let w = db.begin_write().map_err(other)?;
        {
            let mut parts = w.open_table(PARTS).map_err(other)?;
            let mut sent = w.open_table(SENT).map_err(other)?;
            let mut calls = w.open_table(CALLS).map_err(other)?;
            let mut seq = w.open_table(SEQ).map_err(other)?;
            for c in changes {
                match c {
                    Write::Part(h, Some(p)) => {
                        parts.insert((scope, h.as_str()), serde_json::to_vec(&p).map_err(other)?.as_slice()).map_err(other)?;
                    }
                    Write::Part(h, None) => {
                        parts.remove((scope, h.as_str())).map_err(other)?;
                    }
                    Write::Sent(id, Some(m)) => {
                        sent.insert((scope, id), serde_json::to_vec(&m).map_err(other)?.as_slice()).map_err(other)?;
                    }
                    Write::Sent(id, None) => {
                        sent.remove((scope, id)).map_err(other)?;
                    }
                    Write::Call(id, Some(c)) => {
                        calls.insert((scope, id), serde_json::to_vec(&c).map_err(other)?.as_slice()).map_err(other)?;
                    }
                    Write::Call(id, None) => {
                        calls.remove((scope, id)).map_err(other)?;
                    }
                    Write::Seq(kind, v) => {
                        seq.insert((scope, kind), v).map_err(other)?;
                    }
                }
            }
        }
        w.commit().map_err(other)
    }

    /// Records PDUs just read from the module.
    ///
    /// New parts are added (unread if the module had them unread) and known
    /// parts get their current location. If `listed_storages` names the
    /// storages that were listed completely, parts that were in one of them
    /// but are gone now stay in the archive without a location. Pass an
    /// empty slice after reading single messages.
    ///
    /// A new part already archived under another SIM is left there: the
    /// module's own storage ("ME") keeps messages across SIM swaps, and they
    /// belong to the SIM that received them.
    pub fn sync_parts(&self, scope: &str, listed_storages: &[String], items: &[Listed]) -> Result<()> {
        let now = OffsetDateTime::now_utc();
        let mut sims = self.sims.lock().unwrap();
        let in_other_sim = |sims: &BTreeMap<String, Sim>, key: &str| {
            sims.iter().any(|(name, s)| name != scope && s.parts.contains_key(key))
        };
        let mut changes: Vec<(String, Part)> = vec![];
        let mut seen = std::collections::HashSet::new();
        for it in items {
            let key = hash_pdu(&it.pdu);
            if !seen.insert(key.clone()) {
                continue;
            }
            let existing = sims.get(scope).and_then(|s| s.parts.get(&key)).cloned();
            let mut p = match existing {
                Some(p) => {
                    if p.storage == it.storage && p.index == it.index {
                        continue;
                    }
                    p
                }
                None => {
                    if in_other_sim(&sims, &key) {
                        continue;
                    }
                    Part {
                        hash: key.clone(),
                        pdu: it.pdu.trim().to_uppercase(),
                        stat: it.stat,
                        unread: it.stat == 0,
                        storage: String::new(),
                        index: 0,
                        first_seen: now,
                    }
                }
            };
            p.storage = it.storage.clone();
            p.index = it.index;
            changes.push((key, p));
        }
        if !listed_storages.is_empty() {
            let listed: Vec<String> = listed_storages.iter().map(|s| s.to_uppercase()).collect();
            if let Some(sim) = sims.get(scope) {
                for (k, p) in &sim.parts {
                    if !seen.contains(k) && !p.storage.is_empty() && listed.contains(&p.storage.to_uppercase()) {
                        let mut p = p.clone();
                        p.storage.clear();
                        p.index = -1;
                        changes.push((k.clone(), p));
                    }
                }
            }
        }
        if changes.is_empty() {
            return Ok(());
        }
        let writes = changes.iter().map(|(k, p)| Write::Part(k.clone(), Some(p.clone()))).collect();
        self.write(scope, writes)?;
        let sim = sims.entry(scope.to_string()).or_default();
        for (k, p) in changes {
            sim.parts.insert(k, p);
        }
        Ok(())
    }

    /// Every stored part of a SIM.
    pub fn parts(&self, scope: &str) -> Vec<Part> {
        let sims = self.sims.lock().unwrap();
        sims.get(scope).map(|s| s.parts.values().cloned().collect()).unwrap_or_default()
    }

    fn update_parts(&self, scope: &str, hashes: &[String], f: impl Fn(&mut Part) -> bool) -> Result<()> {
        let mut sims = self.sims.lock().unwrap();
        let Some(sim) = sims.get_mut(scope) else { return Ok(()) };
        let mut changed = vec![];
        for h in hashes {
            if let Some(p) = sim.parts.get(h) {
                let mut q = p.clone();
                if f(&mut q) {
                    changed.push((h.clone(), q));
                }
            }
        }
        self.write(scope, changed.iter().map(|(h, p)| Write::Part(h.clone(), Some(p.clone()))).collect())?;
        for (h, p) in changed {
            sim.parts.insert(h, p);
        }
        Ok(())
    }

    /// Clears the unread mark of the given parts.
    pub fn mark_read(&self, scope: &str, hashes: &[String]) -> Result<()> {
        self.update_parts(scope, hashes, |p| std::mem::replace(&mut p.unread, false))
    }

    /// Records that the parts are no longer in the module (they were deleted
    /// there after being archived).
    pub fn clear_location(&self, scope: &str, hashes: &[String]) -> Result<()> {
        self.update_parts(scope, hashes, |p| {
            if p.storage.is_empty() {
                return false;
            }
            p.storage.clear();
            p.index = 0;
            true
        })
    }

    /// Removes parts from the archive.
    pub fn delete_parts(&self, scope: &str, hashes: &[String]) -> Result<()> {
        let mut sims = self.sims.lock().unwrap();
        let Some(sim) = sims.get_mut(scope) else { return Ok(()) };
        let gone: Vec<String> = hashes.iter().filter(|h| sim.parts.contains_key(*h)).cloned().collect();
        self.write(scope, gone.iter().map(|h| Write::Part(h.clone(), None)).collect())?;
        for h in gone {
            sim.parts.remove(&h);
        }
        Ok(())
    }

    /// Records a sent message and returns its id.
    pub fn add_sent(&self, scope: &str, mut m: Sent) -> Result<u64> {
        let mut sims = self.sims.lock().unwrap();
        let sim = sims.entry(scope.to_string()).or_default();
        let id = sim.sent_seq + 1;
        m.id = id;
        self.write(scope, vec![Write::Sent(id, Some(m.clone())), Write::Seq("sent", id)])?;
        sim.sent_seq = id;
        sim.sent.insert(id, m);
        Ok(id)
    }

    /// A SIM's sent messages, oldest first.
    pub fn sent_messages(&self, scope: &str) -> Vec<Sent> {
        let sims = self.sims.lock().unwrap();
        sims.get(scope).map(|s| s.sent.values().cloned().collect()).unwrap_or_default()
    }

    /// Removes a sent message; false if it did not exist.
    pub fn delete_sent(&self, scope: &str, id: u64) -> Result<bool> {
        let mut sims = self.sims.lock().unwrap();
        let Some(sim) = sims.get_mut(scope) else { return Ok(false) };
        if !sim.sent.contains_key(&id) {
            return Ok(false);
        }
        self.write(scope, vec![Write::Sent(id, None)])?;
        sim.sent.remove(&id);
        Ok(true)
    }

    /// Records a call and returns its id.
    pub fn add_call(&self, scope: &str, mut c: CallRecord) -> Result<u64> {
        let mut sims = self.sims.lock().unwrap();
        let sim = sims.entry(scope.to_string()).or_default();
        let id = sim.call_seq + 1;
        c.id = id;
        self.write(scope, vec![Write::Call(id, Some(c.clone())), Write::Seq("calls", id)])?;
        sim.call_seq = id;
        sim.calls.insert(id, c);
        Ok(id)
    }

    /// Rewrites a call (by `c.id`); false if it does not exist. Nothing is
    /// written when it did not change.
    pub fn update_call(&self, scope: &str, c: CallRecord) -> Result<bool> {
        let mut sims = self.sims.lock().unwrap();
        let Some(sim) = sims.get_mut(scope) else { return Ok(false) };
        match sim.calls.get(&c.id) {
            None => return Ok(false),
            Some(old) if *old == c => return Ok(true),
            Some(_) => {}
        }
        self.write(scope, vec![Write::Call(c.id, Some(c.clone()))])?;
        sim.calls.insert(c.id, c);
        Ok(true)
    }

    /// A SIM's calls, oldest first.
    pub fn calls(&self, scope: &str) -> Vec<CallRecord> {
        let sims = self.sims.lock().unwrap();
        sims.get(scope).map(|s| s.calls.values().cloned().collect()).unwrap_or_default()
    }

    /// Removes a call from the log; false if it did not exist.
    pub fn delete_call(&self, scope: &str, id: u64) -> Result<bool> {
        let mut sims = self.sims.lock().unwrap();
        let Some(sim) = sims.get_mut(scope) else { return Ok(false) };
        if !sim.calls.contains_key(&id) {
            return Ok(false);
        }
        self.write(scope, vec![Write::Call(id, None)])?;
        sim.calls.remove(&id);
        Ok(true)
    }

    /// Clears the "new" mark of every missed call; nothing is written when
    /// none is marked.
    pub fn mark_calls_seen(&self, scope: &str) -> Result<()> {
        let mut sims = self.sims.lock().unwrap();
        let Some(sim) = sims.get_mut(scope) else { return Ok(()) };
        let marked: Vec<CallRecord> = sim
            .calls
            .values()
            .filter(|c| c.new)
            .map(|c| CallRecord { new: false, ..c.clone() })
            .collect();
        self.write(scope, marked.iter().map(|c| Write::Call(c.id, Some(c.clone()))).collect())?;
        for c in marked {
            sim.calls.insert(c.id, c);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(storage: &str, index: i32, stat: i32, pdu: &str) -> Listed {
        Listed { storage: storage.into(), index, stat, pdu: pdu.into() }
    }

    fn both() -> Vec<(Store, Option<tempfile::TempDir>)> {
        let dir = tempfile::tempdir().unwrap();
        let file = Store::open(&dir.path().join("m.redb")).unwrap();
        vec![(Store::memory(), None), (file, Some(dir))]
    }

    #[test]
    fn sync_marks_and_locations() {
        for (s, _d) in both() {
            let sc = "iccid:1";
            s.sync_parts(sc, &["ME".into()], &[listed("ME", 0, 0, "aa"), listed("ME", 1, 1, "BB")]).unwrap();
            let mut ps = s.parts(sc);
            ps.sort_by_key(|p| p.index);
            assert_eq!(ps.len(), 2);
            assert!(ps[0].unread && !ps[1].unread);
            assert_eq!(ps[0].pdu, "AA");
            assert_eq!(ps[0].hash, hash_pdu("aa"));
            // "BB" gone from a full listing: kept without a location.
            s.sync_parts(sc, &["ME".into()], &[listed("ME", 0, 0, "AA")]).unwrap();
            let bb = s.parts(sc).into_iter().find(|p| p.pdu == "BB").unwrap();
            assert_eq!(bb.storage, "");
            s.mark_read(sc, &[hash_pdu("AA")]).unwrap();
            assert!(!s.parts(sc).iter().any(|p| p.unread));
            s.clear_location(sc, &[hash_pdu("AA")]).unwrap();
            s.delete_parts(sc, &[hash_pdu("BB")]).unwrap();
            let ps = s.parts(sc);
            assert_eq!(ps.len(), 1);
            assert_eq!(ps[0].storage, "");
            // Another SIM does not take over a part archived for the first.
            s.sync_parts("iccid:2", &[], &[listed("ME", 0, 0, "AA")]).unwrap();
            assert!(s.parts("iccid:2").is_empty());
        }
    }

    #[test]
    fn sent_and_calls() {
        for (s, _d) in both() {
            let sc = "iccid:1";
            let t = OffsetDateTime::now_utc();
            let a = s.add_sent(sc, Sent { id: 0, peer: "10086".into(), text: "x".into(), parts: 1, time: t }).unwrap();
            let b = s.add_sent(sc, Sent { id: 0, peer: "10086".into(), text: "y".into(), parts: 1, time: t }).unwrap();
            assert_eq!((a, b), (1, 2));
            assert!(s.delete_sent(sc, a).unwrap());
            assert!(!s.delete_sent(sc, a).unwrap());
            assert_eq!(s.sent_messages(sc).len(), 1);
            let rec = CallRecord {
                id: 0,
                direction: "in".into(),
                number: "10010".into(),
                started_at: t,
                answered_at: None,
                ended_at: Some(t),
                result: "missed".into(),
                new: true,
            };
            let id = s.add_call(sc, rec.clone()).unwrap();
            s.mark_calls_seen(sc).unwrap();
            assert!(!s.calls(sc)[0].new);
            assert!(s.update_call(sc, CallRecord { id, result: "answered".into(), ..rec.clone() }).unwrap());
            assert!(s.delete_call(sc, id).unwrap());
            assert!(s.calls(sc).is_empty());
        }
    }

    #[test]
    fn survives_reopen_and_refuses_a_second_opener() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("m.redb");
        {
            let s = Store::open(&path).unwrap();
            s.sync_parts("iccid:1", &[], &[listed("ME", 3, 0, "CC")]).unwrap();
            s.add_sent("iccid:1", Sent { id: 0, peer: "1".into(), text: "t".into(), parts: 1, time: OffsetDateTime::now_utc() }).unwrap();
            assert!(matches!(Store::open(&path), Err(Error::InUse(_))));
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.parts("iccid:1")[0].index, 3);
        let id = s.add_sent("iccid:1", Sent { id: 0, peer: "1".into(), text: "u".into(), parts: 1, time: OffsetDateTime::now_utc() }).unwrap();
        assert_eq!(id, 2, "sequence survives");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn call_json() {
        let t = OffsetDateTime::from_unix_timestamp(1_764_750_000).unwrap();
        let c = CallRecord {
            id: 4,
            direction: "out".into(),
            number: String::new(),
            started_at: t,
            answered_at: None,
            ended_at: None,
            result: "ongoing".into(),
            new: false,
        };
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"id":4,"direction":"out","started_at":"2025-12-03T08:20:00Z","result":"ongoing"}"#
        );
    }
}
