//! N-API binding of kurwa-core. Every call is synchronous: the store is in memory and in this process, so a call
//! takes microseconds and a promise would cost more than the work. Durable writes (counters, chains) wait for fsync.
#![deny(clippy::all)]

use kurwa_core as k;
use napi::bindgen_prelude::*;
use napi::Either;
use napi_derive::napi;

fn err(e: k::Error) -> Error {
    let code = match &e {
        k::Error::Io(_) => "KURWA_IO",
        k::Error::Corrupt(_) => "KURWA_CORRUPT",
        k::Error::Invalid(_) => "KURWA_INVALID",
        k::Error::Locked(_) => "KURWA_LOCKED",
        k::Error::Conflict(_) => "KURWA_CONFLICT",
        k::Error::Poisoned(_) => "KURWA_POISONED",
        k::Error::Closed => "KURWA_CLOSED",
    };
    Error::new(Status::GenericFailure, format!("{code}: {e}"))
}

fn id_of(id: i64) -> Result<u64> {
    if id < 0 {
        return Err(Error::new(Status::InvalidArg, "KURWA_INVALID: an id is a whole number of 0 or more".to_string()));
    }
    Ok(id as u64)
}

fn val(v: Either<String, i64>) -> k::Val {
    match v {
        Either::A(s) => k::Val::Str(s),
        Either::B(i) => k::Val::Int(i),
    }
}

fn out_val(v: &k::Val) -> Either<String, i64> {
    match v {
        k::Val::Str(s) => Either::A(s.clone()),
        k::Val::Int(i) => Either::B(*i),
    }
}

#[napi(object)]
pub struct OpenOptions {
    /// "group" (default), "always" or "never"
    pub durability: Option<String>,
    pub group_ms: Option<u32>,
    pub compact_bytes: Option<i64>,
}

#[napi(object)]
pub struct FieldIn {
    pub name: String,
    pub value: Either<String, i64>,
}

#[napi(object)]
pub struct TextIn {
    pub weight: f64,
    pub text: String,
}

#[napi(object)]
pub struct RecordIn {
    pub id: i64,
    pub body: String,
    pub fields: Option<Vec<FieldIn>>,
    pub text: Option<Vec<TextIn>>,
    pub vector: Option<Vec<f64>>,
    pub embed: Option<bool>,
    /// Index the text without keeping it (`get` then returns no text).
    pub index_only: Option<bool>,
    /// ms since the epoch after which the record is gone.
    pub expires_at: Option<i64>,
    /// …or this many ms from now.
    pub ttl_ms: Option<i64>,
}

#[napi(object)]
pub struct RecordOut {
    pub id: i64,
    pub body: String,
    pub fields: Vec<FieldIn>,
    pub text: Vec<String>,
    /// The write sequence of the write that last put it (compare-and-set in `txn`).
    pub version: i64,
    /// ms since the epoch; absent: never expires
    pub expires_at: Option<i64>,
}

#[napi(object)]
pub struct UniqueIn {
    pub name: String,
    pub fields: Vec<String>,
    /// A record with this value of this field is not in the key (a partial unique key).
    pub unless: Option<FieldIn>,
}

#[napi(object)]
pub struct SchemaIn {
    pub version: Option<u32>,
    pub unique: Option<Vec<UniqueIn>>,
    /// Records put without their own expiry expire this many ms after the put.
    pub ttl_ms: Option<i64>,
    pub indexes: Option<Vec<IndexIn>>,
    /// Every body is a sealed value (see `seal`), with no text and no vector.
    pub sealed: Option<bool>,
    /// A ring: the newest `keep` records (by id) of each group of `by`.
    pub keep_last: Option<RingIn>,
}

#[napi(object)]
pub struct RingIn {
    pub by: Vec<String>,
    pub keep: u32,
}

#[napi(object)]
pub struct SealedIn {
    pub key_id: String,
    pub nonce: Buffer,
    pub ciphertext: Buffer,
}

/// The envelope text of bytes the caller encrypted: the body of a record in a sealed collection.
#[napi]
pub fn seal(e: SealedIn) -> Result<String> {
    k::sealed::seal(&k::sealed::Envelope { key_id: e.key_id, nonce: e.nonce.to_vec(), ciphertext: e.ciphertext.to_vec() }).map_err(err)
}

