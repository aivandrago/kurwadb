//! Hash-chained, append-only streams (an audit log). Rows stay on disk; memory holds 16 bytes a row (offset, time).
//!
//! **Retention** (ADR 0017 §5.1, need 3): `Chain::checkpoint(upto)` closes the rows up to `upto` with a checkpoint
//! (the hash and time of row `upto`, how many rows it covers, the id of the checkpoint before, optionally an
//! HMAC-SHA256 signature with a key the caller holds) and removes those rows from the chain file (optionally moving
//! them to an archive file first). The rest of the chain still verifies: from the checkpoint's hash on. Checkpoints
//! are themselves a chain (`prev` = the id of the one before), kept in `chain-<name>.ckpt`.
//!
//! The hash of a row is SHA-256 of a canonical JSON text that is byte-for-byte what devops-operator's audit chain
//! hashes today (`canonicalJson({seq, at, task, actor, kind, data, prev})`, keys sorted), so an existing chain is
//! imported row by row and verified, and both stores agree on every hash. `data` is given already as canonical JSON.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::enc::{R, W};
use crate::log::Log;
use crate::Error;

pub const GENESIS: [u8; 32] = [0u8; 32];

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub seq: u64,
    pub at: i64,
    pub task: Option<String>,
    pub actor: String,
    pub kind: String,
    /// canonical JSON text ("null" when there is none)
    pub data: String,
    pub prev: [u8; 32],
    pub hash: [u8; 32],
}

pub fn hex(b: &[u8; 32]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

pub fn unhex(s: &str) -> Result<[u8; 32], Error> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return Err(Error::Invalid("a hash is 64 hex digits".into()));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let d = |c: u8| -> Result<u8, Error> {
            match c {
                b'0'..=b'9' => Ok(c - b'0'),
                b'a'..=b'f' => Ok(c - b'a' + 10),
                _ => Err(Error::Invalid("a hash is lower-case hex".into())),
            }
        };
        out[i] = d(b[2 * i])? << 4 | d(b[2 * i + 1])?;
    }
    Ok(out)
}

/// A JSON string exactly as JavaScript's JSON.stringify writes it.
pub fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The text that is hashed: canonical JSON with the keys in sorted order.
pub fn canonical(seq: u64, at: i64, task: Option<&str>, actor: &str, kind: &str, data: &str, prev: &[u8; 32]) -> String {
    let mut s = String::with_capacity(96 + actor.len() + kind.len() + data.len());
    s.push_str("{\"actor\":");
    json_str(&mut s, actor);
    s.push_str(",\"at\":");
    s.push_str(&at.to_string());
    s.push_str(",\"data\":");
    s.push_str(data);
    s.push_str(",\"kind\":");
    json_str(&mut s, kind);
    s.push_str(",\"prev\":\"");
    s.push_str(&hex(prev));
    s.push_str("\",\"seq\":");
    s.push_str(&seq.to_string());
    s.push_str(",\"task\":");
    match task {
        Some(t) => json_str(&mut s, t),
        None => s.push_str("null"),
    }
    s.push('}');
    s
}

pub fn row_hash(seq: u64, at: i64, task: Option<&str>, actor: &str, kind: &str, data: &str, prev: &[u8; 32]) -> [u8; 32] {
    Sha256::digest(canonical(seq, at, task, actor, kind, data, prev).as_bytes()).into()
}

pub(crate) fn encode(r: &Row) -> Vec<u8> {
    let mut w = W::default();
    w.u64(r.seq).i64(r.at).opt_str(r.task.as_deref()).str(&r.actor).str(&r.kind).str(&r.data).raw(&r.prev).raw(&r.hash);
    w.0
}

pub(crate) fn decode(b: &[u8]) -> Result<Row, Error> {
    let mut r = R::new(b);
    let row = Row { seq: r.u64()?, at: r.i64()?, task: r.opt_str()?, actor: r.str()?, kind: r.str()?, data: r.str()?, prev: r.arr32()?, hash: r.arr32()? };
    if !r.done() {
        return Err(Error::Corrupt("a chain row has trailing bytes".into()));
    }
    Ok(row)
}

/// A row borrowed from the buffer it was read into (`Chain::read_each`): no allocation a row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowRef<'a> {
    pub seq: u64,
    pub at: i64,
    pub task: Option<&'a str>,
    pub actor: &'a str,
    pub kind: &'a str,
    pub data: &'a str,
    pub prev: &'a [u8; 32],
    pub hash: &'a [u8; 32],
}

