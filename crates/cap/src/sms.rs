//! SMS: PDU mode, new messages announced with +CMTI and read one at a time,
//! a full listing on connect / after deletes / every 10 minutes, long
//! messages joined, an archive per SIM, and (with a persistent archive)
//! received messages removed from the module once they are safely archived.
//! A port of the Go `device/sms.go`.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use modemist_at::Session;
use modemist_baseline as base;
use modemist_sms as sms;
use modemist_store::{Listed, Part, Sent, hash_pdu};
use serde::Serialize;
use time::OffsetDateTime;

use crate::error::{Error, Result};
use crate::manager::{Inner, lock, scope_for};
use crate::types::{is_false, now, ser_opt_time, ser_time};

/// Parts of one long message arrive within this time; a later message
/// that happens to reuse the same reference starts a new group.
const GROUP_WINDOW: time::Duration = time::Duration::hours(72);

/// What the serve loop is asked to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SmsJob {
    /// Everything (after a delete, or when something may have changed).
    Full,
    /// The message a +CMTI announced: storage and index.
    One(String, i64),
}

/// Held while an SMS operation runs (they switch modes and storages).
#[derive(Default)]
pub(crate) struct SmsCtx {
    /// Parts whose removal from the module was tried on this connection
    /// (one try each).
    pub reclaim_tried: HashSet<String>,
}

/// Where one part of a message sits in the module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Location {
    pub storage: String,
    pub index: i64,
}

/// One message as the page shows it; long messages are already joined.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sms {
    /// `m-<hash>` received / stored, `s-<n>` sent.
    pub id: String,
    /// `in` or `out`.
    pub direction: String,
    /// `received`, `draft`, `sent`, `report`.
    pub status: String,
    #[serde(skip_serializing_if = "is_false")]
    pub unread: bool,
    pub peer: String,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_time")]
    pub time: Option<OffsetDateTime>,
    pub text: String,
    /// Parts expected.
    pub parts: u32,
    /// Parts present.
    pub have: u32,
    pub in_module: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<Location>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// The archive keys of the parts.
    #[serde(skip)]
    pub(crate) hashes: Vec<String>,
    /// For `s-` messages.
    #[serde(skip)]
    pub(crate) sent_id: u64,
}

impl Sms {
    fn new(id: String, direction: &str, status: &str) -> Sms {
        Sms {
            id,
            direction: direction.into(),
            status: status.into(),
            unread: false,
            peer: String::new(),
            time: None,
            text: String::new(),
            parts: 1,
            have: 1,
            in_module: false,
            locations: vec![],
            error: String::new(),
            hashes: vec![],
            sent_id: 0,
        }
    }
}

/// The current SIM's message list plus storage usage (`GET {m}/sms`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SmsBox {
    /// `iccid:…` / `imei:…`.
    pub sim: String,
    pub storage: base::Storage,
    /// Received messages are deleted from the module once they are safely
    /// in the archive (the module stores only 50–200).
    #[serde(skip_serializing_if = "is_false")]
    pub auto_clean: bool,
    /// Messages are not read in this mode.
    #[serde(skip_serializing_if = "is_false")]
    pub off: bool,
    pub messages: Vec<Sms>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(serialize_with = "ser_time")]
    pub updated_at: OffsetDateTime,
}

impl Default for SmsBox {
    fn default() -> SmsBox {
        SmsBox {
            sim: String::new(),
            storage: base::Storage::default(),
            auto_clean: false,
            off: false,
            messages: vec![],
            error: String::new(),
            updated_at: now(),
        }
    }
}

fn status_name(stat: i32) -> (&'static str, &'static str) {
    match stat {
        2 => ("out", "draft"),
        3 => ("out", "sent"),
        _ => ("in", "received"),
    }
}

fn text_of(m: &sms::Message) -> String {
    if m.kind == sms::MessageType::StatusReport {
        "[delivery report]".into()
    } else if m.alphabet == sms::Alphabet::EightBit {
        format!("[binary message, {} bytes]", m.binary.len())
    } else {
        m.text.clone()
    }
}

fn short_id(hash: &str) -> String {
    format!("m-{}", &hash[..hash.len().min(12)])
}

