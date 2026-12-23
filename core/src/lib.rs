//! kurwa-core: an embedded store for the memory of AI agents, running inside the agent's own process.
//!
//! * **Records**: typed documents in collections, with secondary indexes on named fields (by service, task, kind,
//!   time…), full-text search (BM25) and vector similarity (flat, exact), fused when both are asked.
//! * **Cache**: values with a time to live, for model answers keyed by a hash of what they were asked.
//! * **Counters**: budgets (per task, day, agent) that refuse an add over their limit; several counters change in
//!   one atomic, durable write, or none does.
//! * **Chains**: append-only hash-chained streams (the audit log), compatible with devops-operator's audit hashes.
//!
//! Durability: a write-ahead log with snapshots. Counters and chains are synced before a call returns. Records and the
//! cache are synced by group commit (default 20 ms), or on every write, by option. **Fail closed**: an I/O error is
//! returned to the caller and the store refuses further writes until it is opened again; it never reads as "absent".
//! One process per directory (an exclusive lock); state is in memory, so reads take no I/O.

pub mod chain;
#[cfg(feature = "embed")]
pub mod embed;
pub mod enc;
pub mod log;
pub mod readonly;
pub mod text;
pub mod vector;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use enc::{R, W};

// ------------------------------------------------------------------------------------------------ errors

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Io(String),
    Corrupt(String),
    Invalid(String),
    Locked(String),
    /// An earlier write failed: nothing is written until the store is opened again.
    Poisoned(String),
    Closed,
}

impl Error {
    pub fn io(path: &Path, e: std::io::Error) -> Error {
        Error::Io(format!("{}: {e}", path.display()))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(s) => write!(f, "I/O error: {s}"),
            Error::Corrupt(s) => write!(f, "damaged store: {s}"),
            Error::Invalid(s) => write!(f, "{s}"),
            Error::Locked(s) => write!(f, "{s}"),
            Error::Poisoned(s) => write!(f, "the store refuses writes after an earlier I/O error ({s}); open it again"),
            Error::Closed => write!(f, "the store is closed"),
        }
    }
}
impl std::error::Error for Error {}

// ------------------------------------------------------------------------------------------------ values