/// Read a sealed body back (key id, nonce, ciphertext); throws when it is not one.
#[napi]
pub fn open_sealed(body: String) -> Result<SealedIn> {
    let e = k::sealed::open(body.as_bytes()).map_err(err)?;
    Ok(SealedIn { key_id: e.key_id, nonce: e.nonce.into(), ciphertext: e.ciphertext.into() })
}

#[napi(object)]
pub struct IndexIn {
    pub name: String,
    pub fields: Vec<String>,
}

#[napi(object)]
pub struct ListIndexIn {
    pub index: String,
    /// Values of the first fields of the index.
    pub prefix: Option<Vec<Either<String, i64>>>,
    /// A range on the next field (both inclusive).
    pub gte: Option<Either<String, i64>>,
    pub lte: Option<Either<String, i64>>,
    pub limit: Option<u32>,
    pub desc: Option<bool>,
}

fn schema_in(s: SchemaIn) -> k::Schema {
    k::Schema {
        version: s.version.unwrap_or(0),
        unique: s.unique.unwrap_or_default().into_iter().map(|u| k::Unique { name: u.name, fields: u.fields, unless: u.unless.map(|f| (f.name, val(f.value))) }).collect(),
        ttl_ms: s.ttl_ms.unwrap_or(0),
        indexes: s.indexes.unwrap_or_default().into_iter().map(|x| k::Index { name: x.name, fields: x.fields }).collect(),
        sealed: s.sealed.unwrap_or(false),
        keep_last: s.keep_last.map(|r| k::Ring { by: r.by, keep: r.keep as u64 }),
    }
}

fn schema_out(s: k::Schema) -> SchemaIn {
    SchemaIn {
        version: Some(s.version),
        unique: Some(s.unique.into_iter().map(|u| UniqueIn { name: u.name, fields: u.fields, unless: u.unless.map(|(name, v)| FieldIn { name, value: out_val(&v) }) }).collect()),
        ttl_ms: (s.ttl_ms != 0).then_some(s.ttl_ms),
        indexes: Some(s.indexes.into_iter().map(|x| IndexIn { name: x.name, fields: x.fields }).collect()),
        sealed: s.sealed.then_some(true),
        keep_last: s.keep_last.map(|r| RingIn { by: r.by, keep: r.keep.min(u32::MAX as u64) as u32 }),
    }
}

fn record_out(d: k::Doc) -> RecordOut {
    RecordOut {
        id: d.id as i64,
        body: String::from_utf8_lossy(&d.body).into_owned(),
        fields: d.fields.iter().map(|(n, v)| FieldIn { name: n.clone(), value: out_val(v) }).collect(),
        text: d.text.into_iter().map(|(_, t)| t).collect(),
        version: d.version as i64,
        expires_at: (d.expires_at != 0).then_some(d.expires_at),
    }
}

/// One operation of a transaction (index.js builds these from `{ put }`, `{ delete }`, `{ counter }`, `{ chain }`).
#[napi(object)]
pub struct TxnOpIn {
    /// "put", "delete", "counter", "chain" or "schema"
    pub op: String,
    /// "schema": the schema (absent: remove it)
    pub schema: Option<SchemaIn>,
    /// "seq": the sequence; "put": take the record's id from this sequence (its `id` is ignored)
    pub seq: Option<String>,
    /// "seq": how many values (default 1); "migrated": the migration's version
    pub n: Option<i64>,
    /// "migrated": the migration's name
    pub migration: Option<String>,
    pub coll: Option<String>,
    pub record: Option<RecordIn>,
    pub id: Option<i64>,
    pub counter: Option<CounterIn>,
    pub stream: Option<String>,
    pub row: Option<ChainIn>,
}

/// One condition: `version`, `exists`, `absent` or `field` + `eq` on a record (`coll`, `id`); or `counter` with
/// `gte` / `lte`.
#[napi(object)]
pub struct CondIn {
    pub coll: Option<String>,
    pub id: Option<i64>,
    pub version: Option<i64>,
    pub exists: Option<bool>,
    pub absent: Option<bool>,
    pub field: Option<String>,
    pub eq: Option<Either<String, i64>>,
    pub counter: Option<String>,
    pub gte: Option<i64>,
    pub lte: Option<i64>,
    /// The migration of this name has not run.
    pub not_migrated: Option<String>,
}

#[napi(object)]
pub struct MigrationOut {
    pub name: String,
    pub version: u32,
    pub at: i64,
}

