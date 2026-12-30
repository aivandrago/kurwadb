//! Read-only opening and inspection, for tools that look at a store while its writer (one process) has it open.
//!
//! **What `Store::open_read_only` guarantees**
//! * It never takes the directory's lock, never creates, changes, truncates or deletes a file, and never syncs: the
//!   writer goes on as if nobody were looking. Every write call on the opened store returns an error.
//! * It sees a state the writer really had: the snapshot (replaced whole by an atomic rename) plus a prefix of whole,
//!   checksummed frames of the log of that snapshot's generation (a compaction writes a new log and a new snapshot
//!   and only then removes the old log, so a snapshot and a prefix of its own log always go together). A frame still
//!   being written ends the prefix (it is not an error). When a compaction ran during the open (the snapshot file
//!   changed under it), the open is made again to get the newer state; if the writer compacts faster than the
//!   reader can read, the last state read is kept: older, still consistent. Each chain file is read the same way, on
//!   its own: a chain is a prefix of its rows, so chains and records may be a few writes apart from each other.
//! * It is a picture, not a live view: writes made after the open are not seen; open again to see them.
//! * Damage that stays the same across a few attempts is reported as `Error::Corrupt`, like `Store::open` does.

use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::enc::W;
use crate::{chain, decode_ops, log, now_ms, put_val, text, wal_name, Atoms, Doc, Error, Inner, Op, Shared, Store, Val};

#[derive(Clone, Debug)]
pub struct ReadOptions {
    /// Keep every version of a record found in the log (the versions since the last snapshot), for `history`.
    pub history: bool,
    /// How many times the open is made again when the files change under it.
    pub retries: u32,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions { history: false, retries: 8 }
    }
}

/// What a collection's log since the last snapshot holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogCounts {
    pub puts: u64,
    /// Puts of an id that was already there (the earlier version is dead weight in the log until a compaction).
    pub overwrites: u64,
    pub deletes: u64,
    pub drops: u64,
    /// Bytes of record bodies written by these puts.
    pub put_bytes: u64,
}

/// One version of a record, as a log frame wrote it.
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    /// The frame's place in the log (0 is the first frame after the snapshot); None: the version the snapshot holds.
    pub frame: Option<u64>,
    /// None: the record was deleted (or its collection dropped) by this frame.
    pub doc: Option<Doc>,
}