/// A value of an indexed field. Integers sort before strings.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Val {
    Int(i64),
    Str(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DocIn {
    /// Opaque bytes (JSON in devops-operator).
    pub body: Vec<u8>,
    /// Indexed fields; a name may repeat (a set of values).
    pub fields: Vec<(String, Val)>,
    /// Weighted parts for full-text search, e.g. `[(2.0, heading), (1.0, text)]`.
    pub text: Vec<(f32, String)>,
    /// A vector for similarity; or `embed: true` and the store's model makes one from the text.
    pub vector: Option<Vec<f32>>,
    pub embed: bool,
    /// Index the text but do not keep it (the caller keeps it elsewhere): saves its memory; `get` returns no text.
    pub index_only: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub id: u64,
    pub body: Vec<u8>,
    pub fields: Vec<(String, Val)>,
    pub text: Vec<(f32, String)>,
}

#[derive(Clone, Debug)]
pub enum Filter {
    /// The document has the field with one of these values.
    In(String, Vec<Val>),
    /// The document has the field with a value in `[lo, hi)`.
    Range(String, Option<Val>, Option<Val>),
}

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub text: Option<String>,
    pub vector: Option<Vec<f32>>,
    /// Also search by the vector of `text`, made by the store's model.
    pub embed: bool,
    pub filters: Vec<Filter>,
    pub k: usize,
    /// Vector hits below this cosine are dropped.
    pub min_cos: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub id: u64,
    /// The rank fusion score when both text and vector were asked; otherwise the BM25 score or the cosine.
    pub score: f32,
    pub bm25: Option<f32>,
    pub cos: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CounterItem {
    pub name: String,
    pub delta: i64,
    /// The add is refused when the new value would be above this.
    pub limit: Option<i64>,
    /// When the counter starts again from zero (ms since the epoch), e.g. the end of the day.
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CounterResult {
    pub ok: bool,
    /// The values after the add (or as they are, when it was refused).
    pub values: Vec<i64>,
    /// The first item over its limit.
    pub refused: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Durability {
    /// fsync before every write returns.
    Always,
    /// Records and cache: fsync within this many ms of a write (one fsync for all writes in the window).
    Group(u64),
    /// No fsync for records and cache (tests, rebuildable data). Counters and chains still sync.
    Never,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub durability: Durability,
    /// A snapshot is taken and the log started again when the log passes this size.
    pub compact_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options { durability: Durability::Group(20), compact_bytes: 16 << 20 }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub collections: usize,
    pub docs: usize,
    pub vectors: usize,
    pub cache_entries: usize,
    pub counters: usize,
    pub chains: usize,
    pub chain_rows: u64,
    pub wal_bytes: u64,
    pub chain_bytes: u64,
    pub generation: u64,
    /// Bytes cut off torn tails when the store was opened.
    pub recovered_cut: u64,
}

// ------------------------------------------------------------------------------------------------ state

#[derive(Default)]
struct Coll {
    docs: HashMap<u64, Doc>,
    idx: BTreeSet<(String, Val, u64)>,
    fts: text::Index,
    vec: vector::Flat,
}

/// Filters prepared for one query: value lists as hash sets.
struct Compiled<'a> {
    ins: Vec<(&'a str, std::collections::HashSet<&'a Val>)>,
    ranges: Vec<(&'a str, Option<&'a Val>, Option<&'a Val>)>,
}

impl<'a> Compiled<'a> {
    fn new(filters: &'a [Filter]) -> Self {
        let mut c = Compiled { ins: vec![], ranges: vec![] };
        for f in filters {
            match f {
                Filter::In(n, vals) => c.ins.push((n.as_str(), vals.iter().collect())),
                Filter::Range(n, lo, hi) => c.ranges.push((n.as_str(), lo.as_ref(), hi.as_ref())),
            }
        }
        c
    }
    fn empty(&self) -> bool {
        self.ins.is_empty() && self.ranges.is_empty()
    }
    fn matches(&self, d: &Doc) -> bool {
        self.ins.iter().all(|(name, vals)| d.fields.iter().any(|(n, v)| n == name && vals.contains(v)))
            && self.ranges.iter().all(|(name, lo, hi)| d.fields.iter().any(|(n, v)| n == name && lo.map_or(true, |l| v >= l) && hi.map_or(true, |h| v < h)))
    }
}

#[derive(Clone)]
struct Counter {
    value: i64,
    expires_at: i64, // 0: never
}

enum Op {
    /// `index`: the text parts to index; `doc.text` holds them too unless the record is index-only.
    Put { coll: String, doc: Doc, index: Vec<(f32, String)>, vector: Option<Vec<f32>> },
    Del { coll: String, id: u64 },
    Drop { coll: String },
    CacheSet { key: String, val: Vec<u8>, exp: i64 },
    CacheDel { key: String },
    CounterSet { name: String, value: i64, exp: i64 },
}

fn put_val(w: &mut W, v: &Val) {
    match v {
        Val::Int(i) => {
            w.u8(0).i64(*i);
        }
        Val::Str(s) => {
            w.u8(1).str(s);
        }
    }
}
fn get_val(r: &mut R) -> Result<Val, Error> {
    match r.u8()? {
        0 => Ok(Val::Int(r.i64()?)),
        1 => Ok(Val::Str(r.str()?)),
        _ => Err(Error::Corrupt("bad value tag".into())),
    }
}

fn encode_ops(ops: &[Op]) -> Vec<u8> {
    let mut w = W::default();
    w.uv(ops.len() as u64);
    for op in ops {
        match op {
            Op::Put { coll, doc, index, vector } => {
                w.u8(1).str(coll).u64(doc.id).bytes(&doc.body).uv(doc.fields.len() as u64);
                for (n, v) in &doc.fields {
                    w.str(n);
                    put_val(&mut w, v);
                }
                w.u8(if doc.text.is_empty() && !index.is_empty() { 0 } else { 1 });
                w.uv(index.len() as u64);
                for (wt, t) in index {
                    w.f32(*wt).str(t);
                }
                match vector {
                    None => {
                        w.u8(0);
                    }
                    Some(v) => {
                        w.u8(1).uv(v.len() as u64);
                        for x in v {
                            w.f32(*x);
                        }
                    }
                }
            }
            Op::Del { coll, id } => {
                w.u8(2).str(coll).u64(*id);
            }
            Op::Drop { coll } => {
                w.u8(3).str(coll);
            }
            Op::CacheSet { key, val, exp } => {
                w.u8(4).str(key).bytes(val).i64(*exp);
            }
            Op::CacheDel { key } => {
                w.u8(5).str(key);
            }
            Op::CounterSet { name, value, exp } => {
                w.u8(6).str(name).i64(*value).i64(*exp);
            }
        }
    }
    w.0
}

fn decode_ops(b: &[u8]) -> Result<Vec<Op>, Error> {
    let mut r = R::new(b);
    let n = r.uv()? as usize;
    let mut ops = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        ops.push(match r.u8()? {
            1 => {
                let coll = r.str()?;
                let id = r.u64()?;
                let body = r.bytes()?.to_vec();
                let nf = r.uv()? as usize;
                let mut fields = Vec::with_capacity(nf.min(1024));
                for _ in 0..nf {
                    let name = r.str()?;
                    fields.push((name, get_val(&mut r)?));
                }
                let stored = r.u8()? == 1;
                let nt = r.uv()? as usize;
                let mut text = Vec::with_capacity(nt.min(1024));
                for _ in 0..nt {
                    let wt = r.f32()?;
                    text.push((wt, r.str()?));
                }
                let vector = match r.u8()? {
                    0 => None,
                    1 => {
                        let d = r.uv()? as usize;
                        let mut v = Vec::with_capacity(d.min(1 << 16));
                        for _ in 0..d {
                            v.push(r.f32()?);
                        }
                        Some(v)
                    }
                    _ => return Err(Error::Corrupt("bad vector tag".into())),
                };
                Op::Put { coll, doc: Doc { id, body, fields, text: if stored { text.clone() } else { vec![] } }, index: text, vector }
            }
            2 => Op::Del { coll: r.str()?, id: r.u64()? },
            3 => Op::Drop { coll: r.str()? },
            4 => Op::CacheSet { key: r.str()?, val: r.bytes()?.to_vec(), exp: r.i64()? },
            5 => Op::CacheDel { key: r.str()? },
            6 => Op::CounterSet { name: r.str()?, value: r.i64()?, exp: r.i64()? },
            t => return Err(Error::Corrupt(format!("unknown operation {t}"))),
        });
    }
    if !r.done() {
        return Err(Error::Corrupt("a log frame has trailing bytes".into()));
    }
    Ok(ops)
}

struct Inner {
    dir: PathBuf,
    opts: Options,
    gen: u64,
    wal: Option<log::Log>,
    colls: HashMap<String, Coll>,
    cache: BTreeMap<String, (Vec<u8>, i64)>,
    counters: HashMap<String, Counter>,
    chains: HashMap<String, chain::Chain>,
    analyzer: text::Analyzer,
    #[cfg(feature = "embed")]
    embedder: Option<embed::Embedder>,
    poisoned: Option<String>,
    group_dirty: bool,
    closed: bool,
    recovered_cut: u64,
    lock: Option<std::fs::File>,
    /// Opened by `Store::open_read_only`: every write is refused and no file is created or changed.
    read_only: bool,
}

impl Inner {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Put { coll, mut doc, index, vector } => {
                let c = self.colls.entry(coll).or_default();
                if let Some(old) = c.docs.remove(&doc.id) {
                    for (n, v) in old.fields {
                        c.idx.remove(&(n, v, doc.id));
                    }
                }
                for (n, v) in &doc.fields {
                    c.idx.insert((n.clone(), v.clone(), doc.id));
                }
                if index.is_empty() {
                    c.fts.remove(doc.id);
                } else {
                    c.fts.put(&self.analyzer, doc.id, &index);
                }
                doc.fields.shrink_to_fit();
                doc.body.shrink_to_fit();
                match vector {
                    Some(v) => {
                        if c.vec.put(doc.id, &v).is_err() {
                            c.vec.remove(doc.id);
                        }
                    }
                    None => c.vec.remove(doc.id),
                }
                c.docs.insert(doc.id, doc);
            }
            Op::Del { coll, id } => {
                if let Some(c) = self.colls.get_mut(&coll) {
                    if let Some(old) = c.docs.remove(&id) {
                        for (n, v) in old.fields {
                            c.idx.remove(&(n, v, id));
                        }
                    }
                    c.fts.remove(id);
                    c.vec.remove(id);
                }
            }
            Op::Drop { coll } => {
                self.colls.remove(&coll);
            }
            Op::CacheSet { key, val, exp } => {
                self.cache.insert(key, (val, exp));
            }
            Op::CacheDel { key } => {
                self.cache.remove(&key);
            }
            Op::CounterSet { name, value, exp } => {
                self.counters.insert(name, Counter { value, expires_at: exp });
            }
        }
    }

    fn check(&self) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if self.read_only {
            return Err(Error::Invalid("the store is open read-only".into()));
        }
        if let Some(p) = &self.poisoned {
            return Err(Error::Poisoned(p.clone()));
        }
        Ok(())
    }

    /// Log the operations as one frame, then apply them. `durable`: fsync before returning.
    fn write(&mut self, ops: Vec<Op>, durable: bool) -> Result<bool, Error> {
        self.check()?;
        let frame = encode_ops(&ops);
        let wal = self.wal.as_mut().ok_or(Error::Closed)?;
        if let Err(e) = wal.append(&frame) {
            self.poisoned = Some(e.to_string());
            return Err(e);
        }
        let sync_now = durable || self.opts.durability == Durability::Always;
        if sync_now {
            if let Err(e) = wal.sync() {
                // the frame may or may not be on disk: the caller is told it failed and nothing more is written
                self.poisoned = Some(e.to_string());
                return Err(e);
            }
        }
        for op in ops {
            self.apply(op);
        }
        let mut wake = false;
        if !sync_now {
            if let Durability::Group(_) = self.opts.durability {
                wake = !self.group_dirty;
                self.group_dirty = true;
            }
        }
        if self.wal.as_ref().map_or(0, |w| w.len) > self.opts.compact_bytes {
            self.compact()?;
        }
        Ok(wake)
    }

    /// The whole state: cache and counters as operations, each collection with its records and its saved indexes
    /// (so opening does not tokenize or embed again).
    fn snapshot(&self, gen: u64, now: i64) -> Vec<u8> {
        let mut ops = Vec::new();
        for (k, (v, exp)) in &self.cache {
            if *exp == 0 || *exp > now {
                ops.push(Op::CacheSet { key: k.clone(), val: v.clone(), exp: *exp });
            }
        }
        for (n, c) in &self.counters {
            if c.expires_at == 0 || c.expires_at > now {
                ops.push(Op::CounterSet { name: n.clone(), value: c.value, exp: c.expires_at });
            }
        }
        let mut w = W::default();
        w.raw(SNAP_MAGIC).u64(gen);
        w.bytes(&encode_ops(&ops));
        let mut names: Vec<&String> = self.colls.keys().collect();
        names.sort();
        w.uv(names.len() as u64);
        for name in names {
            let c = &self.colls[name];
            w.str(name).uv(c.docs.len() as u64);
            let mut ids: Vec<&u64> = c.docs.keys().collect();
            ids.sort();
            for id in ids {
                let d = &c.docs[id];
                w.u64(d.id).bytes(&d.body).uv(d.fields.len() as u64);
                for (n, v) in &d.fields {
                    w.str(n);
                    put_val(&mut w, v);
                }
                w.uv(d.text.len() as u64);
                for (wt, t) in &d.text {
                    w.f32(*wt).str(t);
                }
            }
            c.fts.encode(&mut w);
            c.vec.encode(&mut w);
        }
        let crc = crc32fast::hash(&w.0);
        w.raw(&crc.to_le_bytes());
        w.0
    }

    fn load_snapshot(&mut self, b: &[u8], path: &Path) -> Result<(), Error> {
        if b.len() < 16 || &b[0..4] != SNAP_MAGIC {
            return Err(Error::Corrupt(format!("{}: not a snapshot of this version", path.display())));
        }
        let (body, crc) = b.split_at(b.len() - 4);
        if crc32fast::hash(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return Err(Error::Corrupt(format!("{}: checksum does not match", path.display())));
        }
        let mut r = R::new(&body[4..]);
        self.gen = r.u64()?;
        for op in decode_ops(r.bytes()?)? {
            self.apply(op);
        }
        let nc = r.uv()? as usize;
        for _ in 0..nc {
            let name = r.str()?;
            let mut c = Coll::default();
            let nd = r.uv()? as usize;
            c.docs.reserve(nd.min(1 << 24));
            for _ in 0..nd {
                let id = r.u64()?;
                let body = r.bytes()?.to_vec();
                let nf = r.uv()? as usize;
                let mut fields = Vec::with_capacity(nf.min(1024));
                for _ in 0..nf {
                    let n = r.str()?;
                    let v = get_val(&mut r)?;
                    c.idx.insert((n.clone(), v.clone(), id));
                    fields.push((n, v));
                }
                let nt = r.uv()? as usize;
                let mut text = Vec::with_capacity(nt.min(1024));
                for _ in 0..nt {
                    let wt = r.f32()?;
                    text.push((wt, r.str()?));
                }
                c.docs.insert(id, Doc { id, body, fields, text });
            }
            c.fts = text::Index::decode(&mut r)?;
            c.vec = vector::Flat::decode(&mut r)?;
            self.colls.insert(name, c);
        }
        if !r.done() {
            return Err(Error::Corrupt(format!("{}: trailing bytes", path.display())));
        }
        Ok(())
    }

    /// Write the whole state as a snapshot of the next generation and start an empty log for it.
    fn compact(&mut self) -> Result<(), Error> {
        self.check()?;
        let now = now_ms();
        let gen = self.gen + 1;
        let snap = self.snapshot(gen, now);
        let res = (|| {
            // the new log first (empty), then the snapshot that names it: a crash in between leaves the old pair valid
            let new_wal = self.dir.join(wal_name(gen));
            let _ = std::fs::remove_file(&new_wal);
            let (l, _) = log::Log::open(&new_wal, |_, _| Ok(()))?;
            log::sync_dir(&self.dir)?;
            log::write_atomic(&self.dir.join("snapshot"), &snap)?;
            Ok::<_, Error>(l)
        })();
        match res {
            Ok(l) => {
                let old = self.dir.join(wal_name(self.gen));
                self.wal = Some(l);
                self.gen = gen;
                self.group_dirty = false;
                let _ = std::fs::remove_file(old);
                // expired entries are gone from the snapshot: drop them from memory too
                self.cache.retain(|_, (_, exp)| *exp == 0 || *exp > now);
                self.counters.retain(|_, c| c.expires_at == 0 || c.expires_at > now);
                drop(snap);
                trim();
                Ok(())
            }
            Err(e) => {
                self.poisoned = Some(e.to_string());
                Err(e)
            }
        }
    }

    fn coll(&self, name: &str) -> Option<&Coll> {
        self.colls.get(name)
    }

    fn chain(&mut self, name: &str) -> Result<&mut chain::Chain, Error> {
        valid_chain_name(name)?;
        if !self.chains.contains_key(name) {
            if self.read_only {
                return Err(Error::Invalid(format!("no chain \"{name}\"")));
            }
            let (c, cut) = chain::Chain::open(&self.dir.join(format!("chain-{name}.log")))?;
            self.recovered_cut += cut;
            self.chains.insert(name.to_string(), c);
        }
        Ok(self.chains.get_mut(name).unwrap())
    }
}

