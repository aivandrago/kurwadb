//! Transactions: several operations on records, counters and chains as **one logged frame**.
//!
//! * **All or nothing.** The frame is the commit point: after a crash at any moment, an open finds the whole
//!   transaction or none of it. Chain rows are appended to their chain files after the frame is on disk; an open
//!   appends the ones a crash left out (`Inner::redo_chain_rows`).
//! * **Durable.** A transaction is synced before `Store::txn` returns, like a counter add.
//! * **Conditions** are checked against the state *before* the transaction, all of them, before anything is written:
//!   a record's version (compare-and-set), a record present or absent, a field's value, a counter within bounds. The
//!   first one that does not hold refuses the whole transaction (`ok: false`); nothing is written.
//! * **Operations** are applied in order: a later one sees what an earlier one did (a put, then a delete of the same
//!   record, leaves it absent). A counter add over its limit refuses the transaction like a failed condition.
//! * **Serial.** The store has one writer lock: transactions are applied one after another, in the order of their
//!   write sequence (`TxnResult::lsn`), which is also the version every record they put gets.
//!
//! Wrong input (an empty name, a bad vector) is an `Err`; a condition or limit that does not hold is `Ok` with
//! `ok: false` and the reason in `failed`.

use std::collections::HashMap;

use crate::{chain, now_ms, schema, CounterItem, Doc, DocIn, Error, Inner, Name, Op, Val, FORMAT_V3};

/// The id a put writes.
#[derive(Clone, Debug, PartialEq)]
pub enum TxnId {
    Id(u64),
    /// The next value of this sequence.
    Seq(String),
}

