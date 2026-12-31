//! The client API: requests in the shapes of the Node binding's `Store` (after `index.js` normalised them), as JSON.
//!
//! Request: `{"m": method, "a": [args...], "c": "linearizable" | "lease" | "stale", "ms": 500, "r": [client, seq]}`.
//! Answer: `{"ok": value}` or `{"err": {"code": "KURWA_...", "msg": "..."}}`; values are what the embedded
//! `Store` returns for the same call.

use kurwa_core as k;
use serde_json::{json, Value};

use crate::command::{CondW, CounterW, DocW, Op, Resp, RowW, SchemaW, TxnOpW, TxnOutW, TxnResultW, UniqueW, V};
use crate::consensus::ReadMode;

#[derive(Debug, Clone, PartialEq)]
pub struct ApiErr {
    pub code: &'static str,
    pub msg: String,
}

impl ApiErr {
    pub fn invalid(m: impl Into<String>) -> ApiErr {
        ApiErr { code: "KURWA_INVALID", msg: m.into() }
    }
    pub fn json(&self) -> String {
        json!({"err": {"code": self.code, "msg": self.msg}}).to_string()
    }
}

impl From<k::Error> for ApiErr {
    fn from(e: k::Error) -> ApiErr {
        let code = match &e {
            k::Error::Io(_) => "KURWA_IO",
            k::Error::Corrupt(_) => "KURWA_CORRUPT",
            k::Error::Invalid(_) => "KURWA_INVALID",
            k::Error::Locked(_) => "KURWA_LOCKED",
            k::Error::Conflict(_) => "KURWA_CONFLICT",
            k::Error::Poisoned(_) => "KURWA_POISONED",
            k::Error::Closed => "KURWA_CLOSED",
        };
        ApiErr { code, msg: e.to_string() }
    }
}

pub type R<T> = Result<T, ApiErr>;

pub struct Req {
    pub m: String,
    pub a: Vec<Value>,
    pub mode: Option<ReadMode>,
    pub client: Option<(u64, u64)>,
}

pub fn parse(b: &[u8]) -> R<Req> {
    let v: Value = serde_json::from_slice(b).map_err(|e| ApiErr::invalid(format!("a request: {e}")))?;
    let m = v.get("m").and_then(Value::as_str).ok_or_else(|| ApiErr::invalid("a request needs a method \"m\""))?.to_string();
    let a = match v.get("a") {
        Some(Value::Array(a)) => a.clone(),
        None | Some(Value::Null) => vec![],
        _ => return Err(ApiErr::invalid("arguments \"a\" are an array")),
    };
    let mode = match v.get("c").and_then(Value::as_str) {
        None => None,
        Some("linearizable") => Some(ReadMode::Linearizable),
        Some("lease") => Some(ReadMode::Lease),
        Some("stale") => Some(ReadMode::Stale(v.get("ms").and_then(Value::as_u64).unwrap_or(500))),
        Some(x) => return Err(ApiErr::invalid(format!("consistency \"{x}\": linearizable, lease or stale"))),
    };
    let client = match v.get("r") {
        Some(Value::Array(x)) if x.len() == 2 => Some((x[0].as_u64().unwrap_or(0), x[1].as_u64().unwrap_or(0))),
        _ => None,
    };
    Ok(Req { m, a, mode, client })
}

// ------------------------------------------------------------------------------------------------ argument helpers

fn arg(a: &[Value], i: usize) -> &Value {
    a.get(i).unwrap_or(&Value::Null)
}

fn s(a: &[Value], i: usize, what: &str) -> R<String> {
    arg(a, i).as_str().map(str::to_string).ok_or_else(|| ApiErr::invalid(format!("{what}: a string")))
}