const SNAP_MAGIC: &[u8; 4] = b"KWS2";
/// On close, a log longer than this is folded into a snapshot.
const CLOSE_COMPACT: u64 = 1 << 20;

/// Give freed heap back to the system after a large load (glibc keeps it otherwise, and RSS would show it).
fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // Safety: malloc_trim only releases free memory of the allocator.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn wal_name(gen: u64) -> String {
    format!("wal-{gen:08}.log")
}

fn valid_chain_name(n: &str) -> Result<(), Error> {
    if n.is_empty() || n.len() > 100 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.') || n.starts_with('.') {
        return Err(Error::Invalid(format!("\"{n}\" is not a chain name (letters, digits, _ - .)")));
    }
    Ok(())
}

static FAKE_NOW: AtomicI64 = AtomicI64::new(0);

/// The clock in ms since the epoch (tests set a fake one with `set_clock`).
pub fn now_ms() -> i64 {
    let f = FAKE_NOW.load(Ordering::Relaxed);
    if f != 0 {
        return f;
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Tests: a fixed clock (0: the real one).
pub fn set_clock(ms: i64) {
    FAKE_NOW.store(ms, Ordering::Relaxed);
}

// ------------------------------------------------------------------------------------------------ the store

struct Shared {
    inner: Mutex<Inner>,
    cv: Condvar,
}

pub struct Store {
    sh: Arc<Shared>,
    flusher: Option<JoinHandle<()>>,
}

fn lock_dir(dir: &Path) -> Result<std::fs::File, Error> {
    let p = dir.join("LOCK");
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).map_err(|e| Error::io(&p, e))?;
    // Safety: flock on a file descriptor we own.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r != 0 {
        return Err(Error::Locked(format!("{}: another process has this store open (one process per directory)", dir.display())));
    }
    Ok(f)
}

