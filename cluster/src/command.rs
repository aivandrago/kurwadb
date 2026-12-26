//! Commands: the store writes a cluster replicates (ADR 0016 §3.1), and their results.
//!
//! A command carries everything its apply needs, so that every replica computes the same state from the same log:
//! the time the leader stamped (`Cmd::at`; apply never reads a clock), vectors the leader made from text (a record's
//! `embed` is resolved before it is proposed), and chain rows without their hash (apply links them to the previous
//! row). The types mirror the store's own (`kurwa_core::TxnOp`, `Cond`, `Schema`, ...) with serde, and convert to
//! them at apply.

use std::fmt;

use kurwa_core as k;
use serde::{Deserialize, Serialize};

/// The leader's model: text parts → a vector.
pub type EmbedFn<'a> = dyn Fn(&[(f32, String)]) -> Result<Vec<f32>, k::Error> + 'a;

/// The command versions this build applies (ADR 0016 §4, version gates). A leader proposes only commands of the
/// cluster's active version; it is raised by `Op::EnableVersion` once every voter applies it.
pub const CMD_VERSION_MIN: u32 = 1;
/// 2: `SetDrop`, `ChainCheckpoint`.
pub const CMD_VERSION_MAX: u32 = 3;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cmd {
    /// ms since the epoch, stamped by the leader: `max(leader clock, last committed command time)`.
    pub at: i64,
    /// The command version it was proposed under.
    pub ver: u32,
    /// (client id, sequence) for retries of an ambiguous write: the first result is returned again.
    pub client: Option<(u64, u64)>,
    pub op: Op,
}

impl fmt::Display for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.op.name(), self.at)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum V {
    I(i64),
    S(String),
}