fn os(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn oi(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(Value::as_i64)
}

fn ob(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn id_of(v: &Value, what: &str) -> R<u64> {
    match v.as_i64() {
        Some(x) if x >= 0 => Ok(x as u64),
        _ => Err(ApiErr::invalid(format!("{what}: an id is a whole number from 0"))),
    }
}

fn val(v: &Value) -> R<V> {
    match v {
        Value::String(s) => Ok(V::S(s.clone())),
        Value::Number(n) if n.is_i64() => Ok(V::I(n.as_i64().unwrap())),
        _ => Err(ApiErr::invalid("a field value is a string or a whole number")),
    }
}

fn kval(v: &Value) -> R<k::Val> {
    Ok(val(v)?.to_core())
}

fn out_val(v: &k::Val) -> Value {
    match v {
        k::Val::Int(i) => json!(i),
        k::Val::Str(s) => json!(s.as_ref()),
    }
}

fn now() -> i64 {
    k::now_ms()
}

/// A native RecordIn ({id, body, fields: [{name, value}], text: [{weight, text}], vector, embed, indexOnly,
/// expiresAt, ttlMs}). `ttlMs` becomes an expiry from the leader's clock (the command carries the result).
fn doc(r: &Value) -> R<(u64, DocW)> {
    let id = id_of(r.get("id").unwrap_or(&Value::Null), "record")?;
    let body = match r.get("body") {
        Some(Value::String(s)) => s.clone().into_bytes(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => other.to_string().into_bytes(),
    };
    let mut fields = Vec::new();
    if let Some(Value::Array(fs)) = r.get("fields") {
        for f in fs {
            fields.push((os(f, "name").ok_or_else(|| ApiErr::invalid("a field needs a name"))?, val(f.get("value").unwrap_or(&Value::Null))?));
        }
    }
    let mut text = Vec::new();
    if let Some(Value::Array(ts)) = r.get("text") {
        for t in ts {
            text.push((t.get("weight").and_then(Value::as_f64).unwrap_or(1.0) as f32, os(t, "text").unwrap_or_default()));
        }
    }
    let vector = match r.get("vector") {
        Some(Value::Array(v)) => Some(v.iter().map(|x| x.as_f64().unwrap_or(f64::NAN) as f32).collect()),
        _ => None,
    };
    let expires_at = match (oi(r, "expiresAt"), oi(r, "ttlMs")) {
        (Some(e), _) => e,
        (None, Some(t)) if t > 0 => now().saturating_add(t),
        _ => 0,
    };
    Ok((id, DocW { body, fields, text, vector, embed: ob(r, "embed"), index_only: ob(r, "indexOnly"), expires_at }))
}

fn schema(v: &Value) -> R<Option<SchemaW>> {
    if v.is_null() {
        return Ok(None);
    }
    let strs = |x: Option<&Value>| -> Vec<String> { x.and_then(Value::as_array).map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()).unwrap_or_default() };
    let mut unique = Vec::new();
    for u in v.get("unique").and_then(Value::as_array).cloned().unwrap_or_default() {
        let unless = match u.get("unless") {
            Some(x) if !x.is_null() => Some((os(x, "name").unwrap_or_default(), val(x.get("value").unwrap_or(&Value::Null))?)),
            _ => None,
        };
        unique.push(UniqueW { name: os(&u, "name").unwrap_or_default(), fields: strs(u.get("fields")), unless });
    }
    let indexes = v
        .get("indexes")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|x| crate::command::IndexW { name: os(x, "name").unwrap_or_default(), fields: strs(x.get("fields")) }).collect())
        .unwrap_or_default();
    let keep_last = v.get("keepLast").filter(|x| !x.is_null()).map(|r| (strs(r.get("by")), r.get("keep").and_then(Value::as_u64).unwrap_or(0)));
    Ok(Some(SchemaW {
        version: v.get("version").and_then(Value::as_u64).unwrap_or(0) as u32,
        unique,
        indexes,
        ttl_ms: oi(v, "ttlMs").unwrap_or(0),
        sealed: ob(v, "sealed"),
        keep_last,
        cold_bodies: ob(v, "coldBodies"),
        no_field_index: v.get("fieldIndex").and_then(Value::as_bool) == Some(false),
    }))
}

fn schema_out(s: &k::Schema) -> Value {
    let mut o = json!({
        "version": s.version,
        "unique": s.unique.iter().map(|u| {
            let mut x = json!({"name": u.name, "fields": u.fields});
            if let Some((n, v)) = &u.unless { x["unless"] = json!({"name": n, "value": out_val(v)}); }
            x
        }).collect::<Vec<_>>(),
        "indexes": s.indexes.iter().map(|x| json!({"name": x.name, "fields": x.fields})).collect::<Vec<_>>(),
    });
    if s.ttl_ms != 0 {
        o["ttlMs"] = json!(s.ttl_ms);
    }
    if s.sealed {
        o["sealed"] = json!(true);
    }
    if let Some(r) = &s.keep_last {
        o["keepLast"] = json!({"by": r.by, "keep": r.keep});
    }
    if s.cold_bodies {
        o["coldBodies"] = json!(true);
    }
    if s.no_field_index {
        o["fieldIndex"] = json!(false);
    }
    o
}

fn counter(v: &Value) -> R<CounterW> {
    Ok(CounterW {
        name: os(v, "name").ok_or_else(|| ApiErr::invalid("a counter needs a name"))?,
        delta: oi(v, "delta").ok_or_else(|| ApiErr::invalid("a counter add needs a delta"))?,
        limit: oi(v, "limit"),
        expires_at: oi(v, "expiresAt"),
    })
}