impl RowRef<'_> {
    pub fn to_row(&self) -> Row {
        Row { seq: self.seq, at: self.at, task: self.task.map(str::to_string), actor: self.actor.to_string(), kind: self.kind.to_string(), data: self.data.to_string(), prev: *self.prev, hash: *self.hash }
    }
}

fn utf8(b: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(b).map_err(|_| Error::Corrupt("text is not UTF-8".into()))
}

pub(crate) fn decode_ref(b: &[u8]) -> Result<RowRef<'_>, Error> {
    let mut r = R::new(b);
    let seq = r.u64()?;
    let at = r.i64()?;
    let task = match r.u8()? {
        0 => None,
        1 => Some(utf8(r.bytes()?)?),
        _ => return Err(Error::Corrupt("bad option tag".into())),
    };
    let actor = utf8(r.bytes()?)?;
    let kind = utf8(r.bytes()?)?;
    let data = utf8(r.bytes()?)?;
    let prev: &[u8; 32] = r.take(32)?.try_into().unwrap();
    let hash: &[u8; 32] = r.take(32)?.try_into().unwrap();
    if !r.done() {
        return Err(Error::Corrupt("a chain row has trailing bytes".into()));
    }
    Ok(RowRef { seq, at, task, actor, kind, data, prev, hash })
}

pub struct Chain {
    log: Log,
    /// Offsets and times of rows `base + 1 ..= len()`.
    offsets: Vec<u64>,
    ats: Vec<i64>,
    last: [u8; 32],
    /// Rows `1 ..= base` are behind the last checkpoint (removed from the chain file).
    base: u64,
    ckpts: Vec<Checkpoint>,
    ckpt_log: Option<Log>,
    /// fsync each row before it is acknowledged (off for a cluster replica: its log is the replicated one).
    pub(crate) sync: bool,
}

#[derive(Debug, PartialEq)]
pub struct Verify {
    pub ok: bool,
    /// The last seq verified (the chain's length when it is whole).
    pub rows: u64,
    pub broken_at: Option<u64>,
    pub reason: Option<String>,
    /// The first row verified (1, or the row after the last checkpoint).
    pub from: u64,
    /// Checkpoints whose links were verified.
    pub checkpoints: u64,
    /// Signed checkpoints whose key was not given (their link is checked, their signature not).
    pub unchecked: u64,
}

/// A checkpoint closes rows `..= seq` of a chain: their tail is gone from the chain file, the rest verifies from
/// `hash`. `id` = SHA-256 of `checkpoint_canonical(...)`; `sig` = HMAC-SHA256(key, the same text) when `key_id` is
/// not empty, else zeros.
#[derive(Clone, Debug, PartialEq)]
pub struct Checkpoint {
    pub seq: u64,
    /// The hash of row `seq`.
    pub hash: [u8; 32],
    /// The time of row `seq`.
    pub at: i64,
    /// When the checkpoint was made (ms since the epoch).
    pub made: i64,
    /// Rows this checkpoint closed (seq minus the seq of the one before).
    pub rows: u64,
    /// The id of the checkpoint before (zeros for the first).
    pub prev: [u8; 32],
    pub key_id: String,
    pub sig: [u8; 32],
    pub id: [u8; 32],
}

/// The text a checkpoint's id and signature are made of: canonical JSON, keys sorted.
pub fn checkpoint_canonical(seq: u64, hash: &[u8; 32], at: i64, made: i64, rows: u64, prev: &[u8; 32], key_id: &str) -> String {
    let mut s = String::with_capacity(220);
    s.push_str("{\"at\":");
    s.push_str(&at.to_string());
    s.push_str(",\"hash\":\"");
    s.push_str(&hex(hash));
    s.push_str("\",\"key\":");
    json_str(&mut s, key_id);
    s.push_str(",\"made\":");
    s.push_str(&made.to_string());
    s.push_str(",\"prev\":\"");
    s.push_str(&hex(prev));
    s.push_str("\",\"rows\":");
    s.push_str(&rows.to_string());
    s.push_str(",\"seq\":");
    s.push_str(&seq.to_string());
    s.push('}');
    s
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new().chain_update(ipad).chain_update(msg).finalize();
    Sha256::new().chain_update(opad).chain_update(inner).finalize().into()
}