impl Store {
    pub fn open(dir: impl AsRef<Path>, opts: Options) -> Result<Store, Error> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let lock = lock_dir(&dir)?;
        let mut inner = Inner {
            dir: dir.clone(),
            opts: opts.clone(),
            gen: 0,
            wal: None,
            colls: HashMap::new(),
            cache: BTreeMap::new(),
            counters: HashMap::new(),
            chains: HashMap::new(),
            analyzer: text::Analyzer::default(),
            #[cfg(feature = "embed")]
            embedder: None,
            poisoned: None,
            group_dirty: false,
            closed: false,
            recovered_cut: 0,
            lock: Some(lock),
            read_only: false,
        };
        // snapshot
        let sp = dir.join("snapshot");
        if sp.exists() {
            let b = std::fs::read(&sp).map_err(|e| Error::io(&sp, e))?;
            inner.load_snapshot(&b, &sp)?;
        }
        // the log of this generation; older ones are leftovers of a compaction
        let wp = dir.join(wal_name(inner.gen));
        let mut replay = Vec::new();
        let (wal, cut) = log::Log::open(&wp, |_, b| {
            replay.push(decode_ops(b)?);
            Ok(())
        })?;
        for ops in replay {
            for op in ops {
                inner.apply(op);
            }
        }
        inner.recovered_cut = cut;
        trim();
        inner.wal = Some(wal);
        let gen = inner.gen;
        for e in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))?.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("wal-") && n.ends_with(".log") && n != wal_name(gen) {
                let _ = std::fs::remove_file(e.path());
            }
            if let Some(c) = n.strip_prefix("chain-").and_then(|x| x.strip_suffix(".log")) {
                inner.chain(c)?;
            }
        }
        let sh = Arc::new(Shared { inner: Mutex::new(inner), cv: Condvar::new() });
        let flusher = match opts.durability {
            Durability::Group(ms) => {
                let s = sh.clone();
                Some(std::thread::Builder::new().name("kurwa-flush".into()).spawn(move || flush_loop(s, ms)).map_err(|e| Error::Io(e.to_string()))?)
            }
            _ => None,
        };
        Ok(Store { sh, flusher })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.sh.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self, ops: Vec<Op>, durable: bool) -> Result<(), Error> {
        let wake = self.lock().write(ops, durable)?;
        if wake {
            self.sh.cv.notify_one();
        }
        Ok(())
    }

    // ------------------------------------------------------------------ records

    pub fn put(&self, coll: &str, id: u64, d: DocIn) -> Result<(), Error> {
        self.put_many(coll, vec![(id, d)])
    }

    /// Several records in one atomic write.
    pub fn put_many(&self, coll: &str, docs: Vec<(u64, DocIn)>) -> Result<(), Error> {
        if coll.is_empty() {
            return Err(Error::Invalid("a collection needs a name".into()));
        }
        let mut ops = Vec::with_capacity(docs.len());
        {
            let g = self.lock();
            for (id, d) in docs {
                let vector = match (d.vector, d.embed) {
                    (Some(v), _) => Some(v),
                    (None, true) => Some(g.embed_parts(&d.text)?),
                    (None, false) => None,
                };
                if let Some(v) = &vector {
                    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
                        return Err(Error::Invalid("a vector of finite numbers".into()));
                    }
                    if let Some(c) = g.coll(coll) {
                        if c.vec.len() > 0 && c.vec.dim != v.len() && !(c.vec.len() == 1 && c.vec.get(id).is_some()) {
                            return Err(Error::Invalid(format!("a vector of {} numbers in a collection of {}", v.len(), c.vec.dim)));
                        }
                    }
                }
                let text = if d.index_only { vec![] } else { d.text.clone() };
                ops.push(Op::Put { coll: coll.to_string(), doc: Doc { id, body: d.body, fields: d.fields, text }, index: d.text, vector });
            }
        }
        self.write(ops, false)
    }

    pub fn delete(&self, coll: &str, id: u64) -> Result<bool, Error> {
        let had = self.lock().coll(coll).map_or(false, |c| c.docs.contains_key(&id));
        if had {
            self.write(vec![Op::Del { coll: coll.to_string(), id }], false)?;
        }
        Ok(had)
    }

    pub fn drop_collection(&self, coll: &str) -> Result<(), Error> {
        self.write(vec![Op::Drop { coll: coll.to_string() }], false)
    }

    pub fn get(&self, coll: &str, id: u64) -> Option<Doc> {
        self.lock().coll(coll).and_then(|c| c.docs.get(&id).cloned())
    }

    pub fn count(&self, coll: &str) -> usize {
        self.lock().coll(coll).map_or(0, |c| c.docs.len())
    }

    /// Ids by an indexed field: values in `[lo, hi]` (both inclusive; `None` is open), ordered by value then id.
    pub fn list(&self, coll: &str, field: &str, lo: Option<Val>, hi: Option<Val>, limit: usize, desc: bool) -> Vec<u64> {
        let g = self.lock();
        let Some(c) = g.coll(coll) else { return vec![] };
        let f = field.to_string();
        let lo_b = match lo {
            Some(v) => Bound::Included((f.clone(), v, 0)),
            None => Bound::Included((f.clone(), Val::Int(i64::MIN), 0)),
        };
        let hi_b = match hi {
            Some(v) => Bound::Included((f.clone(), v, u64::MAX)),
            // past every value of this field: the next field name
            None => Bound::Excluded((format!("{f}\u{0}"), Val::Int(i64::MIN), 0)),
        };
        let it = c.idx.range((lo_b, hi_b)).map(|(_, _, id)| *id);
        if desc {
            it.rev().take(limit).collect()
        } else {
            it.take(limit).collect()
        }
    }

    /// Every id of a collection, ascending.
    pub fn ids(&self, coll: &str) -> Vec<u64> {
        let g = self.lock();
        let mut v: Vec<u64> = g.coll(coll).map(|c| c.docs.keys().copied().collect()).unwrap_or_default();
        v.sort_unstable();
        v
    }

    pub fn search(&self, coll: &str, q: &Query) -> Result<Vec<Hit>, Error> {
        let g = self.lock();
        let Some(c) = g.coll(coll) else { return Ok(vec![]) };
        if q.k == 0 {
            return Ok(vec![]);
        }
        let cf = Compiled::new(&q.filters);
        let keep = |id: u64| cf.empty() || c.docs.get(&id).is_some_and(|d| cf.matches(d));
        let text = q.text.as_deref().filter(|t| !t.trim().is_empty());
        let mut bm: Vec<(u64, f32)> = text.map(|t| c.fts.scores(&g.analyzer, t, &keep).into_iter().collect()).unwrap_or_default();
        bm.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let qv = match (&q.vector, q.embed, text) {
            (Some(v), _, _) => Some(v.clone()),
            (None, true, Some(t)) => Some(g.embed_text(t)?),
            _ => None,
        };
        let mut vs: Vec<(u64, f32)> = match &qv {
            Some(v) if c.vec.len() > 0 => c.vec.scan(v, &keep).map_err(Error::Invalid)?,
            _ => vec![],
        };
        if let Some(m) = q.min_cos {
            vs.retain(|x| x.1 >= m);
        }
        vs.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let both = text.is_some() && qv.is_some();
        let mut hits: Vec<Hit> = if both {
            // reciprocal rank fusion (k = 60): no score scales to reconcile
            let mut m: HashMap<u64, Hit> = HashMap::new();
            for (rank, (id, s)) in bm.iter().enumerate() {
                let h = m.entry(*id).or_insert(Hit { id: *id, score: 0.0, bm25: None, cos: None });
                h.score += 1.0 / (61.0 + rank as f32);
                h.bm25 = Some(*s);
            }
            for (rank, (id, s)) in vs.iter().enumerate() {
                let h = m.entry(*id).or_insert(Hit { id: *id, score: 0.0, bm25: None, cos: None });
                h.score += 1.0 / (61.0 + rank as f32);
                h.cos = Some(*s);
            }
            m.into_values().collect()
        } else if qv.is_some() {
            vs.into_iter().map(|(id, s)| Hit { id, score: s, bm25: None, cos: Some(s) }).collect()
        } else {
            bm.into_iter().map(|(id, s)| Hit { id, score: s, bm25: Some(s), cos: None }).collect()
        };
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
        hits.truncate(q.k);
        Ok(hits)
    }

    // ------------------------------------------------------------------ embeddings

    #[cfg(feature = "embed")]
    pub fn load_embedder(&self, dir: impl AsRef<Path>) -> Result<usize, Error> {
        let e = embed::Embedder::load(dir.as_ref())?;
        let d = e.dim;
        self.lock().embedder = Some(e);
        Ok(d)
    }

    pub fn embed(&self, text: &str) -> Result<Vec<f32>, Error> {
        self.lock().embed_text(text)
    }

    /// Give memory back after a bulk load: the model's resident pages, and the heap the allocator holds free.
    pub fn trim(&self) {
        #[cfg(feature = "embed")]
        if let Some(e) = &self.lock().embedder {
            e.release_pages();
        }
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // Safety: malloc_trim only returns free heap pages to the system.
        unsafe {
            libc::malloc_trim(0);
        }
    }

    // ------------------------------------------------------------------ cache

    pub fn cache_get(&self, key: &str) -> Option<Vec<u8>> {
        let now = now_ms();
        self.lock().cache.get(key).filter(|(_, exp)| *exp == 0 || *exp > now).map(|(v, _)| v.clone())
    }

    /// `ttl_ms` 0: kept until deleted.
    pub fn cache_set(&self, key: &str, val: &[u8], ttl_ms: i64) -> Result<(), Error> {
        if key.is_empty() {
            return Err(Error::Invalid("a cache key".into()));
        }
        let exp = if ttl_ms > 0 { now_ms() + ttl_ms } else { 0 };
        self.write(vec![Op::CacheSet { key: key.to_string(), val: val.to_vec(), exp }], false)
    }

    pub fn cache_del(&self, key: &str) -> Result<bool, Error> {
        let had = self.lock().cache.contains_key(key);
        if had {
            self.write(vec![Op::CacheDel { key: key.to_string() }], false)?;
        }
        Ok(had)
    }

    /// Live entries whose key starts with `prefix`, in key order.
    pub fn cache_scan(&self, prefix: &str, limit: usize) -> Vec<(String, Vec<u8>)> {
        let now = now_ms();
        let g = self.lock();
        g.cache
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter(|(_, (_, exp))| *exp == 0 || *exp > now)
            .take(limit)
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect()
    }

    // ------------------------------------------------------------------ counters

    pub fn counter_get(&self, name: &str) -> i64 {
        let now = now_ms();
        self.lock().counters.get(name).filter(|c| c.expires_at == 0 || c.expires_at > now).map_or(0, |c| c.value)
    }

    /// Add to several counters at once: all of them change, durably, or none does. An item over its limit refuses
    /// the whole add. An I/O error is an error, never an "ok".
    pub fn counter_add(&self, items: &[CounterItem]) -> Result<CounterResult, Error> {
        if items.is_empty() {
            return Ok(CounterResult { ok: true, values: vec![], refused: None });
        }
        let now = now_ms();
        let mut g = self.lock();
        g.check()?;
        let mut next: HashMap<&str, (i64, i64)> = HashMap::new();
        let mut values = Vec::with_capacity(items.len());
        let mut refused = None;
        for (i, it) in items.iter().enumerate() {
            if it.name.is_empty() {
                return Err(Error::Invalid("a counter needs a name".into()));
            }
            let (cur, exp) = next.get(it.name.as_str()).copied().unwrap_or_else(|| {
                g.counters.get(&it.name).filter(|c| c.expires_at == 0 || c.expires_at > now).map_or((0, it.expires_at.unwrap_or(0)), |c| (c.value, c.expires_at))
            });
            let v = cur.checked_add(it.delta).ok_or_else(|| Error::Invalid(format!("counter {} would overflow", it.name)))?;
            if refused.is_none() && it.limit.is_some_and(|l| v > l) {
                refused = Some(i);
            }
            let exp = it.expires_at.unwrap_or(exp);
            next.insert(&it.name, (v, exp));
            values.push(v);
        }
        if let Some(r) = refused {
            let cur = items.iter().map(|it| g.counters.get(&it.name).filter(|c| c.expires_at == 0 || c.expires_at > now).map_or(0, |c| c.value)).collect();
            return Ok(CounterResult { ok: false, values: cur, refused: Some(r) });
        }
        let ops = next.into_iter().map(|(n, (value, exp))| Op::CounterSet { name: n.to_string(), value, exp }).collect();
        g.write(ops, true)?;
        Ok(CounterResult { ok: true, values, refused: None })
    }

    // ------------------------------------------------------------------ chains

    pub fn chain_append(&self, stream: &str, at: i64, task: Option<String>, actor: String, kind: String, data: String) -> Result<chain::Row, Error> {
        let mut g = self.lock();
        g.check()?;
        let r = g.chain(stream)?.append(at, task, actor, kind, data);
        if let Err(e @ Error::Io(_)) = &r {
            g.poisoned = Some(e.to_string());
        }
        r
    }

    pub fn chain_import(&self, stream: &str, row: chain::Row) -> Result<chain::Row, Error> {
        let mut g = self.lock();
        g.check()?;
        let r = g.chain(stream)?.import(row);
        if let Err(e @ Error::Io(_)) = &r {
            g.poisoned = Some(e.to_string());
        }
        r
    }

    /// Import many rows with one fsync (see `chain::Chain::import_many`). Returns how many were added.
    pub fn chain_import_many(&self, stream: &str, rows: Vec<chain::Row>) -> Result<u64, Error> {
        let mut g = self.lock();
        g.check()?;
        let r = g.chain(stream)?.import_many(rows);
        if let Err(e @ Error::Io(_)) = &r {
            g.poisoned = Some(e.to_string());
        }
        r
    }

    pub fn chain_read(&self, stream: &str, from_seq: u64, limit: usize) -> Result<Vec<chain::Row>, Error> {
        self.lock().chain(stream)?.read(from_seq, limit)
    }

    pub fn chain_len(&self, stream: &str) -> Result<u64, Error> {
        Ok(self.lock().chain(stream)?.len())
    }

    pub fn chain_last(&self, stream: &str) -> Result<(u64, [u8; 32]), Error> {
        let mut g = self.lock();
        let c = g.chain(stream)?;
        Ok((c.len(), c.last()))
    }

    pub fn chain_seq_at(&self, stream: &str, at: i64) -> Result<u64, Error> {
        Ok(self.lock().chain(stream)?.seq_at(at))
    }

    pub fn chain_verify(&self, stream: &str) -> Result<chain::Verify, Error> {
        self.lock().chain(stream)?.verify()
    }

    // ------------------------------------------------------------------ maintenance

    /// fsync whatever group commit has not synced yet.
    pub fn sync(&self) -> Result<(), Error> {
        let mut g = self.lock();
        g.check()?;
        let r = g.wal.as_mut().ok_or(Error::Closed)?.sync();
        if let Err(e) = &r {
            g.poisoned = Some(e.to_string());
        }
        g.group_dirty = false;
        r
    }

    pub fn compact(&self) -> Result<(), Error> {
        self.lock().compact()
    }

    pub fn stats(&self) -> Stats {
        let g = self.lock();
        Stats {
            collections: g.colls.len(),
            docs: g.colls.values().map(|c| c.docs.len()).sum(),
            vectors: g.colls.values().map(|c| c.vec.len()).sum(),
            cache_entries: g.cache.len(),
            counters: g.counters.len(),
            chains: g.chains.len(),
            chain_rows: g.chains.values().map(|c| c.len()).sum(),
            wal_bytes: g.wal.as_ref().map_or(0, |w| w.len),
            chain_bytes: g.chains.values().map(|c| c.bytes()).sum(),
            generation: g.gen,
            recovered_cut: g.recovered_cut,
        }
    }

    /// Sync and close; later calls return `Closed`. Also done on drop.
    pub fn close(&mut self) -> Result<(), Error> {
        let r = {
            let mut g = self.lock();
            if g.closed {
                return Ok(());
            }
            // a long log is folded into a snapshot now, so the next open loads saved indexes instead of replaying it
            let r = if g.poisoned.is_some() {
                Ok(())
            } else if g.wal.as_ref().map_or(0, |w| w.len) > CLOSE_COMPACT {
                g.compact()
            } else {
                g.wal.as_mut().map_or(Ok(()), |w| w.sync())
            };
            g.closed = true;
            g.wal = None;
            g.chains.clear();
            g.lock = None; // the directory is free for the next open
            r
        };
        self.sh.cv.notify_all();
        if let Some(h) = self.flusher.take() {
            let _ = h.join();
        }
        r
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Inner {
    #[allow(unused_variables)]
    fn embed_text(&self, t: &str) -> Result<Vec<f32>, Error> {
        #[cfg(feature = "embed")]
        if let Some(e) = &self.embedder {
            return Ok(e.embed(t));
        }
        Err(Error::Invalid("no embedding model is loaded".into()))
    }
    fn embed_parts(&self, parts: &[(f32, String)]) -> Result<Vec<f32>, Error> {
        let t: Vec<&str> = parts.iter().map(|(_, s)| s.as_str()).collect();
        self.embed_text(&t.join("\n"))
    }
}

/// Group commit: sleeps on a condition variable while nothing is written (no timer, no CPU when idle); after the first
/// write of a window it waits `ms` and syncs once for every write in it.
fn flush_loop(sh: Arc<Shared>, ms: u64) {
    loop {
        let mut g = sh.inner.lock().unwrap_or_else(|p| p.into_inner());
        while !g.group_dirty && !g.closed {
            g = sh.cv.wait(g).unwrap_or_else(|p| p.into_inner());
        }
        if g.closed {
            return;
        }
        drop(g);
        std::thread::sleep(Duration::from_millis(ms));
        let mut g = sh.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.closed {
            return;
        }
        if g.group_dirty && g.poisoned.is_none() {
            if let Some(w) = g.wal.as_mut() {
                if let Err(e) = w.sync() {
                    g.poisoned = Some(e.to_string());
                }
            }
        }
        g.group_dirty = false;
    }
}