fn txn_op(o: &Value) -> R<TxnOpW> {
    let coll = || os(o, "coll").filter(|c| !c.is_empty()).ok_or_else(|| ApiErr::invalid("a transaction operation needs a collection"));
    Ok(match o.get("op").and_then(Value::as_str).unwrap_or("") {
        "put" => {
            let c = coll()?;
            let seq = os(o, "seq");
            let mut rec = o.get("record").cloned().ok_or_else(|| ApiErr::invalid("put: a record"))?;
            if seq.is_some() {
                rec["id"] = json!(0);
            }
            let (id, doc) = doc(&rec)?;
            TxnOpW::Put { coll: c, id, seq, doc }
        }
        "delete" => TxnOpW::Delete { coll: coll()?, id: id_of(o.get("id").unwrap_or(&Value::Null), "delete")? },
        "counter" => TxnOpW::Counter(counter(o.get("counter").unwrap_or(&Value::Null))?),
        "chain" => {
            let r = o.get("row").cloned().unwrap_or(Value::Null);
            TxnOpW::Chain {
                stream: os(o, "stream").ok_or_else(|| ApiErr::invalid("chain: a stream"))?,
                at: oi(&r, "at").unwrap_or(0),
                task: os(&r, "task"),
                actor: os(&r, "actor").unwrap_or_default(),
                kind: os(&r, "kind").unwrap_or_default(),
                data: os(&r, "data").unwrap_or_else(|| "null".into()),
            }
        }
        "migrated" => TxnOpW::Migrated { name: os(o, "migration").ok_or_else(|| ApiErr::invalid("migrated: a name"))?, version: oi(o, "n").unwrap_or(0).clamp(0, u32::MAX as i64) as u32 },
        "seq" => TxnOpW::Seq { name: os(o, "seq").ok_or_else(|| ApiErr::invalid("seq: a sequence name"))?, n: oi(o, "n").unwrap_or(1).max(0) as u64 },
        "schema" => TxnOpW::Schema { coll: coll()?, schema: schema(o.get("schema").unwrap_or(&Value::Null))? },
        x => return Err(ApiErr::invalid(format!("unknown transaction operation \"{x}\""))),
    })
}

fn cond(c: &Value) -> R<CondW> {
    if let Some(name) = os(c, "notMigrated") {
        return Ok(CondW::NotMigrated { name });
    }
    if let Some(name) = os(c, "counter") {
        return Ok(CondW::Counter { name, min: oi(c, "gte"), max: oi(c, "lte") });
    }
    let coll = os(c, "coll").ok_or_else(|| ApiErr::invalid("a condition needs a collection or a counter"))?;
    let id = id_of(c.get("id").unwrap_or(&Value::Null), "condition")?;
    Ok(if let Some(v) = oi(c, "version") {
        CondW::Version { coll, id, version: v.max(0) as u64 }
    } else if ob(c, "absent") {
        CondW::Absent { coll, id }
    } else if let Some(field) = os(c, "field") {
        CondW::FieldEq { coll, id, field, value: val(c.get("eq").unwrap_or(&Value::Null))? }
    } else if ob(c, "exists") {
        CondW::Exists { coll, id }
    } else {
        return Err(ApiErr::invalid("a condition: version, exists, absent, or field with eq"));
    })
}

fn bytes_key(v: &Value) -> R<Vec<u8>> {
    v.as_str().map(|s| s.as_bytes().to_vec()).ok_or_else(|| ApiErr::invalid("a key is a string"))
}

// ------------------------------------------------------------------------------------------------ writes