impl Checkpoint {
    fn canonical(&self) -> String {
        checkpoint_canonical(self.seq, &self.hash, self.at, self.made, self.rows, &self.prev, &self.key_id)
    }
    /// Whether the signature holds for this key (constant time over the 32 bytes).
    pub fn signed_by(&self, key: &[u8]) -> bool {
        let m = hmac_sha256(key, self.canonical().as_bytes());
        m.iter().zip(self.sig.iter()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
    }
}

fn encode_ckpt(c: &Checkpoint) -> Vec<u8> {
    let mut w = W::default();
    w.u64(c.seq).raw(&c.hash).i64(c.at).i64(c.made).u64(c.rows).raw(&c.prev).str(&c.key_id).raw(&c.sig).raw(&c.id);
    w.0
}

fn decode_ckpt(b: &[u8]) -> Result<Checkpoint, Error> {
    let mut r = R::new(b);
    let c = Checkpoint { seq: r.u64()?, hash: r.arr32()?, at: r.i64()?, made: r.i64()?, rows: r.u64()?, prev: r.arr32()?, key_id: r.str()?, sig: r.arr32()?, id: r.arr32()? };
    if !r.done() {
        return Err(Error::Corrupt("a checkpoint has trailing bytes".into()));
    }
    Ok(c)
}

/// Rows copied a read when a chain file is written again (bounds the buffer).
const COPY_ROWS: usize = 4096;

impl Chain {
    pub fn open(path: &Path) -> Result<(Chain, u64), Error> {
        Chain::open_with(path, false)
    }

    /// Open an existing chain without writing to it (see `Log::open_read_only`); appending to it fails.
    pub fn open_read_only(path: &Path) -> Result<(Chain, u64), Error> {
        Chain::open_with(path, true)
    }

    fn open_with(path: &Path, read_only: bool) -> Result<(Chain, u64), Error> {
        // the checkpoints first: they say where the chain file starts
        let cp = ckpt_path(path);
        let mut ckpts: Vec<Checkpoint> = Vec::new();
        let mut ckpt_log = None;
        if cp.exists() {
            let mut bad: Option<String> = None;
            let visit = |_: u64, b: &[u8]| {
                let c = decode_ckpt(b)?;
                let (pseq, pid) = ckpts.last().map_or((0, GENESIS), |p| (p.seq, p.id));
                let id: [u8; 32] = Sha256::digest(c.canonical().as_bytes()).into();
                if c.prev != pid || c.seq <= pseq || c.rows != c.seq - pseq || c.id != id {
                    bad.get_or_insert(format!("{}: checkpoint {} does not follow the one before", cp.display(), ckpts.len() + 1));
                }
                ckpts.push(c);
                Ok(())
            };
            let (l, _) = if read_only { Log::open_read_only(&cp, visit)? } else { Log::open(&cp, visit)? };
            if let Some(b) = bad {
                return Err(Error::Corrupt(b));
            }
            ckpt_log = Some(l);
        }
        let (base, base_hash) = ckpts.last().map_or((0, GENESIS), |c| (c.seq, c.hash));
        let mut offsets = Vec::new();
        let mut ats = Vec::new();
        let mut last = base_hash;
        let mut next: Option<u64> = None;
        let mut skipped = 0u64;
        let visit = |off: u64, b: &[u8]| {
            let r = decode(b)?;
            let want = next.unwrap_or(if r.seq <= base { r.seq.max(1) } else { base + 1 });
            if r.seq != want {
                return Err(Error::Corrupt(format!("{}: row {} where {} was expected", path.display(), r.seq, want)));
            }
            next = Some(r.seq + 1);
            if r.seq <= base {
                // rows a checkpoint closed and a crash left in the file (the file is written again below)
                if r.seq == base && r.hash != base_hash {
                    return Err(Error::Corrupt(format!("{}: row {} differs from its checkpoint", path.display(), r.seq)));
                }
                skipped += 1;
                return Ok(());
            }
            offsets.push(off);
            ats.push(r.at);
            last = r.hash;
            Ok(())
        };
        let (log, cut) = if read_only { Log::open_read_only(path, visit)? } else { Log::open(path, visit)? };
        if let Some(n) = next {
            if n <= base {
                return Err(Error::Corrupt(format!("{}: the chain ends at row {} before its checkpoint at {base}", path.display(), n - 1)));
            }
        }
        let mut c = Chain { log, offsets, ats, last, base, ckpts, ckpt_log, sync: true };
        if skipped > 0 && !read_only {
            c.rewrite()?;
        }
        Ok((c, cut))
    }