fn single(p: &Part, m: Option<&sms::Message>, text: String, error: String) -> Sms {
    let (dir, status) = status_name(p.stat);
    let mut x = Sms::new(short_id(&p.hash), dir, status);
    x.unread = p.unread;
    x.text = text;
    x.error = error;
    x.hashes = vec![p.hash.clone()];
    if let Some(m) = m {
        x.peer = m.peer.value.clone();
        x.time = m.service_center_time.map(|t| t.time);
        if m.kind == sms::MessageType::StatusReport {
            x.direction = "in".into();
            x.status = "report".into();
        }
    }
    if !p.storage.is_empty() {
        x.in_module = true;
        x.locations = vec![Location { storage: p.storage.clone(), index: p.index.into() }];
    }
    x
}

/// Decodes stored parts and joins long messages. Missing parts show as
/// "[…]" so nothing silently disappears.
pub(crate) fn build_messages(parts: &[Part]) -> Vec<Sms> {
    struct Decoded<'a> {
        p: &'a Part,
        m: sms::Message,
        when: OffsetDateTime,
        seq: u8,
        c: sms::Concatenation,
    }
    let mut out = Vec::new();
    let mut multi: Vec<Decoded> = Vec::new();
    for p in parts {
        let m = match sms::decode_hex_pdu(&p.pdu) {
            Ok(m) => m,
            Err(e) => {
                out.push(single(p, None, String::new(), format!("cannot decode: {e}")));
                continue;
            }
        };
        match m.header.as_ref().and_then(|h| h.concatenation) {
            None => {
                let t = text_of(&m);
                out.push(single(p, Some(&m), t, String::new()));
            }
            Some(c) => {
                let when = m.service_center_time.map(|t| t.time).unwrap_or(p.first_seen);
                multi.push(Decoded { p, m, when, seq: c.sequence, c });
            }
        }
    }

    // Group long-message parts: same sender, reference and size, close in time.
    multi.sort_by_key(|d| d.when);
    struct Group {
        key: String,
        anchor: OffsetDateTime,
        total: u8,
        seqs: HashSet<u8>,
        parts: Vec<usize>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (i, d) in multi.iter().enumerate() {
        let key = format!("{}|{}|{}|{}|{}", d.m.kind.as_str(), d.m.peer.value, d.c.reference, d.c.total, d.c.sixteen_bit);
        let g = groups
            .iter_mut()
            .position(|g| g.key == key && !g.seqs.contains(&d.seq) && d.when - g.anchor < GROUP_WINDOW);
        let g = match g {
            Some(g) => &mut groups[g],
            None => {
                groups.push(Group { key, anchor: d.when, total: d.c.total, seqs: HashSet::new(), parts: vec![] });
                groups.last_mut().unwrap()
            }
        };
        g.seqs.insert(d.seq);
        g.parts.push(i);
    }
    for g in &mut groups {
        g.parts.sort_by_key(|&i| multi[i].seq);
        let first = &multi[g.parts[0]];
        let mut x = single(first.p, Some(&first.m), String::new(), String::new());
        x.hashes.clear();
        x.locations.clear();
        x.in_module = false;
        x.unread = false;
        // The id comes from the part seen first, so it does not change when
        // later parts arrive.
        let id_part = g
            .parts
            .iter()
            .map(|&i| multi[i].p)
            .min_by(|a, b| a.first_seen.cmp(&b.first_seen).then_with(|| a.hash.cmp(&b.hash)))
            .unwrap();
        x.id = short_id(&id_part.hash);
        let mut text = String::new();
        let mut next: u32 = 1;
        for &i in &g.parts {
            let d = &multi[i];
            while next < d.seq.into() {
                text.push_str("[…]");
                next += 1;
            }
            text.push_str(&text_of(&d.m));
            next = u32::from(d.seq) + 1;
            x.hashes.push(d.p.hash.clone());
            x.unread |= d.p.unread;
            if !d.p.storage.is_empty() {
                x.in_module = true;
                x.locations.push(Location { storage: d.p.storage.clone(), index: d.p.index.into() });
            }
        }
        while next <= g.total.into() {
            text.push_str("[…]");
            next += 1;
        }
        x.text = text;
        x.parts = g.total.into();
        x.have = g.parts.len() as u32;
        out.push(x);
    }
    out
}