#[napi(object)]
pub struct TxnFailOut {
    pub index: u32,
    /// "cond" or "limit"
    pub kind: String,
    pub message: String,
}

/// What one operation did: `id` (put), `deleted` (delete), `value` (counter), `row` (chain).
#[napi(object)]
pub struct TxnOutItem {
    pub id: Option<i64>,
    /// "seq": the first value taken
    pub first: Option<i64>,
    pub deleted: Option<bool>,
    pub value: Option<i64>,
    pub row: Option<ChainRow>,
}

#[napi(object)]
pub struct TxnOutResult {
    pub ok: bool,
    pub failed: Option<TxnFailOut>,
    pub lsn: i64,
    pub results: Vec<TxnOutItem>,
}

#[napi(object)]
pub struct FilterIn {
    pub field: String,
    /// One of these values…
    pub any: Option<Vec<Either<String, i64>>>,
    /// …or a value in [gte, lt).
    pub gte: Option<Either<String, i64>>,
    pub lt: Option<Either<String, i64>>,
}

#[napi(object)]
pub struct QueryIn {
    pub text: Option<String>,
    pub vector: Option<Vec<f64>>,
    pub embed: Option<bool>,
    pub filters: Option<Vec<FilterIn>>,
    pub k: u32,
    pub min_cos: Option<f64>,
}

#[napi(object)]
pub struct HitOut {
    pub id: i64,
    pub score: f64,
    pub bm25: Option<f64>,
    pub cos: Option<f64>,
}

#[napi(object)]
pub struct ListIn {
    pub field: String,
    pub eq: Option<Either<String, i64>>,
    pub gte: Option<Either<String, i64>>,
    pub lte: Option<Either<String, i64>>,
    pub limit: Option<u32>,
    pub desc: Option<bool>,
}

#[napi(object)]
pub struct CacheEntry {
    pub key: String,
    pub value: String,
}

#[napi(object)]
pub struct CounterIn {
    pub name: String,
    pub delta: i64,
    pub limit: Option<i64>,
    pub expires_at: Option<i64>,
}

#[napi(object)]
pub struct CounterOut {
    pub ok: bool,
    pub values: Vec<i64>,
    pub refused: Option<u32>,
}

#[napi(object)]
pub struct ChainIn {
    pub at: i64,
    pub task: Option<String>,
    pub actor: String,
    pub kind: String,
    /// canonical JSON text ("null" when there is none)
    pub data: String,
}

#[napi(object)]
pub struct ChainRow {
    pub seq: i64,
    pub at: i64,
    pub task: Option<String>,
    pub actor: String,
    pub kind: String,
    pub data: String,
    pub prev: String,
    pub hash: String,
}

#[napi(object)]
pub struct VerifyOut {
    pub ok: bool,
    pub rows: i64,
    pub broken_at: Option<i64>,
    pub reason: Option<String>,
}

#[napi(object)]
pub struct LastOut {
    pub seq: i64,
    pub hash: String,
}

#[napi(object)]
pub struct StatsOut {
    pub collections: u32,
    pub docs: u32,
    pub vectors: u32,
    pub cache_entries: u32,
    pub counters: u32,
    pub chains: u32,
    pub chain_rows: i64,
    pub wal_bytes: i64,
    pub chain_bytes: i64,
    pub generation: i64,
    pub recovered_cut: i64,
    pub lsn: i64,
    pub v3: bool,
}

fn row_out(r: k::chain::Row) -> ChainRow {
    ChainRow {
        seq: r.seq as i64,
        at: r.at,
        task: r.task,
        actor: r.actor,
        kind: r.kind,
        data: r.data,
        prev: k::chain::hex(&r.prev),
        hash: k::chain::hex(&r.hash),
    }
}

fn row_in(row: ChainRow) -> Result<k::chain::Row> {
    Ok(k::chain::Row {
        seq: row.seq.max(0) as u64,
        at: row.at,
        task: row.task,
        actor: row.actor,
        kind: row.kind,
        data: row.data,
        prev: k::chain::unhex(&row.prev).map_err(err)?,
        hash: k::chain::unhex(&row.hash).map_err(err)?,
    })
}