    /// The checkpoints, oldest first.
    pub fn checkpoints(&self) -> &[Checkpoint] {
        &self.ckpts
    }

    /// The chain's open files and the end of their last whole frame (what a point-in-time copy holds of them).
    pub(crate) fn files(&self) -> Vec<(PathBuf, u64)> {
        let mut v = vec![(self.log.path.clone(), self.log.len)];
        if let Some(l) = &self.ckpt_log {
            v.push((l.path.clone(), l.len));
        }
        v
    }

    /// The first row the chain file holds (1, or the row after the last checkpoint).
    pub fn first(&self) -> u64 {
        self.base + 1
    }

    /// Write the chain file again with rows `base + 1 ..` only (after a checkpoint): a new file, synced, renamed over
    /// the old one. A reader that has the old file open keeps reading it.
    fn rewrite(&mut self) -> Result<(), Error> {
        let path = self.log.path.clone();
        let tmp = path.with_extension("log.tmp");
        let _ = std::fs::remove_file(&tmp);
        {
            let (mut out, _) = Log::open(&tmp, |_, _| Ok(()))?;
            self.copy_rows(self.base + 1, self.len(), &mut out)?;
            out.dirty = true;
            out.sync()?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| Error::io(&path, e))?;
        crate::log::sync_dir(path.parent().unwrap_or(Path::new(".")))?;
        let mut offsets = Vec::with_capacity(self.offsets.len());
        let (log, _) = Log::open(&path, |off, _| {
            offsets.push(off);
            Ok(())
        })?;
        if offsets.len() != self.offsets.len() {
            return Err(Error::Corrupt(format!("{}: {} rows written again, {} expected", path.display(), offsets.len(), self.offsets.len())));
        }
        self.log = log;
        self.offsets = offsets;
        Ok(())
    }

    /// Append the frames of rows `from ..= to` (all in the file) to `out`, a span of rows a read.
    fn copy_rows(&self, from: u64, to: u64, out: &mut Log) -> Result<(), Error> {
        let mut s = from;
        while s <= to {
            let i = (s - self.base - 1) as usize;
            let j = (i + COPY_ROWS).min((to - self.base) as usize);
            let end = if j < self.offsets.len() { self.offsets[j] } else { self.log.len };
            self.log.read_span_each(self.offsets[i], end, |_, p| out.append(p).map(|_| ()))?;
            s = self.base + j as u64 + 1;
        }
        Ok(())
    }

    /// Close rows `..= upto` with a checkpoint and remove them from the chain file. `key`: (key id, key) to sign it
    /// (HMAC-SHA256); `archive`: first copy the rows to `chain-<name>.<from>-<upto>.arch` (the same frames; its last
    /// row's hash is the checkpoint's `hash`). The checkpoint is synced before the chain file is written again: a
    /// crash in between leaves the old rows in the file, and the next open removes them.
    pub fn checkpoint(&mut self, upto: u64, made: i64, key: Option<(&str, &[u8])>, archive: bool) -> Result<Checkpoint, Error> {
        if upto <= self.base || upto > self.len() {
            return Err(Error::Invalid(format!("a checkpoint at row {upto}: the chain holds rows {} to {}", self.base + 1, self.len())));
        }
        if let Some((id, k)) = key {
            if id.is_empty() || k.is_empty() {
                return Err(Error::Invalid("a signing key needs an id and bytes".into()));
            }
        }
        let mut row = None;
        self.read_each(upto, 1, |r| {
            row = Some((*r.hash, r.at));
            Ok(())
        })?;
        let (hash, at) = row.ok_or_else(|| Error::Corrupt(format!("row {upto} not found")))?;
        if archive {
            let to = archive_path(&self.log.path, self.base + 1, upto);
            let tmp = to.with_extension("arch.tmp");
            let _ = std::fs::remove_file(&tmp);
            {
                let (mut out, _) = Log::open(&tmp, |_, _| Ok(()))?;
                self.copy_rows(self.base + 1, upto, &mut out)?;
                out.dirty = true;
                out.sync()?;
            }
            std::fs::rename(&tmp, &to).map_err(|e| Error::io(&to, e))?;
        }
        let (pseq, prev) = self.ckpts.last().map_or((0, GENESIS), |p| (p.seq, p.id));
        let key_id = key.map_or(String::new(), |(id, _)| id.to_string());
        let text = checkpoint_canonical(upto, &hash, at, made, upto - pseq, &prev, &key_id);
        let id: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        let sig = key.map_or([0u8; 32], |(_, k)| hmac_sha256(k, text.as_bytes()));
        let c = Checkpoint { seq: upto, hash, at, made, rows: upto - pseq, prev, key_id, sig, id };
        let first = self.ckpt_log.is_none();
        if first {
            let (l, _) = Log::open(&ckpt_path(&self.log.path), |_, _| Ok(()))?;
            self.ckpt_log = Some(l);
        }
        let l = self.ckpt_log.as_mut().unwrap();
        l.append(&encode_ckpt(&c))?;
        l.sync()?;
        if first || archive {
            crate::log::sync_dir(self.log.path.parent().unwrap_or(Path::new(".")))?;
        }
        // the checkpoint is the commit point; the rows it closed leave memory and the file
        let n = (upto - self.base) as usize;
        self.ckpts.push(c.clone());
        self.base = upto;
        self.offsets.drain(..n);
        self.ats.drain(..n);
        self.rewrite()?;
        Ok(c)
    }

