//! N-API binding of kurwa-core. Every call is synchronous: the store is in memory and in this process, so a call
//! takes microseconds and a promise would cost more than the work. Durable writes (counters, chains) wait for fsync.
#![deny(clippy::all)]

use std::collections::HashMap;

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

fn ids_of(ids: Vec<i64>) -> Result<Vec<u64>> {
    ids.into_iter().map(id_of).collect()
}

fn val(v: Either<String, i64>) -> k::Val {
    match v {
        Either::A(s) => k::Val::Str(s.into()),
        Either::B(i) => k::Val::Int(i),
    }
}

fn out_val(v: &k::Val) -> Either<String, i64> {
    match v {
        k::Val::Str(s) => Either::A(s.to_string()),
        k::Val::Int(i) => Either::B(*i),
    }
}

/// What `Store.backup` copied and checked.
#[napi(object)]
pub struct BackupOut {
    pub generation: f64,
    pub bytes: f64,
    pub files: Vec<String>,
    pub collections: f64,
    pub records: f64,
    pub chains: f64,
    pub chain_rows: f64,
}

#[napi(object)]
pub struct OpenOptions {
    /// "group" (default), "always" or "never"
    pub durability: Option<String>,
    pub group_ms: Option<u32>,
    pub compact_bytes: Option<i64>,
    /// When collections get a vector graph and its parameters (ADR 0020).
    pub vector_index: Option<VectorIndexIn>,
}

#[napi(object)]
pub struct VectorIndexIn {
    /// Vectors a collection needs for the binary pre-filter (default 5000; 0: never).
    pub prefilter_min: Option<u32>,
    /// Vectors a collection needs for a graph (default 0: never a graph).
    pub graph_min: Option<u32>,
    /// Neighbors a node (default 16; level 0 keeps twice as many).
    pub m: Option<u32>,
    pub ef_construction: Option<u32>,
    pub ef_search: Option<u32>,
    /// A filtered search scans its candidates instead of walking the graph when they are at most this many (default 4000).
    pub exact_max: Option<u32>,
    /// The graph answers only while its recall@10, measured on a sample of the searches, is at least this (default 0.95).
    pub min_recall: Option<f64>,
    /// One search in this many is a sample (default 256).
    pub sample_every: Option<u32>,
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
    /// Bodies on disk (a memory-mapped segment written at compaction), not in memory.
    pub cold_bodies: Option<bool>,
    /// `false`: no per-field index (`list` walks the records); the schema's indexes, unique keys and ids still work.
    pub field_index: Option<bool>,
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

/// The terms of a Russian and English text (each word stemmed by its script), for `terms` in `put` and `search`.
#[napi]
pub fn terms_ru_en(text: String) -> Vec<String> {
    k::text::terms_ru_en(&text)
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
        cold_bodies: s.cold_bodies.unwrap_or(false),
        no_field_index: s.field_index == Some(false),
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
        cold_bodies: s.cold_bodies.then_some(true),
        field_index: s.no_field_index.then_some(false),
    }
}