#[derive(Clone, Debug, Default)]
pub struct OpenReport {
    pub generation: u64,
    pub snapshot_bytes: u64,
    /// ms since the epoch
    pub snapshot_mtime: Option<i64>,
    /// The whole frames read from the log; `wal_file_bytes` is the size of the file (grown ahead with zeros).
    pub wal_bytes: u64,
    pub wal_file_bytes: u64,
    pub wal_mtime: Option<i64>,
    pub wal_frames: u64,
    /// Non-zero bytes after the last whole frame: a write in flight (or a torn write the writer cuts on its next open).
    pub wal_tail_bytes: u64,
    pub chain_tail_bytes: u64,
    /// By collection.
    pub log: BTreeMap<String, LogCounts>,
    pub cache_sets: u64,
    pub cache_deletes: u64,
    pub counter_sets: u64,
    /// Chain rows written by transactions (their chain files hold them too).
    pub chain_rows: u64,
    /// By (collection, id), oldest first: only with `ReadOptions::history`.
    pub history: HashMap<(String, u64), Vec<Version>>,
    /// How many opens it took (more than 1 when the writer compacted meanwhile).
    pub attempts: u32,
    /// The writer compacted during every attempt: the state is consistent but older than the files now hold.
    pub superseded: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CollInfo {
    pub name: String,
    pub records: usize,
    pub vectors: usize,
    /// 0 when the collection has no vectors.
    pub dim: usize,
    /// Records in the full-text index.
    pub text_docs: usize,
    /// Entries of the secondary indexes (one per field value of a record).
    pub index_entries: usize,
    pub body_bytes: u64,
    /// Text kept with the records (index-only text is not kept).
    pub text_bytes: u64,
    /// Indexed field names with the number of values.
    pub fields: Vec<(String, usize)>,
    /// Bytes this collection takes in a snapshot: its records, its full-text index, its vectors.
    pub snapshot_record_bytes: u64,
    pub snapshot_text_index_bytes: u64,
    pub snapshot_vector_bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CacheEntry {
    pub key: String,
    pub bytes: usize,
    /// ms since the epoch; 0: no expiry
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CounterEntry {
    pub name: String,
    pub value: i64,
    /// ms since the epoch; 0: no expiry
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChainInfo {
    pub name: String,
    pub rows: u64,
    pub bytes: u64,
    pub head: [u8; 32],
    pub last_at: Option<i64>,
}

enum Attempt {
    Again(Error),
    Fail(Error),
}

/// The identity of a file: a rename puts a new inode in place.
fn ident(p: &Path) -> Result<Option<(u64, u64, u64, i64)>, Error> {
    match std::fs::metadata(p) {
        Ok(m) => Ok(Some((m.dev(), m.ino(), m.len(), m.mtime_nsec() + m.mtime() * 1_000_000_000))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(p, e)),
    }
}

fn mtime_ms(p: &Path) -> Option<i64> {
    std::fs::metadata(p).ok().map(|m| m.mtime() * 1000 + m.mtime_nsec() / 1_000_000)
}

impl Store {
    /// Open a store directory for reading only, safe while another process has it open for writing: see the module
    /// documentation for what is guaranteed. The directory must exist.
    pub fn open_read_only(dir: impl AsRef<Path>, o: ReadOptions) -> Result<(Store, OpenReport), Error> {
        let dir = dir.as_ref();
        let md = std::fs::metadata(dir).map_err(|e| Error::io(dir, e))?;
        if !md.is_dir() {
            return Err(Error::Invalid(format!("{}: not a directory", dir.display())));
        }
        let mut last = Error::Invalid("no attempt".into());
        for attempt in 1..=o.retries.max(1) {
            match open_once(dir, &o) {
                // a compaction ran meanwhile: what was read is consistent but older; read again for the newer state
                Ok((_, _, false)) if attempt < o.retries.max(1) => std::thread::sleep(Duration::from_millis(5 * attempt as u64)),
                Ok((inner, mut rep, fresh)) => {
                    rep.attempts = attempt;
                    rep.superseded = !fresh;
                    let sh = Arc::new(Shared { inner: Mutex::new(inner), cv: Condvar::new() });
                    return Ok((Store { sh, flusher: None }, rep));
                }
                Err(Attempt::Fail(e)) => return Err(e),
                Err(Attempt::Again(e)) => {
                    last = e;
                    std::thread::sleep(Duration::from_millis(10 * attempt as u64));
                }
            }
        }
        Err(last)
    }

    /// Names of the record collections, sorted.
    pub fn collections(&self) -> Vec<String> {
        let mut v: Vec<String> = self.lock().colls.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn collection_info(&self, name: &str) -> Option<CollInfo> {
        let g = self.lock();
        let c = g.colls.get(name)?;
        let mut fields: BTreeMap<&str, usize> = BTreeMap::new();
        let (mut body, mut textb) = (0u64, 0u64);
        let mut rec = W::default();
        let mut ids: Vec<&u64> = c.docs.keys().collect();
        ids.sort();
        for id in ids {
            let d = &c.docs[id];
            let b = g.body_bytes(c, d);
            body += b.len() as u64;
            textb += d.text.iter().map(|(_, t)| t.len() as u64).sum::<u64>();
            for (n, _) in &d.fields {
                *fields.entry(&**n).or_default() += 1;
            }
            // the same bytes as the snapshot writes for a record
            rec.u64(d.id).bytes(b).uv(d.fields.len() as u64);
            for (n, v) in &d.fields {
                rec.str(n);
                put_val(&mut rec, v);
            }
            rec.uv(d.text.len() as u64);
            for (wt, t) in &d.text {
                rec.f32(*wt).str(t);
            }
        }
        let mut ft = W::default();
        c.fts.encode(&mut ft);
        let mut vb = W::default();
        c.vec.encode(&mut vb);
        Some(CollInfo {
            name: name.to_string(),
            records: c.docs.len(),
            vectors: c.vec.len(),
            dim: if c.vec.len() > 0 { c.vec.dim } else { 0 },
            text_docs: c.fts.len(),
            index_entries: c.idx.len(),
            body_bytes: body,
            text_bytes: textb,
            fields: fields.into_iter().map(|(n, k)| (n.to_string(), k)).collect(),
            snapshot_record_bytes: rec.0.len() as u64,
            snapshot_text_index_bytes: ft.0.len() as u64,
            snapshot_vector_bytes: vb.0.len() as u64,
        })
    }

    /// The distinct values of an indexed field with the number of records that have each.
    pub fn field_values(&self, coll: &str, field: &str) -> Vec<(Val, usize)> {
        let g = self.lock();
        let Some(c) = g.colls.get(coll) else { return vec![] };
        let mut out: Vec<(Val, usize)> = Vec::new();
        let lo: (crate::Name, Val, u64) = (field.into(), Val::Int(i64::MIN), 0u64);
        for (n, v, _) in c.idx.range(lo..) {
            if &**n != field {
                break;
            }
            match out.last_mut() {
                Some((lv, k)) if lv == v => *k += 1,
                _ => out.push((v.clone(), 1)),
            }
        }
        out
    }

    /// The stored vector of a record (de-quantized: a unit vector to within the int8 quantization).
    pub fn vector_of(&self, coll: &str, id: u64) -> Option<Vec<f32>> {
        self.lock().colls.get(coll).and_then(|c| c.vec.get(id))
    }

    /// Ids of a collection after `after` (exclusive), ascending.
    pub fn ids_after(&self, coll: &str, after: Option<u64>, limit: usize) -> Vec<u64> {
        let g = self.lock();
        let Some(c) = g.colls.get(coll) else { return vec![] };
        let now = now_ms();
        let mut v: Vec<u64> = c.docs.values().filter(|d| d.expires_at == 0 || d.expires_at > now).map(|d| d.id).filter(|id| after.is_none_or(|a| *id > a)).collect();
        v.sort_unstable();
        v.truncate(limit);
        v
    }

    /// Cache entries whose key starts with `prefix`, after the key `after` (exclusive), in key order. Expired entries
    /// are included only when asked (they stay until the next compaction).
    pub fn cache_entries(&self, prefix: &str, after: Option<&str>, limit: usize, expired: bool) -> Vec<CacheEntry> {
        let now = now_ms();
        let g = self.lock();
        let start = match after {
            Some(a) if a >= prefix => std::ops::Bound::Excluded(a.to_string()),
            _ => std::ops::Bound::Included(prefix.to_string()),
        };
        g.cache
            .range((start, std::ops::Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter(|(_, (_, exp))| expired || *exp == 0 || *exp > now)
            .take(limit)
            .map(|(k, (v, exp))| CacheEntry { key: k.clone(), bytes: v.len(), expires_at: *exp })
            .collect()
    }

    /// A cache value with its expiry, also when it has expired.
    pub fn cache_raw(&self, key: &str) -> Option<(Vec<u8>, i64)> {
        self.lock().cache.get(key).cloned()
    }

    /// Every counter (expired ones too), by name.
    pub fn counters(&self) -> Vec<CounterEntry> {
        let g = self.lock();
        let mut v: Vec<CounterEntry> = g.counters.iter().map(|(n, c)| CounterEntry { name: n.clone(), value: c.value, expires_at: c.expires_at }).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// The chains this store has opened (every chain file, for a store opened read-only or after `Store::open`).
    pub fn chains(&self) -> Vec<ChainInfo> {
        let g = self.lock();
        let mut v: Vec<ChainInfo> = g.chains.iter().map(|(n, c)| ChainInfo { name: n.clone(), rows: c.len(), bytes: c.bytes(), head: c.last(), last_at: c.last_at() }).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    pub fn is_read_only(&self) -> bool {
        self.lock().read_only
    }
}

/// The state, its report, and whether the snapshot file was the same at the end of the read as at its start.
fn open_once(dir: &Path, o: &ReadOptions) -> Result<(Inner, OpenReport, bool), Attempt> {
    let fail = Attempt::Fail;
    let sp = dir.join("snapshot");
    let before = ident(&sp).map_err(fail)?;
    let mut inner = Inner {
        dir: dir.to_path_buf(),
        opts: Default::default(),
        gen: 0,
        wal: None,
        colls: HashMap::new(),
        cache: BTreeMap::new(),
        counters: HashMap::new(),
        chains: HashMap::new(),
        schemas: HashMap::new(),
        seqs: BTreeMap::new(),
        migrations: BTreeMap::new(),
        sets: BTreeMap::new(),
        analyzer: text::Analyzer::default(),
        #[cfg(feature = "embed")]
        embedder: None,
        poisoned: None,
        group_dirty: false,
        closed: false,
        recovered_cut: 0,
        lock: None,
        read_only: true,
        lsn: 0,
        v3: false,
        seg: None,
        cold_ram: 0,
        atoms: Atoms::default(),
        vopts: Default::default(),
        auto_compact: true,
    };
    let mut rep = OpenReport::default();
    if before.is_some() {
        let b = match std::fs::read(&sp) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Attempt::Again(Error::io(&sp, e))),
            Err(e) => return Err(fail(Error::io(&sp, e))),
        };
        rep.snapshot_bytes = b.len() as u64;
        // a damaged read of a file that is being replaced is tried again
        inner.load_snapshot(&b, &sp).map_err(Attempt::Again)?;
        rep.snapshot_mtime = mtime_ms(&sp);
    }
    rep.generation = inner.gen;
    let wp = dir.join(wal_name(inner.gen));
    let wal_was_there = wp.exists();
    let mut frames: Vec<Vec<Op>> = Vec::new();
    let scanned = log::Log::open_read_only(&wp, |_, b| {
        frames.push(decode_ops(b)?);
        Ok(())
    });
    match scanned {
        Ok((l, tail)) => {
            rep.wal_bytes = l.len;
            rep.wal_tail_bytes = tail;
            rep.wal_file_bytes = std::fs::metadata(&wp).map(|m| m.len()).unwrap_or(0);
            rep.wal_mtime = mtime_ms(&wp);
        }
        // no log of this generation (not there before the open, or not after it): removed by a compaction after the
        // snapshot was read, or not made yet by a writer that is opening; the snapshot alone is a state the writer had
        Err(Error::Io(_)) if !wal_was_there || !wp.exists() => {}
        Err(e @ Error::Corrupt(_)) => return Err(Attempt::Again(e)),
        Err(e) => return Err(fail(e)),
    }
    let fresh = ident(&sp).map_err(fail)? == before;
    rep.wal_frames = frames.len() as u64;
    for (fi, ops) in frames.into_iter().enumerate() {
        // the write sequence moves on by one a frame, as in the writer
        inner.lsn += 1;
        for op in ops {
            account(&inner, &mut rep, fi as u64, &op, o.history);
            inner.apply(op);
        }
    }
    let mut names: Vec<String> = Vec::new();
    for e in std::fs::read_dir(dir).map_err(|e| fail(Error::io(dir, e)))?.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if let Some(c) = n.strip_prefix("chain-").and_then(|x| x.strip_suffix(".log")) {
            if crate::valid_chain_name(c).is_ok() {
                names.push(c.to_string());
            }
        }
    }
    names.sort();
    for c in names {
        match chain::Chain::open_read_only(&dir.join(format!("chain-{c}.log"))) {
            Ok((ch, tail)) => {
                rep.chain_tail_bytes += tail;
                inner.chains.insert(c, ch);
            }
            Err(e @ Error::Corrupt(_)) => return Err(Attempt::Again(e)),
            Err(e) => return Err(fail(e)),
        }
    }
    Ok((inner, rep, fresh))
}

/// The history of a record starts with the version the snapshot (or an earlier frame) left, if any.
fn seed<'a>(inner: &Inner, rep: &'a mut OpenReport, coll: &str, id: u64) -> &'a mut Vec<Version> {
    let h = rep.history.entry((coll.to_string(), id)).or_default();
    if h.is_empty() {
        if let Some(d) = inner.colls.get(coll).and_then(|c| c.docs.get(&id)) {
            h.push(Version { frame: None, doc: Some(inner.doc_out(coll, d)) });
        }
    }
    h
}

/// Count what an operation of the log does, before it is applied.
fn account(inner: &Inner, rep: &mut OpenReport, frame: u64, op: &Op, history: bool) {
    match op {
        Op::Put { coll, doc, .. } => {
            let had = inner.colls.get(coll).is_some_and(|c| c.docs.contains_key(&doc.id));
            let lc = rep.log.entry(coll.clone()).or_default();
            lc.puts += 1;
            lc.put_bytes += doc.body.len() as u64;
            if had {
                lc.overwrites += 1;
            }
            if history {
                seed(inner, rep, coll, doc.id).push(Version { frame: Some(frame), doc: Some(doc.clone()) });
            }
        }
        Op::Del { coll, id } => {
            let had = inner.colls.get(coll).is_some_and(|c| c.docs.contains_key(id));
            if had {
                rep.log.entry(coll.clone()).or_default().deletes += 1;
                if history {
                    seed(inner, rep, coll, *id).push(Version { frame: Some(frame), doc: None });
                }
            }
        }
        Op::Drop { coll } => {
            rep.log.entry(coll.clone()).or_default().drops += 1;
            if history {
                let ids: Vec<u64> = inner.colls.get(coll).map(|c| c.docs.keys().copied().collect()).unwrap_or_default();
                for id in ids {
                    seed(inner, rep, coll, id).push(Version { frame: Some(frame), doc: None });
                }
            }
        }
        Op::CacheSet { .. } => rep.cache_sets += 1,
        Op::CacheDel { .. } => rep.cache_deletes += 1,
        Op::CounterSet { .. } => rep.counter_sets += 1,
        Op::ChainRow { .. } => rep.chain_rows += 1,
        Op::Format { .. } | Op::SchemaSet { .. } | Op::SeqSet { .. } | Op::Migrated { .. } | Op::SetPut { .. } | Op::SetDel { .. } | Op::SetDrop { .. } => {}
    }
}