    pub fn len(&self) -> u64 {
        self.base + self.offsets.len() as u64
    }
    pub fn last(&self) -> [u8; 32] {
        self.last
    }
    /// The time of the last row.
    pub fn last_at(&self) -> Option<i64> {
        self.ats.last().copied()
    }

    fn push(&mut self, r: Row) -> Result<Row, Error> {
        let off = self.log.append(&encode(&r))?;
        // durable before it is acknowledged: an audit row must survive a power cut
        if self.sync {
            self.log.sync()?;
        }
        self.offsets.push(off);
        self.ats.push(r.at);
        self.last = r.hash;
        Ok(r)
    }

    pub fn append(&mut self, at: i64, task: Option<String>, actor: String, kind: String, data: String) -> Result<Row, Error> {
        if data.is_empty() {
            return Err(Error::Invalid("data is JSON text (\"null\" when there is none)".into()));
        }
        let seq = self.len() + 1;
        let prev = self.last;
        let hash = row_hash(seq, at, task.as_deref(), &actor, &kind, &data, &prev);
        self.push(Row { seq, at, task, actor, kind, data, prev, hash })
    }

    /// Add a row made elsewhere (a migration): it must be the next one and its hash must hold.
    pub fn import(&mut self, r: Row) -> Result<Row, Error> {
        self.check_next(&r)?;
        self.push(r)
    }

    /// Many imported rows with one fsync at the end (a migration of a long chain). On an error the rows before it
    /// stay, synced; the bad row and the ones after it are not added.
    pub fn import_many(&mut self, rows: Vec<Row>) -> Result<u64, Error> {
        let mut n = 0;
        for r in rows {
            let off = match self.check_next(&r).and_then(|_| self.log.append(&encode(&r))) {
                Ok(off) => off,
                Err(e) => {
                    self.log.sync()?;
                    return Err(e);
                }
            };
            self.offsets.push(off);
            self.ats.push(r.at);
            self.last = r.hash;
            n += 1;
        }
        self.log.sync()?;
        Ok(n)
    }

    fn check_next(&self, r: &Row) -> Result<(), Error> {
        if r.seq != self.len() + 1 {
            return Err(Error::Invalid(format!("row {} where {} is next", r.seq, self.len() + 1)));
        }
        if r.prev != self.last {
            return Err(Error::Invalid(format!("row {}: prev does not match the hash of the row before", r.seq)));
        }
        if row_hash(r.seq, r.at, r.task.as_deref(), &r.actor, &r.kind, &r.data, &r.prev) != r.hash {
            return Err(Error::Invalid(format!("row {}: content does not match its hash", r.seq)));
        }
        Ok(())
    }

    pub fn read(&self, from_seq: u64, limit: usize) -> Result<Vec<Row>, Error> {
        let mut out = Vec::new();
        self.read_each(from_seq, limit, |r| {
            out.push(r.to_row());
            Ok(())
        })?;
        Ok(out)
    }