fn record_out(d: k::Doc) -> RecordOut {
    RecordOut {
        id: d.id as i64,
        body: String::from_utf8_lossy(&d.body).into_owned(),
        fields: d.fields.iter().map(|(n, v)| FieldIn { name: n.to_string(), value: out_val(v) }).collect(),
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
    /// Text and vector together: how many of each side's best are fused; 0: the complete lists.
    pub fusion_depth: Option<u32>,
    /// Score every vector even when the collection has a vector graph.
    pub exact: Option<bool>,
    /// Candidates kept by a graph search.
    pub ef: Option<u32>,
}

fn filters_in(f: Option<Vec<FilterIn>>) -> Vec<k::Filter> {
    f.unwrap_or_default()
        .into_iter()
        .map(|f| match f.any {
            Some(vals) => k::Filter::In(f.field, vals.into_iter().map(val).collect()),
            None => k::Filter::Range(f.field, f.gte.map(val), f.lt.map(val)),
        })
        .collect()
}

#[napi(object)]
pub struct PackScopeIn {
    pub node: Either<String, i64>,
    /// task | own | ancestor | dependency
    pub class: String,
}

#[napi(object)]
pub struct PackMustIn {
    pub coll: String,
    pub kind: Option<String>,
    pub filters: Option<Vec<FilterIn>>,
    pub limit: Option<u32>,
}

#[napi(object)]
pub struct PackSourceIn {
    pub coll: String,
    pub kind: Option<String>,
    pub text: Option<bool>,
    pub vector: Option<bool>,
    pub external: Option<Vec<i64>>,
    pub filters: Option<Vec<FilterIn>>,
    pub k: Option<u32>,
    pub share: Option<f64>,
}

/// ADR 0006: see core/src/pack.rs.
#[napi(object)]
pub struct PackIn {
    pub text: Option<String>,
    pub vector: Option<Vec<f64>>,
    pub budget: Option<u32>,
    pub scope: Option<Vec<PackScopeIn>>,
    pub node_field: Option<String>,
    pub must: Option<Vec<PackMustIn>>,
    pub sources: Option<Vec<PackSourceIn>>,
    /// task, own, ancestor, dependency
    pub class_weights: Option<Vec<f64>>,
    pub class_caps: Option<Vec<u32>>,
    pub dedupe_cos: Option<f64>,
    pub dedupe_bits: Option<u32>,
    pub mmr_lambda: Option<f64>,
    /// "" for none
    pub tokens_field: Option<String>,
    pub default_tokens: Option<u32>,
}

#[napi(object)]
pub struct PackItemOut {
    pub coll: String,
    pub id: i64,
    pub kind: String,
    pub node: String,
    pub class: String,
    pub why: String,
    pub score: f64,
    pub tokens: u32,
    pub version: i64,
}

#[napi(object)]
pub struct PackDupOut {
    pub coll: String,
    pub id: i64,
    pub dup_of_coll: String,
    pub dup_of: i64,
}

#[napi(object)]
pub struct PackOut {
    pub items: Vec<PackItemOut>,
    pub tokens: u32,
    pub budget: u32,
    pub dropped: u32,
    pub dups: Vec<PackDupOut>,
    pub over: bool,
    /// hex
    pub hash: String,
}

fn pack_in(q: PackIn) -> Result<k::PackQuery> {
    let d = k::PackQuery::default();
    let mut scope = Vec::new();
    for s in q.scope.unwrap_or_default() {
        let c = k::Class::parse(&s.class).ok_or_else(|| Error::new(Status::InvalidArg, format!("KURWA_INVALID: pack scope class {}: task, own, ancestor or dependency", s.class)))?;
        scope.push((val(s.node), c));
    }
    let four = |v: Option<Vec<f64>>, dflt: [f32; 4]| -> [f32; 4] {
        let mut o = dflt;
        for (i, x) in v.unwrap_or_default().into_iter().take(4).enumerate() {
            o[i] = x as f32;
        }
        o
    };
    let mut caps = [0usize; 4];
    for (i, x) in q.class_caps.unwrap_or_default().into_iter().take(4).enumerate() {
        caps[i] = x as usize;
    }
    Ok(k::PackQuery {
        text: q.text.unwrap_or_default(),
        vector: q.vector.map(|v| v.into_iter().map(|x| x as f32).collect()),
        scope,
        node_field: q.node_field.unwrap_or(d.node_field),
        must: q.must.unwrap_or_default().into_iter().map(|m| k::PackMust { kind: m.kind.unwrap_or_else(|| m.coll.clone()), coll: m.coll, filters: filters_in(m.filters), limit: m.limit.unwrap_or(0) as usize }).collect(),
        sources: q
            .sources
            .unwrap_or_default()
            .into_iter()
            .map(|s| k::PackSource {
                kind: s.kind.unwrap_or_else(|| s.coll.clone()),
                coll: s.coll,
                text: s.text.unwrap_or(false),
                vector: s.vector.unwrap_or(false),
                external: s.external.map(|v| v.into_iter().map(|x| x as u64).collect()),
                filters: filters_in(s.filters),
                k: s.k.unwrap_or(0) as usize,
                share: s.share.map(|x| x as f32),
            })
            .collect(),
        budget_tokens: q.budget.unwrap_or(d.budget_tokens),
        class_weights: four(q.class_weights, d.class_weights),
        class_caps: caps,
        dedupe_cos: q.dedupe_cos.map_or(d.dedupe_cos, |x| x as f32),
        dedupe_bits: q.dedupe_bits.unwrap_or(d.dedupe_bits),
        mmr_lambda: q.mmr_lambda.map_or(d.mmr_lambda, |x| x as f32),
        tokens_field: match q.tokens_field {
            Some(f) if f.is_empty() => None,
            Some(f) => Some(f),
            None => d.tokens_field,
        },
        default_tokens: q.default_tokens.unwrap_or(d.default_tokens),
    })
}

fn pack_out(p: k::Pack) -> PackOut {
    PackOut {
        items: p
            .items
            .into_iter()
            .map(|i| PackItemOut { coll: i.coll, id: i.id as i64, kind: i.kind, node: i.node, class: i.class.name().into(), why: i.why.name().into(), score: i.score as f64, tokens: i.tokens, version: i.version as i64 })
            .collect(),
        tokens: p.tokens,
        budget: p.budget,
        dropped: p.dropped,
        dups: p.dups.into_iter().map(|(c, i, dc, di)| PackDupOut { coll: c, id: i as i64, dup_of_coll: dc, dup_of: di as i64 }).collect(),
        over: p.over,
        hash: p.hash.iter().map(|b| format!("{b:02x}")).collect(),
    }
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

/// Rows packed for one crossing of N-API (`chainReadPacked`): every string field of every row in one text, `ends`
/// the end of each field in UTF-16 units (six a row: task, actor, kind, data, prev, hash), `nums` three a row (seq,
/// at, 1 when the row has a task). The wrapper slices the text back into row objects; one string and two typed
/// arrays cross instead of eight properties a row.
#[napi(object)]
pub struct ChainPacked {
    pub text: String,
    pub ends: Uint32Array,
    pub nums: Float64Array,
}

/// Bodies packed for one crossing of N-API (`getBodiesPacked`): all in one text, `ends` the end of each in UTF-16
/// units.
#[napi(object)]
pub struct BodiesPacked {
    pub text: String,
    pub ends: Uint32Array,
}

#[derive(Default)]
struct Packer {
    text: String,
    ends: Vec<u32>,
    pos: u32,
}

impl Packer {
    fn push(&mut self, b: &[u8]) {
        let s = String::from_utf8_lossy(b);
        self.text.push_str(&s);
        self.pos += if s.is_ascii() { s.len() as u32 } else { s.encode_utf16().count() as u32 };
        self.ends.push(self.pos);
    }
    fn done(self) -> BodiesPacked {
        BodiesPacked { text: self.text, ends: Uint32Array::new(self.ends) }
    }
}

/// Bodies that are JSON texts joined into JSON array texts (an empty body is `null`), in a buffer kept for the next
/// call on this thread (a page read allocates nothing on the Rust side once the buffer has grown). What made the
/// slowest pages (p99) slow, and how it is avoided (measured: `bench/dop/sessions.js`):
///
/// * A JavaScript string above ~128 kB is a large object of its own (fresh pages from the kernel, filled, unmapped
///   later): a page is cut into arrays of about `JSON_PART` bytes, at the end of a body.
/// * N-API decodes UTF-8 itself, and one character beyond ASCII made the whole page a two-byte string decoded from
///   UTF-8. Here every part is Latin-1 (one byte a character, copied into a one-byte string as it is): characters
///   above U+00FF, which valid JSON has only inside strings, are written as `\uXXXX` escapes, which `JSON.parse`
///   reads back to the same text. (Two-byte parts encoded here were slower: measured and dropped.)
struct JsonArray<'a> {
    buf: &'a mut Vec<u8>,
    /// Where each array but the last ends in `buf`.
    cuts: Vec<usize>,
    start: usize,
}

const JSON_PART: usize = 48 << 10;

impl JsonArray<'_> {
    fn push(&mut self, b: &[u8]) {
        if self.buf.len() > self.start && self.buf.len() - self.start >= JSON_PART {
            self.buf.push(b']');
            self.cuts.push(self.buf.len());
            self.start = self.buf.len();
        }
        self.buf.push(if self.buf.len() == self.start { b'[' } else { b',' });
        if b.is_empty() {
            self.buf.extend_from_slice(b"null");
        } else if b.is_ascii() {
            self.buf.extend_from_slice(b);
        } else {
            latin1_json(b, self.buf);
        }
    }
}

