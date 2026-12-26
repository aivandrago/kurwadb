//! Collection schemas (ADR 0017 §3): a versioned record per collection with its constraints.
//!
//! * **Unique keys**: a tuple of indexed fields that at most one live record of the collection may have. A record
//!   without one of the fields is not in the key (as SQL's NULL); a key field with more than one value is an error.
//!   `unless` makes the key partial: a record with that value of that field is left out
//!   (SQLite's `UNIQUE … WHERE field != value`). Checked inside every write — `txn`, `put_many` — against the state as
//!   the earlier operations of the same write left it, so two writers can never both insert the same key.
//! * A schema is set with `Store::schema_set` or a `TxnOp::Schema` (durable, logged like any write). Setting it checks
//!   the records already there; a duplicate refuses the schema. Dropping a collection's records keeps its schema.
//!
//! The indexes of a schema are not stored: they are built from the records when a store opens.

use std::collections::{BTreeSet, HashMap};

use crate::enc::{R, W};
use crate::{get_val, put_val, Doc, Error, Name, Val};

#[derive(Clone, Debug, PartialEq)]
pub struct Unique {
    pub name: String,
    pub fields: Vec<String>,
    /// A record with this value of this field is not in the key.
    pub unless: Option<(String, Val)>,
}

/// An ordered index on several fields, e.g. (workspace, status, updated): equality on the first ones and a range on
/// the next one, ascending or descending, in one ordered walk. A record without one of the fields is not in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub name: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Schema {
    /// The caller's version of the schema (migrations compare it); the store only keeps it.
    pub version: u32,
    pub unique: Vec<Unique>,
    pub indexes: Vec<Index>,
    /// A put without its own expiry expires this many ms after it is written (retention); 0: never.
    pub ttl_ms: i64,
    /// Every record body is a sealed value (`sealed::open`), with no text and no vector: a put of anything else is
    /// refused.
    pub sealed: bool,
    /// A ring: keep only the newest `keep` records (highest ids) of each group, trimmed in the same write.
    pub keep_last: Option<Ring>,
    /// Record bodies on disk, not in memory (ADR 0017 §5.1 need 1): at each compaction the bodies go to a
    /// memory-mapped segment file (`bodies-<generation>.seg`), memory keeps their place; bodies written since stay
    /// in memory until the next compaction. Fields, text and vectors stay in memory as before.
    pub cold_bodies: bool,
    /// No per-field index (the one `Store::list` reads): a collection read only through its schema's ordered indexes,
    /// unique keys and ids does not need it, and it costs an entry per field of every record. `list` on such a
    /// collection walks its records instead (same answer, slower).
    pub no_field_index: bool,
}

/// Groups by the values of `by` (none: the whole collection is one group). A record without one of the fields is
/// in no group and is never trimmed.
#[derive(Clone, Debug, PartialEq)]
pub struct Ring {
    pub by: Vec<String>,
    pub keep: u64,
}

const T_END: u8 = 0;
const T_UNIQUE: u8 = 1;
const T_TTL: u8 = 2;
const T_INDEX: u8 = 3;
const T_SEALED: u8 = 4;
const T_RING: u8 = 5;
const T_COLD: u8 = 6;
const T_NO_FIELD_INDEX: u8 = 7;

pub(crate) fn encode(s: &Schema, w: &mut W) {
    w.uv(s.version as u64);
    for u in &s.unique {
        w.u8(T_UNIQUE).str(&u.name).uv(u.fields.len() as u64);
        for f in &u.fields {
            w.str(f);
        }
        match &u.unless {
            None => {
                w.u8(0);
            }
            Some((f, v)) => {
                w.u8(1).str(f);
                put_val(w, v);
            }
        }
    }
    if s.ttl_ms != 0 {
        w.u8(T_TTL).i64(s.ttl_ms);
    }
    if s.sealed {
        w.u8(T_SEALED);
    }
    if s.cold_bodies {
        w.u8(T_COLD);
    }
    if s.no_field_index {
        w.u8(T_NO_FIELD_INDEX);
    }
    if let Some(r) = &s.keep_last {
        w.u8(T_RING).uv(r.keep).uv(r.by.len() as u64);
        for f in &r.by {
            w.str(f);
        }
    }
    for x in &s.indexes {
        w.u8(T_INDEX).str(&x.name).uv(x.fields.len() as u64);
        for f in &x.fields {
            w.str(f);
        }
    }
    w.u8(T_END);
}

pub(crate) fn decode(r: &mut R) -> Result<Schema, Error> {
    let mut s = Schema { version: r.uv()? as u32, ..Default::default() };
    loop {
        match r.u8()? {
            T_END => return Ok(s),
            T_UNIQUE => {
                let name = r.str()?;
                let n = r.uv()? as usize;
                let mut fields = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    fields.push(r.str()?);
                }
                let unless = match r.u8()? {
                    0 => None,
                    1 => Some((r.str()?, get_val(r)?)),
                    _ => return Err(Error::Corrupt("bad schema option tag".into())),
                };
                s.unique.push(Unique { name, fields, unless });
            }
            T_TTL => s.ttl_ms = r.i64()?,
            T_SEALED => s.sealed = true,
            T_COLD => s.cold_bodies = true,
            T_NO_FIELD_INDEX => s.no_field_index = true,
            T_RING => {
                let keep = r.uv()?;
                let n = r.uv()? as usize;
                let mut by = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    by.push(r.str()?);
                }
                s.keep_last = Some(Ring { by, keep });
            }
            T_INDEX => {
                let name = r.str()?;
                let n = r.uv()? as usize;
                let mut fields = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    fields.push(r.str()?);
                }
                s.indexes.push(Index { name, fields });
            }
            t => return Err(Error::Corrupt(format!("schema part {t} is newer than this build reads"))),
        }
    }
}