    /// The rows from `from_seq`, at most `limit`, each given to `visit` borrowed (no allocation a row). The rows are
    /// one span of the file: one read, not one a row.
    pub fn read_each(&self, from_seq: u64, limit: usize, mut visit: impl FnMut(RowRef<'_>) -> Result<(), Error>) -> Result<usize, Error> {
        // rows before the last checkpoint are gone: a read from before it starts at the first row there is
        let start = (from_seq.max(self.base + 1) - self.base - 1).min(self.offsets.len() as u64) as usize;
        let end = start.saturating_add(limit).min(self.offsets.len());
        if start == end {
            return Ok(0);
        }
        let to = if end < self.offsets.len() { self.offsets[end] } else { self.log.len };
        let want = &self.offsets[start..end];
        let mut i = 0;
        self.log.read_span_each(want[0], to, |o, payload| {
            if i < want.len() && o == want[i] {
                visit(decode_ref(payload)?)?;
                i += 1;
            }
            Ok(())
        })?;
        if i != want.len() {
            return Err(Error::Corrupt(format!("{}: {} of {} rows found where the index says", self.log.path.display(), i, want.len())));
        }
        Ok(i)
    }

    /// The first seq whose time is at or after `at` (times are append order, so mostly sorted).
    pub fn seq_at(&self, at: i64) -> u64 {
        self.base + self.ats.partition_point(|&x| x < at) as u64 + 1
    }

    pub fn verify(&self) -> Result<Verify, Error> {
        self.verify_with(&|_| None)
    }

    /// Verify the checkpoints (their links, and the signature of each whose key `key` gives) and the rows after the
    /// last one, from its hash on.
    pub fn verify_with(&self, key: &dyn Fn(&str) -> Option<Vec<u8>>) -> Result<Verify, Error> {
        let mut unchecked = 0u64;
        for (i, c) in self.ckpts.iter().enumerate() {
            if c.key_id.is_empty() {
                continue;
            }
            match key(&c.key_id) {
                Some(k) if c.signed_by(&k) => {}
                Some(_) => {
                    return Ok(Verify { ok: false, rows: self.base, broken_at: Some(c.seq), reason: Some(format!("checkpoint {}: the signature does not match key {}", i + 1, c.key_id)), from: self.base + 1, checkpoints: i as u64, unchecked });
                }
                None => unchecked += 1,
            }
        }
        let checkpoints = self.ckpts.len() as u64;
        let from = self.base + 1;
        let mut prev = self.ckpts.last().map_or(GENESIS, |c| c.hash);
        let mut n = self.base;
        let mut broken: Option<Verify> = None;
        let mut at = from;
        while broken.is_none() && at <= self.len() {
            self.read_each(at, 4096, |r| {
                if broken.is_some() {
                    return Ok(());
                }
                n += 1;
                let bad = |why: String| Some(Verify { ok: false, rows: n, broken_at: Some(r.seq), reason: Some(why), from, checkpoints, unchecked });
                if r.seq != n {
                    broken = bad(format!("missing row {n}"));
                } else if *r.prev != prev {
                    broken = bad("prev does not match the hash of the row before".into());
                } else if row_hash(r.seq, r.at, r.task, r.actor, r.kind, r.data, r.prev) != *r.hash {
                    broken = bad("row content does not match its hash".into());
                }
                prev = *r.hash;
                Ok(())
            })?;
            at += 4096;
        }
        Ok(broken.unwrap_or(Verify { ok: true, rows: n, broken_at: None, reason: None, from, checkpoints, unchecked }))
    }

    pub fn bytes(&self) -> u64 {
        self.log.len
    }
}

fn ckpt_path(chain_file: &Path) -> PathBuf {
    chain_file.with_extension("ckpt")
}

fn archive_path(chain_file: &Path, from: u64, to: u64) -> PathBuf {
    chain_file.with_extension(format!("{from:012}-{to:012}.arch"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_text_is_sorted_and_escaped() {
        let s = canonical(3, 1700, None, "a\"b", "k\n", "{\"x\":1}", &GENESIS);
        assert_eq!(s, format!("{{\"actor\":\"a\\\"b\",\"at\":1700,\"data\":{{\"x\":1}},\"kind\":\"k\\n\",\"prev\":\"{}\",\"seq\":3,\"task\":null}}", "0".repeat(64)));
        let mut t = String::new();
        json_str(&mut t, "\u{01}\u{7f}é\u{2028}");
        assert_eq!(t, "\"\\u0001\u{7f}é\u{2028}\"");
    }

    #[test]
    fn hmac_matches_rfc4231() {
        // RFC 4231 test case 2
        let m = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex(&m), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        // test case 6: a key longer than the block
        let m = hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First");
        assert_eq!(hex(&m), "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
    }

    #[test]
    fn hex_roundtrip() {
        let h = row_hash(1, 2, Some("t"), "a", "k", "null", &GENESIS);
        assert_eq!(unhex(&hex(&h)).unwrap(), h);
    }
}