/// A JSON text as Latin-1 bytes: runs of ASCII copied as they are, characters up to U+00FF as one byte, the others
/// as `\uXXXX` (UTF-16 units), decoded here byte by byte (no `char` iteration: a page of Cyrillic output is mostly
/// two-byte sequences). Broken UTF-8 becomes U+FFFD, as a lossy conversion makes it.
fn latin1_json(b: &[u8], out: &mut Vec<u8>) {
    if std::str::from_utf8(b).is_err() {
        return latin1_json(String::from_utf8_lossy(b).as_bytes(), out);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let esc = |out: &mut Vec<u8>, u: u32| out.extend_from_slice(&[b'\\', b'u', HEX[(u >> 12) as usize & 15], HEX[(u >> 8) as usize & 15], HEX[(u >> 4) as usize & 15], HEX[u as usize & 15]]);
    out.reserve(b.len() * 3);
    let mut i = 0;
    while i < b.len() {
        let run = b[i..].iter().position(|&c| c >= 0x80).unwrap_or(b.len() - i);
        out.extend_from_slice(&b[i..i + run]);
        i += run;
        if i >= b.len() {
            break;
        }
        // valid UTF-8 (checked above): a lead byte and its continuation bytes
        let c0 = b[i] as u32;
        if c0 < 0xe0 {
            let cp = ((c0 & 0x1f) << 6) | (b[i + 1] as u32 & 0x3f);
            if cp <= 0xff {
                out.push(cp as u8);
            } else {
                esc(out, cp);
            }
            i += 2;
        } else if c0 < 0xf0 {
            esc(out, ((c0 & 0x0f) << 12) | ((b[i + 1] as u32 & 0x3f) << 6) | (b[i + 2] as u32 & 0x3f));
            i += 3;
        } else {
            let cp = ((c0 & 0x07) << 18) | ((b[i + 1] as u32 & 0x3f) << 12) | ((b[i + 2] as u32 & 0x3f) << 6) | (b[i + 3] as u32 & 0x3f);
            let v = cp - 0x10000;
            esc(out, 0xd800 | (v >> 10));
            esc(out, 0xdc00 | (v & 0x3ff));
            i += 4;
        }
    }
}

thread_local! {
    static JSON_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A buffer larger than this is not kept after the call.
const JSON_KEEP: usize = 4 << 20;

/// Fill JSON array texts with `fill` and make them JavaScript (one-byte) strings: an array of one or more texts,
/// each a JSON array (the wrapper parses each and joins them).
fn json_text(env: &Env, fill: impl FnOnce(&mut JsonArray) -> Result<()>) -> Result<Array> {
    JSON_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        let mut j = JsonArray { buf: &mut buf, cuts: Vec::new(), start: 0 };
        fill(&mut j)?;
        let JsonArray { cuts, start, .. } = j;
        if buf.len() == start {
            buf.push(b'[');
        }
        buf.push(b']');
        let mut out = env.create_array(cuts.len() as u32 + 1)?;
        let mut from = 0;
        for (i, end) in cuts.iter().copied().chain(std::iter::once(buf.len())).enumerate() {
            out.set(i as u32, env.create_string_latin1(&buf[from..end])?)?;
            from = end;
        }
        if buf.capacity() > JSON_KEEP {
            *buf = Vec::new();
        }
        Ok(out)
    })
}