pub(crate) fn validate(s: &Schema) -> Result<(), Error> {
    if s.sealed && s.cold_bodies {
        return Err(Error::Invalid("a sealed collection keeps its bodies in memory (cold_bodies is not for sealed values)".into()));
    }
    if let Some(r) = &s.keep_last {
        if r.keep == 0 || r.by.iter().any(|f| f.is_empty()) {
            return Err(Error::Invalid("a ring keeps 1 or more records a group".into()));
        }
    }
    if s.ttl_ms < 0 {
        return Err(Error::Invalid("ttl_ms is 0 (never) or more".into()));
    }
    for (i, x) in s.indexes.iter().enumerate() {
        if x.name.is_empty() || x.fields.is_empty() || x.fields.iter().any(|f| f.is_empty()) {
            return Err(Error::Invalid("an index needs a name and one or more fields".into()));
        }
        if s.indexes[..i].iter().any(|y| y.name == x.name) {
            return Err(Error::Invalid(format!("two indexes named \"{}\"", x.name)));
        }
    }
    for (i, u) in s.unique.iter().enumerate() {
        if u.name.is_empty() || u.fields.is_empty() || u.fields.iter().any(|f| f.is_empty()) {
            return Err(Error::Invalid("a unique key needs a name and one or more fields".into()));
        }
        if s.unique[..i].iter().any(|x| x.name == u.name) {
            return Err(Error::Invalid(format!("two unique keys named \"{}\"", u.name)));
        }
    }
    Ok(())
}

/// The key of a record under a unique key: None when a field is missing or the record is left out by `unless`.
pub(crate) fn key_of(fields: &[(Name, Val)], u: &Unique) -> Result<Option<Vec<Val>>, Error> {
    if let Some((f, v)) = &u.unless {
        if fields.iter().any(|(n, x)| **n == **f && x == v) {
            return Ok(None);
        }
    }
    tuple_of(fields, &u.fields, "unique key", &u.name)
}

/// The values of `names` in a record, one each: None when one is missing; several values of one is an error.
pub(crate) fn tuple_of(fields: &[(Name, Val)], names: &[String], what: &str, name: &str) -> Result<Option<Vec<Val>>, Error> {
    let mut key = Vec::with_capacity(names.len());
    for f in names {
        let mut it = fields.iter().filter(|(n, _)| **n == **f);
        let Some((_, v)) = it.next() else { return Ok(None) };
        if it.next().is_some() {
            return Err(Error::Invalid(format!("field \"{f}\" of {what} \"{name}\" has more than one value")));
        }
        key.push(v.clone());
    }
    Ok(Some(key))
}

/// The entries of a record in an index.
pub(crate) fn index_key(fields: &[(Name, Val)], x: &Index) -> Option<Vec<Val>> {
    tuple_of(fields, &x.fields, "index", &x.name).ok().flatten()
}

/// The group of a record in a ring.
pub(crate) fn ring_key(fields: &[(Name, Val)], r: &Ring) -> Option<Vec<Val>> {
    tuple_of(fields, &r.by, "ring", "keep_last").ok().flatten()
}

pub(crate) fn build_ring(s: &Schema, docs: &HashMap<u64, Doc>) -> BTreeSet<(Vec<Val>, u64)> {
    match &s.keep_last {
        None => BTreeSet::new(),
        Some(r) => docs.values().filter_map(|d| ring_key(&d.fields, r).map(|k| (k, d.id))).collect(),
    }
}

/// The composite indexes of a collection's records.
pub(crate) fn build_indexes(s: &Schema, docs: &HashMap<u64, Doc>) -> Vec<BTreeSet<(Vec<Val>, u64)>> {
    s.indexes.iter().map(|x| docs.values().filter_map(|d| index_key(&d.fields, x).map(|k| (k, d.id))).collect()).collect()
}

/// The smallest value above `v` (a bound for "everything up to v, whatever follows").
pub(crate) fn succ(v: &Val) -> Val {
    match v {
        Val::Int(i) if *i < i64::MAX => Val::Int(i + 1),
        Val::Int(_) => Val::Str("".into()),
        Val::Str(s) => Val::Str(format!("{s}\u{0}").into()),
    }
}

/// Which of two records holds a key in a rebuilt index: one that never expires, else the one that expires last (a
/// live record always beats an expired one).
fn keeps(new: &Doc, old: &Doc) -> bool {
    match (new.expires_at, old.expires_at) {
        (0, _) => true,
        (_, 0) => false,
        (a, b) => a > b,
    }
}

/// The unique indexes of a collection's records. A record whose key field has several values is left out (it was
/// written before the schema; setting the schema refuses it, so this only happens with damaged input).
pub(crate) fn build_unique(s: &Schema, docs: &HashMap<u64, Doc>) -> Vec<HashMap<Vec<Val>, u64>> {
    s.unique
        .iter()
        .map(|u| {
            let mut m: HashMap<Vec<Val>, u64> = HashMap::new();
            for d in docs.values() {
                if let Ok(Some(k)) = key_of(&d.fields, u) {
                    match m.get(&k) {
                        Some(h) if !keeps(d, &docs[h]) => {}
                        _ => {
                            m.insert(k, d.id);
                        }
                    }
                }
            }
            m
        })
        .collect()
}