/// Newest first; messages without a time last, by id.
pub(crate) fn sort_messages(msgs: &mut [Sms]) {
    msgs.sort_by(|a, b| match (a.time, b.time) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.id.cmp(&b.id),
    });
}

/// A number for the concatenation reference of a long message.
fn random_u8() -> u8 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.finish() as u8
}

fn same_storage(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The values of a `+CNMI: 2,1,0,0,0` answer, for setting them again
/// unchanged; None unless they are plain numbers.
pub(crate) fn cnmi_values<S: AsRef<str>>(lines: &[S]) -> Option<String> {
    let line = lines.iter().map(|l| l.as_ref().trim()).find(|l| l.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("+CNMI:")))?;
    let v: String = line[6..].chars().filter(|c| !c.is_whitespace()).collect();
    let ok = !v.is_empty() && v.split(',').all(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()));
    ok.then_some(v)
}

impl Inner {
    /// The current message list.
    pub(crate) fn sms_box(&self) -> Arc<SmsBox> {
        lock(&self.sms_box).clone()
    }

    pub(crate) fn cur_scope(&self) -> String {
        lock(&self.scope).clone()
    }

    fn set_box(&self, mut b: SmsBox) {
        let snap = {
            let mut cur = lock(&self.sms_box);
            b.updated_at = cur.updated_at;
            if **cur == b {
                return;
            }
            b.updated_at = now();
            *cur = Arc::new(b);
            cur.clone()
        };
        self.publish(crate::types::EventKind::Sms(snap));
    }

    /// Reads the SIM's messages from the archive and publishes them.
    pub(crate) fn rebuild_box(&self, scope: &str, storage: base::Storage, err: &str) {
        if scope.is_empty() {
            self.set_box(SmsBox { error: err.into(), ..SmsBox::default() });
            return;
        }
        let mut msgs = build_messages(&self.store.parts(scope));
        for s in self.store.sent_messages(scope) {
            let mut x = Sms::new(format!("s-{}", s.id), "out", "sent");
            x.peer = s.peer;
            x.time = Some(s.time);
            x.text = s.text;
            x.parts = s.parts;
            x.have = s.parts;
            x.sent_id = s.id;
            msgs.push(x);
        }
        sort_messages(&mut msgs);
        self.set_box(SmsBox {
            sim: scope.into(),
            storage,
            auto_clean: self.auto_clean,
            messages: msgs,
            error: err.into(),
            ..SmsBox::default()
        });
    }

    /// New messages are stored and announced with +CMTI; false when the
    /// module does not take PDU mode.
    pub(crate) async fn sms_setup(&self, s: &Session) -> bool {
        let _g = self.sms.lock().await;
        if self.exec_ok(s, "AT+CMGF=0").await.is_none() {
            self.log("sms: module does not accept PDU mode (AT+CMGF=0); SMS disabled");
            return false;
        }
        if let Some(r) = self.exec_ok(s, "AT+CNMI?").await
            && let Ok((_, mt)) = base::parse_cnmi(&r.lines)
        {
            if mt != 1 {
                if self.exec_ok(s, "AT+CNMI=2,1,0,0,0").await.is_some() {
                    self.log(format!("sms: set AT+CNMI=2,1,0,0,0 so new messages are stored and announced (was mt={mt})"));
                }
            } else if let Some(cur) = cnmi_values(&r.lines) {
                // Already right, but set again as it is: some firmwares
                // announce +CMTI only on the port that set AT+CNMI last
                // (Fibocom's atrouter: inside an FM650, on its TCP port,
                // the capability heard no +CMTI until it did, 2026-12-11).
                self.exec_ok(s, &format!("AT+CNMI={cur}")).await;
            }
        }
        true
    }