/// A key of a key set as it is put: `exp` 0 is never; `val` a short text (a reason).
#[napi(object)]
pub struct SetItemIn {
    pub key: String,
    pub at: i64,
    pub exp: i64,
    pub val: Option<String>,
}

#[napi(object)]
pub struct SetEntryOut {
    pub at: i64,
    pub exp: i64,
    pub val: Option<String>,
}

/// `setFirst`: the index of the first key of the list that counts, with its entry.
#[napi(object)]
pub struct SetFirstOut {
    pub index: u32,
    pub at: i64,
    pub exp: i64,
    pub val: Option<String>,
}

/// `setScan`: the key hashes (32 hex digits each, one text), `at`/`exp` two numbers an entry, the texts.
#[napi(object)]
pub struct SetScanOut {
    pub hashes: String,
    pub nums: Float64Array,
    pub vals: Vec<Option<String>>,
}

#[napi(object)]
pub struct VerifyOut {
    pub ok: bool,
    pub rows: i64,
    pub broken_at: Option<i64>,
    pub reason: Option<String>,
    /// The first row verified (after the last checkpoint).
    pub from: i64,
    pub checkpoints: i64,
    /// Signed checkpoints whose key was not given.
    pub unchecked: i64,
}

/// `chainCheckpoint` options: `keyId` + `key` sign the checkpoint (HMAC-SHA256); `archive` keeps the rows in an
/// archive file next to the chain.
#[napi(object)]
pub struct CheckpointIn {
    pub key_id: Option<String>,
    pub key: Option<Buffer>,
    pub archive: Option<bool>,
}

