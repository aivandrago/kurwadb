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

pub mod backup;
pub mod chain;
pub mod codes;
#[cfg(feature = "embed")]
pub mod embed;
#[cfg(feature = "embed")]
mod unigram;
pub mod enc;
pub mod hnsw;
pub mod keyset;
pub mod log;
pub mod pack;
pub mod readonly;
pub mod schema;
pub mod sealed;
pub mod text;
pub mod txn;
mod exact;
pub mod vector;

pub use pack::{Class, Pack, PackItem, PackMust, PackQuery, PackSource, Why};
pub use schema::{Index, Ring, Schema, Unique};
pub use txn::{Cond, FailKind, TxnFail, TxnId, TxnOp, TxnOut, TxnResult};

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
    /// A unique key is taken (a plain write; a transaction answers `ok: false` instead).
    Conflict(String),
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
            Error::Conflict(s) => write!(f, "{s}"),
            Error::Poisoned(s) => write!(f, "the store refuses writes after an earlier I/O error ({s}); open it again"),
            Error::Closed => write!(f, "the store is closed"),
        }
    }
}
impl std::error::Error for Error {}

// ------------------------------------------------------------------------------------------------ values

/// A field name or a text value of a field. Shared: the store keeps one copy of each distinct name and text value
/// (the records, the field index and the schema's indexes hold the same one), so a value repeated over many records
/// costs one pointer each.
pub type Name = Arc<str>;

/// A value of an indexed field. Integers sort before strings.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Val {
    Int(i64),
    Str(Name),
}

/// The distinct field names and text values of a store (see `Name`); a value no record holds any more is dropped at
/// the next compaction.
#[derive(Default)]
pub(crate) struct Atoms(std::collections::HashSet<Name>);