fn doc_in(r: RecordIn) -> Result<(u64, k::DocIn)> {
    Ok((
        id_of(r.id)?,
        k::DocIn {
            body: r.body.into_bytes(),
            fields: r.fields.unwrap_or_default().into_iter().map(|f| (f.name, val(f.value))).collect(),
            text: r.text.unwrap_or_default().into_iter().map(|t| (t.weight as f32, t.text)).collect(),
            vector: r.vector.map(|v| v.into_iter().map(|x| x as f32).collect()),
            embed: r.embed.unwrap_or(false),
            index_only: r.index_only.unwrap_or(false),
            expires_at: match (r.expires_at, r.ttl_ms) {
                (Some(e), _) => e,
                (None, Some(t)) if t > 0 => k::now_ms().saturating_add(t),
                _ => 0,
            },
        },
    ))
}

fn invalid(m: &str) -> Error {
    Error::new(Status::InvalidArg, format!("KURWA_INVALID: {m}"))
}

fn txn_op(o: TxnOpIn) -> Result<k::TxnOp> {
    let coll = || o.coll.clone().filter(|c| !c.is_empty()).ok_or_else(|| invalid("a transaction operation needs a collection"));
    Ok(match o.op.as_str() {
        "put" => {
            let c = coll()?;
            let mut rec = o.record.ok_or_else(|| invalid("put: a record"))?;
            if o.seq.is_some() {
                rec.id = 0;
            }
            let (id, doc) = doc_in(rec)?;
            let id = match o.seq {
                Some(s) => k::TxnId::Seq(s),
                None => k::TxnId::Id(id),
            };
            k::TxnOp::Put { coll: c, id, doc }
        }
        "delete" => k::TxnOp::Delete { coll: coll()?, id: id_of(o.id.ok_or_else(|| invalid("delete: an id"))?)? },
        "counter" => {
            let i = o.counter.ok_or_else(|| invalid("counter: an item"))?;
            k::TxnOp::CounterAdd(k::CounterItem { name: i.name, delta: i.delta, limit: i.limit, expires_at: i.expires_at })
        }
        "chain" => {
            let r = o.row.ok_or_else(|| invalid("chain: a row"))?;
            k::TxnOp::ChainAppend { stream: o.stream.ok_or_else(|| invalid("chain: a stream"))?, at: r.at, task: r.task, actor: r.actor, kind: r.kind, data: r.data }
        }
        "migrated" => k::TxnOp::Migrated { name: o.migration.ok_or_else(|| invalid("migrated: a name"))?, version: o.n.unwrap_or(0).clamp(0, u32::MAX as i64) as u32 },
        "seq" => k::TxnOp::SeqNext { name: o.seq.ok_or_else(|| invalid("seq: a sequence name"))?, n: o.n.unwrap_or(1).max(0) as u64 },
        "schema" => k::TxnOp::Schema { coll: coll()?, schema: o.schema.map(schema_in) },
        x => return Err(invalid(&format!("unknown transaction operation \"{x}\""))),
    })
}

fn cond(c: CondIn) -> Result<k::Cond> {
    if let Some(name) = c.not_migrated {
        return Ok(k::Cond::NotMigrated { name });
    }
    if let Some(name) = c.counter {
        return Ok(k::Cond::Counter { name, min: c.gte, max: c.lte });
    }
    let coll = c.coll.ok_or_else(|| invalid("a condition needs a collection or a counter"))?;
    let id = id_of(c.id.ok_or_else(|| invalid("a condition on a record needs an id"))?)?;
    Ok(if let Some(v) = c.version {
        k::Cond::Version { coll, id, version: v.max(0) as u64 }
    } else if c.absent == Some(true) {
        k::Cond::Absent { coll, id }
    } else if let Some(field) = c.field {
        k::Cond::FieldEq { coll, id, field, value: val(c.eq.ok_or_else(|| invalid("a field condition needs eq"))?) }
    } else if c.exists == Some(true) {
        k::Cond::Exists { coll, id }
    } else {
        return Err(invalid("a condition: version, exists, absent, or field with eq"));
    })
}

#[napi]
pub struct Store {
    s: k::Store,
}

#[napi]
impl Store {
    #[napi(factory)]
    pub fn open(dir: String, options: Option<OpenOptions>) -> Result<Store> {
        let mut o = k::Options::default();
        if let Some(x) = options {
            let ms = x.group_ms.unwrap_or(20) as u64;
            o.durability = match x.durability.as_deref() {
                None | Some("group") => k::Durability::Group(ms),
                Some("always") => k::Durability::Always,
                Some("never") => k::Durability::Never,
                Some(d) => return Err(Error::new(Status::InvalidArg, format!("KURWA_INVALID: durability \"{d}\": group, always or never"))),
            };
            if let Some(b) = x.compact_bytes {
                o.compact_bytes = b.max(4096) as u64;
            }
        }
        Ok(Store { s: k::Store::open(dir, o).map_err(err)? })
    }