/// The command of a write method; `None`: not a write.
pub fn write_op(m: &str, a: &[Value]) -> R<Option<Op>> {
    Ok(Some(match m {
        "put" => {
            let recs = match arg(a, 1) {
                Value::Array(r) => r.clone(),
                r @ Value::Object(_) => vec![r.clone()],
                _ => return Err(ApiErr::invalid("put: a record or records")),
            };
            Op::Put { coll: s(a, 0, "collection")?, docs: recs.iter().map(doc).collect::<R<_>>()? }
        }
        "delete" => Op::Delete { coll: s(a, 0, "collection")?, id: id_of(arg(a, 1), "delete")? },
        "txn" => {
            let ops = arg(a, 0).as_array().ok_or_else(|| ApiErr::invalid("txn: operations"))?.iter().map(txn_op).collect::<R<_>>()?;
            let conds = arg(a, 1).as_array().map(|c| c.iter().map(cond).collect::<R<Vec<_>>>()).transpose()?.unwrap_or_default();
            Op::Txn { ops, conds }
        }
        "schemaSet" => Op::SchemaSet { coll: s(a, 0, "collection")?, schema: schema(arg(a, 1))? },
        "dropCollection" => Op::DropCollection { coll: s(a, 0, "collection")? },
        "seqNext" => Op::SeqNext { name: s(a, 0, "sequence")?, n: arg(a, 1).as_u64().unwrap_or(1) },
        "cacheSet" => Op::CacheSet { key: s(a, 0, "key")?, val: s(a, 1, "value")?.into_bytes(), ttl_ms: arg(a, 2).as_i64().unwrap_or(0) },
        "cacheDel" => Op::CacheDel { key: s(a, 0, "key")? },
        "counterAdd" => {
            let items = match arg(a, 0) {
                Value::Array(x) => x.iter().map(counter).collect::<R<_>>()?,
                x @ Value::Object(_) => vec![counter(x)?],
                _ => return Err(ApiErr::invalid("counterAdd: items")),
            };
            Op::CounterAdd { items }
        }
        "chainAppend" => {
            let r = arg(a, 1);
            Op::ChainAppend {
                stream: s(a, 0, "stream")?,
                at: oi(r, "at").unwrap_or(0),
                task: os(r, "task"),
                actor: os(r, "actor").unwrap_or_default(),
                kind: os(r, "kind").unwrap_or_default(),
                data: os(r, "data").unwrap_or_else(|| "null".into()),
            }
        }
        // `setMark(set, key, { exp?, ttlMs? })`: put at the command's time (a cluster has one clock: the leader's)
        "setMark" | "effectOnce" => {
            let o = arg(a, 2);
            let ttl = match (o.as_i64(), oi(o, "ttlMs"), oi(o, "exp")) {
                (Some(t), _, _) => t,
                (_, Some(t), _) => t,
                (_, _, Some(e)) if e > 0 => (e - now()).max(1),
                _ => 0,
            };
            Op::SetMark { set: s(a, 0, "set")?, key: bytes_key(arg(a, 1))?, ttl_ms: ttl }
        }
        "setPut" => {
            let items = match arg(a, 1) {
                Value::Array(x) => x.clone(),
                x @ Value::Object(_) => vec![x.clone()],
                _ => return Err(ApiErr::invalid("setPut: items")),
            };
            let items = items.iter().map(|i| Ok((bytes_key(i.get("key").unwrap_or(&Value::Null))?, oi(i, "at").unwrap_or(0), oi(i, "exp").unwrap_or(0), os(i, "val")))).collect::<R<_>>()?;
            Op::SetPut { set: s(a, 0, "set")?, items }
        }
        "setDel" => {
            let keys = match arg(a, 1) {
                Value::Array(x) => x.iter().map(bytes_key).collect::<R<_>>()?,
                x => vec![bytes_key(x)?],
            };
            Op::SetDel { set: s(a, 0, "set")?, keys }
        }
        "setDrop" => Op::SetDrop { set: s(a, 0, "set")? },
        // from a replica (the server refuses it from clients)
        "backupDone" => Op::BackupDone { rec: serde_json::from_value(arg(a, 0).clone()).map_err(|e| ApiErr::invalid(format!("backupDone: {e}")))? },
        // `chainCheckpoint(stream, upto, { keyId?, archive? })`: the key is the replicas' (`--checkpoint-keys`); the
        // leader puts its fingerprint into the command
        "chainCheckpoint" => {
            let o = arg(a, 2);
            if o.get("key").is_some_and(|k| !k.is_null()) {
                return Err(ApiErr::invalid("chainCheckpoint: a key is not sent over the network; the replicas sign with the key of `keyId` from their checkpoint key file (--checkpoint-keys)"));
            }
            let upto = arg(a, 1).as_u64().ok_or_else(|| ApiErr::invalid("chainCheckpoint: upto, a row number"))?;
            Op::ChainCheckpoint { stream: s(a, 0, "stream")?, upto, key: os(o, "keyId").map(|id| (id, [0u8; 16])), archive: ob(o, "archive") }
        }
        "leaseAcquire" => Op::LeaseAcquire { key: s(a, 0, "lease")?, owner: s(a, 1, "owner")?, ttl_ms: arg(a, 2).as_i64().unwrap_or(0) },
        "leaseRenew" => Op::LeaseRenew { key: s(a, 0, "lease")?, owner: s(a, 1, "owner")?, fence: arg(a, 2).as_u64().unwrap_or(0), ttl_ms: arg(a, 3).as_i64().unwrap_or(0) },
        "leaseRelease" => Op::LeaseRelease { key: s(a, 0, "lease")?, owner: s(a, 1, "owner")?, fence: arg(a, 2).as_u64().unwrap_or(0) },
        // `fenced({ key, owner, fence }, method, args)`: the write applies only while that lease is held
        "fenced" => {
            let f = arg(a, 0);
            let inner_m = s(a, 1, "method")?;
            let inner_a = arg(a, 2).as_array().cloned().unwrap_or_default();
            let op = write_op(&inner_m, &inner_a)?.ok_or_else(|| ApiErr::invalid(format!("fenced: {inner_m} is not a write")))?;
            Op::Fenced { key: os(f, "key").unwrap_or_default(), owner: os(f, "owner").unwrap_or_default(), fence: f.get("fence").and_then(Value::as_u64).unwrap_or(0), op: Box::new(op) }
        }
        _ => return Ok(None),
    }))
}

pub fn row_json(r: &RowW) -> Value {
    json!({"seq": r.seq, "at": r.at, "task": r.task, "actor": r.actor, "kind": r.kind, "data": r.data, "prev": k::chain::hex(&r.prev), "hash": k::chain::hex(&r.hash)})
}

fn txn_json(r: &TxnResultW) -> Value {
    let mut o = json!({"ok": r.ok, "lsn": r.lsn, "results": r.outs.iter().map(|x| match x {
        TxnOutW::Put { id } => json!({"id": id}),
        TxnOutW::Deleted(d) => json!({"deleted": d}),
        TxnOutW::Counter(v) => json!({"value": v}),
        TxnOutW::Chain(row) => json!({"row": row_json(row)}),
        TxnOutW::Seq(v) => json!({"first": v}),
        TxnOutW::Schema | TxnOutW::Migrated => json!({}),
    }).collect::<Vec<_>>()});
    if let Some((i, kind, msg)) = &r.failed {
        o["failed"] = json!({"index": i, "kind": kind, "message": msg});
    }
    o
}

