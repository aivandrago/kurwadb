//! Hash-chained, append-only streams (an audit log). Rows stay on disk; memory holds 16 bytes a row (offset, time).
//!
//! The hash of a row is SHA-256 of a canonical JSON text that is byte-for-byte what devops-operator's audit chain
//! hashes today (`canonicalJson({seq, at, task, actor, kind, data, prev})`, keys sorted), so an existing chain is
//! imported row by row and verified, and both stores agree on every hash. `data` is given already as canonical JSON.

use std::path::Path;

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

pub struct Chain {
    log: Log,
    offsets: Vec<u64>,
    ats: Vec<i64>,
    last: [u8; 32],
}

#[derive(Debug, PartialEq)]
pub struct Verify {
    pub ok: bool,
    pub rows: u64,
    pub broken_at: Option<u64>,
    pub reason: Option<String>,
}

impl Chain {
    pub fn open(path: &Path) -> Result<(Chain, u64), Error> {
        Chain::open_with(path, false)
    }

    /// Open an existing chain without writing to it (see `Log::open_read_only`); appending to it fails.
    pub fn open_read_only(path: &Path) -> Result<(Chain, u64), Error> {
        Chain::open_with(path, true)
    }

    fn open_with(path: &Path, read_only: bool) -> Result<(Chain, u64), Error> {
        let mut offsets = Vec::new();
        let mut ats = Vec::new();
        let mut last = GENESIS;
        let visit = |off: u64, b: &[u8]| {
            let r = decode(b)?;
            if r.seq != offsets.len() as u64 + 1 {
                return Err(Error::Corrupt(format!("{}: row {} where {} was expected", path.display(), r.seq, offsets.len() + 1)));
            }
            offsets.push(off);
            ats.push(r.at);
            last = r.hash;
            Ok(())
        };
        let (log, cut) = if read_only { Log::open_read_only(path, visit)? } else { Log::open(path, visit)? };
        Ok((Chain { log, offsets, ats, last }, cut))
    }

    pub fn len(&self) -> u64 {
        self.offsets.len() as u64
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
        self.log.sync()?;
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
        let start = (from_seq.max(1) as usize - 1).min(self.offsets.len());
        let end = start.saturating_add(limit).min(self.offsets.len());
        if start == end {
            return Ok(Vec::new());
        }
        // the rows are one span of the file: one read, not two per row
        let to = if end < self.offsets.len() { self.offsets[end] } else { self.log.len };
        let want = &self.offsets[start..end];
        let mut out = Vec::with_capacity(want.len());
        let mut i = 0;
        for (o, payload) in self.log.read_span(want[0], to)? {
            if i < want.len() && o == want[i] {
                out.push(decode(&payload)?);
                i += 1;
            }
        }
        if i != want.len() {
            return Err(Error::Corrupt(format!("{}: {} of {} rows found where the index says", self.log.path.display(), i, want.len())));
        }
        Ok(out)
    }

    /// The first seq whose time is at or after `at` (times are append order, so mostly sorted).
    pub fn seq_at(&self, at: i64) -> u64 {
        self.ats.partition_point(|&x| x < at) as u64 + 1
    }

    pub fn verify(&self) -> Result<Verify, Error> {
        let mut prev = GENESIS;
        let mut n = 0u64;
        let mut page: Vec<Row> = Vec::new();
        for i in 0..self.offsets.len() {
            if i % 4096 == 0 {
                page = self.read(i as u64 + 1, 4096)?;
                page.reverse();
            }
            let r = page.pop().ok_or_else(|| Error::Corrupt(format!("{}: row {} not read", self.log.path.display(), i + 1)))?;
            n += 1;
            let seq = i as u64 + 1;
            let bad = |why: &str| Verify { ok: false, rows: n, broken_at: Some(r.seq), reason: Some(why.into()) };
            if r.seq != seq {
                return Ok(Verify { reason: Some(format!("missing row {seq}")), ..bad("") });
            }
            if r.prev != prev {
                return Ok(bad("prev does not match the hash of the row before"));
            }
            if row_hash(r.seq, r.at, r.task.as_deref(), &r.actor, &r.kind, &r.data, &r.prev) != r.hash {
                return Ok(bad("row content does not match its hash"));
            }
            prev = r.hash;
        }
        Ok(Verify { ok: true, rows: n, broken_at: None, reason: None })
    }

    pub fn bytes(&self) -> u64 {
        self.log.len
    }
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
    fn hex_roundtrip() {
        let h = row_hash(1, 2, Some("t"), "a", "k", "null", &GENESIS);
        assert_eq!(unhex(&hex(&h)).unwrap(), h);
    }
}