    // ------------------------------------------------------------------ records

    #[napi]
    pub fn put(&self, coll: String, records: Vec<RecordIn>) -> Result<()> {
        let docs = records.into_iter().map(doc_in).collect::<Result<Vec<_>>>()?;
        self.s.put_many(&coll, docs).map_err(err)
    }

    /// Operations as one durable, all-or-nothing write, when every condition holds (see kurwa-core `txn`).
    #[napi]
    pub fn txn(&self, ops: Vec<TxnOpIn>, conds: Option<Vec<CondIn>>) -> Result<TxnOutResult> {
        let ops = ops.into_iter().map(txn_op).collect::<Result<Vec<_>>>()?;
        let conds = conds.unwrap_or_default().into_iter().map(cond).collect::<Result<Vec<_>>>()?;
        let r = self.s.txn(ops, &conds).map_err(err)?;
        Ok(TxnOutResult {
            ok: r.ok,
            failed: r.failed.map(|f| TxnFailOut { index: f.index as u32, kind: f.kind.as_str().to_string(), message: f.message }),
            lsn: r.lsn as i64,
            results: r
                .outs
                .into_iter()
                .map(|o| match o {
                    k::TxnOut::Put { id } => TxnOutItem { id: Some(id as i64), first: None, deleted: None, value: None, row: None },
                    k::TxnOut::Deleted(d) => TxnOutItem { id: None, first: None, deleted: Some(d), value: None, row: None },
                    k::TxnOut::Counter(v) => TxnOutItem { id: None, first: None, deleted: None, value: Some(v), row: None },
                    k::TxnOut::Chain(r) => TxnOutItem { id: None, first: None, deleted: None, value: None, row: Some(row_out(r)) },
                    k::TxnOut::Seq(v) => TxnOutItem { id: None, first: Some(v as i64), deleted: None, value: None, row: None },
                    k::TxnOut::Migrated => TxnOutItem { id: None, first: None, deleted: None, value: None, row: None },
                    k::TxnOut::Schema => TxnOutItem { id: None, first: None, deleted: None, value: None, row: None },
                })
                .collect(),
        })
    }

    /// Set a collection's schema (null removes it): unique keys checked against the records already there.
    #[napi]
    pub fn schema_set(&self, coll: String, schema: Option<SchemaIn>) -> Result<()> {
        self.s.schema_set(&coll, schema.map(schema_in)).map_err(err)
    }

    #[napi]
    pub fn schema(&self, coll: String) -> Option<SchemaIn> {
        self.s.schema(&coll).map(schema_out)
    }

    /// The live record holding a unique key.
    #[napi]
    pub fn get_unique(&self, coll: String, name: String, key: Vec<Either<String, i64>>) -> Result<Option<RecordOut>> {
        let key: Vec<k::Val> = key.into_iter().map(val).collect();
        Ok(self.s.get_unique(&coll, &name, &key).map_err(err)?.map(record_out))
    }

    /// Ids by a composite index: equality on its first fields, a range on the next one.
    #[napi]
    pub fn list_index(&self, coll: String, q: ListIndexIn) -> Result<Vec<i64>> {
        let prefix: Vec<k::Val> = q.prefix.unwrap_or_default().into_iter().map(val).collect();
        Ok(self
            .s
            .list_index(&coll, &q.index, &prefix, q.gte.map(val), q.lte.map(val), q.limit.unwrap_or(1000) as usize, q.desc.unwrap_or(false))
            .map_err(err)?
            .into_iter()
            .map(|x| x as i64)
            .collect())
    }

    #[napi]
    pub fn migration(&self, name: String) -> Option<MigrationOut> {
        self.s.migration(&name).map(|(version, at)| MigrationOut { name, version, at })
    }

    #[napi]
    pub fn migrations(&self) -> Vec<MigrationOut> {
        self.s.migrations().into_iter().map(|(name, version, at)| MigrationOut { name, version, at }).collect()
    }