/// The answer to a write, in the embedded `Store`'s shape for `m`.
pub fn write_answer(m: &str, r: Resp, index: u64) -> R<Value> {
    Ok(match r {
        Resp::Err(kind, msg) => {
            let code = match kind {
                crate::command::ErrKind::Invalid => "KURWA_INVALID",
                crate::command::ErrKind::Conflict => "KURWA_CONFLICT",
                crate::command::ErrKind::Fenced => "KURWA_FENCED",
                crate::command::ErrKind::Version => "KURWA_VERSION",
            };
            return Err(ApiErr { code, msg });
        }
        Resp::Ok => match m {
            "put" | "schemaSet" | "dropCollection" | "cacheSet" | "setPut" => Value::Null,
            _ => json!({"index": index}),
        },
        Resp::Bool(b) => json!(b),
        Resp::Int(i) => json!(i),
        Resp::Count(n) => json!(n),
        Resp::Counter { ok, values, refused } => {
            let mut o = json!({"ok": ok, "values": values});
            if let Some(r) = refused {
                o["refused"] = json!(r);
            }
            o
        }
        Resp::Row(r) => row_json(&r),
        Resp::Txn(t) => txn_json(&t),
        Resp::Lease { ok, fence, owner, exp } => json!({"ok": ok, "fence": fence, "owner": owner, "exp": exp}),
        Resp::Checkpoint(c) => checkpoint_json(&c),
    })
}

/// A checkpoint in the embedded binding's shape.
pub fn checkpoint_json(c: &crate::command::CheckpointW) -> Value {
    let h = k::chain::hex;
    json!({"seq": c.seq, "hash": h(&c.hash), "at": c.at, "made": c.made, "rows": c.rows, "prev": h(&c.prev), "keyId": c.key_id, "sig": h(&c.sig), "id": h(&c.id)})
}

/// The read mode a method uses when the request names none: counters, leases and chain tails are linearizable.
pub fn default_mode(m: &str, conn: ReadMode) -> ReadMode {
    match m {
        "counterGet" | "lease" | "chainLast" | "chainLen" | "seqLast" | "chainRead" => ReadMode::Linearizable,
        _ => conn,
    }
}

// ------------------------------------------------------------------------------------------------ reads

fn record_out(d: k::Doc) -> Value {
    let mut o = json!({
        "id": d.id,
        "body": String::from_utf8_lossy(&d.body),
        "fields": d.fields.iter().map(|(n, v)| json!({"name": n.as_ref(), "value": out_val(v)})).collect::<Vec<_>>(),
        "text": d.text.into_iter().map(|(_, t)| t).collect::<Vec<_>>(),
        "version": d.version,
    });
    if d.expires_at != 0 {
        o["expiresAt"] = json!(d.expires_at);
    }
    o
}

fn ids_of(v: &Value) -> Vec<u64> {
    v.as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default()
}

fn filters_of(v: Option<&Value>) -> R<Vec<k::Filter>> {
    let mut filters = Vec::new();
    for f in v.and_then(Value::as_array).cloned().unwrap_or_default() {
        let field = os(&f, "field").unwrap_or_default();
        filters.push(match f.get("any").and_then(Value::as_array) {
            Some(vals) => k::Filter::In(field, vals.iter().map(kval).collect::<R<_>>()?),
            None => k::Filter::Range(field, opt_val(f.get("gte").unwrap_or(&Value::Null))?, opt_val(f.get("lt").unwrap_or(&Value::Null))?),
        });
    }
    Ok(filters)
}