    /// Re-reads the ICCID (the SIM may have been swapped) and returns the scope.
    async fn refresh_scope(&self, s: &Session) -> String {
        let mut id = self.state().identity;
        if let Some(r) = self.exec_ok(s, base::ICCID_COMMAND).await {
            let iccid = base::parse_iccid(&r.lines);
            if !iccid.is_empty() && iccid != id.iccid {
                id.iccid = iccid.clone();
                self.set_state(|st| st.identity.iccid = iccid);
            }
        }
        let scope = scope_for(&id);
        *lock(&self.scope) = scope.clone();
        scope
    }

    /// Lists the storage again when its count changed since the last
    /// listing (a message whose +CMTI went elsewhere, or one deleted by
    /// someone else).
    pub(crate) async fn sms_check(&self, s: &Session) {
        let st = self.read_storage(s).await;
        if st.name.is_empty() {
            return;
        }
        let known = self.sms_box().storage.clone();
        if st.used != known.used || !same_storage(&st.name, &known.name) {
            self.log(format!("sms: storage {} holds {} (was {}); listing it", st.name, st.used, known.used));
            self.full_sync(s, "").await;
        }
    }

    async fn read_storage(&self, s: &Session) -> base::Storage {
        match self.exec_ok(s, "AT+CPMS?").await {
            Some(r) => base::parse_cpms(&r.lines).unwrap_or_default(),
            None => base::Storage::default(),
        }
    }

    async fn select_storage(&self, s: &Session, mem: &str) -> bool {
        self.exec_ok(s, &format!("AT+CPMS=\"{mem}\"")).await.is_some()
    }

    async fn list_storage(&self, s: &Session, mem: &str) -> std::result::Result<Vec<Listed>, String> {
        let r = s.exec("AT+CMGL=4", Duration::from_secs(20)).await.map_err(|e| e.to_string())?;
        if !r.ok() {
            return Err(format!("AT+CMGL=4: {}", r.fin));
        }
        Ok(base::parse_cmgl(&r.lines)
            .into_iter()
            .map(|p| Listed { storage: mem.into(), index: p.index as i32, stat: p.stat as i32, pdu: p.pdu })
            .collect())
    }

    /// Deletes received messages from the module once they are in the
    /// archive, like SimHolder's cleanup: each slot is read again and
    /// deleted only if it still holds exactly the archived PDU (the module
    /// reuses slots), with AT+CMGD=<index>,0 (that slot only). One try per
    /// part per connection; a failure leaves the message where it is.
    /// Returns whether anything was deleted.
    pub(crate) async fn reclaim(&self, s: &Session, scope: &str, ctx: &mut SmsCtx) -> bool {
        if !self.auto_clean {
            return false;
        }
        let parts = self.store.parts(scope);
        let cur = self.read_storage(s).await.name;
        let mut in_mem = cur.clone();
        let mut cleared = Vec::new();
        for p in parts {
            if p.storage.is_empty() || (p.stat != 0 && p.stat != 1) || ctx.reclaim_tried.contains(&p.hash) {
                continue; // drafts / sent ones in the module are not ours to remove
            }
            ctx.reclaim_tried.insert(p.hash.clone());
            if !same_storage(&in_mem, &p.storage) {
                if !self.select_storage(s, &p.storage).await {
                    continue;
                }
                in_mem = p.storage.clone();
            }
            let Some(r) = self.exec_ok(s, &format!("AT+CMGR={}", p.index)).await else { continue };
            match base::parse_cmgr(&r.lines) {
                Some((_, pdu)) if hash_pdu(&pdu) == p.hash => {}
                _ => continue, // the slot holds something else now
            }
            match self.exec(s, &format!("AT+CMGD={},0", p.index)).await {
                Some(r) if r.ok() => cleared.push(p.hash.clone()),
                r => {
                    let fin = r.map(|r| r.fin).unwrap_or_else(|| "no answer".into());
                    self.log(format!(
                        "sms: could not delete {}:{} from the module ({fin}); it stays there",
                        p.storage, p.index
                    ));
                }
            }
        }
        if !cur.is_empty() && !same_storage(&in_mem, &cur) {
            self.select_storage(s, &cur).await;
        }
        if cleared.is_empty() {
            return false;
        }
        if let Err(e) = self.store.clear_location(scope, &cleared) {
            self.log(format!("sms: store: {e}"));
        }
        self.log(format!("sms: {} message part(s) archived and removed from the module", cleared.len()));
        true
    }