impl V {
    pub fn to_core(&self) -> k::Val {
        match self {
            V::I(i) => k::Val::Int(*i),
            V::S(s) => k::Val::Str(s.as_str().into()),
        }
    }
    pub fn from_core(v: &k::Val) -> V {
        match v {
            k::Val::Int(i) => V::I(*i),
            k::Val::Str(s) => V::S(s.to_string()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DocW {
    pub body: Vec<u8>,
    pub fields: Vec<(String, V)>,
    pub text: Vec<(f32, String)>,
    pub vector: Option<Vec<f32>>,
    /// Must be false in a proposed command (the leader replaced it with `vector`).
    pub embed: bool,
    pub index_only: bool,
    pub expires_at: i64,
}

impl DocW {
    pub fn to_core(&self) -> k::DocIn {
        k::DocIn {
            body: self.body.clone(),
            fields: self.fields.iter().map(|(n, v)| (n.as_str().into(), v.to_core())).collect(),
            text: self.text.clone(),
            vector: self.vector.clone(),
            embed: self.embed,
            index_only: self.index_only,
            expires_at: self.expires_at,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CounterW {
    pub name: String,
    pub delta: i64,
    pub limit: Option<i64>,
    pub expires_at: Option<i64>,
}

impl CounterW {
    pub fn to_core(&self) -> k::CounterItem {
        k::CounterItem { name: self.name.clone(), delta: self.delta, limit: self.limit, expires_at: self.expires_at }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UniqueW {
    pub name: String,
    pub fields: Vec<String>,
    pub unless: Option<(String, V)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexW {
    pub name: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SchemaW {
    pub version: u32,
    pub unique: Vec<UniqueW>,
    pub indexes: Vec<IndexW>,
    pub ttl_ms: i64,
    pub sealed: bool,
    pub keep_last: Option<(Vec<String>, u64)>,
    pub cold_bodies: bool,
    pub no_field_index: bool,
}

impl SchemaW {
    pub fn to_core(&self) -> k::Schema {
        k::Schema {
            version: self.version,
            unique: self.unique.iter().map(|u| k::Unique { name: u.name.clone(), fields: u.fields.clone(), unless: u.unless.as_ref().map(|(n, v)| (n.clone(), v.to_core())) }).collect(),
            indexes: self.indexes.iter().map(|x| k::Index { name: x.name.clone(), fields: x.fields.clone() }).collect(),
            ttl_ms: self.ttl_ms,
            sealed: self.sealed,
            keep_last: self.keep_last.as_ref().map(|(by, keep)| k::Ring { by: by.clone(), keep: *keep }),
            cold_bodies: self.cold_bodies,
            no_field_index: self.no_field_index,
        }
    }
    pub fn from_core(s: &k::Schema) -> SchemaW {
        SchemaW {
            version: s.version,
            unique: s.unique.iter().map(|u| UniqueW { name: u.name.clone(), fields: u.fields.clone(), unless: u.unless.as_ref().map(|(n, v)| (n.clone(), V::from_core(v))) }).collect(),
            indexes: s.indexes.iter().map(|x| IndexW { name: x.name.clone(), fields: x.fields.clone() }).collect(),
            ttl_ms: s.ttl_ms,
            sealed: s.sealed,
            keep_last: s.keep_last.as_ref().map(|r| (r.by.clone(), r.keep)),
            cold_bodies: s.cold_bodies,
            no_field_index: s.no_field_index,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TxnOpW {
    Put { coll: String, id: u64, seq: Option<String>, doc: DocW },
    Delete { coll: String, id: u64 },
    Counter(CounterW),
    /// `at` 0: the command's time.
    Chain { stream: String, at: i64, task: Option<String>, actor: String, kind: String, data: String },
    Schema { coll: String, schema: Option<SchemaW> },
    Seq { name: String, n: u64 },
    Migrated { name: String, version: u32 },
}

impl TxnOpW {
    pub fn to_core(&self, at: i64) -> k::TxnOp {
        match self {
            TxnOpW::Put { coll, id, seq, doc } => k::TxnOp::Put { coll: coll.clone(), id: match seq { Some(s) => k::TxnId::Seq(s.clone()), None => k::TxnId::Id(*id) }, doc: doc.to_core() },
            TxnOpW::Delete { coll, id } => k::TxnOp::Delete { coll: coll.clone(), id: *id },
            TxnOpW::Counter(c) => k::TxnOp::CounterAdd(c.to_core()),
            TxnOpW::Chain { stream, at: a, task, actor, kind, data } => {
                k::TxnOp::ChainAppend { stream: stream.clone(), at: if *a == 0 { at } else { *a }, task: task.clone(), actor: actor.clone(), kind: kind.clone(), data: data.clone() }
            }
            TxnOpW::Schema { coll, schema } => k::TxnOp::Schema { coll: coll.clone(), schema: schema.as_ref().map(|s| s.to_core()) },
            TxnOpW::Seq { name, n } => k::TxnOp::SeqNext { name: name.clone(), n: *n },
            TxnOpW::Migrated { name, version } => k::TxnOp::Migrated { name: name.clone(), version: *version },
        }
    }
    fn embeds(&self) -> bool {
        matches!(self, TxnOpW::Put { doc, .. } if doc.embed)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CondW {
    Version { coll: String, id: u64, version: u64 },
    Exists { coll: String, id: u64 },
    Absent { coll: String, id: u64 },
    FieldEq { coll: String, id: u64, field: String, value: V },
    Counter { name: String, min: Option<i64>, max: Option<i64> },
    NotMigrated { name: String },
}

impl CondW {
    pub fn to_core(&self) -> k::Cond {
        match self {
            CondW::Version { coll, id, version } => k::Cond::Version { coll: coll.clone(), id: *id, version: *version },
            CondW::Exists { coll, id } => k::Cond::Exists { coll: coll.clone(), id: *id },
            CondW::Absent { coll, id } => k::Cond::Absent { coll: coll.clone(), id: *id },
            CondW::FieldEq { coll, id, field, value } => k::Cond::FieldEq { coll: coll.clone(), id: *id, field: field.clone(), value: value.to_core() },
            CondW::Counter { name, min, max } => k::Cond::Counter { name: name.clone(), min: *min, max: *max },
            CondW::NotMigrated { name } => k::Cond::NotMigrated { name: name.clone() },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Op {
    /// Nothing (a barrier, or the first command of a new leader's term).
    Noop,
    Put { coll: String, docs: Vec<(u64, DocW)> },
    Delete { coll: String, id: u64 },
    Txn { ops: Vec<TxnOpW>, conds: Vec<CondW> },
    SchemaSet { coll: String, schema: Option<SchemaW> },
    DropCollection { coll: String },
    SeqNext { name: String, n: u64 },
    /// `ttl_ms` 0: kept until deleted; else it expires `ttl_ms` after the command's time.
    CacheSet { key: String, val: Vec<u8>, ttl_ms: i64 },
    CacheDel { key: String },
    CounterAdd { items: Vec<CounterW> },
    /// `at` 0: the command's time. The row's hash is computed at apply from the chain's previous row.
    ChainAppend { stream: String, at: i64, task: Option<String>, actor: String, kind: String, data: String },
    /// The effect ledger's "first time?": put `key` unless it is there and live; `ttl_ms` 0: never expires.
    SetMark { set: String, key: Vec<u8>, ttl_ms: i64 },
    SetPut { set: String, items: Vec<(Vec<u8>, i64, i64, Option<String>)> },
    SetDel { set: String, keys: Vec<Vec<u8>> },
    /// Step D (ADR 0016 §7): the fence of a granted lease is the log index of the command that granted it.
    LeaseAcquire { key: String, owner: String, ttl_ms: i64 },
    LeaseRenew { key: String, owner: String, fence: u64, ttl_ms: i64 },
    LeaseRelease { key: String, owner: String, fence: u64 },
    /// Apply `op` only while (`key`, `owner`, `fence`) holds the lease: a worker that lost its lease cannot write.
    Fenced { key: String, owner: String, fence: u64, op: Box<Op> },
    /// Raise the cluster's active command version (proposed after every voter reported that it applies it).
    EnableVersion { v: u32 },
    /// Version 2: remove a key set.
    SetDrop { set: String },
    /// Version 2: close rows `..= upto` of a chain with a checkpoint (its `made` time is the command's time). `key`:
    /// (key id, fingerprint) of the HMAC key in the replicas' key file (`ckeys`); the key itself is never here.
    ChainCheckpoint { stream: String, upto: u64, key: Option<(String, [u8; 16])>, archive: bool },
    /// Version 3: the outcome of a scheduled backup, so that every replica reports the last one (`clusterStatus`)
    /// and the schedule survives restarts and leader changes.
    BackupDone { rec: BackupRec },
}

/// One backup to object storage (`backup`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRec {
    /// When it finished (ms since the epoch).
    pub at: i64,
    /// `s3://bucket/key` of the object (or of the prefix, when it failed before a name).
    pub target: String,
    /// Bytes of the encrypted object.
    pub bytes: u64,
    /// The applied index the backup holds.
    pub index: u64,
    /// The replica that made it.
    pub by: u64,
    pub ok: bool,
    pub error: Option<String>,
    /// The time of the last successful one (kept across failures).
    pub last_ok_at: i64,
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Noop => "noop",
            Op::Put { .. } => "put",
            Op::Delete { .. } => "delete",
            Op::Txn { .. } => "txn",
            Op::SchemaSet { .. } => "schemaSet",
            Op::DropCollection { .. } => "dropCollection",
            Op::SeqNext { .. } => "seqNext",
            Op::CacheSet { .. } => "cacheSet",
            Op::CacheDel { .. } => "cacheDel",
            Op::CounterAdd { .. } => "counterAdd",
            Op::ChainAppend { .. } => "chainAppend",
            Op::SetMark { .. } => "setMark",
            Op::SetPut { .. } => "setPut",
            Op::SetDel { .. } => "setDel",
            Op::LeaseAcquire { .. } => "leaseAcquire",
            Op::LeaseRenew { .. } => "leaseRenew",
            Op::LeaseRelease { .. } => "leaseRelease",
            Op::Fenced { .. } => "fenced",
            Op::EnableVersion { .. } => "enableVersion",
            Op::SetDrop { .. } => "setDrop",
            Op::ChainCheckpoint { .. } => "chainCheckpoint",
            Op::BackupDone { .. } => "backupDone",
        }
    }

    /// The command version a cluster must have enabled before this command may be proposed.
    pub fn min_version(&self) -> u32 {
        match self {
            Op::SetDrop { .. } | Op::ChainCheckpoint { .. } => 2,
            Op::BackupDone { .. } => 3,
            Op::Fenced { op, .. } => op.min_version(),
            _ => 1,
        }
    }

    /// A record that still asks for a vector from text: the leader must resolve it before proposing.
    pub fn needs_embedding(&self) -> bool {
        match self {
            Op::Put { docs, .. } => docs.iter().any(|(_, d)| d.embed),
            Op::Txn { ops, .. } => ops.iter().any(|o| o.embeds()),
            Op::Fenced { op, .. } => op.needs_embedding(),
            _ => false,
        }
    }

    /// Resolve `embed: true` with `f` (the leader's model): the vector goes into the command.
    pub fn resolve_embeddings(&mut self, f: &EmbedFn) -> Result<(), k::Error> {
        let fix = |d: &mut DocW| -> Result<(), k::Error> {
            if d.embed {
                if d.vector.is_none() {
                    d.vector = Some(f(&d.text)?);
                }
                d.embed = false;
            }
            Ok(())
        };
        match self {
            Op::Put { docs, .. } => docs.iter_mut().try_for_each(|(_, d)| fix(d)),
            Op::Txn { ops, .. } => ops.iter_mut().try_for_each(|o| match o {
                TxnOpW::Put { doc, .. } => fix(doc),
                _ => Ok(()),
            }),
            Op::Fenced { op, .. } => op.resolve_embeddings(f),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RowW {
    pub seq: u64,
    pub at: i64,
    pub task: Option<String>,
    pub actor: String,
    pub kind: String,
    pub data: String,
    pub prev: [u8; 32],
    pub hash: [u8; 32],
}

impl RowW {
    pub fn from_core(r: &k::chain::Row) -> RowW {
        RowW { seq: r.seq, at: r.at, task: r.task.clone(), actor: r.actor.clone(), kind: r.kind.clone(), data: r.data.clone(), prev: r.prev, hash: r.hash }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TxnOutW {
    Put { id: u64 },
    Deleted(bool),
    Counter(i64),
    Chain(RowW),
    Schema,
    Seq(u64),
    Migrated,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TxnResultW {
    pub ok: bool,
    /// (operation or condition index, "cond" | "limit" | "unique", message)
    pub failed: Option<(u32, String, String)>,
    pub lsn: u64,
    pub outs: Vec<TxnOutW>,
}

impl TxnResultW {
    pub fn from_core(r: &k::TxnResult) -> TxnResultW {
        TxnResultW {
            ok: r.ok,
            failed: r.failed.as_ref().map(|f| {
                let kind = match f.kind {
                    k::FailKind::Cond => "cond",
                    k::FailKind::Limit => "limit",
                    _ => "unique",
                };
                (f.index as u32, kind.to_string(), f.message.clone())
            }),
            lsn: r.lsn,
            outs: r
                .outs
                .iter()
                .map(|o| match o {
                    k::TxnOut::Put { id } => TxnOutW::Put { id: *id },
                    k::TxnOut::Deleted(b) => TxnOutW::Deleted(*b),
                    k::TxnOut::Counter(v) => TxnOutW::Counter(*v),
                    k::TxnOut::Chain(r) => TxnOutW::Chain(RowW::from_core(r)),
                    k::TxnOut::Schema => TxnOutW::Schema,
                    k::TxnOut::Seq(v) => TxnOutW::Seq(*v),
                    k::TxnOut::Migrated => TxnOutW::Migrated,
                })
                .collect(),
        }
    }
}

/// A store error that every replica meets the same way (wrong input, a taken unique key): the command is in the
/// log and answered with it. An I/O error is not one of these: the replica stops (ADR 0016 §3.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ErrKind {
    Invalid,
    Conflict,
    /// The command's lease is not held by its owner and fence (any more).
    Fenced,
    /// The command needs a newer version than the cluster's active one.
    Version,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Resp {
    Ok,
    Err(ErrKind, String),
    Bool(bool),
    Int(i64),
    Count(u64),
    Counter { ok: bool, values: Vec<i64>, refused: Option<u32> },
    Row(RowW),
    Txn(TxnResultW),
    /// ok: granted (or renewed, released); else the holder and its fence and expiry.
    Lease { ok: bool, fence: u64, owner: String, exp: i64 },
    /// A chain checkpoint made (version 2).
    Checkpoint(CheckpointW),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckpointW {
    pub seq: u64,
    pub hash: [u8; 32],
    pub at: i64,
    pub made: i64,
    pub rows: u64,
    pub prev: [u8; 32],
    pub key_id: String,
    pub sig: [u8; 32],
    pub id: [u8; 32],
}

impl CheckpointW {
    pub fn from_core(c: &k::chain::Checkpoint) -> CheckpointW {
        CheckpointW { seq: c.seq, hash: c.hash, at: c.at, made: c.made, rows: c.rows, prev: c.prev, key_id: c.key_id.clone(), sig: c.sig, id: c.id }
    }
}