#[derive(Clone, Debug)]
pub enum TxnOp {
    Put { coll: String, id: TxnId, doc: DocIn },
    Delete { coll: String, id: u64 },
    CounterAdd(CounterItem),
    /// A row of a hash-chained stream; `data` is canonical JSON text ("null" when there is none).
    ChainAppend { stream: String, at: i64, task: Option<String>, actor: String, kind: String, data: String },
    /// Set a collection's schema (None removes it). It must come before any write to that collection in the same
    /// transaction; the records already there are checked against its unique keys.
    Schema { coll: String, schema: Option<schema::Schema> },
    /// Take `n` values of a sequence: the output is the first.
    SeqNext { name: String, n: u64 },
    /// Record that a migration ran (see `Store::migrate`).
    Migrated { name: String, version: u32 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cond {
    /// The record is there and its version is this one (compare-and-set).
    Version { coll: String, id: u64, version: u64 },
    Exists { coll: String, id: u64 },
    Absent { coll: String, id: u64 },
    /// The record is there and has this value of the field.
    FieldEq { coll: String, id: u64, field: String, value: Val },
    /// The counter's value (0 when it is not there or its window ended) is within `[min, max]`.
    Counter { name: String, min: Option<i64>, max: Option<i64> },
    /// The migration has not run.
    NotMigrated { name: String },
}

/// What each operation did, in the order of the operations.
#[derive(Clone, Debug, PartialEq)]
pub enum TxnOut {
    Put { id: u64 },
    /// Whether the record was there.
    Deleted(bool),
    /// The counter's value after the add.
    Counter(i64),
    Chain(chain::Row),
    Schema,
    /// The first value taken.
    Seq(u64),
    Migrated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailKind {
    /// A condition did not hold: `index` is its place in the conditions.
    Cond,
    /// A counter add went over its limit: `index` is the operation.
    Limit,
    /// A put (or a schema) would give a unique key to a second record: `index` is the operation.
    Unique,
}

impl FailKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailKind::Cond => "cond",
            FailKind::Limit => "limit",
            FailKind::Unique => "unique",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TxnFail {
    pub index: usize,
    pub kind: FailKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TxnResult {
    pub ok: bool,
    pub failed: Option<TxnFail>,
    /// The write sequence of this transaction (the version of every record it put); when it was refused or wrote
    /// nothing, the sequence as it stands.
    pub lsn: u64,
    /// Empty when refused.
    pub outs: Vec<TxnOut>,
}

impl TxnResult {
    /// For the plain calls (`put_many`, `delete`): a refusal is an error.
    pub(crate) fn into_plain(&self) -> Result<(), Error> {
        match &self.failed {
            None => Ok(()),
            Some(f) if f.kind == FailKind::Unique => Err(Error::Conflict(f.message.clone())),
            Some(f) => Err(Error::Invalid(f.message.clone())),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `put_many`, `delete`: the frame they always wrote (no format change), group-commit durability.
    Plain,
    /// `Store::txn`: synced before it returns; marks the store as using the phase-3 format.
    Txn,
}

/// Take `n` values of sequence `name`: the first, with `seqs` (this transaction's) moved on.
fn take(committed: &std::collections::BTreeMap<String, u64>, seqs: &mut Vec<(String, u64)>, name: &str, n: u64) -> Result<u64, Error> {
    if name.is_empty() {
        return Err(Error::Invalid("a sequence needs a name".into()));
    }
    let at = match seqs.iter().position(|(s, _)| s == name) {
        Some(p) => p,
        None => {
            seqs.push((name.to_string(), committed.get(name).copied().unwrap_or(0)));
            seqs.len() - 1
        }
    };
    let used_up = || Error::Invalid(format!("sequence {name} is used up"));
    let first = seqs[at].1.checked_add(1).ok_or_else(used_up)?;
    seqs[at].1 = seqs[at].1.checked_add(n).ok_or_else(used_up)?;
    Ok(first)
}

fn refused(index: usize, kind: FailKind, message: String, lsn: u64) -> TxnResult {
    TxnResult { ok: false, failed: Some(TxnFail { index, kind, message }), lsn, outs: vec![] }
}

/// Unique keys during a transaction.
#[derive(Default)]
struct Uniq {
    /// (collection, key index, key) → who holds it after the earlier operations (None: freed by them).
    claimed: HashMap<(String, usize, Vec<Val>), Option<u64>>,
    /// Schemas set by this transaction, with their indexes of the records already there.
    schemas: HashMap<String, (Option<schema::Schema>, Vec<HashMap<Vec<Val>, u64>>)>,
}

impl Inner {
    /// The records of a collection against a new schema: its unique indexes, or the first key two live records share.
    fn check_schema(&self, coll: &str, sc: &schema::Schema, now: i64) -> Result<Result<Vec<HashMap<Vec<Val>, u64>>, String>, Error> {
        let mut maps = Vec::with_capacity(sc.unique.len());
        let empty = HashMap::new();
        let docs = self.colls.get(coll).map_or(&empty, |c| &c.docs);
        for u in &sc.unique {
            let mut m: HashMap<Vec<Val>, u64> = HashMap::new();
            let mut ids: Vec<&u64> = docs.keys().collect();
            ids.sort();
            for id in ids {
                let d = &docs[id];
                if !(d.expires_at == 0 || d.expires_at > now) {
                    continue;
                }
                if let Some(k) = schema::key_of(&d.fields, u)? {
                    if let Some(h) = m.insert(k.clone(), *id) {
                        return Ok(Err(format!("records {h} and {id} of \"{coll}\" share unique key \"{}\" {k:?}", u.name)));
                    }
                }
            }
            maps.push(m);
        }
        Ok(Ok(maps))
    }

    /// Move the unique keys of record `id` from its fields before this operation to `new` (None: deleted). Returns
    /// a message when a key is held by another live record.
    fn claim(&self, uq: &mut Uniq, pending: &HashMap<(String, u64), Option<Vec<(Name, Val)>>>, coll: &str, id: u64, new: Option<&[(Name, Val)]>, now: i64) -> Result<Option<String>, Error> {
        let sc = match uq.schemas.get(coll) {
            Some((s, _)) => s.as_ref(),
            None => self.schemas.get(coll),
        };
        let Some(sc) = sc.filter(|s| !s.unique.is_empty() || !s.indexes.is_empty()) else { return Ok(None) };
        let committed;
        let old: Option<&[(Name, Val)]> = match pending.get(&(coll.to_string(), id)) {
            Some(p) => p.as_deref(),
            None => {
                committed = self.colls.get(coll).and_then(|c| c.docs.get(&id)).map(|d| d.fields.clone());
                committed.as_deref()
            }
        };
        let sc = sc.clone();
        if let Some(f) = new {
            for x in &sc.indexes {
                schema::tuple_of(f, &x.fields, "index", &x.name)?;
            }
        }
        for (ui, u) in sc.unique.iter().enumerate() {
            let old_k = old.and_then(|f| schema::key_of(f, u).ok().flatten());
            let new_k = match new {
                Some(f) => schema::key_of(f, u)?,
                None => None,
            };
            if old_k == new_k {
                continue;
            }
            if let Some(k) = old_k {
                uq.claimed.insert((coll.to_string(), ui, k), None);
            }
            if let Some(k) = new_k {
                let slot = (coll.to_string(), ui, k);
                let holder = match uq.claimed.get(&slot) {
                    Some(h) => *h,
                    None => {
                        let base = match uq.schemas.get(coll) {
                            Some((_, maps)) => maps.get(ui),
                            None => self.colls.get(coll).and_then(|c| c.uniq.get(ui)),
                        };
                        base.and_then(|m| m.get(&slot.2)).copied().filter(|h| self.live(coll, *h, now).is_some())
                    }
                };
                if let Some(h) = holder.filter(|h| *h != id) {
                    return Ok(Some(format!("unique key \"{}\" {:?} of \"{coll}\" is held by record {h}", u.name, slot.2)));
                }
                uq.claimed.insert(slot, Some(id));
            }
        }
        Ok(None)
    }

    /// Rings: in every group a put of this transaction went into, keep the newest `keep` records (by id) and delete
    /// the rest in the same frame.
    fn trim_rings(&self, uq: &Uniq, pending: &mut HashMap<(String, u64), Option<Vec<(Name, Val)>>>, wal: &mut Vec<Op>, now: i64) {
        let ring_of = |coll: &str| -> Option<schema::Ring> {
            match uq.schemas.get(coll) {
                Some((s, _)) => s.as_ref().and_then(|s| s.keep_last.clone()),
                None => self.schemas.get(coll).and_then(|s| s.keep_last.clone()),
            }
        };
        let mut groups: Vec<(String, schema::Ring, Vec<Val>)> = Vec::new();
        for ((coll, _), f) in pending.iter() {
            let Some(f) = f else { continue };
            let Some(r) = ring_of(coll) else { continue };
            if let Some(g) = schema::ring_key(f, &r) {
                if !groups.iter().any(|(c, _, x)| c == coll && *x == g) {
                    groups.push((coll.clone(), r, g));
                }
            }
        }
        groups.sort_by(|a, b| (&a.0, &a.2).cmp(&(&b.0, &b.2)));
        for (coll, r, g) in groups {
            let c = self.colls.get(&coll);
            // committed members (from the ring index, or from the records when this transaction set the schema)
            let mut ids: Vec<u64> = match (uq.schemas.contains_key(&coll), c) {
                (_, None) => vec![],
                (false, Some(c)) => {
                    let lo = (g.clone(), 0u64);
                    c.ring.range(lo..).take_while(|(k, _)| *k == g).map(|(_, id)| *id).collect()
                }
                (true, Some(c)) => c.docs.values().filter(|d| schema::ring_key(&d.fields, &r).as_ref() == Some(&g)).map(|d| d.id).collect(),
            };
            ids.retain(|id| !pending.contains_key(&(coll.clone(), *id)) && c.is_some_and(|c| c.alive(*id, now)));
            for ((pc, id), f) in pending.iter() {
                if *pc == coll && f.as_ref().is_some_and(|f| schema::ring_key(f, &r).as_ref() == Some(&g)) {
                    ids.push(*id);
                }
            }
            ids.sort_unstable();
            if ids.len() as u64 > r.keep {
                let n = ids.len() - r.keep as usize;
                for id in &ids[..n] {
                    wal.push(Op::Del { coll: coll.clone(), id: *id });
                    pending.insert((coll.clone(), *id), None);
                }
            }
        }
    }

    /// A record as reads see it: there and not expired.
    pub(crate) fn live(&self, coll: &str, id: u64, now: i64) -> Option<&Doc> {
        self.colls.get(coll).and_then(|c| c.docs.get(&id)).filter(|d| d.expires_at == 0 || d.expires_at > now)
    }

    fn counter_now(&self, name: &str, now: i64) -> (i64, i64) {
        self.counters.get(name).filter(|c| c.expires_at == 0 || c.expires_at > now).map_or((0, 0), |c| (c.value, c.expires_at))
    }

    fn holds(&self, c: &Cond, now: i64) -> Result<bool, Error> {
        Ok(match c {
            Cond::Version { coll, id, version } => self.live(coll, *id, now).is_some_and(|d| d.version == *version),
            Cond::Exists { coll, id } => self.live(coll, *id, now).is_some(),
            Cond::Absent { coll, id } => self.live(coll, *id, now).is_none(),
            Cond::FieldEq { coll, id, field, value } => self.live(coll, *id, now).is_some_and(|d| d.fields.iter().any(|(n, v)| **n == **field && v == value)),
            Cond::Counter { name, min, max } => {
                if name.is_empty() {
                    return Err(Error::Invalid("a counter needs a name".into()));
                }
                let v = self.counter_now(name, now).0;
                min.is_none_or(|m| v >= m) && max.is_none_or(|m| v <= m)
            }
            Cond::NotMigrated { name } => !self.migrations.contains_key(name),
        })
    }

    /// A record as a put will log it: its vector made or checked, its text kept or not.
    fn prepare_put(&self, coll: &str, id: u64, d: DocIn) -> Result<Op, Error> {
        if coll.is_empty() {
            return Err(Error::Invalid("a collection needs a name".into()));
        }
        let vector = match (d.vector, d.embed) {
            (Some(v), _) => Some(v),
            (None, true) => Some(self.embed_parts(&d.text)?),
            (None, false) => None,
        };
        if let Some(v) = &vector {
            if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
                return Err(Error::Invalid("a vector of finite numbers".into()));
            }
            if let Some(c) = self.coll(coll) {
                if c.vec.len() > 0 && c.vec.dim != v.len() && !(c.vec.len() == 1 && c.vec.get(id).is_some()) {
                    return Err(Error::Invalid(format!("a vector of {} numbers in a collection of {}", v.len(), c.vec.dim)));
                }
            }
        }
        if d.expires_at < 0 {
            return Err(Error::Invalid("expires_at is ms since the epoch (0: never)".into()));
        }
        let expires_at = match (d.expires_at, self.schemas.get(coll).map_or(0, |s| s.ttl_ms)) {
            (0, 0) => 0,
            (0, ttl) => now_ms().saturating_add(ttl),
            (e, _) => e,
        };
        let text = if d.index_only { vec![] } else { d.text.clone() };
        Ok(Op::Put { coll: coll.to_string(), doc: Doc { id, body: d.body, fields: d.fields, text, version: 0, expires_at }, index: d.text, vector })
    }

    /// Check, prepare and log a transaction. Returns the result and whether the group-commit flusher must be woken.
    pub(crate) fn txn(&mut self, ops: Vec<TxnOp>, conds: &[Cond], mode: Mode) -> Result<(TxnResult, bool), Error> {
        self.check()?;
        let now = now_ms();
        for (i, c) in conds.iter().enumerate() {
            if !self.holds(c, now)? {
                return Ok((refused(i, FailKind::Cond, format!("condition {i} does not hold: {c:?}"), self.lsn), false));
            }
        }
        // what earlier operations of this transaction did to records (their fields, None: deleted), unique keys
        // (who holds them now, None: freed), schemas, counters and chains
        let mut pending: HashMap<(String, u64), Option<Vec<(Name, Val)>>> = HashMap::new();
        let mut uq = Uniq::default();
        let mut counters: HashMap<String, (i64, i64)> = HashMap::new();
        let mut counter_order: Vec<String> = Vec::new();
        let mut chains: HashMap<String, (u64, [u8; 32])> = HashMap::new();
        let mut seqs: Vec<(String, u64)> = Vec::new();
        let mut wal: Vec<Op> = Vec::with_capacity(ops.len() + 1);
        let mut outs = Vec::with_capacity(ops.len());
        for (i, op) in ops.into_iter().enumerate() {
            match op {
                TxnOp::Migrated { name, version } => {
                    if name.is_empty() {
                        return Err(Error::Invalid("a migration needs a name".into()));
                    }
                    wal.push(Op::Migrated { name, version, at: now });
                    outs.push(TxnOut::Migrated);
                }
                TxnOp::SeqNext { name, n } => {
                    if n == 0 {
                        return Err(Error::Invalid("take 1 or more values of a sequence".into()));
                    }
                    outs.push(TxnOut::Seq(take(&self.seqs, &mut seqs, &name, n)?));
                }
                TxnOp::Put { coll, id, doc } => {
                    let id = match id {
                        TxnId::Id(id) => id,
                        TxnId::Seq(name) => take(&self.seqs, &mut seqs, &name, 1)?,
                    };
                    let sealed_coll = match uq.schemas.get(&coll) {
                        Some((s, _)) => s.as_ref().is_some_and(|s| s.sealed),
                        None => self.schemas.get(&coll).is_some_and(|s| s.sealed),
                    };
                    if sealed_coll {
                        if !doc.text.is_empty() || doc.vector.is_some() || doc.embed {
                            return Err(Error::Invalid(format!("records of \"{coll}\" are sealed: no text and no vector")));
                        }
                        crate::sealed::open(&doc.body).map_err(|e| Error::Invalid(format!("records of \"{coll}\" are sealed: {e}")))?;
                    }
                    let p = self.prepare_put(&coll, id, doc)?;
                    let Op::Put { doc: d, .. } = &p else { unreachable!() };
                    let fields = d.fields.clone();
                    if let Some(msg) = self.claim(&mut uq, &pending, &coll, id, Some(&fields), now)? {
                        return Ok((refused(i, FailKind::Unique, msg, self.lsn), false));
                    }
                    pending.insert((coll, id), Some(fields));
                    wal.push(p);
                    outs.push(TxnOut::Put { id });
                }
                TxnOp::Delete { coll, id } => {
                    let had = match pending.get(&(coll.clone(), id)) {
                        Some(p) => p.is_some(),
                        // a plain delete removes an expired record too (it is still in memory until a compaction)
                        None => self.colls.get(&coll).is_some_and(|c| c.docs.contains_key(&id)),
                    };
                    if had {
                        self.claim(&mut uq, &pending, &coll, id, None, now)?;
                        pending.insert((coll.clone(), id), None);
                        wal.push(Op::Del { coll, id });
                    }
                    outs.push(TxnOut::Deleted(had));
                }
                TxnOp::Schema { coll, schema: sc } => {
                    if coll.is_empty() {
                        return Err(Error::Invalid("a collection needs a name".into()));
                    }
                    if pending.keys().any(|(c, _)| *c == coll) || uq.schemas.contains_key(&coll) {
                        return Err(Error::Invalid(format!("set the schema of \"{coll}\" before writing to it in a transaction, and once")));
                    }
                    let maps = match &sc {
                        None => vec![],
                        Some(sc) => {
                            schema::validate(sc)?;
                            if sc.sealed {
                                if let Some(c) = self.colls.get(&coll) {
                                    if let Some(d) = c.docs.values().find(|d| (d.expires_at == 0 || d.expires_at > now) && (!crate::sealed::is_sealed(&d.body) || c.fts.contains(d.id) || c.vec.get(d.id).is_some())) {
                                        return Err(Error::Invalid(format!("record {} of \"{coll}\" is not sealed: seal it before the schema says so", d.id)));
                                    }
                                }
                            }
                            match self.check_schema(&coll, sc, now)? {
                                Ok(m) => m,
                                Err(msg) => return Ok((refused(i, FailKind::Unique, msg, self.lsn), false)),
                            }
                        }
                    };
                    uq.schemas.insert(coll.clone(), (sc.clone(), maps));
                    wal.push(Op::SchemaSet { coll, schema: sc });
                    outs.push(TxnOut::Schema);
                }
                TxnOp::CounterAdd(it) => {
                    if it.name.is_empty() {
                        return Err(Error::Invalid("a counter needs a name".into()));
                    }
                    // as `counter_add`: a counter that is not there (or whose window ended) starts at 0 with this item's window
                    let (cur, exp) = match counters.get(&it.name) {
                        Some(x) => *x,
                        None => self.counters.get(&it.name).filter(|c| c.expires_at == 0 || c.expires_at > now).map_or((0, it.expires_at.unwrap_or(0)), |c| (c.value, c.expires_at)),
                    };
                    let v = cur.checked_add(it.delta).ok_or_else(|| Error::Invalid(format!("counter {} would overflow", it.name)))?;
                    if it.limit.is_some_and(|l| v > l) {
                        return Ok((refused(i, FailKind::Limit, format!("counter {} would be {v}, over its limit {}", it.name, it.limit.unwrap()), self.lsn), false));
                    }
                    if !counters.contains_key(&it.name) {
                        counter_order.push(it.name.clone());
                    }
                    counters.insert(it.name, (v, it.expires_at.unwrap_or(exp)));
                    outs.push(TxnOut::Counter(v));
                }
                TxnOp::ChainAppend { stream, at, task, actor, kind, data } => {
                    if data.is_empty() {
                        return Err(Error::Invalid("data is JSON text (\"null\" when there is none)".into()));
                    }
                    let (len, last) = match chains.get(&stream) {
                        Some(x) => *x,
                        None => {
                            let c = self.chain(&stream)?;
                            (c.len(), c.last())
                        }
                    };
                    let seq = len + 1;
                    let hash = chain::row_hash(seq, at, task.as_deref(), &actor, &kind, &data, &last);
                    let row = chain::Row { seq, at, task, actor, kind, data, prev: last, hash };
                    chains.insert(stream.clone(), (seq, hash));
                    wal.push(Op::ChainRow { stream, row: row.clone() });
                    outs.push(TxnOut::Chain(row));
                }
            }
        }
        self.trim_rings(&uq, &mut pending, &mut wal, now);
        for (name, value) in seqs {
            wal.push(Op::SeqSet { name, value });
        }
        for name in counter_order {
            let (value, exp) = counters[&name];
            wal.push(Op::CounterSet { name, value, exp });
        }
        if wal.is_empty() {
            return Ok((TxnResult { ok: true, failed: None, lsn: self.lsn, outs }, false));
        }
        // an expiring record needs the format that keeps expiries in snapshots
        let needs_v3 = mode == Mode::Txn || wal.iter().any(|o| matches!(o, Op::Put { doc, .. } if doc.expires_at != 0));
        if needs_v3 && !self.v3 {
            wal.insert(0, Op::Format { v: FORMAT_V3 });
        }
        let wake = self.write(wal, mode == Mode::Txn)?;
        Ok((TxnResult { ok: true, failed: None, lsn: self.lsn, outs }, wake))
    }
}