/// The pack query (ADR 0006) in the shape of the Node binding's native call (bindings/node/shape.js `packIn`).
pub fn pack_query(q: &Value) -> R<k::PackQuery> {
    let d = k::PackQuery::default();
    let mut scope = Vec::new();
    for s in q.get("scope").and_then(Value::as_array).cloned().unwrap_or_default() {
        let cls = os(&s, "class").unwrap_or_default();
        let c = k::Class::parse(&cls).ok_or_else(|| ApiErr::invalid(format!("pack scope class {cls}: task, own, ancestor or dependency")))?;
        scope.push((kval(s.get("node").unwrap_or(&Value::Null))?, c));
    }
    let f32s = |k: &str| q.get(k).and_then(Value::as_array).map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect::<Vec<f32>>());
    let mut weights = d.class_weights;
    for (i, x) in f32s("classWeights").unwrap_or_default().into_iter().take(4).enumerate() {
        weights[i] = x;
    }
    let mut caps = [0usize; 4];
    for (i, x) in q.get("classCaps").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().take(4).enumerate() {
        caps[i] = x.as_u64().unwrap_or(0) as usize;
    }
    let mut must = Vec::new();
    for m in q.get("must").and_then(Value::as_array).cloned().unwrap_or_default() {
        let coll = os(&m, "coll").ok_or_else(|| ApiErr::invalid("pack must: coll"))?;
        must.push(k::PackMust { kind: os(&m, "kind").unwrap_or_else(|| coll.clone()), coll, filters: filters_of(m.get("filters"))?, limit: m.get("limit").and_then(Value::as_u64).unwrap_or(0) as usize });
    }
    let mut sources = Vec::new();
    for s in q.get("sources").and_then(Value::as_array).cloned().unwrap_or_default() {
        let coll = os(&s, "coll").ok_or_else(|| ApiErr::invalid("pack source: coll"))?;
        sources.push(k::PackSource {
            kind: os(&s, "kind").unwrap_or_else(|| coll.clone()),
            coll,
            text: ob(&s, "text"),
            vector: ob(&s, "vector"),
            external: s.get("external").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect()),
            filters: filters_of(s.get("filters"))?,
            k: s.get("k").and_then(Value::as_u64).unwrap_or(0) as usize,
            share: s.get("share").and_then(Value::as_f64).map(|x| x as f32),
        });
    }
    Ok(k::PackQuery {
        text: os(q, "text").unwrap_or_default(),
        vector: f32s("vector"),
        scope,
        node_field: os(q, "nodeField").unwrap_or(d.node_field),
        must,
        sources,
        budget_tokens: q.get("budget").and_then(Value::as_u64).map_or(d.budget_tokens, |b| b.min(u32::MAX as u64) as u32),
        class_weights: weights,
        class_caps: caps,
        dedupe_cos: q.get("dedupeCos").and_then(Value::as_f64).map_or(d.dedupe_cos, |x| x as f32),
        dedupe_bits: q.get("dedupeBits").and_then(Value::as_u64).map_or(d.dedupe_bits, |x| x as u32),
        mmr_lambda: q.get("mmrLambda").and_then(Value::as_f64).map_or(d.mmr_lambda, |x| x as f32),
        tokens_field: match os(q, "tokensField") {
            Some(f) if f.is_empty() => None,
            Some(f) => Some(f),
            None => d.tokens_field,
        },
        default_tokens: q.get("defaultTokens").and_then(Value::as_u64).map_or(d.default_tokens, |x| x as u32),
    })
}

/// A pack in the Node binding's shape.
pub fn pack_json(p: &k::Pack) -> Value {
    json!({
        "items": p.items.iter().map(|i| json!({"coll": i.coll, "id": i.id, "kind": i.kind, "node": i.node, "class": i.class.name(), "why": i.why.name(), "score": i.score, "tokens": i.tokens, "version": i.version})).collect::<Vec<_>>(),
        "tokens": p.tokens,
        "budget": p.budget,
        "dropped": p.dropped,
        "dups": p.dups.iter().map(|(c, i, dc, di)| json!({"coll": c, "id": i, "dupOfColl": dc, "dupOf": di})).collect::<Vec<_>>(),
        "over": p.over,
        "hash": p.hash.iter().map(|b| format!("{b:02x}")).collect::<String>(),
    })
}

fn opt_val(v: &Value) -> R<Option<k::Val>> {
    if v.is_null() {
        Ok(None)
    } else {
        kval(v).map(Some)
    }
}

/// A JSON array of bodies that are JSON text, as one string (no parse here: the client parses once).
fn json_bodies(store: &k::Store, coll: &str, ids: &[u64]) -> String {
    let mut out = String::from("[");
    let mut first = true;
    store.bodies_each(coll, ids, |_, b| {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(&String::from_utf8_lossy(b));
    });
    out.push(']');
    out
}

fn list_index_ids(store: &k::Store, coll: &str, q: &Value) -> R<Vec<u64>> {
    let prefix = q.get("prefix").and_then(Value::as_array).map(|p| p.iter().map(kval).collect::<R<Vec<_>>>()).transpose()?.unwrap_or_default();
    let index = os(q, "index").ok_or_else(|| ApiErr::invalid("listIndex: an index"))?;
    Ok(store.list_index(coll, &index, &prefix, opt_val(q.get("gte").unwrap_or(&Value::Null))?, opt_val(q.get("lte").unwrap_or(&Value::Null))?, q.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize, ob(q, "desc"))?)
}