#[napi(object)]
pub struct CheckpointOut {
    pub seq: i64,
    pub hash: String,
    pub at: i64,
    pub made: i64,
    pub rows: i64,
    pub prev: String,
    pub key_id: String,
    pub sig: String,
    pub id: String,
}

fn ckpt_out(c: k::chain::Checkpoint) -> CheckpointOut {
    CheckpointOut { seq: c.seq as i64, hash: k::chain::hex(&c.hash), at: c.at, made: c.made, rows: c.rows as i64, prev: k::chain::hex(&c.prev), key_id: c.key_id, sig: k::chain::hex(&c.sig), id: k::chain::hex(&c.id) }
}

fn verify_out(v: k::chain::Verify) -> VerifyOut {
    VerifyOut { ok: v.ok, rows: v.rows as i64, broken_at: v.broken_at.map(|x| x as i64), reason: v.reason, from: v.from as i64, checkpoints: v.checkpoints as i64, unchecked: v.unchecked as i64 }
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
    /// Bytes of the body segment (bodies of `coldBodies` collections on disk).
    pub cold_bytes: i64,
    /// Bytes of bodies of `coldBodies` collections written since the last compaction (in memory).
    pub cold_ram_bytes: i64,
    /// Entries of all key sets.
    pub set_keys: i64,
    /// Collections with a vector graph, and the vectors in their graphs.
    pub vector_graphs: u32,
    pub graph_nodes: u32,
    /// Bytes of all vectors and their graphs.
    pub vector_bytes: i64,
    /// Bytes of the finer half of the vectors, in a mapped file (on disk, not in memory).
    pub vector_exact_bytes: i64,
    /// Collections whose graph answers now, and the lowest measured graph recall@10 (1 before any measurement).
    pub graphs_used: u32,
    pub graph_recall: f64,
    /// Collections whose graph was dropped for a measured recall below the line.
    pub graphs_parked: u32,
    /// Collections with the binary pre-filter on, and its lowest measured recall@10 (1 before any measurement).
    pub prefilters: u32,
    pub prefilter_recall: f64,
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
            fields: r.fields.unwrap_or_default().into_iter().map(|f| (f.name.into(), val(f.value))).collect(),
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
    /// Open a store directory for reading only, while another process may have it open for writing: no lock is
    /// taken and no file is changed; it is a picture of a state the writer really had (core `Store::open_read_only`).
    /// Every write call fails.
    #[napi(factory)]
    pub fn open_read_only(dir: String) -> Result<Store> {
        let (s, _) = k::Store::open_read_only(dir, k::readonly::ReadOptions::default()).map_err(err)?;
        Ok(Store { s })
    }

    /// A verified copy of the store in `dir` in the new or empty directory `into`, also while another process writes
    /// it (core `Store::backup`). Blocks until the copy is checked.
    #[napi]
    pub fn backup(dir: String, into: String) -> Result<BackupOut> {
        let r = k::Store::backup(dir, into).map_err(err)?;
        Ok(BackupOut {
            generation: r.generation as f64,
            bytes: r.files.iter().map(|f| f.1).sum::<u64>() as f64,
            files: r.files.into_iter().map(|f| f.0).collect(),
            collections: r.collections as f64,
            records: r.records as f64,
            chains: r.chains as f64,
            chain_rows: r.chain_rows as f64,
        })
    }

    /// Whether a process has the store in `dir` open for writing now.
    #[napi]
    pub fn is_locked(dir: String) -> Result<bool> {
        k::Store::is_locked(dir).map_err(err)
    }

    #[napi(factory)]
    pub fn open(dir: String, options: Option<OpenOptions>) -> Result<Store> {
        let mut o = k::Options::default();
        let mut vi = None;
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
            vi = x.vector_index;
        }
        let s = k::Store::open(dir, o).map_err(err)?;
        if let Some(v) = vi {
            let d = k::vector::IndexOptions::default();
            let o = k::vector::IndexOptions {
                prefilter_min: v.prefilter_min.map_or(d.prefilter_min, |x| x as usize),
                graph_min: v.graph_min.map_or(d.graph_min, |x| x as usize),
                params: k::hnsw::Params {
                    m: v.m.map_or(d.params.m, |x| x as usize),
                    ef_construction: v.ef_construction.map_or(d.params.ef_construction, |x| x as usize),
                    ef_search: v.ef_search.map_or(d.params.ef_search, |x| x as usize),
                },
                exact_max: v.exact_max.map_or(d.exact_max, |x| x as usize),
                min_recall: v.min_recall.map_or(d.min_recall, |x| x as f32),
                sample_every: v.sample_every.unwrap_or(d.sample_every),
            };
            s.set_vector_index(o).map_err(err)?;
        }
        Ok(Store { s })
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

    /// Bodies of many records at once (missing ids are skipped), each made a JavaScript string (kept for comparison;
    /// the wrapper's `getBodies` uses `getBodiesPacked`).
    #[napi]
    pub fn get_bodies(&self, coll: String, ids: Vec<i64>) -> Result<Vec<String>> {
        let ids = ids_of(ids)?;
        let mut out = Vec::with_capacity(ids.len());
        self.s.bodies_each(&coll, &ids, |_, b| out.push(String::from_utf8_lossy(b).into_owned()));
        Ok(out)
    }

    /// Bodies of many records in one text with the end of each (UTF-16 units): one string crosses N-API, the wrapper
    /// slices it. Read borrowed from the store (no copy of each record), under one lock.
    #[napi]
    pub fn get_bodies_packed(&self, coll: String, ids: Vec<i64>) -> Result<BodiesPacked> {
        let ids = ids_of(ids)?;
        let mut p = Packer::default();
        self.s.bodies_each(&coll, &ids, |_, b| p.push(b));
        Ok(p.done())
    }

    /// Bodies (JSON) of many records as the text of one JSON array, for one `JSON.parse` (missing ids are skipped).
    #[napi]
    pub fn get_json(&self, env: Env, coll: String, ids: Vec<i64>) -> Result<Array> {
        let ids = ids_of(ids)?;
        json_text(&env, |j| {
            self.s.bodies_each(&coll, &ids, |_, b| j.push(b));
            Ok(())
        })
    }

    /// The bodies (JSON) of the records a composite index read finds, in its order, as one JSON array text.
    #[napi]
    pub fn list_index_json(&self, env: Env, coll: String, q: ListIndexIn) -> Result<Array> {
        let prefix: Vec<k::Val> = q.prefix.unwrap_or_default().into_iter().map(val).collect();
        json_text(&env, |j| {
            self.s
                .list_index_bodies(&coll, &q.index, &prefix, q.gte.map(val), q.lte.map(val), q.limit.unwrap_or(1000) as usize, q.desc.unwrap_or(false), |_, b| j.push(b))
                .map(|_| ())
                .map_err(err)
        })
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

    /// The context pack (ADR 0006).
    #[napi]
    pub fn pack(&self, q: PackIn) -> Result<PackOut> {
        let q = pack_in(q)?;
        Ok(pack_out(self.s.pack(&q).map_err(err)?))
    }

    /// The records whose words are closest to a text (ADR 0022).
    #[napi]
    pub fn alike(&self, coll: String, text: String, filters: Option<Vec<FilterIn>>, k: u32, min: f64) -> Vec<HitOut> {
        self.s
            .alike(&coll, &text, &filters_in(filters), k as usize, min as f32)
            .into_iter()
            .map(|(id, score)| HitOut { id: id as i64, score: score as f64, bm25: None, cos: None })
            .collect()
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
            fusion_depth: q.fusion_depth.map(|x| x as usize),
            exact: q.exact.unwrap_or(false),
            ef: q.ef.map(|x| x as usize),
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

    /// Load a static embedding model from a directory (vocab.txt or tokenizer.json, + model.safetensors). Returns its dimension.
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
    pub fn chain_read_packed(&self, stream: String, from_seq: i64, limit: u32) -> Result<ChainPacked> {
        let mut text = String::new();
        let mut ends: Vec<u32> = Vec::new();
        let mut nums: Vec<f64> = Vec::new();
        let mut pos: u32 = 0;
        let mut push = |text: &mut String, ends: &mut Vec<u32>, s: &str| {
            text.push_str(s);
            pos += if s.is_ascii() { s.len() as u32 } else { s.encode_utf16().count() as u32 };
            ends.push(pos);
        };
        self.s
            .chain_read_each(&stream, from_seq.max(1) as u64, limit as usize, |r| {
                if text.is_empty() {
                    let n = limit.min(4096) as usize;
                    text.reserve(n * (128 + 24 + r.actor.len() + r.kind.len() + r.data.len() + r.task.map_or(0, str::len)));
                    ends.reserve(n * 6);
                    nums.reserve(n * 3);
                }
                push(&mut text, &mut ends, r.task.unwrap_or(""));
                push(&mut text, &mut ends, r.actor);
                push(&mut text, &mut ends, r.kind);
                push(&mut text, &mut ends, r.data);
                push(&mut text, &mut ends, &k::chain::hex(r.prev));
                push(&mut text, &mut ends, &k::chain::hex(r.hash));
                nums.push(r.seq as f64);
                nums.push(r.at as f64);
                nums.push(if r.task.is_some() { 1.0 } else { 0.0 });
                Ok(())
            })
            .map_err(err)?;
        Ok(ChainPacked { text, ends: Uint32Array::new(ends), nums: Float64Array::new(nums) })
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

    /// Verify a chain; `keys`: key id → key, to check the signatures of its checkpoints too.
    #[napi]
    pub fn chain_verify(&self, stream: String, keys: Option<HashMap<String, Buffer>>) -> Result<VerifyOut> {
        let keys: HashMap<String, Vec<u8>> = keys.unwrap_or_default().into_iter().map(|(k, v)| (k, v.to_vec())).collect();
        let v = self.s.chain_verify_with(&stream, &|id| keys.get(id).cloned()).map_err(err)?;
        Ok(verify_out(v))
    }

    /// Put `key` unless it is there and counts at `now`: true when it was put (durable before it returns).
    #[napi]
    pub fn set_mark(&self, set: String, key: String, at: i64, exp: i64, now: i64) -> Result<bool> {
        self.s.set_mark(&set, key.as_bytes(), at, exp, now).map_err(err)
    }

    /// Put keys as given, in one write (group commit).
    #[napi]
    pub fn set_put(&self, set: String, items: Vec<SetItemIn>) -> Result<()> {
        let v: Vec<(&[u8], i64, i64, Option<&str>)> = items.iter().map(|i| (i.key.as_bytes(), i.at, i.exp, i.val.as_deref())).collect();
        self.s.set_put(&set, &v).map_err(err)
    }

    /// The entry of a key (one that expired too: compare `exp`).
    #[napi]
    pub fn set_get(&self, set: String, key: String) -> Option<SetEntryOut> {
        self.s.set_get(&set, key.as_bytes()).map(|e| SetEntryOut { at: e.at, exp: e.exp, val: e.val.map(String::from) })
    }

    /// The first of `keys` in the set that counts at `now`.
    #[napi]
    pub fn set_first(&self, set: String, keys: Vec<String>, now: i64) -> Option<SetFirstOut> {
        let ks: Vec<&[u8]> = keys.iter().map(|k| k.as_bytes()).collect();
        self.s.set_first(&set, &ks, now).map(|(i, e)| SetFirstOut { index: i as u32, at: e.at, exp: e.exp, val: e.val.map(String::from) })
    }

    #[napi]
    pub fn set_del(&self, set: String, keys: Vec<String>) -> Result<u32> {
        let ks: Vec<&[u8]> = keys.iter().map(|k| k.as_bytes()).collect();
        self.s.set_del(&set, &ks).map(|n| n as u32).map_err(err)
    }

    #[napi]
    pub fn set_drop(&self, set: String) -> Result<()> {
        self.s.set_drop(&set).map_err(err)
    }

    #[napi]
    pub fn set_count(&self, set: String) -> u32 {
        self.s.set_len(&set) as u32
    }

    #[napi]
    pub fn set_scan(&self, set: String) -> SetScanOut {
        let mut hashes = String::new();
        let mut nums = Vec::new();
        let mut vals = Vec::new();
        self.s.set_scan(&set, |h, e| {
            hashes.push_str(&format!("{h:032x}"));
            nums.push(e.at as f64);
            nums.push(e.exp as f64);
            vals.push(e.val.as_deref().map(str::to_string));
        });
        SetScanOut { hashes, nums: Float64Array::new(nums), vals }
    }

    /// Bytes the key sets take in memory.
    #[napi]
    pub fn set_memory(&self) -> i64 {
        self.s.set_memory() as i64
    }

    /// Retention: close rows up to `upto` with a checkpoint and remove them from the chain file.
    #[napi]
    pub fn chain_checkpoint(&self, stream: String, upto: i64, o: Option<CheckpointIn>) -> Result<CheckpointOut> {
        let o = o.unwrap_or(CheckpointIn { key_id: None, key: None, archive: None });
        let key = match (&o.key_id, &o.key) {
            (Some(id), Some(k)) => Some((id.as_str(), k.as_ref())),
            (None, None) => None,
            _ => return Err(invalid("a signed checkpoint needs both keyId and key")),
        };
        self.s.chain_checkpoint(&stream, upto.max(0) as u64, key, o.archive.unwrap_or(false)).map(ckpt_out).map_err(err)
    }

    #[napi]
    pub fn chain_checkpoints(&self, stream: String) -> Result<Vec<CheckpointOut>> {
        Ok(self.s.chain_checkpoints(&stream).map_err(err)?.into_iter().map(ckpt_out).collect())
    }

    /// The first row the chain still holds (1 until a checkpoint).
    #[napi]
    pub fn chain_first(&self, stream: String) -> Result<i64> {
        self.s.chain_first(&stream).map(|x| x as i64).map_err(err)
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
            cold_bytes: s.cold_bytes as i64,
            cold_ram_bytes: s.cold_ram_bytes as i64,
            set_keys: s.set_keys as i64,
            vector_graphs: s.vector_graphs as u32,
            graph_nodes: s.graph_nodes as u32,
            vector_bytes: s.vector_bytes as i64,
            vector_exact_bytes: s.vector_exact_bytes as i64,
            graphs_used: s.graphs_used as u32,
            graph_recall: s.graph_recall as f64,
            graphs_parked: s.graphs_parked as u32,
            prefilters: s.prefilters as u32,
            prefilter_recall: s.prefilter_recall as f64,
        }
    }

    #[napi]
    pub fn close(&mut self) -> Result<()> {
        self.s.close().map_err(err)
    }
}