    /// Take `n` new values of a sequence (durable, never issued twice): the first.
    #[napi]
    pub fn seq_next(&self, name: String, n: Option<i64>) -> Result<i64> {
        self.s.seq_next(&name, n.unwrap_or(1).max(0) as u64).map(|v| v as i64).map_err(err)
    }

    #[napi]
    pub fn seq_last(&self, name: String) -> i64 {
        self.s.seq_last(&name) as i64
    }

    /// The version of a record, if it is there.
    #[napi]
    pub fn version(&self, coll: String, id: i64) -> Result<Option<i64>> {
        Ok(self.s.version(&coll, id_of(id)?).map(|v| v as i64))
    }

    #[napi]
    pub fn get(&self, coll: String, id: i64) -> Result<Option<RecordOut>> {
        Ok(self.s.get(&coll, id_of(id)?).map(record_out))
    }

    /// Bodies of many records at once (missing ids are skipped).
    #[napi]
    pub fn get_bodies(&self, coll: String, ids: Vec<i64>) -> Result<Vec<String>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(d) = self.s.get(&coll, id_of(id)?) {
                out.push(String::from_utf8_lossy(&d.body).into_owned());
            }
        }
        Ok(out)
    }

    #[napi]
    pub fn delete(&self, coll: String, id: i64) -> Result<bool> {
        self.s.delete(&coll, id_of(id)?).map_err(err)
    }

    #[napi]
    pub fn drop_collection(&self, coll: String) -> Result<()> {
        self.s.drop_collection(&coll).map_err(err)
    }

    #[napi]
    pub fn count(&self, coll: String) -> u32 {
        self.s.count(&coll) as u32
    }

    #[napi]
    pub fn ids(&self, coll: String) -> Vec<i64> {
        self.s.ids(&coll).into_iter().map(|x| x as i64).collect()
    }

    #[napi]
    pub fn list(&self, coll: String, q: ListIn) -> Vec<i64> {
        let (lo, hi) = match q.eq {
            Some(v) => {
                let v = val(v);
                (Some(v.clone()), Some(v))
            }
            None => (q.gte.map(val), q.lte.map(val)),
        };
        self.s.list(&coll, &q.field, lo, hi, q.limit.unwrap_or(1000) as usize, q.desc.unwrap_or(false)).into_iter().map(|x| x as i64).collect()
    }

    #[napi]
    pub fn search(&self, coll: String, q: QueryIn) -> Result<Vec<HitOut>> {
        let filters = q
            .filters
            .unwrap_or_default()
            .into_iter()
            .map(|f| match f.any {
                Some(vals) => k::Filter::In(f.field, vals.into_iter().map(val).collect()),
                None => k::Filter::Range(f.field, f.gte.map(val), f.lt.map(val)),
            })
            .collect();
        let query = k::Query {
            text: q.text,
            vector: q.vector.map(|v| v.into_iter().map(|x| x as f32).collect()),
            embed: q.embed.unwrap_or(false),
            filters,
            k: q.k as usize,
            min_cos: q.min_cos.map(|x| x as f32),
        };
        Ok(self
            .s
            .search(&coll, &query)
            .map_err(err)?
            .into_iter()
            .map(|h| HitOut { id: h.id as i64, score: h.score as f64, bm25: h.bm25.map(|x| x as f64), cos: h.cos.map(|x| x as f64) })
            .collect())
    }

    // ------------------------------------------------------------------ embeddings

    /// Load a static embedding model from a directory (vocab.txt + model.safetensors). Returns its dimension.
    #[napi]
    pub fn load_embedder(&self, dir: String) -> Result<u32> {
        self.s.load_embedder(dir).map(|d| d as u32).map_err(err)
    }

    /// Give memory back after a bulk load (the model's resident pages, free heap).
    #[napi]
    pub fn trim(&self) {
        self.s.trim()
    }

    #[napi]
    pub fn embed(&self, text: String) -> Result<Float32Array> {
        Ok(Float32Array::new(self.s.embed(&text).map_err(err)?))
    }

    // ------------------------------------------------------------------ cache

    #[napi]
    pub fn cache_get(&self, key: String) -> Option<String> {
        self.s.cache_get(&key).map(|v| String::from_utf8_lossy(&v).into_owned())
    }

    /// `ttlMs` 0: kept until deleted.
    #[napi]
    pub fn cache_set(&self, key: String, value: String, ttl_ms: i64) -> Result<()> {
        self.s.cache_set(&key, value.as_bytes(), ttl_ms).map_err(err)
    }

    #[napi]
    pub fn cache_del(&self, key: String) -> Result<bool> {
        self.s.cache_del(&key).map_err(err)
    }

    #[napi]
    pub fn cache_scan(&self, prefix: String, limit: Option<u32>) -> Vec<CacheEntry> {
        self.s
            .cache_scan(&prefix, limit.unwrap_or(10_000) as usize)
            .into_iter()
            .map(|(key, v)| CacheEntry { key, value: String::from_utf8_lossy(&v).into_owned() })
            .collect()
    }

    // ------------------------------------------------------------------ counters

    #[napi]
    pub fn counter_add(&self, items: Vec<CounterIn>) -> Result<CounterOut> {
        let items: Vec<k::CounterItem> = items.into_iter().map(|i| k::CounterItem { name: i.name, delta: i.delta, limit: i.limit, expires_at: i.expires_at }).collect();
        let r = self.s.counter_add(&items).map_err(err)?;
        Ok(CounterOut { ok: r.ok, values: r.values, refused: r.refused.map(|x| x as u32) })
    }

    #[napi]
    pub fn counter_get(&self, name: String) -> i64 {
        self.s.counter_get(&name)
    }

    // ------------------------------------------------------------------ chains

    #[napi]
    pub fn chain_append(&self, stream: String, row: ChainIn) -> Result<ChainRow> {
        self.s.chain_append(&stream, row.at, row.task, row.actor, row.kind, row.data).map(row_out).map_err(err)
    }

    #[napi]
    pub fn chain_import(&self, stream: String, row: ChainRow) -> Result<ChainRow> {
        self.s.chain_import(&stream, row_in(row)?).map(row_out).map_err(err)
    }

    /// Many rows, one fsync: the migration of an existing chain. Returns how many were added.
    #[napi]
    pub fn chain_import_many(&self, stream: String, rows: Vec<ChainRow>) -> Result<i64> {
        let rows = rows.into_iter().map(row_in).collect::<Result<Vec<_>>>()?;
        self.s.chain_import_many(&stream, rows).map(|n| n as i64).map_err(err)
    }

    #[napi]
    pub fn chain_read(&self, stream: String, from_seq: i64, limit: u32) -> Result<Vec<ChainRow>> {
        Ok(self.s.chain_read(&stream, from_seq.max(1) as u64, limit as usize).map_err(err)?.into_iter().map(row_out).collect())
    }

    #[napi]
    pub fn chain_last(&self, stream: String) -> Result<LastOut> {
        let (seq, h) = self.s.chain_last(&stream).map_err(err)?;
        Ok(LastOut { seq: seq as i64, hash: k::chain::hex(&h) })
    }

    #[napi]
    pub fn chain_seq_at(&self, stream: String, at: i64) -> Result<i64> {
        self.s.chain_seq_at(&stream, at).map(|x| x as i64).map_err(err)
    }

    #[napi]
    pub fn chain_verify(&self, stream: String) -> Result<VerifyOut> {
        let v = self.s.chain_verify(&stream).map_err(err)?;
        Ok(VerifyOut { ok: v.ok, rows: v.rows as i64, broken_at: v.broken_at.map(|x| x as i64), reason: v.reason })
    }

    // ------------------------------------------------------------------ maintenance

    #[napi]
    pub fn sync(&self) -> Result<()> {
        self.s.sync().map_err(err)
    }

    #[napi]
    pub fn compact(&self) -> Result<()> {
        self.s.compact().map_err(err)
    }

    #[napi]
    pub fn stats(&self) -> StatsOut {
        let s = self.s.stats();
        StatsOut {
            collections: s.collections as u32,
            docs: s.docs as u32,
            vectors: s.vectors as u32,
            cache_entries: s.cache_entries as u32,
            counters: s.counters as u32,
            chains: s.chains as u32,
            chain_rows: s.chain_rows as i64,
            wal_bytes: s.wal_bytes as i64,
            chain_bytes: s.chain_bytes as i64,
            generation: s.generation as i64,
            recovered_cut: s.recovered_cut as i64,
            lsn: s.lsn as i64,
            v3: s.v3,
        }
    }

    #[napi]
    pub fn close(&mut self) -> Result<()> {
        self.s.close().map_err(err)
    }
}