/// Run a read method on the local store: its answer as JSON text (`None`: not a read method).
/// `keys`: the replica's checkpoint keys (`chainVerify` checks the checkpoint signatures with them).
pub fn read(store: &k::Store, m: &str, a: &[Value], keys: &dyn Fn(&str) -> Option<Vec<u8>>) -> R<Option<String>> {
    let v: Value = match m {
        "get" => store.get(&s(a, 0, "collection")?, id_of(arg(a, 1), "get")?).map(record_out).unwrap_or(Value::Null),
        "getJson" => return Ok(Some(json_bodies(store, &s(a, 0, "collection")?, &ids_of(arg(a, 1))))),
        "listIndexJson" => {
            let coll = s(a, 0, "collection")?;
            let ids = list_index_ids(store, &coll, arg(a, 1))?;
            return Ok(Some(json_bodies(store, &coll, &ids)));
        }
        "getBodies" => {
            let mut out = Vec::new();
            store.bodies_each(&s(a, 0, "collection")?, &ids_of(arg(a, 1)), |_, b| out.push(Value::String(String::from_utf8_lossy(b).into_owned())));
            Value::Array(out)
        }
        "version" => store.version(&s(a, 0, "collection")?, id_of(arg(a, 1), "version")?).map(|x| json!(x)).unwrap_or(Value::Null),
        "listIndex" => json!(list_index_ids(store, &s(a, 0, "collection")?, arg(a, 1))?),
        "schema" => store.schema(&s(a, 0, "collection")?).map(|x| schema_out(&x)).unwrap_or(Value::Null),
        "getUnique" => {
            let key = match arg(a, 2) {
                Value::Array(x) => x.iter().map(kval).collect::<R<Vec<_>>>()?,
                x => vec![kval(x)?],
            };
            store.get_unique(&s(a, 0, "collection")?, &s(a, 1, "unique key")?, &key)?.map(record_out).unwrap_or(Value::Null)
        }
        "count" => json!(store.count(&s(a, 0, "collection")?)),
        "ids" => json!(store.ids(&s(a, 0, "collection")?)),
        "list" => {
            let q = arg(a, 1);
            let (lo, hi) = match q.get("eq").filter(|x| !x.is_null()) {
                Some(e) => {
                    let v = kval(e)?;
                    (Some(v.clone()), Some(v))
                }
                None => (opt_val(q.get("gte").unwrap_or(&Value::Null))?, opt_val(q.get("lte").unwrap_or(&Value::Null))?),
            };
            json!(store.list(&s(a, 0, "collection")?, &os(q, "field").unwrap_or_default(), lo, hi, q.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize, ob(q, "desc")))
        }
        "pack" => pack_json(&store.pack(&pack_query(arg(a, 0))?)?),
        "alike" => {
            let q = arg(a, 1);
            let v = store.alike(&s(a, 0, "collection")?, &os(q, "text").unwrap_or_default(), &filters_of(q.get("filters"))?, q.get("k").and_then(Value::as_u64).unwrap_or(3) as usize, q.get("min").and_then(Value::as_f64).unwrap_or(0.0) as f32);
            Value::Array(v.into_iter().map(|(id, score)| json!({"id": id, "score": score})).collect())
        }
        "search" => {
            let q = arg(a, 1);
            let filters = filters_of(q.get("filters"))?;
            let query = k::Query {
                text: os(q, "text"),
                vector: q.get("vector").and_then(Value::as_array).map(|v| v.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect()),
                embed: ob(q, "embed"),
                filters,
                k: q.get("k").and_then(Value::as_u64).unwrap_or(10) as usize,
                min_cos: q.get("minCos").and_then(Value::as_f64).map(|x| x as f32),
                fusion_depth: q.get("fusionDepth").and_then(Value::as_u64).map(|x| x as usize),
                exact: ob(q, "exact"),
                ef: q.get("ef").and_then(Value::as_u64).map(|x| x as usize),
            };
            let hits = store.search(&s(a, 0, "collection")?, &query)?;
            Value::Array(
                hits.into_iter()
                    .map(|h| {
                        let mut o = json!({"id": h.id, "score": h.score});
                        if let Some(b) = h.bm25 {
                            o["bm25"] = json!(b);
                        }
                        if let Some(c) = h.cos {
                            o["cos"] = json!(c);
                        }
                        o
                    })
                    .collect(),
            )
        }
        "cacheGet" => store.cache_get(&s(a, 0, "key")?).map(|v| Value::String(String::from_utf8_lossy(&v).into_owned())).unwrap_or(Value::Null),
        "cacheScan" => json!(store.cache_scan(&s(a, 0, "prefix")?, arg(a, 1).as_u64().unwrap_or(10_000) as usize).into_iter().map(|(k, v)| json!({"key": k, "value": String::from_utf8_lossy(&v)})).collect::<Vec<_>>()),
        "counterGet" => json!(store.counter_get(&s(a, 0, "counter")?)),
        "chainRead" | "chainReadObjects" => {
            let rows = store.chain_read(&s(a, 0, "stream")?, arg(a, 1).as_u64().unwrap_or(1).max(1), arg(a, 2).as_u64().unwrap_or(1000) as usize)?;
            Value::Array(rows.iter().map(|r| row_json(&RowW::from_core(r))).collect())
        }
        "chainLast" => {
            let (seq, h) = store.chain_last(&s(a, 0, "stream")?)?;
            json!({"seq": seq, "hash": k::chain::hex(&h)})
        }
        "chainLen" => json!(store.chain_len(&s(a, 0, "stream")?)?),
        "chainSeqAt" => json!(store.chain_seq_at(&s(a, 0, "stream")?, arg(a, 1).as_i64().unwrap_or(0))?),
        "chainFirst" => json!(store.chain_first(&s(a, 0, "stream")?)?),
        "chainVerify" => {
            let v = store.chain_verify_with(&s(a, 0, "stream")?, keys)?;
            json!({"ok": v.ok, "rows": v.rows, "brokenAt": v.broken_at, "reason": v.reason, "from": v.from, "checkpoints": v.checkpoints, "unchecked": v.unchecked})
        }
        "setGet" => match store.set_get(&s(a, 0, "set")?, &bytes_key(arg(a, 1))?) {
            Some(e) => {
                let mut o = json!({"at": e.at, "exp": e.exp});
                if let Some(v) = e.val {
                    o["val"] = json!(v.as_ref());
                }
                o
            }
            None => Value::Null,
        },
        "setFirst" => {
            let keys: Vec<Vec<u8>> = arg(a, 1).as_array().map(|x| x.iter().map(bytes_key).collect::<R<_>>()).transpose()?.unwrap_or_default();
            let ks: Vec<&[u8]> = keys.iter().map(|x| x.as_slice()).collect();
            match store.set_first(&s(a, 0, "set")?, &ks, arg(a, 2).as_i64().unwrap_or_else(now)) {
                Some((i, e)) => {
                    let mut o = json!({"index": i, "at": e.at, "exp": e.exp, "key": arg(a, 1)[i]});
                    if let Some(v) = e.val {
                        o["val"] = json!(v.as_ref());
                    }
                    o
                }
                None => Value::Null,
            }
        }
        "setCount" => json!(store.set_len(&s(a, 0, "set")?)),
        "seqLast" => json!(store.seq_last(&s(a, 0, "sequence")?)),
        "migration" => store.migration(&s(a, 0, "migration")?).map(|(v, at)| json!({"name": arg(a, 0), "version": v, "at": at})).unwrap_or(Value::Null),
        "migrations" => json!(store.migrations().into_iter().map(|(n, v, at)| json!({"name": n, "version": v, "at": at})).collect::<Vec<_>>()),
        "stats" => {
            let st = store.stats();
            json!({"collections": st.collections, "docs": st.docs, "vectors": st.vectors, "cacheEntries": st.cache_entries, "counters": st.counters, "chains": st.chains, "chainRows": st.chain_rows, "walBytes": st.wal_bytes, "chainBytes": st.chain_bytes, "generation": st.generation, "recoveredCut": st.recovered_cut, "lsn": st.lsn, "v3": st.v3, "coldBytes": st.cold_bytes, "coldRamBytes": st.cold_ram_bytes, "setKeys": st.set_keys, "vectorGraphs": st.vector_graphs, "graphNodes": st.graph_nodes, "vectorBytes": st.vector_bytes, "vectorExactBytes": st.vector_exact_bytes, "graphsUsed": st.graphs_used, "graphRecall": st.graph_recall, "graphsParked": st.graphs_parked, "prefilters": st.prefilters, "prefilterRecall": st.prefilter_recall})
        }
        "setScan" => {
            let mut out = Vec::new();
            store.set_scan(&s(a, 0, "set")?, |h, e| {
                let mut o = json!({"hash": format!("{h:032x}"), "at": e.at, "exp": e.exp});
                if let Some(v) = &e.val {
                    o["val"] = json!(v.as_ref());
                }
                out.push(o);
            });
            json!(out)
        }
        "chainCheckpoints" => json!(store.chain_checkpoints(&s(a, 0, "stream")?)?.iter().map(|c| checkpoint_json(&crate::command::CheckpointW::from_core(c))).collect::<Vec<_>>()),
        _ => return Ok(None),
    };
    Ok(Some(v.to_string()))
}

/// A SHA-256 over the named parts of the store (records with versions and bodies, counters, chain heads, key-set
/// entries): replicas that applied the same log give the same digest. `{colls, counters, chains, sets}`.
pub fn digest(store: &k::Store, q: &Value) -> R<Value> {
    use sha2::{Digest, Sha256};
    let names = |k: &str| -> Vec<String> { q.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default() };
    let mut h = Sha256::new();
    for c in names("colls") {
        h.update(format!("coll {c}\n"));
        for id in store.ids(&c) {
            if let Some(d) = store.get(&c, id) {
                h.update(format!("{id} v{} {}\n", d.version, d.body.len()));
                h.update(&d.body);
            }
        }
    }
    for c in names("counters") {
        h.update(format!("counter {c} {}\n", store.counter_get(&c)));
    }
    for c in names("chains") {
        let (n, last) = store.chain_last(&c)?;
        h.update(format!("chain {c} {n} {}\n", k::chain::hex(&last)));
    }
    for c in names("sets") {
        h.update(format!("set {c}\n"));
        store.set_scan(&c, |key, e| h.update(format!("{key:x} {} {}\n", e.at, e.exp)));
    }
    let out = h.finalize();
    Ok(json!(out.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}