    /// Lists the read storage (and `extra_mem`, if a +CMTI named another
    /// one) and records it.
    pub(crate) async fn full_sync(&self, s: &Session, extra_mem: &str) {
        let mut ctx = self.sms.lock().await;
        if self.exec_ok(s, "AT+CMGF=0").await.is_none() {
            self.rebuild_box(&self.cur_scope(), base::Storage::default(), "module does not support PDU-mode SMS");
            return;
        }
        let scope = self.refresh_scope(s).await;
        let mut st = self.read_storage(s).await;
        let mut items = match self.list_storage(s, &st.name).await {
            Ok(items) => items,
            Err(e) => {
                self.rebuild_box(&scope, st, &e);
                return;
            }
        };
        let mut listed = vec![st.name.clone()];
        if !extra_mem.is_empty() && !st.name.is_empty() && !same_storage(extra_mem, &st.name) && self.select_storage(s, extra_mem).await {
            if let Ok(more) = self.list_storage(s, extra_mem).await {
                items.extend(more);
                listed.push(extra_mem.to_string());
            }
            self.select_storage(s, &st.name).await;
        }
        let mut err = String::new();
        match self.store.sync_parts(&scope, &listed, &items) {
            Err(e) => err = format!("store: {e}"),
            Ok(()) => {
                if self.reclaim(s, &scope, &mut ctx).await {
                    st = self.read_storage(s).await;
                }
            }
        }
        self.rebuild_box(&scope, st, &err);
    }

    /// Reads just the message a +CMTI announced; a full sync if the module
    /// will not read it on its own.
    pub(crate) async fn read_one(&self, s: &Session, mem: &str, index: i64) {
        if !self.try_read_one(s, mem, index).await {
            self.full_sync(s, mem).await;
        }
    }

    async fn try_read_one(&self, s: &Session, mem: &str, index: i64) -> bool {
        let mut ctx = self.sms.lock().await;
        if self.exec_ok(s, "AT+CMGF=0").await.is_none() {
            return false;
        }
        let scope = self.cur_scope();
        if scope.is_empty() {
            return false;
        }
        let st = self.read_storage(s).await;
        let switched = !mem.is_empty() && !st.name.is_empty() && !same_storage(mem, &st.name);
        if switched && !self.select_storage(s, mem).await {
            return false;
        }
        let r = self.exec_ok(s, &format!("AT+CMGR={index}")).await;
        if switched {
            self.select_storage(s, &st.name).await;
        }
        let Some((stat, pdu)) = r.and_then(|r| base::parse_cmgr(&r.lines)) else { return false };
        let where_ = if mem.is_empty() { st.name.clone() } else { mem.to_string() };
        let item = Listed { storage: where_, index: index as i32, stat: stat as i32, pdu };
        match self.store.sync_parts(&scope, &[], &[item]) {
            Err(e) => self.log(format!("sms: store: {e}")),
            Ok(()) => {
                self.reclaim(s, &scope, &mut ctx).await;
            }
        }
        let st = self.read_storage(s).await; // usage changed
        self.rebuild_box(&scope, st, "");
        true
    }

    fn find_sms(&self, id: &str) -> Option<Sms> {
        lock(&self.sms_box).messages.iter().find(|m| m.id == id).cloned()
    }