impl Atoms {
    pub(crate) fn get(&mut self, s: &Name) -> Name {
        match self.0.get(&**s) {
            Some(a) => a.clone(),
            None => {
                self.0.insert(s.clone());
                s.clone()
            }
        }
    }
    pub(crate) fn fields(&mut self, f: &mut [(Name, Val)]) {
        for (n, v) in f.iter_mut() {
            *n = self.get(n);
            if let Val::Str(s) = v {
                *s = self.get(s);
            }
        }
    }
    /// Drop the values only this table holds.
    pub(crate) fn sweep(&mut self) {
        self.0.retain(|a| Arc::strong_count(a) > 1);
        self.0.shrink_to_fit();
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DocIn {
    /// Opaque bytes (JSON in devops-operator).
    pub body: Vec<u8>,
    /// Indexed fields; a name may repeat (a set of values).
    pub fields: Vec<(Name, Val)>,
    /// Weighted parts for full-text search, e.g. `[(2.0, heading), (1.0, text)]`.
    pub text: Vec<(f32, String)>,
    /// A vector for similarity; or `embed: true` and the store's model makes one from the text.
    pub vector: Option<Vec<f32>>,
    pub embed: bool,
    /// Index the text but do not keep it (the caller keeps it elsewhere): saves its memory; `get` returns no text.
    pub index_only: bool,
    /// ms since the epoch after which the record is gone (invisible to every read, removed at the next compaction);
    /// 0: the collection schema's `ttl_ms` from now, if it has one, else never.
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub id: u64,
    pub body: Vec<u8>,
    pub fields: Vec<(Name, Val)>,
    pub text: Vec<(f32, String)>,
    /// The write sequence (`Stats::lsn`) of the write that last put this record: compare-and-set in `txn`.
    pub version: u64,
    /// ms since the epoch after which the record is gone; 0: never.
    pub expires_at: i64,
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
    /// Text and vector together: how many of each side's best are fused (reciprocal rank fusion). None: the default
    /// (`fusion_depth`); `Some(0)`: the complete lists (every match of either side).
    pub fusion_depth: Option<usize>,
    /// Score every vector (a full scan) even when the collection has a vector graph: the exact answer.
    pub exact: bool,
    /// Candidates kept by a graph search (default `IndexOptions::params.ef_search`; at least k).
    pub ef: Option<usize>,
}

/// Below this many records a hybrid search fuses the complete lists by default (the answers of every release before
/// 2026-12-26, and cheap at that size); at and above it each side's best `max(4 k, 50)`.
pub const FUSION_COMPLETE_MAX: usize = 5000;

/// The default number of each side's best fused by a hybrid search over `records` records (`Query::fusion_depth`);
/// `usize::MAX`: the complete lists.
pub fn fusion_depth(k: usize, records: usize) -> usize {
    if records < FUSION_COMPLETE_MAX {
        usize::MAX
    } else {
        k.saturating_mul(4).max(50)
    }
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
    /// No fsync at all, counters and chains included: a replica of a cluster (ADR 0016), whose writes are durable in
    /// the replicated log before they are applied here; after a crash the replica is rebuilt from its last snapshot
    /// and that log, never from what this directory holds.
    Replicated,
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
    /// The write sequence: one more for every logged write (a frame). Record versions are values of it.
    pub lsn: u64,
    /// The store has used a phase-3 feature (transactions…) and writes the snapshot format that keeps versions.
    pub v3: bool,
    /// Bytes of the body segment (bodies of `cold_bodies` collections on disk, memory-mapped).
    pub cold_bytes: u64,
    /// Bytes of bodies of `cold_bodies` collections written since the last compaction (still in memory).
    pub cold_ram_bytes: u64,
    /// Entries of all key sets.
    pub set_keys: u64,
    /// Collections with a vector graph (ADR 0020), and the vectors in their graphs.
    pub vector_graphs: usize,
    pub graph_nodes: usize,
    /// Bytes held by the vectors of all collections and their graphs.
    pub vector_bytes: u64,
    /// Bytes of the finer half of the vectors, in a mapped file (ADR 0023): on disk, not in memory.
    pub vector_exact_bytes: u64,
    /// Collections whose graph answers searches now (its measured recall holds), and the lowest measured recall@10 of
    /// any graph (1.0 when no graph has been measured yet).
    pub graphs_used: usize,
    pub graph_recall: f32,
    /// Collections whose graph was dropped for a measured recall below the line (built again at twice the size).
    pub graphs_parked: usize,
    /// Collections whose binary pre-filter is on, and the lowest measured recall@10 of any (1.0 before a measurement).
    pub prefilters: usize,
    pub prefilter_recall: f32,
}

// ------------------------------------------------------------------------------------------------ search helpers

/// The best `n` of (id, score) pairs: highest score first, then lowest id — the order of a full sort, cut at `n`.
struct TopK {
    n: usize,
    heap: std::collections::BinaryHeap<Worst>,
    /// Everything, when there is no limit (sorted once at the end: cheaper than a heap of all of it).
    all: Vec<(u64, f32)>,
}

/// Ordered so that the heap's root is the worst entry kept (lowest score, then highest id).
#[derive(PartialEq)]
struct Worst(f32, u64);
impl Eq for Worst {}
impl PartialOrd for Worst {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Worst {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.0.total_cmp(&self.0).then(self.1.cmp(&o.1))
    }
}

impl TopK {
    fn new(n: usize) -> Self {
        TopK { n, heap: std::collections::BinaryHeap::with_capacity(n.min(4096) + 1), all: Vec::new() }
    }
    #[inline]
    fn push(&mut self, id: u64, s: f32) {
        if self.n == usize::MAX {
            self.all.push((id, s));
        } else if self.heap.len() < self.n {
            self.heap.push(Worst(s, id));
        } else if let Some(mut w) = self.heap.peek_mut() {
            if Worst(s, id) < *w {
                *w = Worst(s, id);
            }
        }
    }
    /// The lowest score kept, once `n` are kept.
    #[allow(dead_code)]
    fn floor(&self) -> Option<f32> {
        (self.heap.len() >= self.n).then(|| self.heap.peek().map(|w| w.0)).flatten()
    }
    fn into_sorted(mut self) -> Vec<(u64, f32)> {
        if self.n == usize::MAX {
            top_n(&mut self.all, usize::MAX);
            return self.all;
        }
        self.heap.into_sorted_vec().into_iter().map(|w| (w.1, w.0)).collect()
    }
}

/// Sort (score descending, id ascending) and keep the first `n`, without sorting what is cut.
fn top_n(v: &mut Vec<(u64, f32)>, n: usize) {
    let cmp = |a: &(u64, f32), b: &(u64, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
    if n < v.len() {
        v.select_nth_unstable_by(n, cmp);
        v.truncate(n);
    }
    v.sort_unstable_by(cmp);
}

/// The ids that can pass a search's filters, from the field index: ascending, deduplicated. Once one filter has given
/// its ids, a later filter with more than 8 times as many index entries is not worth reading and is left to the
/// per-record check. The flag is true when every filter was answered by the index (the ids pass all of them).
fn candidates(idx: &BTreeSet<(Name, Val, u64)>, filters: &[Filter]) -> Option<(Vec<u64>, bool)> {
    let mut sets: Vec<Vec<u64>> = Vec::new();
    let mut all = true;
    let mut cap = usize::MAX;
    'f: for f in filters {
        let mut ids: Vec<u64> = Vec::new();
        let ranges: Vec<(Bound<(Name, Val, u64)>, Bound<(Name, Val, u64)>)> = match f {
            Filter::In(n, vals) => {
                let n: Name = n.as_str().into();
                vals.iter().map(|v| (Bound::Included((n.clone(), v.clone(), 0)), Bound::Included((n.clone(), v.clone(), u64::MAX)))).collect()
            }
            Filter::Range(n, lo, hi) => {
                let nm: Name = n.as_str().into();
                let lo_b = Bound::Included((nm.clone(), lo.clone().unwrap_or(Val::Int(i64::MIN)), 0));
                let hi_b = match hi {
                    Some(h) => Bound::Excluded((nm.clone(), h.clone(), 0)),
                    None => Bound::Excluded((format!("{n}\u{0}").into(), Val::Int(i64::MIN), 0)),
                };
                vec![(lo_b, hi_b)]
            }
        };
        for (lo, hi) in ranges {
            if matches!((&lo, &hi), (Bound::Included(a), Bound::Excluded(b)) if a >= b) {
                continue;
            }
            for (_, _, id) in idx.range((lo, hi)) {
                ids.push(*id);
                if ids.len() > cap {
                    all = false;
                    continue 'f;
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        cap = cap.min(ids.len().saturating_mul(8).max(64));
        sets.push(ids);
    }
    if sets.is_empty() {
        return None;
    }
    sets.sort_by_key(|s| s.len());
    let mut it = sets.into_iter();
    let mut acc = it.next().unwrap();
    for s in it {
        let mut j = 0;
        acc.retain(|id| {
            while j < s.len() && s[j] < *id {
                j += 1;
            }
            j < s.len() && s[j] == *id
        });
    }
    Some((acc, all))
}

// ------------------------------------------------------------------------------------------------ state

#[derive(Default)]
struct Coll {
    docs: HashMap<u64, Doc>,
    idx: BTreeSet<(Name, Val, u64)>,
    fts: text::Index,
    vec: vector::Flat,
    /// The unique indexes of the collection's schema (key → record id), in the order of `Schema::unique`.
    uniq: Vec<HashMap<Vec<Val>, u64>>,
    /// The composite indexes of the schema, in the order of `Schema::indexes`.
    comp: Vec<BTreeSet<(Vec<Val>, u64)>>,
    /// The ring of the schema: (group, id).
    ring: BTreeSet<(Vec<Val>, u64)>,
    /// The records that expire: (expires_at, id).
    ttl: BTreeSet<(i64, u64)>,
    /// Records whose body is in the body segment (`schema.cold_bodies`): id → (offset, length); their `Doc::body`
    /// is empty.
    cold: HashMap<u64, (u64, u32)>,
}

impl Coll {
    fn alive(&self, id: u64, now: i64) -> bool {
        self.docs.get(&id).is_some_and(|d| d.expires_at == 0 || d.expires_at > now)
    }
    /// How many records have expired (and wait for a compaction).
    fn expired(&self, now: i64) -> usize {
        if self.ttl.is_empty() {
            0
        } else {
            self.ttl.range(..=(now, u64::MAX)).count()
        }
    }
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
        self.ins.iter().all(|(name, vals)| d.fields.iter().any(|(n, v)| &**n == *name && vals.contains(v)))
            && self.ranges.iter().all(|(name, lo, hi)| d.fields.iter().any(|(n, v)| &**n == *name && lo.map_or(true, |l| v >= l) && hi.map_or(true, |h| v < h)))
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
    /// A chain row written by a transaction: logged here first, then appended to its chain file (and appended again
    /// on open if a crash came between the two).
    ChainRow { stream: String, row: chain::Row },
    /// The store uses the phase-3 format from this frame on (snapshots keep record versions).
    Format { v: u32 },
    /// A collection's schema is set (None: removed).
    SchemaSet { coll: String, schema: Option<schema::Schema> },
    /// A sequence has issued every value up to `value` (it never goes back).
    SeqSet { name: String, value: u64 },
    /// A migration ran (in the same frame as its writes).
    Migrated { name: String, version: u32, at: i64 },
    /// A key of a key set (by its hash) is put.
    SetPut { set: String, h: u128, at: i64, exp: i64, val: Option<String> },
    SetDel { set: String, h: u128 },
    SetDrop { set: String },
}

/// The snapshot and frame format a store writes once it has used a phase-3 feature.
const FORMAT_V3: u32 = 3;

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
        1 => Ok(Val::Str(r.str()?.into())),
        _ => Err(Error::Corrupt("bad value tag".into())),
    }
}

fn encode_ops(ops: &[Op]) -> Vec<u8> {
    let mut w = W::default();
    w.uv(ops.len() as u64);
    for op in ops {
        match op {
            Op::Put { coll, doc, index, vector } => {
                // tag 9: the same with the record's expiry at the end (only an expiring record needs it)
                w.u8(if doc.expires_at != 0 { 9 } else { 1 }).str(coll).u64(doc.id).bytes(&doc.body).uv(doc.fields.len() as u64);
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
                if doc.expires_at != 0 {
                    w.i64(doc.expires_at);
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
            Op::ChainRow { stream, row } => {
                w.u8(7).str(stream).bytes(&chain::encode(row));
            }
            Op::Format { v } => {
                w.u8(15).uv(*v as u64);
            }
            Op::SeqSet { name, value } => {
                w.u8(10).str(name).u64(*value);
            }
            Op::Migrated { name, version, at } => {
                w.u8(11).str(name).uv(*version as u64).i64(*at);
            }
            Op::SetPut { set, h, at, exp, val } => {
                w.u8(12).str(set).raw(&h.to_be_bytes()).i64(*at).i64(*exp).opt_str(val.as_deref());
            }
            Op::SetDel { set, h } => {
                w.u8(13).str(set).raw(&h.to_be_bytes());
            }
            Op::SetDrop { set } => {
                w.u8(14).str(set);
            }
            Op::SchemaSet { coll, schema: sc } => {
                w.u8(8).str(coll);
                match sc {
                    None => {
                        w.u8(0);
                    }
                    Some(x) => {
                        w.u8(1);
                        schema::encode(x, &mut w);
                    }
                }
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
            t @ (1 | 9) => {
                let coll = r.str()?;
                let id = r.u64()?;
                let body = r.bytes()?.to_vec();
                let nf = r.uv()? as usize;
                let mut fields = Vec::with_capacity(nf.min(1024));
                for _ in 0..nf {
                    let name: Name = r.str()?.into();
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
                let expires_at = if t == 9 { r.i64()? } else { 0 };
                Op::Put { coll, doc: Doc { id, body, fields, text: if stored { text.clone() } else { vec![] }, version: 0, expires_at }, index: text, vector }
            }
            2 => Op::Del { coll: r.str()?, id: r.u64()? },
            3 => Op::Drop { coll: r.str()? },
            4 => Op::CacheSet { key: r.str()?, val: r.bytes()?.to_vec(), exp: r.i64()? },
            5 => Op::CacheDel { key: r.str()? },
            6 => Op::CounterSet { name: r.str()?, value: r.i64()?, exp: r.i64()? },
            8 => {
                let coll = r.str()?;
                let sc = match r.u8()? {
                    0 => None,
                    1 => Some(schema::decode(&mut r)?),
                    _ => return Err(Error::Corrupt("bad schema tag".into())),
                };
                Op::SchemaSet { coll, schema: sc }
            }
            10 => Op::SeqSet { name: r.str()?, value: r.u64()? },
            11 => Op::Migrated { name: r.str()?, version: r.uv()? as u32, at: r.i64()? },
            12 => Op::SetPut { set: r.str()?, h: u128::from_be_bytes(r.take(16)?.try_into().unwrap()), at: r.i64()?, exp: r.i64()?, val: r.opt_str()? },
            13 => Op::SetDel { set: r.str()?, h: u128::from_be_bytes(r.take(16)?.try_into().unwrap()) },
            14 => Op::SetDrop { set: r.str()? },
            7 => Op::ChainRow { stream: r.str()?, row: chain::decode(r.bytes()?)? },
            15 => {
                let v = r.uv()?;
                if v as u32 != FORMAT_V3 {
                    return Err(Error::Corrupt(format!("format {v} is newer than this build reads")));
                }
                Op::Format { v: v as u32 }
            }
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
    /// Schemas by collection (kept when a collection's records are dropped).
    schemas: HashMap<String, schema::Schema>,
    /// Sequences: the last value each has issued.
    seqs: BTreeMap<String, u64>,
    /// Migrations that ran: name → (version, when).
    migrations: BTreeMap<String, (u32, i64)>,
    /// Key sets (`seen`, `once_post`, `deny`…) by name.
    sets: BTreeMap<String, keyset::KeySet>,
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
    /// The write sequence (see `Stats::lsn`).
    lsn: u64,
    /// A phase-3 feature was used: snapshots are written as `KWS3` (with versions), never as `KWS2` again.
    v3: bool,
    /// The body segment of this generation (bodies of `cold_bodies` collections), mapped read-only.
    seg: Option<BodySeg>,
    /// Bytes of bodies of `cold_bodies` collections held in memory (written since the segment was made).
    cold_ram: u64,
    /// One copy of each field name and text value (see `Name`).
    atoms: Atoms,
    /// When collections get a vector graph (ADR 0020), for every collection.
    vopts: vector::IndexOptions,
    /// A write compacts once the bodies of `cold_bodies` collections in memory pass the cold delta (see
    /// `Store::set_auto_compact`).
    auto_compact: bool,
}

/// An immutable file of record bodies written at a compaction (`bodies-<gen>.seg`: magic `KBS1`, the generation,
/// then the bodies back to back; its length and CRC-32 are in the snapshot). Never written in place or truncated: a
/// compaction writes the next one and unlinks this one, so a reader that has it mapped keeps a valid map.
struct BodySeg {
    map: memmap2::Mmap,
}

impl BodySeg {
    /// Drop the mapped pages from the process (a compaction that copied every body leaves the old segment
    /// resident otherwise; the pages stay in the page cache and fault in again on the next read).
    fn release(&self) {
        // Safety: the whole mapping; MADV_DONTNEED on a read-only file mapping only drops pages from this process.
        unsafe {
            libc::madvise(self.map.as_ptr() as *mut libc::c_void, self.map.len(), libc::MADV_DONTNEED);
        }
    }

    fn get(&self, off: u64, len: u32) -> &[u8] {
        self.map.get(off as usize..off as usize + len as usize).unwrap_or(&[])
    }
}

const SEG_MAGIC: &[u8; 4] = b"KBS1";
const SEG_HEADER: u64 = 12;

fn seg_name(gen: u64) -> String {
    format!("bodies-{gen:08}.seg")
}

static PARALLEL_MIN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(20_000);

/// A hybrid search runs its two halves at the same time from this many vectors on (default 20,000); tests and
/// measurements set it.
#[doc(hidden)]
pub fn set_parallel_min(n: usize) {
    PARALLEL_MIN.store(n, Ordering::Relaxed);
}

/// CPUs this process may use (read once: on Linux it reads the cgroup's files).
fn cores() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

static COLD_DELTA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(4 << 20);

/// A compaction runs when this many bytes of bodies of `cold_bodies` collections are held in memory (default 4 MiB),
/// so they move to the segment; tests set a small value.
#[doc(hidden)]
pub fn set_cold_delta(bytes: u64) {
    COLD_DELTA.store(bytes.max(1), Ordering::Relaxed);
}

/// Map a body segment and check it against the length and CRC the snapshot gives (read in 1 MiB steps, not through
/// the map, so the check leaves no pages of the map resident).
fn open_seg(path: &Path, gen: u64, len: u64, crc: u32) -> Result<BodySeg, Error> {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
    let flen = f.metadata().map_err(|e| Error::io(path, e))?.len();
    if flen != len || len < SEG_HEADER {
        return Err(Error::Corrupt(format!("{}: {flen} bytes where the snapshot says {len}", path.display())));
    }
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; (1 << 20).min(len as usize)];
    let mut pos = 0u64;
    while pos < len {
        let n = ((len - pos) as usize).min(buf.len());
        f.read_exact_at(&mut buf[..n], pos).map_err(|e| Error::io(path, e))?;
        if pos == 0 && (&buf[0..4] != SEG_MAGIC || u64::from_le_bytes(buf[4..12].try_into().unwrap()) != gen) {
            return Err(Error::Corrupt(format!("{}: not the body segment of generation {gen}", path.display())));
        }
        h.update(&buf[..n]);
        pos += n as u64;
    }
    if h.finalize() != crc {
        return Err(Error::Corrupt(format!("{}: checksum does not match", path.display())));
    }
    // Safety: the file is never written in place or truncated (a compaction writes a new one and unlinks this one).
    let map = unsafe { memmap2::Mmap::map(&f) }.map_err(|e| Error::io(path, e))?;
    let _ = map.advise(memmap2::Advice::Random);
    Ok(BodySeg { map })
}

impl Inner {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Put { coll, mut doc, index, vector } => {
                self.atoms.fields(&mut doc.fields);
                let sc = self.schemas.get(&coll);
                let c = self.colls.entry(coll).or_default();
                if let Some(sc) = sc {
                    if c.uniq.len() != sc.unique.len() || c.comp.len() != sc.indexes.len() {
                        c.uniq = schema::build_unique(sc, &c.docs);
                        c.comp = schema::build_indexes(sc, &c.docs);
                        c.ring = schema::build_ring(sc, &c.docs);
                    }
                    let old = c.docs.get(&doc.id).map(|d| d.fields.clone());
                    if let Some(r) = &sc.keep_last {
                        if let Some(k) = old.as_ref().and_then(|f| schema::ring_key(f, r)) {
                            c.ring.remove(&(k, doc.id));
                        }
                        if let Some(k) = schema::ring_key(&doc.fields, r) {
                            c.ring.insert((k, doc.id));
                        }
                    }
                    for (x, set) in sc.indexes.iter().zip(c.comp.iter_mut()) {
                        if let Some(k) = old.as_ref().and_then(|f| schema::index_key(f, x)) {
                            set.remove(&(k, doc.id));
                        }
                        if let Some(k) = schema::index_key(&doc.fields, x) {
                            set.insert((k, doc.id));
                        }
                    }
                    for (u, m) in sc.unique.iter().zip(c.uniq.iter_mut()) {
                        if let Some(k) = old.as_ref().and_then(|f| schema::key_of(f, u).ok().flatten()) {
                            if m.get(&k) == Some(&doc.id) {
                                m.remove(&k);
                            }
                        }
                        if let Ok(Some(k)) = schema::key_of(&doc.fields, u) {
                            m.insert(k, doc.id);
                        }
                    }
                }
                let cold = sc.is_some_and(|s| s.cold_bodies);
                let fidx = !sc.is_some_and(|s| s.no_field_index);
                let was_cold = c.cold.remove(&doc.id).is_some();
                if let Some(old) = c.docs.remove(&doc.id) {
                    if old.expires_at != 0 {
                        c.ttl.remove(&(old.expires_at, doc.id));
                    }
                    if cold && !was_cold {
                        self.cold_ram = self.cold_ram.saturating_sub(old.body.len() as u64);
                    }
                    if fidx {
                        for (n, v) in old.fields {
                            c.idx.remove(&(n, v, doc.id));
                        }
                    }
                }
                if cold {
                    self.cold_ram += doc.body.len() as u64;
                }
                if doc.expires_at != 0 {
                    c.ttl.insert((doc.expires_at, doc.id));
                }
                if fidx {
                    for (n, v) in &doc.fields {
                        c.idx.insert((n.clone(), v.clone(), doc.id));
                    }
                }
                if index.is_empty() {
                    c.fts.remove(doc.id);
                } else {
                    c.fts.put(&self.analyzer, doc.id, &index);
                }
                doc.fields.shrink_to_fit();
                doc.body.shrink_to_fit();
                doc.version = self.lsn;
                match vector {
                    Some(v) => {
                        if c.vec.options() != &self.vopts {
                            c.vec.set_options(self.vopts.clone());
                        }
                        if c.vec.put(doc.id, &v).is_err() {
                            c.vec.remove(doc.id);
                        }
                    }
                    None => c.vec.remove(doc.id),
                }
                c.docs.insert(doc.id, doc);
            }
            Op::Del { coll, id } => {
                let sc = self.schemas.get(&coll);
                if let Some(c) = self.colls.get_mut(&coll) {
                    if let (Some(sc), Some(d)) = (sc, c.docs.get(&id)) {
                        if let Some(k) = sc.keep_last.as_ref().and_then(|r| schema::ring_key(&d.fields, r)) {
                            c.ring.remove(&(k, id));
                        }
                        for (x, set) in sc.indexes.iter().zip(c.comp.iter_mut()) {
                            if let Some(k) = schema::index_key(&d.fields, x) {
                                set.remove(&(k, id));
                            }
                        }
                        for (u, m) in sc.unique.iter().zip(c.uniq.iter_mut()) {
                            if let Ok(Some(k)) = schema::key_of(&d.fields, u) {
                                if m.get(&k) == Some(&id) {
                                    m.remove(&k);
                                }
                            }
                        }
                    }
                    let was_cold = c.cold.remove(&id).is_some();
                    if let Some(old) = c.docs.remove(&id) {
                        if old.expires_at != 0 {
                            c.ttl.remove(&(old.expires_at, id));
                        }
                        if !was_cold && sc.is_some_and(|s| s.cold_bodies) {
                            self.cold_ram = self.cold_ram.saturating_sub(old.body.len() as u64);
                        }
                        for (n, v) in old.fields {
                            c.idx.remove(&(n, v, id));
                        }
                    }
                    c.fts.remove(id);
                    c.vec.remove(id);
                }
            }
            Op::Drop { coll } => {
                if let Some(c) = self.colls.remove(&coll) {
                    if self.schemas.get(&coll).is_some_and(|s| s.cold_bodies) {
                        let ram: u64 = c.docs.values().filter(|d| !c.cold.contains_key(&d.id)).map(|d| d.body.len() as u64).sum();
                        self.cold_ram = self.cold_ram.saturating_sub(ram);
                    }
                }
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
            // chain files are written by `commit` (and by `redo_chain_rows` on open), not from memory
            Op::ChainRow { .. } => {}
            Op::Format { .. } => self.v3 = true,
            Op::SeqSet { name, value } => {
                let v = self.seqs.entry(name).or_insert(0);
                *v = (*v).max(value);
            }
            Op::Migrated { name, version, at } => {
                self.migrations.insert(name, (version, at));
            }
            Op::SetPut { set, h, at, exp, val } => {
                self.sets.entry(set).or_default().m.insert(h, keyset::Entry { at, exp, val: val.map(String::into_boxed_str) });
            }
            Op::SetDel { set, h } => {
                if let Some(s) = self.sets.get_mut(&set) {
                    s.m.remove(&h);
                }
            }
            Op::SetDrop { set } => {
                self.sets.remove(&set);
            }
            Op::SchemaSet { coll, schema: sc } => {
                let was = self.schemas.get(&coll).is_some_and(|s| s.cold_bodies);
                let had_fidx = !self.schemas.get(&coll).is_some_and(|s| s.no_field_index);
                let fidx = !sc.as_ref().is_some_and(|s| s.no_field_index);
                let now_cold = sc.as_ref().is_some_and(|s| s.cold_bodies);
                let c = self.colls.entry(coll.clone()).or_default();
                if was && !now_cold {
                    // bodies come back into memory from the segment
                    for (id, (off, len)) in c.cold.drain() {
                        if let (Some(d), Some(seg)) = (c.docs.get_mut(&id), self.seg.as_ref()) {
                            d.body = seg.get(off, len).to_vec();
                        }
                    }
                    let ram: u64 = c.docs.values().map(|d| d.body.len() as u64).sum();
                    self.cold_ram = self.cold_ram.saturating_sub(ram);
                } else if !was && now_cold {
                    self.cold_ram += c.docs.values().map(|d| d.body.len() as u64).sum::<u64>();
                }
                if had_fidx && !fidx {
                    c.idx = BTreeSet::new();
                } else if !had_fidx && fidx {
                    c.idx = c.docs.values().flat_map(|d| d.fields.iter().map(move |(n, v)| (n.clone(), v.clone(), d.id))).collect();
                }
                match sc {
                    Some(sc) => {
                        c.uniq = schema::build_unique(&sc, &c.docs);
                        c.comp = schema::build_indexes(&sc, &c.docs);
                        c.ring = schema::build_ring(&sc, &c.docs);
                        self.schemas.insert(coll, sc);
                    }
                    None => {
                        c.uniq.clear();
                        c.comp.clear();
                        c.ring.clear();
                        self.schemas.remove(&coll);
                    }
                }
            }
        }
    }

    /// Remove expired records from memory (a compaction leaves them out of the snapshot this way).
    fn purge_expired(&mut self, now: i64) {
        let mut gone = Vec::new();
        for (name, c) in &self.colls {
            for (_, id) in c.ttl.range(..=(now, u64::MAX)) {
                gone.push((name.clone(), *id));
            }
        }
        for (coll, id) in gone {
            self.apply(Op::Del { coll, id });
        }
    }

    /// Build the derived indexes of every collection that has a schema (after a snapshot is loaded).
    fn rebuild_derived(&mut self) {
        for (name, sc) in &self.schemas {
            let c = self.colls.entry(name.clone()).or_default();
            c.uniq = schema::build_unique(sc, &c.docs);
            c.comp = schema::build_indexes(sc, &c.docs);
            c.ring = schema::build_ring(sc, &c.docs);
        }
    }

    /// Apply the operations of one logged frame: the write sequence moves on by one.
    fn apply_frame(&mut self, ops: Vec<Op>) {
        self.lsn += 1;
        for op in ops {
            self.apply(op);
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
    ///
    /// The frame is the commit point. Chain rows in it are appended to their chain files after the frame is on disk
    /// and before memory changes; a crash in between is repaired on open (`redo_chain_rows`), so after an open a
    /// frame is there whole or not at all. An I/O error poisons the store: the outcome of that write is known only
    /// after the store is opened again (all of it, or none).
    fn write(&mut self, ops: Vec<Op>, durable: bool) -> Result<bool, Error> {
        self.check()?;
        let frame = encode_ops(&ops);
        let wal = self.wal.as_mut().ok_or(Error::Closed)?;
        if let Err(e) = wal.append(&frame) {
            self.poisoned = Some(e.to_string());
            return Err(e);
        }
        crash_point(1);
        let has_rows = ops.iter().any(|o| matches!(o, Op::ChainRow { .. }));
        let sync_now = durable || has_rows || self.opts.durability == Durability::Always;
        let sync_now = sync_now && self.opts.durability != Durability::Replicated;
        if sync_now {
            if let Err(e) = wal.sync() {
                // the frame may or may not be on disk: the caller is told it failed and nothing more is written
                self.poisoned = Some(e.to_string());
                return Err(e);
            }
        }
        crash_point(2);
        if has_rows {
            for op in &ops {
                if let Op::ChainRow { stream, row } = op {
                    let r = self.chain(stream).and_then(|c| c.import(row.clone()));
                    if let Err(e) = r {
                        self.poisoned = Some(e.to_string());
                        return Err(e);
                    }
                    crash_point(3);
                }
            }
        }
        crash_point(4);
        self.apply_frame(ops);
        let mut wake = false;
        if !sync_now {
            if let Durability::Group(_) = self.opts.durability {
                wake = !self.group_dirty;
                self.group_dirty = true;
            }
        }
        if self.wal.as_ref().map_or(0, |w| w.len) > self.opts.compact_bytes || (self.auto_compact && self.cold_ram > COLD_DELTA.load(Ordering::Relaxed)) {
            self.compact()?;
        }
        Ok(wake)
    }

    /// The whole state: cache and counters as operations, each collection with its records and its saved indexes
    /// (so opening does not tokenize or embed again). Written as it is encoded: `seg_out` gets the body segment
    /// (stores with a `cold_bodies` collection; written whole before the snapshot, whose header names its length and
    /// checksum) and `out` the snapshot, both in steps of about a MiB, so a compaction holds the state, not a second
    /// copy of it in memory. Returns where each cold body is in the segment.
    fn snapshot_to(&self, gen: u64, now: i64, out: &mut dyn std::io::Write, seg_out: &mut dyn FnMut() -> Result<Box<dyn std::io::Write>, Error>) -> Result<SnapLayout, Error> {
        const STEP: usize = 1 << 20;
        let wr = |o: &mut dyn std::io::Write, w: &mut W, h: &mut crc32fast::Hasher, force: bool| -> Result<(), Error> {
            if force || w.0.len() >= STEP {
                h.update(&w.0);
                o.write_all(&w.0).map_err(|e| Error::Io(e.to_string()))?;
                w.0.clear();
            }
            Ok(())
        };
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
        for (n, v) in &self.seqs {
            ops.push(Op::SeqSet { name: n.clone(), value: *v });
        }
        for (n, (version, at)) in &self.migrations {
            ops.push(Op::Migrated { name: n.clone(), version: *version, at: *at });
        }
        for (n, set) in &self.sets {
            let mut hs: Vec<(&u128, &keyset::Entry)> = set.m.iter().collect();
            hs.sort_by_key(|x| *x.0);
            for (h, e) in hs {
                ops.push(Op::SetPut { set: n.clone(), h: *h, at: e.at, exp: e.exp, val: e.val.as_deref().map(str::to_string) });
            }
        }
        let mut names: Vec<&String> = self.schemas.keys().collect();
        names.sort();
        for n in names {
            ops.push(Op::SchemaSet { coll: n.clone(), schema: Some(self.schemas[n].clone()) });
        }
        // a collection with a vector graph writes `KWS5` (the `KWS3` layout, flags, and each graph after its vectors)
        let v5 = self.colls.values().any(|c| c.vec.has_graph_state());
        let v3 = self.v3 || v5;
        // a store with a `cold_bodies` collection writes `KWS4`: their bodies go to the segment of this generation
        let v4 = v3 && self.schemas.values().any(|s| s.cold_bodies);
        let mut locs = Vec::new();
        let mut seg_len_crc = None;
        if v4 {
            let mut so = seg_out()?;
            let mut seg = W::default();
            let mut h = crc32fast::Hasher::new();
            let mut len = 0u64;
            seg.raw(SEG_MAGIC).u64(gen);
            let mut names: Vec<&String> = self.colls.keys().collect();
            names.sort();
            for name in names {
                let c = &self.colls[name];
                if !self.schemas.get(name).is_some_and(|s| s.cold_bodies) {
                    continue;
                }
                let mut ids: Vec<&u64> = c.docs.keys().collect();
                ids.sort();
                let mut l = Vec::with_capacity(ids.len());
                for id in ids {
                    let b = self.body_bytes(c, &c.docs[id]);
                    l.push((*id, len + seg.0.len() as u64, b.len() as u32));
                    seg.raw(b);
                    if seg.0.len() >= STEP {
                        len += seg.0.len() as u64;
                        wr(&mut *so, &mut seg, &mut h, true)?;
                        if let Some(old) = &self.seg {
                            old.release();
                        }
                    }
                }
                locs.push((name.clone(), l));
            }
            len += seg.0.len() as u64;
            wr(&mut *so, &mut seg, &mut h, true)?;
            so.flush().map_err(|e| Error::Io(e.to_string()))?;
            if let Some(old) = &self.seg {
                old.release();
            }
            seg_len_crc = Some((len, h.finalize()));
        }
        let cold: HashMap<&str, HashMap<u64, (u64, u32)>> = locs.iter().map(|(n, l)| (n.as_str(), l.iter().map(|(i, o, n)| (*i, (*o, *n))).collect())).collect();
        let mut h = crc32fast::Hasher::new();
        let mut w = W::default();
        w.raw(if v5 { SNAP_MAGIC_V5 } else if v4 { SNAP_MAGIC_V4 } else if v3 { SNAP_MAGIC_V3 } else { SNAP_MAGIC }).u64(gen);
        if v3 {
            w.u64(self.lsn);
        }
        if v5 {
            w.u32(v4 as u32 | 2);
        }
        if let Some((len, crc)) = seg_len_crc {
            w.u64(len).u32(crc);
        }
        w.bytes(&encode_ops(&ops));
        drop(ops);
        let mut names: Vec<&String> = self.colls.keys().collect();
        names.sort();
        w.uv(names.len() as u64);
        for name in names {
            let c = &self.colls[name];
            let cl = cold.get(name.as_str());
            w.str(name);
            if v4 {
                w.u8(cl.is_some() as u8);
            }
            w.uv(c.docs.len() as u64);
            let mut ids: Vec<&u64> = c.docs.keys().collect();
            ids.sort();
            for id in ids {
                let d = &c.docs[id];
                w.u64(d.id);
                if v3 {
                    w.uv(d.version).i64(d.expires_at);
                }
                match cl.and_then(|m| m.get(&d.id)) {
                    Some((off, len)) => {
                        w.uv(*off).uv(*len as u64);
                    }
                    None => {
                        w.bytes(&d.body);
                    }
                }
                w.uv(d.fields.len() as u64);
                for (n, v) in &d.fields {
                    w.str(n);
                    put_val(&mut w, v);
                }
                w.uv(d.text.len() as u64);
                for (wt, t) in &d.text {
                    w.f32(*wt).str(t);
                }
                wr(&mut *out, &mut w, &mut h, false)?;
            }
            c.fts.encode(&mut w);
            wr(&mut *out, &mut w, &mut h, false)?;
            c.vec.encode(&mut w);
            if v5 {
                c.vec.encode_graph(&mut w);
            }
            wr(&mut *out, &mut w, &mut h, false)?;
        }
        wr(&mut *out, &mut w, &mut h, true)?;
        let crc = h.finalize();
        out.write_all(&crc.to_le_bytes()).map_err(|e| Error::Io(e.to_string()))?;
        Ok(SnapLayout { seg: seg_len_crc, locs, crc })
    }

    fn load_snapshot(&mut self, b: &[u8], path: &Path) -> Result<(), Error> {
        self.load_snapshot_with(b, path, &mut |_| {})
    }

    /// Load a snapshot; `done(n)` is told that the first `n` bytes of `b` are read and not needed again (a mapped
    /// file drops them from the process, ADR 0016 §13: a reopen holds the decoded state, not the file as well).
    fn load_snapshot_with(&mut self, b: &[u8], path: &Path, done: &mut dyn FnMut(usize)) -> Result<(), Error> {
        let v5 = b.len() >= 16 && &b[0..4] == SNAP_MAGIC_V5;
        let mut v4 = b.len() >= 16 && &b[0..4] == SNAP_MAGIC_V4;
        let v3 = v5 || v4 || (b.len() >= 16 && &b[0..4] == SNAP_MAGIC_V3);
        if b.len() < 16 || (&b[0..4] != SNAP_MAGIC && !v3) {
            return Err(Error::Corrupt(format!("{}: not a snapshot of this version", path.display())));
        }
        let (body, crc) = b.split_at(b.len() - 4);
        let mut h = crc32fast::Hasher::new();
        for (i, part) in body.chunks(SNAP_STEP).enumerate() {
            h.update(part);
            done(i * SNAP_STEP + part.len());
        }
        // the decode reads the file again from the start
        done(0);
        let crc = u32::from_le_bytes(crc.try_into().unwrap());
        if h.finalize() != crc {
            return Err(Error::Corrupt(format!("{}: checksum does not match", path.display())));
        }
        let mut r = R::new(&body[4..]);
        self.gen = r.u64()?;
        if v3 {
            self.lsn = r.u64()?;
            self.v3 = true;
        }
        if v5 {
            let flags = r.u32()?;
            if flags & !3 != 0 || flags & 2 == 0 {
                return Err(Error::Corrupt(format!("{}: snapshot flags {flags:#x} not known to this build", path.display())));
            }
            v4 = flags & 1 != 0;
        }
        if v4 {
            let (len, crc) = (r.u64()?, r.u32()?);
            let sp = path.parent().unwrap_or(Path::new(".")).join(seg_name(self.gen));
            self.seg = Some(open_seg(&sp, self.gen, len, crc)?);
        }
        // the finer half of the vectors, when the build that wrote this snapshot kept it (ADR 0023)
        let mut fine = exact::open(&path.parent().unwrap_or(Path::new(".")).join(exact::name(self.gen)), self.gen, crc).unwrap_or_default();
        let seg_len = self.seg.as_ref().map_or(0, |s| s.map.len() as u64);
        for op in decode_ops(r.bytes()?)? {
            self.apply(op);
        }
        let nc = r.uv()? as usize;
        for _ in 0..nc {
            let name = r.str()?;
            let mut c = Coll::default();
            let fidx = !self.schemas.get(&name).is_some_and(|s| s.no_field_index);
            let is_cold = v4 && r.u8()? == 1;
            let nd = r.uv()? as usize;
            c.docs.reserve(nd.min(1 << 24));
            for _ in 0..nd {
                let id = r.u64()?;
                let (version, expires_at) = if v3 { (r.uv()?, r.i64()?) } else { (0, 0) };
                let body = if is_cold {
                    let (off, len) = (r.uv()?, r.uv()?);
                    if off < SEG_HEADER || off + len > seg_len || len > u32::MAX as u64 {
                        return Err(Error::Corrupt(format!("{}: a body outside its segment", path.display())));
                    }
                    c.cold.insert(id, (off, len as u32));
                    Vec::new()
                } else {
                    r.bytes()?.to_vec()
                };
                let nf = r.uv()? as usize;
                let mut fields = Vec::with_capacity(nf.min(1024));
                for _ in 0..nf {
                    let n: Name = r.str()?.into();
                    let v = get_val(&mut r)?;
                    fields.push((n, v));
                }
                let nt = r.uv()? as usize;
                let mut text = Vec::with_capacity(nt.min(1024));
                for _ in 0..nt {
                    let wt = r.f32()?;
                    text.push((wt, r.str()?));
                }
                if expires_at != 0 {
                    c.ttl.insert((expires_at, id));
                }
                self.atoms.fields(&mut fields);
                if fidx {
                    for (n, v) in &fields {
                        c.idx.insert((n.clone(), v.clone(), id));
                    }
                }
                c.docs.insert(id, Doc { id, body, fields, text, version, expires_at });
                done(4 + r.pos);
            }
            c.fts = text::Index::decode(&mut r)?;
            done(4 + r.pos);
            c.vec = vector::Flat::decode(&mut r)?;
            c.vec.set_exact(fine.remove(&name));
            if v5 {
                c.vec.decode_graph(&mut r)?;
            }
            done(4 + r.pos);
            self.colls.insert(name, c);
        }
        if !r.done() {
            return Err(Error::Corrupt(format!("{}: trailing bytes", path.display())));
        }
        self.rebuild_derived();
        Ok(())
    }

    /// Write the whole state as a snapshot of the next generation and start an empty log for it.
    ///
    /// A replica (`Durability::Replicated`) writes the files without a sync: its directory is rebuilt from its last
    /// snapshot bundle on every open, never trusted as it is, so a sync would only hold the store's lock longer.
    fn compact(&mut self) -> Result<(), Error> {
        self.check()?;
        let now = now_ms();
        self.purge_expired(now);
        let gen = self.gen + 1;
        let durable = self.opts.durability != Durability::Replicated;
        let sync_dir = |d: &Path| if durable { log::sync_dir(d) } else { Ok(()) };
        let res = (|| {
            // the body segment and the new log first, then the snapshot that names them: a crash in between leaves
            // the old pair valid (the new files are leftovers, removed at the next open)
            let seg_path = self.dir.join(seg_name(gen));
            let seg_tmp = seg_path.with_extension("tmp");
            let snap_path = self.dir.join("snapshot");
            let snap_tmp = snap_path.with_extension("tmp");
            let mut seg_file: Option<std::fs::File> = None;
            let f = std::fs::File::create(&snap_tmp).map_err(|e| Error::io(&snap_tmp, e))?;
            let mut out = std::io::BufWriter::with_capacity(1 << 20, f);
            let layout = self.snapshot_to(gen, now, &mut out, &mut || {
                let f = std::fs::File::create(&seg_tmp).map_err(|e| Error::io(&seg_tmp, e))?;
                seg_file = Some(f.try_clone().map_err(|e| Error::io(&seg_tmp, e))?);
                Ok(Box::new(std::io::BufWriter::with_capacity(1 << 20, f)))
            })?;
            let seg = match (layout.seg, seg_file) {
                (Some((len, crc)), Some(sf)) => {
                    if durable {
                        sf.sync_all().map_err(|e| Error::io(&seg_tmp, e))?;
                    }
                    drop(sf);
                    std::fs::rename(&seg_tmp, &seg_path).map_err(|e| Error::io(&seg_path, e))?;
                    sync_dir(&self.dir)?;
                    Some(open_seg(&seg_path, gen, len, crc)?)
                }
                _ => None,
            };
            let new_wal = self.dir.join(wal_name(gen));
            let _ = std::fs::remove_file(&new_wal);
            let (l, _) = log::Log::open(&new_wal, |_, _| Ok(()))?;
            sync_dir(&self.dir)?;
            let f = out.into_inner().map_err(|e| Error::io(&snap_tmp, e.into_error()))?;
            if durable {
                f.sync_all().map_err(|e| Error::io(&snap_tmp, e))?;
            }
            drop(f);
            // the finer half of the vectors, before the snapshot it belongs to: a crash in between leaves a file of a
            // generation that never was, removed at the next open
            let parts: Vec<exact::Part> = self.colls.iter().filter_map(|(n, c)| c.vec.exact_part(n)).collect();
            let mut fine = HashMap::new();
            if !parts.is_empty() {
                let p = self.dir.join(exact::name(gen));
                let tmp = p.with_extension("tmp");
                exact::write(&tmp, gen, layout.crc, &parts, durable)?;
                std::fs::rename(&tmp, &p).map_err(|e| Error::io(&p, e))?;
                sync_dir(&self.dir)?;
                fine = exact::open(&p, gen, layout.crc).ok_or_else(|| Error::Corrupt(format!("{}: does not read back", p.display())))?;
            }
            std::fs::rename(&snap_tmp, &snap_path).map_err(|e| Error::io(&snap_path, e))?;
            sync_dir(&self.dir)?;
            Ok::<_, Error>((l, seg, layout.locs, fine))
        })();
        match res {
            Ok((l, new_seg, locs, mut fine)) => {
                let old = self.dir.join(wal_name(self.gen));
                let old_seg = self.dir.join(seg_name(self.gen));
                self.wal = Some(l);
                self.gen = gen;
                self.group_dirty = false;
                let _ = std::fs::remove_file(old);
                let _ = std::fs::remove_file(old_seg);
                let _ = std::fs::remove_file(self.dir.join(exact::name(gen - 1)));
                for (n, c) in self.colls.iter_mut() {
                    c.vec.set_exact(fine.remove(n));
                }
                // the bodies of cold collections now live in the new segment: memory keeps their place only
                self.seg = new_seg;
                for (name, l) in locs {
                    if let Some(c) = self.colls.get_mut(&name) {
                        c.cold.clear();
                        for (id, off, len) in l {
                            if let Some(d) = c.docs.get_mut(&id) {
                                d.body = Vec::new();
                                c.cold.insert(id, (off, len));
                            }
                        }
                    }
                }
                self.cold_ram = 0;
                // expired entries are gone from the snapshot: drop them from memory too
                self.cache.retain(|_, (_, exp)| *exp == 0 || *exp > now);
                self.counters.retain(|_, c| c.expires_at == 0 || c.expires_at > now);
                for s in self.sets.values_mut() {
                    s.m.shrink_to_fit();
                }
                self.atoms.sweep();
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
            let (mut c, cut) = chain::Chain::open(&self.dir.join(format!("chain-{name}.log")))?;
            c.sync = self.opts.durability != Durability::Replicated;
            self.recovered_cut += cut;
            self.chains.insert(name.to_string(), c);
        }
        Ok(self.chains.get_mut(name).unwrap())
    }
}

impl Inner {
    /// Ids by a composite index (see `Store::list_index`).
    #[allow(clippy::too_many_arguments)]
    fn list_index(&self, coll: &str, index: &str, prefix: &[Val], lo: Option<Val>, hi: Option<Val>, limit: usize, desc: bool) -> Result<Vec<u64>, Error> {
        let g = self;
        let sc = g.schemas.get(coll);
        let xi = sc.and_then(|s| s.indexes.iter().position(|x| x.name == index)).ok_or_else(|| Error::Invalid(format!("collection \"{coll}\" has no index \"{index}\"")))?;
        let width = sc.unwrap().indexes[xi].fields.len();
        if prefix.len() > width || (prefix.len() == width && (lo.is_some() || hi.is_some())) {
            return Err(Error::Invalid(format!("index \"{index}\" has {width} fields")));
        }
        if let (Some(l), Some(h)) = (&lo, &hi) {
            if l > h {
                return Ok(vec![]);
            }
        }
        let Some(set) = g.colls.get(coll).and_then(|c| c.comp.get(xi)) else { return Ok(vec![]) };
        let c = &g.colls[coll];
        let with = |v: Val| {
            let mut k = prefix.to_vec();
            k.push(v);
            k
        };
        let lo_b = match lo {
            Some(v) => Bound::Included((with(v), 0)),
            None => Bound::Included((prefix.to_vec(), 0)),
        };
        let hi_b = match (hi, prefix.last()) {
            (Some(v), _) => Bound::Excluded((with(schema::succ(&v)), 0)),
            (None, Some(last)) => {
                let mut k = prefix[..prefix.len() - 1].to_vec();
                k.push(schema::succ(last));
                Bound::Excluded((k, 0))
            }
            (None, None) => Bound::Unbounded,
        };
        let now = now_ms();
        let ttl = !c.ttl.is_empty();
        let it = set.range((lo_b, hi_b)).map(|(_, id)| *id).filter(|id| !ttl || c.alive(*id, now));
        Ok(if desc { it.rev().take(limit).collect() } else { it.take(limit).collect() })
    }

    /// The body of a live record, borrowed (from memory or from the body segment).
    fn body(&self, coll: &str, id: u64, now: i64) -> Option<&[u8]> {
        let c = self.colls.get(coll)?;
        self.live(coll, id, now).map(|d| self.body_bytes(c, d))
    }

    pub(crate) fn body_bytes<'a>(&'a self, c: &'a Coll, d: &'a Doc) -> &'a [u8] {
        match c.cold.get(&d.id) {
            Some(&(off, len)) => self.seg.as_ref().map_or(&[][..], |s| s.get(off, len)),
            None => &d.body,
        }
    }

    /// A record as a read returns it: a copy, with its body read from the segment when it is there.
    pub(crate) fn doc_out(&self, coll: &str, d: &Doc) -> Doc {
        let mut o = d.clone();
        if let Some(c) = self.colls.get(coll) {
            if c.cold.contains_key(&d.id) {
                o.body = self.body_bytes(c, d).to_vec();
            }
        }
        o
    }
}

impl Inner {
    /// The chain rows of the frames replayed on open: a row the chain file already has must be the same row (same
    /// hash); the next one is appended (a crash came after its frame was on disk and before its chain file was
    /// written); anything else is damage.
    fn redo_chain_rows(&mut self, rows: Vec<(String, chain::Row)>) -> Result<(), Error> {
        for (stream, row) in rows {
            let c = self.chain(&stream)?;
            if row.seq < c.first() {
                // closed by a checkpoint since: its hash was checked when the checkpoint was made
                continue;
            }
            if row.seq <= c.len() {
                let have = c.read(row.seq, 1)?;
                if have.first().map(|r| r.hash) != Some(row.hash) {
                    return Err(Error::Corrupt(format!("chain {stream}: row {} differs from the row the log committed", row.seq)));
                }
            } else if row.seq == c.len() + 1 {
                c.import(row)?;
            } else {
                return Err(Error::Corrupt(format!("chain {stream}: the log committed row {} but the chain ends at {}", row.seq, c.len())));
            }
        }
        Ok(())
    }
}

static CRASH_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tests only: SIGKILL this process when a write reaches `point` (1 frame appended, 2 frame synced, 3 after each chain
/// row, 4 before memory changes) for the `nth` time (1-based). 0 turns it off.
#[doc(hidden)]
pub fn set_crash_point(point: u32, nth: u32) {
    CRASH_AT.store(((point as u64) << 32) | nth as u64, Ordering::SeqCst);
}

#[inline]
fn crash_point(point: u32) {
    let v = CRASH_AT.load(Ordering::Relaxed);
    if v == 0 || (v >> 32) as u32 != point {
        return;
    }
    let left = (v & 0xffff_ffff) as u32;
    if left <= 1 {
        // Safety: a signal to this very process, as a power cut or an OOM kill would end it.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGKILL);
        }
    } else {
        CRASH_AT.store(((point as u64) << 32) | (left - 1) as u64, Ordering::SeqCst);
    }
}

const SNAP_MAGIC: &[u8; 4] = b"KWS2";
/// The snapshot of a store that has used a phase-3 feature: also the write sequence and, per record, its version and
/// expiry. A store that never used one keeps writing `KWS2`, byte for byte as before, so an older build still opens it.
const SNAP_MAGIC_V3: &[u8; 4] = b"KWS3";
/// `KWS3` and the body segment of the generation: a store with a `cold_bodies` collection. An older build refuses it.
const SNAP_MAGIC_V4: &[u8; 4] = b"KWS4";
/// The `KWS3` layout with flags (1: a body segment, as `KWS4`; 2: vector graphs) and the graph of each collection
/// after its vectors: a store with a collection past the vector-graph line (ADR 0020). An older build refuses it.
const SNAP_MAGIC_V5: &[u8; 4] = b"KWS5";

/// What `Inner::snapshot_to` wrote besides the snapshot: the body segment's length and CRC (with `cold_bodies`
/// collections) and where each body is in it.
struct SnapLayout {
    seg: Option<(u64, u32)>,
    locs: Vec<(String, Vec<(u64, u64, u32)>)>,
    /// The snapshot's own checksum.
    crc: u32,
}
/// A snapshot is checked and read in steps of this size; the steps behind are released.
const SNAP_STEP: usize = 8 << 20;

/// A snapshot file mapped for one front-to-back read at open: the pages read are released from the process as the
/// read moves on (they stay in the page cache, which the kernel reclaims under a memory limit), so opening a store
/// costs its decoded state, not the file on top of it.
struct MappedSnap {
    map: memmap2::Mmap,
}

impl MappedSnap {
    fn open(path: &Path) -> Result<MappedSnap, Error> {
        let f = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
        if f.metadata().map_err(|e| Error::io(path, e))?.len() == 0 {
            return Err(Error::Corrupt(format!("{}: an empty snapshot", path.display())));
        }
        // Safety: a snapshot is written to a new file and renamed into place, never written in place or truncated.
        let map = unsafe { memmap2::Mmap::map(&f) }.map_err(|e| Error::io(path, e))?;
        let _ = map.advise(memmap2::Advice::Sequential);
        Ok(MappedSnap { map })
    }

    /// The first `upto` bytes are read: release the whole pages before it once a step's worth is behind. A read
    /// that starts again from the front (`upto` 0) starts the count again.
    fn release(&self, dropped: &mut usize, upto: usize) {
        if upto == 0 {
            *dropped = 0;
            return;
        }
        // Safety: sysconf has no preconditions.
        let page = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as usize;
        let end = upto.min(self.map.len()) / page * page;
        if end < *dropped + SNAP_STEP {
            return;
        }
        // Safety: the range is inside the mapping and page-aligned; MADV_DONTNEED on a read-only file mapping only
        // drops the pages from this process (a later read faults them in from the file again).
        unsafe {
            libc::madvise(self.map.as_ptr().add(*dropped) as *mut libc::c_void, end - *dropped, libc::MADV_DONTNEED);
        }
        *dropped = end;
    }
}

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

thread_local! {
    static CMD_NOW: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Run `f` with the clock of this thread fixed at `ms`: every expiry, TTL and record time `f`'s store calls compute
/// comes from `ms`, not from the system clock. A replica of a cluster applies each command at the time the leader
/// stamped into it (ADR 0016 §3.1), so every replica computes the same state. Nested calls keep the outer time.
pub fn with_clock<R>(ms: i64, f: impl FnOnce() -> R) -> R {
    let prev = CMD_NOW.with(|c| c.replace(ms));
    struct Back(i64);
    impl Drop for Back {
        fn drop(&mut self) {
            CMD_NOW.with(|c| c.set(self.0));
        }
    }
    let _back = Back(prev);
    f()
}

/// The clock in ms since the epoch (tests set a fake one with `set_clock`; a cluster replica's apply, `with_clock`).
pub fn now_ms() -> i64 {
    let t = CMD_NOW.with(|c| c.get());
    if t != 0 {
        return t;
    }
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
    // A process that forks (to run a command) holds a copy of every descriptor until the child execs, the lock's
    // too: a store closed and opened again in that moment would be refused. So a held lock is tried again for up to
    // 200 ms before the open is refused; a store really open elsewhere is still refused, only a little later.
    let mut r = -1;
    for i in 0..20 {
        // Safety: flock on a file descriptor we own.
        r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK) {
            break;
        }
        if i < 19 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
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
            lock: Some(lock),
            read_only: false,
            lsn: 0,
            // a replica keeps its write sequence (record versions, feed positions) in every snapshot from the first
            v3: opts.durability == Durability::Replicated,
            seg: None,
            cold_ram: 0,
            atoms: Atoms::default(),
            vopts: vector::IndexOptions::default(),
            auto_compact: true,
        };
        // snapshot
        let sp = dir.join("snapshot");
        if sp.exists() {
            let m = MappedSnap::open(&sp)?;
            let mut dropped = 0;
            inner.load_snapshot_with(&m.map, &sp, &mut |n| m.release(&mut dropped, n))?;
        }
        // the log of this generation; older ones are leftovers of a compaction. Applied frame by frame as it is read
        // (not collected first: a long log would be in memory twice).
        let wp = dir.join(wal_name(inner.gen));
        let mut rows = Vec::new();
        let (wal, cut) = log::Log::open(&wp, |_, b| {
            let ops = decode_ops(b)?;
            for op in &ops {
                if let Op::ChainRow { stream, row } = op {
                    rows.push((stream.clone(), row.clone()));
                }
            }
            inner.apply_frame(ops);
            Ok(())
        })?;
        inner.recovered_cut = cut;
        trim();
        inner.wal = Some(wal);
        let gen = inner.gen;
        for e in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))?.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if (n.starts_with("wal-") && n.ends_with(".log") && n != wal_name(gen)) || (n.starts_with("bodies-") && (n.ends_with(".seg") || n.ends_with(".tmp")) && n != seg_name(gen))
                || (n.starts_with("exact-") && (n.ends_with(".seg") || n.ends_with(".tmp")) && n != exact::name(gen))
            {
                let _ = std::fs::remove_file(e.path());
            }
            if let Some(c) = n.strip_prefix("chain-").and_then(|x| x.strip_suffix(".log")) {
                inner.chain(c)?;
            }
        }
        inner.redo_chain_rows(rows)?;
        // a collection past the vector-graph line without a saved graph (a store written by an older build) gets one
        for c in inner.colls.values_mut() {
            c.vec.settle();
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

    // ------------------------------------------------------------------ key sets

    fn set_write(&self, mut ops: Vec<Op>, durable: bool) -> Result<(), Error> {
        let mut g = self.lock();
        if !g.v3 {
            ops.insert(0, Op::Format { v: FORMAT_V3 });
        }
        let wake = g.write(ops, durable)?;
        drop(g);
        self.woke(wake);
        Ok(())
    }

    /// Put `key` unless it is there and counts at `now` (its `exp` is later): "the first time?" of the effect ledger
    /// (an event seen, a message posted once). Durable before it returns `true`; `false`: it was there (nothing is
    /// written).
    pub fn set_mark(&self, set: &str, key: &[u8], at: i64, exp: i64, now: i64) -> Result<bool, Error> {
        let h = keyset::key_hash(key);
        let mut g = self.lock();
        g.check()?;
        if g.sets.get(set).and_then(|s| s.m.get(&h)).is_some_and(|e| e.live(now)) {
            return Ok(false);
        }
        let mut ops = vec![Op::SetPut { set: set.to_string(), h, at, exp, val: None }];
        if !g.v3 {
            ops.insert(0, Op::Format { v: FORMAT_V3 });
        }
        let wake = g.write(ops, true)?;
        drop(g);
        self.woke(wake);
        Ok(true)
    }

    /// Put keys as they are given (group commit), in one write: (key, at, exp, val).
    pub fn set_put(&self, set: &str, items: &[(&[u8], i64, i64, Option<&str>)]) -> Result<(), Error> {
        if items.is_empty() {
            return Ok(());
        }
        let ops = items.iter().map(|(k, at, exp, val)| Op::SetPut { set: set.to_string(), h: keyset::key_hash(k), at: *at, exp: *exp, val: val.map(str::to_string) }).collect();
        self.set_write(ops, false)
    }

    /// The entry of a key (also one that expired: the caller compares `exp`).
    pub fn set_get(&self, set: &str, key: &[u8]) -> Option<keyset::Entry> {
        let h = keyset::key_hash(key);
        self.lock().sets.get(set).and_then(|s| s.m.get(&h)).cloned()
    }

    /// The first of `keys` that is in the set and counts at `now`, with its entry (one lock for all).
    pub fn set_first(&self, set: &str, keys: &[&[u8]], now: i64) -> Option<(usize, keyset::Entry)> {
        let g = self.lock();
        let s = g.sets.get(set)?;
        keys.iter().enumerate().find_map(|(i, k)| s.m.get(&keyset::key_hash(k)).filter(|e| e.live(now)).map(|e| (i, e.clone())))
    }

    /// Remove keys; returns how many were there.
    pub fn set_del(&self, set: &str, keys: &[&[u8]]) -> Result<usize, Error> {
        let hs: Vec<u128> = {
            let g = self.lock();
            let Some(s) = g.sets.get(set) else { return Ok(0) };
            keys.iter().map(|k| keyset::key_hash(k)).filter(|h| s.m.contains_key(h)).collect()
        };
        if hs.is_empty() {
            return Ok(0);
        }
        let n = hs.len();
        self.set_write(hs.into_iter().map(|h| Op::SetDel { set: set.to_string(), h }).collect(), false)?;
        Ok(n)
    }

    pub fn set_drop(&self, set: &str) -> Result<(), Error> {
        if !self.lock().sets.contains_key(set) {
            return Ok(());
        }
        self.set_write(vec![Op::SetDrop { set: set.to_string() }], false)
    }

    /// Entries of a set (expired ones too).
    pub fn set_len(&self, set: &str) -> usize {
        self.lock().sets.get(set).map_or(0, |s| s.m.len())
    }

    /// Every entry of a set with its key hash, in hash order (to compare with another copy).
    pub fn set_scan(&self, set: &str, mut visit: impl FnMut(u128, &keyset::Entry)) -> usize {
        let g = self.lock();
        let Some(s) = g.sets.get(set) else { return 0 };
        let mut hs: Vec<(&u128, &keyset::Entry)> = s.m.iter().collect();
        hs.sort_by_key(|x| *x.0);
        for (h, e) in &hs {
            visit(**h, e);
        }
        hs.len()
    }

    /// Bytes the sets take in memory (entries × the map's slots, and the texts).
    pub fn set_memory(&self) -> usize {
        let g = self.lock();
        g.sets.values().map(|s| s.m.capacity() * (std::mem::size_of::<(u128, keyset::Entry)>() + 1) + s.m.values().map(|e| e.val.as_ref().map_or(0, |v| v.len())).sum::<usize>()).sum()
    }

    // ------------------------------------------------------------------ records

    pub fn put(&self, coll: &str, id: u64, d: DocIn) -> Result<(), Error> {
        self.put_many(coll, vec![(id, d)])
    }

    /// Several records in one atomic write.
    pub fn put_many(&self, coll: &str, docs: Vec<(u64, DocIn)>) -> Result<(), Error> {
        let ops = docs.into_iter().map(|(id, doc)| TxnOp::Put { coll: coll.to_string(), id: TxnId::Id(id), doc }).collect();
        let (r, wake) = self.lock().txn(ops, &[], txn::Mode::Plain)?;
        self.woke(wake);
        r.into_plain()
    }

    pub fn delete(&self, coll: &str, id: u64) -> Result<bool, Error> {
        let (r, wake) = self.lock().txn(vec![TxnOp::Delete { coll: coll.to_string(), id }], &[], txn::Mode::Plain)?;
        self.woke(wake);
        r.into_plain()?;
        Ok(matches!(r.outs.first(), Some(TxnOut::Deleted(true))))
    }

    /// Several operations on records, counters and chains as **one logged frame**: applied all or nothing, durable
    /// before it returns, and only when every condition holds against the state before it (see `txn`).
    pub fn txn(&self, ops: Vec<TxnOp>, conds: &[Cond]) -> Result<TxnResult, Error> {
        let (r, wake) = self.lock().txn(ops, conds, txn::Mode::Txn)?;
        self.woke(wake);
        Ok(r)
    }

    /// Set (or, with None, remove) a collection's schema: durable; refused with `Error::Conflict` when the records
    /// already there break one of its unique keys.
    pub fn schema_set(&self, coll: &str, schema: Option<Schema>) -> Result<(), Error> {
        let r = self.txn(vec![TxnOp::Schema { coll: coll.to_string(), schema }], &[])?;
        r.into_plain()
    }

    /// Take `n` (1 or more) new values of a sequence, durably: returns the first; they are `first..first + n`. Values
    /// start at 1 and are never issued twice, also across crashes (as SQLite's AUTOINCREMENT).
    pub fn seq_next(&self, name: &str, n: u64) -> Result<u64, Error> {
        if n == 0 {
            return Err(Error::Invalid("take 1 or more values of a sequence".into()));
        }
        let r = self.txn(vec![TxnOp::SeqNext { name: name.to_string(), n }], &[])?;
        match r.outs.first() {
            Some(TxnOut::Seq(v)) => Ok(*v),
            _ => Err(Error::Invalid("no value".into())),
        }
    }

    /// Run a migration **exactly once** for this store: if `name` has not run, `f` reads what it needs and returns the
    /// operations and conditions of the migration; they are committed as one transaction together with the record
    /// that `name` ran (and on the condition that it still has not). A crash before that commit leaves no trace, and
    /// the next open runs it again; after it, never again. Returns whether it ran now. A migration whose own
    /// conditions or limits do not hold is an error, and is not marked as run.
    pub fn migrate<F>(&self, name: &str, version: u32, f: F) -> Result<bool, Error>
    where
        F: FnOnce(&Store) -> Result<(Vec<TxnOp>, Vec<Cond>), Error>,
    {
        if name.is_empty() {
            return Err(Error::Invalid("a migration needs a name".into()));
        }
        if self.migration(name).is_some() {
            return Ok(false);
        }
        let (mut ops, mut conds) = f(self)?;
        ops.push(TxnOp::Migrated { name: name.to_string(), version });
        conds.push(Cond::NotMigrated { name: name.to_string() });
        let last = conds.len() - 1;
        let r = self.txn(ops, &conds)?;
        match r.failed {
            None => Ok(true),
            // another thread ran it meanwhile
            Some(f) if f.kind == txn::FailKind::Cond && f.index == last => Ok(false),
            Some(f) => Err(Error::Invalid(format!("migration {name} refused: {}", f.message))),
        }
    }

    /// When a migration ran: (version, ms since the epoch).
    pub fn migration(&self, name: &str) -> Option<(u32, i64)> {
        self.lock().migrations.get(name).copied()
    }

    /// Every migration that ran, by name.
    pub fn migrations(&self) -> Vec<(String, u32, i64)> {
        self.lock().migrations.iter().map(|(n, (v, at))| (n.clone(), *v, *at)).collect()
    }

    /// The last value a sequence issued (0: none yet).
    pub fn seq_last(&self, name: &str) -> u64 {
        self.lock().seqs.get(name).copied().unwrap_or(0)
    }

    pub fn schema(&self, coll: &str) -> Option<Schema> {
        self.lock().schemas.get(coll).cloned()
    }

    /// The live record that holds `key` under the unique key `name` of the collection's schema.
    pub fn get_unique(&self, coll: &str, name: &str, key: &[Val]) -> Result<Option<Doc>, Error> {
        let g = self.lock();
        let ui = g.schemas.get(coll).and_then(|s| s.unique.iter().position(|u| u.name == name)).ok_or_else(|| Error::Invalid(format!("collection \"{coll}\" has no unique key \"{name}\"")))?;
        let now = now_ms();
        Ok(g.colls.get(coll).and_then(|c| c.uniq.get(ui)).and_then(|m| m.get(key)).and_then(|id| g.live(coll, *id, now)).map(|d| g.doc_out(coll, d)))
    }

    /// Ids by a composite index of the collection's schema: records whose first fields equal `prefix` and whose next
    /// field is in `[lo, hi]` (both inclusive, `None` open), in index order (then by id), or reversed with `desc`.
    /// E.g. index (ws, status, updated): `prefix [ws, "open"]`, `lo` a time, `desc`: the open items, newest first.
    pub fn list_index(&self, coll: &str, index: &str, prefix: &[Val], lo: Option<Val>, hi: Option<Val>, limit: usize, desc: bool) -> Result<Vec<u64>, Error> {
        self.lock().list_index(coll, index, prefix, lo, hi, limit, desc)
    }

    /// The bodies of live records, each borrowed for the time of `visit` (no copy of the record), all under one
    /// lock; missing and expired ids are skipped. Returns how many were visited.
    pub fn bodies_each(&self, coll: &str, ids: &[u64], mut visit: impl FnMut(u64, &[u8])) -> usize {
        let g = self.lock();
        let now = now_ms();
        let mut n = 0;
        for &id in ids {
            if let Some(b) = g.body(coll, id, now) {
                visit(id, b);
                n += 1;
            }
        }
        n
    }

    /// `list_index` and `bodies_each` under one lock: the bodies of the records the index read finds, in its order.
    #[allow(clippy::too_many_arguments)]
    pub fn list_index_bodies(&self, coll: &str, index: &str, prefix: &[Val], lo: Option<Val>, hi: Option<Val>, limit: usize, desc: bool, mut visit: impl FnMut(u64, &[u8])) -> Result<usize, Error> {
        let g = self.lock();
        let ids = g.list_index(coll, index, prefix, lo, hi, limit, desc)?;
        let now = now_ms();
        let mut n = 0;
        for id in ids {
            if let Some(b) = g.body(coll, id, now) {
                visit(id, b);
                n += 1;
            }
        }
        Ok(n)
    }

    /// The version of a record (`Doc::version`), if it is there.
    pub fn version(&self, coll: &str, id: u64) -> Option<u64> {
        self.lock().coll(coll).and_then(|c| c.docs.get(&id)).map(|d| d.version)
    }

    fn woke(&self, wake: bool) {
        if wake {
            self.sh.cv.notify_one();
        }
    }

    pub fn drop_collection(&self, coll: &str) -> Result<(), Error> {
        self.write(vec![Op::Drop { coll: coll.to_string() }], false)
    }

    /// A live record (not expired).
    pub fn get(&self, coll: &str, id: u64) -> Option<Doc> {
        let g = self.lock();
        g.live(coll, id, now_ms()).map(|d| g.doc_out(coll, d))
    }

    /// Live records of a collection.
    pub fn count(&self, coll: &str) -> usize {
        self.lock().coll(coll).map_or(0, |c| c.docs.len() - c.expired(now_ms()))
    }

    /// Ids by an indexed field: values in `[lo, hi]` (both inclusive; `None` is open), ordered by value then id.
    pub fn list(&self, coll: &str, field: &str, lo: Option<Val>, hi: Option<Val>, limit: usize, desc: bool) -> Vec<u64> {
        let g = self.lock();
        let Some(c) = g.coll(coll) else { return vec![] };
        let f: Name = field.into();
        let lo_b = match lo {
            Some(v) => Bound::Included((f.clone(), v, 0)),
            None => Bound::Included((f.clone(), Val::Int(i64::MIN), 0)),
        };
        let hi_b = match hi {
            Some(v) => Bound::Included((f.clone(), v, u64::MAX)),
            // past every value of this field: the next field name
            None => Bound::Excluded((format!("{f}\u{0}").into(), Val::Int(i64::MIN), 0)),
        };
        let now = now_ms();
        let ttl = !c.ttl.is_empty();
        // a collection without the field index: its entries of this field, made for this read
        let walked: BTreeSet<(Name, Val, u64)>;
        let idx = if g.schemas.get(coll).is_some_and(|s| s.no_field_index) {
            walked = c.docs.values().flat_map(|d| d.fields.iter().filter(|(n, _)| **n == *field).map(move |(n, v)| (n.clone(), v.clone(), d.id))).collect();
            &walked
        } else {
            &c.idx
        };
        let it = idx.range((lo_b, hi_b)).map(|(_, _, id)| *id).filter(|id| !ttl || c.alive(*id, now));
        if desc {
            it.rev().take(limit).collect()
        } else {
            it.take(limit).collect()
        }
    }

    /// Every id of a collection, ascending.
    pub fn ids(&self, coll: &str) -> Vec<u64> {
        let g = self.lock();
        let now = now_ms();
        let mut v: Vec<u64> = g.coll(coll).map(|c| c.docs.values().filter(|d| d.expires_at == 0 || d.expires_at > now).map(|d| d.id).collect()).unwrap_or_default();
        v.sort_unstable();
        v
    }

    /// The records whose words are closest to `text`, best first, with how much they share (0..=1; 1: the same words),
    /// from `min` on (ADR 0022): "is this known already?" before a write. Rare words weigh more. It reads nothing but the
    /// text index and decides nothing: two records about the same thing can be two facts.
    pub fn alike(&self, coll: &str, text: &str, filters: &[Filter], k: usize, min: f32) -> Vec<(u64, f32)> {
        let g = self.lock();
        let Some(c) = g.coll(coll) else { return vec![] };
        let cf = Compiled::new(filters);
        let now = now_ms();
        let ttl = !c.ttl.is_empty();
        let mut v = c.fts.alike(&g.analyzer, text, &|id| (!ttl || c.alive(id, now)) && (cf.empty() || c.docs.get(&id).is_some_and(|d| cf.matches(d))));
        v.retain(|x| x.1 >= min);
        top_n(&mut v, k);
        v
    }

    pub fn search(&self, coll: &str, q: &Query) -> Result<Vec<Hit>, Error> {
        let g = self.lock();
        let Some(c) = g.coll(coll) else { return Ok(vec![]) };
        if q.k == 0 {
            return Ok(vec![]);
        }
        let cf = Compiled::new(&q.filters);
        let now = now_ms();
        let ttl = !c.ttl.is_empty();
        let keep = |id: u64| (!ttl || c.alive(id, now)) && (cf.empty() || c.docs.get(&id).is_some_and(|d| cf.matches(d)));
        // filter first: the field index gives the records that can pass (when a filter is selective), and only those
        // are scored; `exact` when every filter was answered by the index, so nothing is left to check a record
        let fidx = !g.schemas.get(coll).is_some_and(|s| s.no_field_index);
        let cand = if cf.empty() || !fidx { None } else { candidates(&c.idx, &q.filters) };
        let exact = cand.as_ref().is_some_and(|x| x.1) && !ttl;
        let keep_c = |id: u64| exact || keep(id);
        let keep = &keep;
        let text = q.text.as_deref().filter(|t| !t.trim().is_empty());
        let qv = match (&q.vector, q.embed, text) {
            (Some(v), _, _) => Some(v.clone()),
            (None, true, Some(t)) => Some(g.embed_text(t)?),
            _ => None,
        };
        let both = text.is_some() && qv.is_some();
        // one side alone: its top k (by score, then id), the same as sorting the complete list and cutting it; both:
        // each side's top `fusion_depth` (0: complete lists)
        let depth = if both {
            match q.fusion_depth {
                Some(0) => usize::MAX,
                Some(d) => d.max(q.k),
                None => fusion_depth(q.k, c.docs.len()),
            }
        } else {
            q.k
        };
        let analyzer = &g.analyzer;
        let words = || match text {
            None => vec![],
            Some(t) => {
                let mask = cand.as_ref().map(|(ids, _)| {
                    let mut mask = vec![0u64; c.fts.slots().div_ceil(64)];
                    for id in ids {
                        if let Some(s) = c.fts.slot_of(*id) {
                            mask[(s >> 6) as usize] |= 1u64 << (s & 63);
                        }
                    }
                    mask
                });
                let kf: &dyn Fn(u64) -> bool = if cand.is_some() { &keep_c } else { keep };
                let mut v = c.fts.scores_in(analyzer, t, mask.as_deref(), kf);
                top_n(&mut v, depth);
                v
            }
        };
        // the vector side finds a few more than asked by the 8-bit rows, and the best of them are scored again exactly
        // (in a hybrid search too only these: the ranks further down add next to nothing to the fused score)
        let fine = q.k.saturating_add(q.k.clamp(10, 50));
        let more = depth.max(fine);
        let meaning = || -> Result<Vec<(u64, f32)>, Error> {
            Ok(match &qv {
                Some(v) if c.vec.len() > 0 => {
                    let u = c.vec.prepare(v).map_err(Error::Invalid)?;
                    let floor = q.min_cos.unwrap_or(f32::NEG_INFINITY);
                    let min = floor - vector::ROUGH;
                    // the full scan (of the candidates, when a filter gave them): exact up to the 8-bit rows
                    let scan = || {
                        let mut top = TopK::new(more);
                        let mut score = |r: usize, check: bool| {
                            let id = c.vec.id_at(r);
                            if id != vector::FREE && (!check || keep(id)) {
                                let cos = c.vec.cos_at(&u, r);
                                if cos >= min {
                                    top.push(id, cos);
                                }
                            }
                        };
                        match &cand {
                            Some((ids, _)) => {
                                // the rows of the candidates in memory order: a selective filter reads few rows, a wide one
                                // reads them like the full scan, marked in a bitmap instead of sorted
                                if ids.len() * 8 < c.vec.len() {
                                    let mut rows: Vec<usize> = ids.iter().filter_map(|id| c.vec.slot_of(*id)).collect();
                                    rows.sort_unstable();
                                    rows.into_iter().for_each(|r| score(r, !exact));
                                } else {
                                    let mut bits = vec![0u64; c.vec.rows().div_ceil(64)];
                                    for r in ids.iter().filter_map(|id| c.vec.slot_of(*id)) {
                                        bits[r >> 6] |= 1u64 << (r & 63);
                                    }
                                    for (w, mut b) in bits.into_iter().enumerate() {
                                        while b != 0 {
                                            let r = (w << 6) | b.trailing_zeros() as usize;
                                            b &= b - 1;
                                            score(r, !exact);
                                        }
                                    }
                                }
                            }
                            None => (0..c.vec.rows()).for_each(|r| score(r, true)),
                        }
                        top.into_sorted()
                    };
                    // the graph (ADR 0020): past the vector-graph line, unless the caller wants the exact answer, the
                    // complete list is asked (complete fusion), or a filter leaves few enough candidates to scan them
                    let walk = || {
                        let found = match &cand {
                            None => c.vec.graph_top(&u, more, q.ef, &|r| keep(c.vec.id_at(r))),
                            Some((ids, _)) => {
                                let mut bits = vec![0u64; c.vec.rows().div_ceil(64)];
                                for r in ids.iter().filter_map(|id| c.vec.slot_of(*id)) {
                                    bits[r >> 6] |= 1u64 << (r & 63);
                                }
                                c.vec.graph_top(&u, more, q.ef, &|r| bits[r >> 6] & (1u64 << (r & 63)) != 0 && keep_c(c.vec.id_at(r)))
                            }
                        };
                        let mut v: Vec<(u64, f32)> = found.unwrap_or_default().into_iter().map(|(r, cos)| (c.vec.id_at(r), cos)).filter(|x| x.1 >= min).collect();
                        top_n(&mut v, more);
                        v
                    };
                    // the binary pre-filter (ADR 0020): the best rows by code, rescored with the 8-bit rows
                    let pre = || {
                        let bits;
                        let only = match &cand {
                            None => None,
                            Some((ids, _)) => {
                                let mut b = vec![0u64; c.vec.rows().div_ceil(64)];
                                for r in ids.iter().filter_map(|id| c.vec.slot_of(*id)) {
                                    b[r >> 6] |= 1u64 << (r & 63);
                                }
                                bits = b;
                                Some(&bits[..])
                            }
                        };
                        let check = cand.is_none() || !exact;
                        let rows = c.vec.prefilter_rows(&u, depth, only, &|r| !check || keep(c.vec.id_at(r)))?;
                        let mut top = TopK::new(more);
                        for r in rows {
                            let cos = c.vec.cos_at(&u, r);
                            if cos >= min {
                                top.push(c.vec.id_at(r), cos);
                            }
                        }
                        Some(top.into_sorted())
                    };
                    let wide = !q.exact && depth != usize::MAX && cand.as_ref().is_none_or(|(ids, _)| ids.len() > c.vec.options().exact_max);
                    let eligible = c.vec.graph().is_some() && !q.exact && depth != usize::MAX && cand.as_ref().is_none_or(|(ids, _)| ids.len() > c.vec.options().exact_max);
                    // the graph answers while its recall, measured on a sample of these searches, holds (or when the
                    // caller set `ef`); a sampled search is answered by the scan
                    let (graph, sample) = match (eligible, q.ef) {
                        (false, _) => (false, false),
                        (true, Some(_)) => (true, false),
                        (true, None) => c.vec.graph_turn(),
                    };
                    let ids_of = |v: &[(u64, f32)]| v.iter().map(|h| h.0).collect::<Vec<_>>();
                    let mut best = if sample {
                        let (g, x) = (walk(), scan());
                        c.vec.record(&ids_of(&g), &ids_of(&x));
                        x
                    } else if graph {
                        walk()
                    } else if wide && c.vec.prefilter().is_some() {
                        if c.vec.prefilter_sample() {
                            let x = scan();
                            if let Some(p) = pre() {
                                c.vec.prefilter_record(&ids_of(&p), &ids_of(&x));
                            }
                            x
                        } else {
                            pre().unwrap_or_else(scan)
                        }
                    } else {
                        scan()
                    };
                    // a short complete list (a filter's few candidates) is scored exactly as a whole
                    let fine = if best.len() < more && best.len() <= 128 { best.len() } else { fine };
                    c.vec.refine(&u, &mut best, fine);
                    best.truncate(depth);
                    best.retain(|x| x.1 >= floor);
                    best
                }
                _ => vec![],
            })
        };
        // two halves of a hybrid search are independent reads: on a large collection they run at the same time (on a
        // small one a thread costs more than it saves)
        let (mut bm, vs) = if both && c.vec.len() >= PARALLEL_MIN.load(Ordering::Relaxed) && cores() > 1 {
            std::thread::scope(|s| {
                let w = s.spawn(words);
                let v = meaning();
                (w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)), v)
            })
        } else {
            (words(), meaning())
        };
        let mut vs = vs?;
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
            std::mem::take(&mut vs).into_iter().map(|(id, s)| Hit { id, score: s, bm25: None, cos: Some(s) }).collect()
        } else {
            std::mem::take(&mut bm).into_iter().map(|(id, s)| Hit { id, score: s, bm25: Some(s), cos: None }).collect()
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

    /// The vector `put` makes for a record with `embed: true` and these text parts (a cluster leader resolves it
    /// before it proposes the write, so followers need no model to apply it).
    pub fn embed_parts(&self, parts: &[(f32, String)]) -> Result<Vec<f32>, Error> {
        self.lock().embed_parts(parts)
    }

    /// Whether a model is loaded (`load_embedder`).
    pub fn has_embedder(&self) -> bool {
        #[cfg(feature = "embed")]
        {
            self.lock().embedder.is_some()
        }
        #[cfg(not(feature = "embed"))]
        {
            false
        }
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

    /// The rows of `chain_read`, each borrowed for the time of `visit` (no allocation a row; for bindings that copy
    /// the rows out in their own shape). Returns how many rows were visited.
    pub fn chain_read_each(&self, stream: &str, from_seq: u64, limit: usize, visit: impl FnMut(chain::RowRef<'_>) -> Result<(), Error>) -> Result<usize, Error> {
        self.lock().chain(stream)?.read_each(from_seq, limit, visit)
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

    /// `chain_verify`, and the signature of every checkpoint whose key id `key` knows.
    pub fn chain_verify_with(&self, stream: &str, key: &dyn Fn(&str) -> Option<Vec<u8>>) -> Result<chain::Verify, Error> {
        self.lock().chain(stream)?.verify_with(key)
    }

    /// Retention for a chain: close rows `..= upto` with a checkpoint (signed with `key` = (id, bytes) if given) and
    /// remove them from the chain file, after copying them to an archive file if `archive` (see `Chain::checkpoint`).
    /// The rows after it still verify; reads start at the first row kept.
    pub fn chain_checkpoint(&self, stream: &str, upto: u64, key: Option<(&str, &[u8])>, archive: bool) -> Result<chain::Checkpoint, Error> {
        let mut g = self.lock();
        g.check()?;
        let r = g.chain(stream)?.checkpoint(upto, now_ms(), key, archive);
        if let Err(Error::Io(e)) = &r {
            g.poisoned = Some(e.clone());
        }
        r
    }

    pub fn chain_checkpoints(&self, stream: &str) -> Result<Vec<chain::Checkpoint>, Error> {
        Ok(self.lock().chain(stream)?.checkpoints().to_vec())
    }

    /// The first row a chain still holds (1 until a checkpoint).
    pub fn chain_first(&self, stream: &str) -> Result<u64, Error> {
        Ok(self.lock().chain(stream)?.first())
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

    /// Whether a write compacts the store once the bodies of `cold_bodies` collections held in memory pass the cold
    /// delta (on by default). A cluster replica turns it off and compacts on its own schedule, so that its replicas
    /// do not all compact at the same command; the log size limit (`Options::compact_bytes`) still applies.
    pub fn set_auto_compact(&self, on: bool) {
        self.lock().auto_compact = on;
    }

    /// A point-in-time copy of the store's files, made in about the time of a few hard links: every file is linked
    /// into `into` (an existing empty directory on the same file system) and returned with its length now. The logs
    /// (the store's log, chain files, checkpoints) are only appended to, and every other file is replaced by a
    /// rename, never written in place, so the first `len` bytes of each link stay as they are while the store goes
    /// on writing and compacting. Read them, then remove the directory.
    pub fn link_files(&self, into: &Path) -> Result<Vec<(String, u64)>, Error> {
        let mut g = self.lock();
        g.check()?;
        let dir = g.dir.clone();
        let mut names = Vec::new();
        for e in std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))? {
            let e = e.map_err(|e| Error::io(&dir, e))?;
            if !e.file_type().map_err(|x| Error::io(&e.path(), x))?.is_file() {
                continue;
            }
            let n = e.file_name().to_string_lossy().to_string();
            if n == "LOCK" || n.starts_with('.') || n.ends_with(".tmp") {
                continue;
            }
            names.push(n);
        }
        names.sort();
        // a chain not opened yet is opened now: its file may hold zeros after its last row that a later append fills
        for n in &names {
            if let Some(c) = n.strip_prefix("chain-").and_then(|x| x.strip_suffix(".log")) {
                g.chain(c)?;
            }
        }
        let mut lens: HashMap<PathBuf, u64> = HashMap::new();
        if let Some(w) = &g.wal {
            lens.insert(w.path.clone(), w.len);
        }
        for c in g.chains.values() {
            lens.extend(c.files());
        }
        let mut out = Vec::with_capacity(names.len());
        for n in names {
            let p = dir.join(&n);
            let to = into.join(&n);
            std::fs::hard_link(&p, &to).map_err(|e| Error::io(&to, e))?;
            let len = match lens.get(&p) {
                Some(l) => *l,
                None => std::fs::metadata(&to).map_err(|e| Error::io(&to, e))?.len(),
            };
            out.push((n, len));
        }
        Ok(out)
    }

    /// When collections get a vector graph and its parameters (ADR 0020), for every collection of this store, now
    /// and later: a collection past `graph_min` vectors builds its graph here (that can take seconds), one below half
    /// of it drops its graph. Not saved: give it again after every open (the default is `IndexOptions::default()`).
    pub fn set_vector_index(&self, o: vector::IndexOptions) -> Result<(), Error> {
        if o.params.m < 2 || o.params.m > 120 || o.params.ef_construction == 0 || o.params.ef_search == 0 || !(0.0..=1.0).contains(&o.min_recall) || o.sample_every == 0 {
            return Err(Error::Invalid("vector index: m must be 2..=120, ef_construction, ef_search and sample_every above 0, min_recall 0..=1".into()));
        }
        let mut g = self.lock();
        g.vopts = o.clone();
        for c in g.colls.values_mut() {
            c.vec.set_options(o.clone());
        }
        Ok(())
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
            lsn: g.lsn,
            v3: g.v3,
            cold_bytes: g.seg.as_ref().map_or(0, |s| s.map.len() as u64),
            cold_ram_bytes: g.cold_ram,
            set_keys: g.sets.values().map(|s| s.m.len() as u64).sum(),
            vector_graphs: g.colls.values().filter(|c| c.vec.graph().is_some()).count(),
            graph_nodes: g.colls.values().filter_map(|c| c.vec.graph()).map(|x| x.nodes - x.deleted).sum(),
            vector_exact_bytes: g.colls.values().map(|c| c.vec.exact_bytes()).sum(),
            vector_bytes: g.colls.values().map(|c| c.vec.bytes() as u64).sum(),
            graphs_used: g.colls.values().filter(|c| c.vec.graph().is_some() && { let (n, r) = c.vec.watch.state(); n >= 16 && r >= c.vec.options().min_recall }).count(),
            graph_recall: g.colls.values().filter(|c| c.vec.graph().is_some() && c.vec.watch.state().0 > 0).map(|c| c.vec.watch.state().1).fold(1.0, f32::min),
            graphs_parked: g.colls.values().filter(|c| c.vec.parked() > 0).count(),
            prefilters: g.colls.values().filter(|c| c.vec.prefilter().is_some()).count(),
            prefilter_recall: g.colls.values().filter_map(|c| c.vec.prefilter()).filter(|p| p.watch.state().0 > 0).map(|p| p.watch.state().1).fold(1.0, f32::min),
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