    /// Sends `text` to `number`, split into parts as needed, and records it.
    pub(crate) async fn send_sms(&self, number: &str, text: &str) -> Result<Sms> {
        let s = self.session()?;
        let number = number.trim();
        let parts = sms::encode_submit(&sms::SubmitOptions {
            destination: number.into(),
            text: text.into(),
            concat_reference: random_u8().into(),
            ..sms::SubmitOptions::default()
        })
        .map_err(|e| Error::BadRequest(format!("cannot send this message: {e}")))?;
        let _g = self.sms.lock().await;
        match s.exec("AT+CMGF=0", self.set.cmd_timeout).await {
            Ok(r) if r.ok() => {}
            Ok(r) => return Err(Error::Module(format!("AT+CMGF=0 failed: {}", r.fin))),
            Err(e) => return Err(e.into()),
        }
        let n = parts.len();
        for (i, p) in parts.iter().enumerate() {
            let mut give = || Some(p.hex.clone());
            let r = s
                .exec_prompt(&format!("AT+CMGS={}", p.tpdu_length), Duration::from_secs(90), Some(&mut give))
                .await
                .map_err(|e| match e {
                    modemist_at::Error::Io(m) => Error::Module(format!("part {}/{n}: {m}", i + 1)),
                    other => other.into(),
                })?;
            if !r.ok() {
                return Err(Error::Module(format!("part {}/{n}: {}", i + 1, r.fin)));
            }
        }
        let t = now();
        let scope = self.cur_scope();
        let id = match self.store.add_sent(&scope, Sent { id: 0, peer: number.into(), text: text.into(), parts: n as u32, time: t }) {
            Ok(id) => id,
            Err(e) => {
                self.log(format!("sms: sent, but could not record it: {e}"));
                0
            }
        };
        let b = self.sms_box();
        self.rebuild_box(&scope, b.storage.clone(), &b.error);
        let mut x = Sms::new(format!("s-{id}"), "out", "sent");
        x.peer = number.into();
        x.time = Some(t);
        x.text = text.into();
        x.parts = n as u32;
        x.have = n as u32;
        x.sent_id = id;
        Ok(x)
    }

    /// Deletes a message: from the module (all its parts) and from the
    /// archive. A message only in the archive can be deleted offline.
    pub(crate) async fn delete_sms(&self, id: &str) -> Result<()> {
        let target = self.find_sms(id).ok_or_else(|| Error::NotFound("message not found".into()))?;
        let scope = self.cur_scope();
        let b = self.sms_box();
        if target.sent_id > 0 {
            self.store.delete_sent(&scope, target.sent_id)?;
            self.rebuild_box(&scope, b.storage.clone(), &b.error);
            return Ok(());
        }
        if target.locations.is_empty() {
            self.store.delete_parts(&scope, &target.hashes)?;
            self.rebuild_box(&scope, b.storage.clone(), &b.error);
            return Ok(());
        }
        let s = self.session()?;
        let mut failed = Vec::new();
        {
            let _g = self.sms.lock().await;
            let cur = self.read_storage(&s).await.name;
            let mut by_storage: BTreeMap<String, Vec<i64>> = BTreeMap::new();
            for l in &target.locations {
                by_storage.entry(l.storage.clone()).or_default().push(l.index);
            }
            for (mem, idxs) in by_storage {
                let switched = !cur.is_empty() && !same_storage(&cur, &mem);
                if switched {
                    self.select_storage(&s, &mem).await;
                }
                for idx in idxs {
                    match self.exec(&s, &format!("AT+CMGD={idx}")).await {
                        Some(r) if r.ok() => {}
                        r => failed.push(format!("{mem}:{idx} ({})", r.map(|r| r.fin).unwrap_or_else(|| "no answer".into()))),
                    }
                }
                if switched {
                    self.select_storage(&s, &cur).await;
                }
            }
        }
        if failed.is_empty() {
            self.store.delete_parts(&scope, &target.hashes)?;
            // the list changes now; the full listing below brings the usage
            self.rebuild_box(&scope, b.storage.clone(), &b.error);
        }
        let _ = self.sms_tx.try_send(SmsJob::Full); // re-check what is left in the module
        if !failed.is_empty() {
            return Err(Error::Module(format!("could not delete {}; kept in the archive", failed.join(", "))));
        }
        Ok(())
    }

    /// Clears the unread mark of a message.
    pub(crate) fn mark_sms_read(&self, id: &str) -> Result<()> {
        let target = self.find_sms(id).ok_or_else(|| Error::NotFound("message not found".into()))?;
        if target.sent_id > 0 || !target.unread {
            return Ok(());
        }
        let scope = self.cur_scope();
        self.store.mark_read(&scope, &target.hashes)?;
        let b = self.sms_box();
        self.rebuild_box(&scope, b.storage.clone(), &b.error);
        Ok(())
    }
}
