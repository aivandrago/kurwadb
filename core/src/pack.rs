//! Context pack (ADR 0006): one call from a question to the items to put in a prompt, in order, within a token
//! budget — must-haves first, then candidates from several sources fused by rank (reciprocal rank fusion with a
//! weight per scope class), near-duplicates dropped, the rest ordered for diversity (MMR) and packed greedily.
//!
//! Not here yet (ADR 0006 §2.2): scopes as a traversal (ADR 0011: the caller gives the nodes and their classes),
//! feedback weights and `shown` accounting (ADR 0014), `as_of` (ADR 0010). A pack is a read: nothing is written.

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::{now_ms, Compiled, Error, Filter, Query, Store, Val};

/// Where an item's node sits relative to the task (ADR 0006 §2.1 step 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Class {
    Task = 0,
    Own = 1,
    Ancestor = 2,
    Dependency = 3,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Task => "task",
            Class::Own => "own",
            Class::Ancestor => "ancestor",
            Class::Dependency => "dependency",
        }
    }
    pub fn parse(s: &str) -> Option<Class> {
        Some(match s {
            "task" => Class::Task,
            "own" => Class::Own,
            "ancestor" => Class::Ancestor,
            "dependency" => Class::Dependency,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct PackSource {
    /// e.g. "rec.facts", "rec.chunks"
    pub coll: String,
    /// The label of its items ("fact", "chunk").
    pub kind: String,
    /// Rank by the collection's BM25 index.
    pub text: bool,
    /// Rank by its vectors (the query's vector, or the store's model on the query text).
    pub vector: bool,
    /// A ranking computed by the caller (ids in rank order), e.g. full-text ranks from another database.
    pub external: Option<Vec<u64>>,
    pub filters: Vec<Filter>,
    /// Candidates from each of its rankings (0: 30).
    pub k: usize,
    /// At most this share of the budget for its items.
    pub share: Option<f32>,
}

#[derive(Clone, Debug, Default)]
pub struct PackMust {
    pub coll: String,
    pub kind: String,
    /// The records matching these are included first, in id order.
    pub filters: Vec<Filter>,
    /// At most this many (0: all).
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct PackQuery {
    pub text: String,
    /// The query's vector; none: made by the store's model when it has one and a source asks for vectors.
    pub vector: Option<Vec<f32>>,
    /// The nodes in scope with their class. Empty: no scope (every record, class `own`).
    pub scope: Vec<(Val, Class)>,
    /// The field holding a record's node ("node").
    pub node_field: String,
    pub must: Vec<PackMust>,
    pub sources: Vec<PackSource>,
    pub budget_tokens: u32,
    /// RRF weight per class: task, own, ancestor, dependency.
    pub class_weights: [f32; 4],
    /// At most this many items per class besides the must-haves (0: no cap).
    pub class_caps: [usize; 4],
    /// Cosine at and above which an item is a duplicate of one already chosen.
    pub dedupe_cos: f32,
    /// SimHash distance at and below which an item without a vector is a duplicate.
    pub dedupe_bits: u32,
    pub mmr_lambda: f32,
    /// An integer field with the item's token count; else its text's characters / 4, else `default_tokens`.
    pub tokens_field: Option<String>,
    pub default_tokens: u32,
}

impl Default for PackQuery {
    fn default() -> Self {
        PackQuery {
            text: String::new(),
            vector: None,
            scope: Vec::new(),
            node_field: "node".into(),
            must: Vec::new(),
            sources: Vec::new(),
            budget_tokens: 2000,
            class_weights: [1.0, 1.0, 0.8, 0.6],
            class_caps: [0; 4],
            dedupe_cos: 0.92,
            dedupe_bits: 3,
            mmr_lambda: 0.7,
            tokens_field: Some("tokens".into()),
            default_tokens: 50,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Must,
    Text,
    Vector,
    External,
    /// Found by more than one ranking.
    Fused,
}

impl Why {
    pub fn name(self) -> &'static str {
        match self {
            Why::Must => "must",
            Why::Text => "text",
            Why::Vector => "vector",
            Why::External => "external",
            Why::Fused => "fused",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PackItem {
    pub coll: String,
    pub id: u64,
    pub kind: String,
    /// The record's node ("" when it has none).
    pub node: String,
    pub class: Class,
    pub why: Why,
    /// The fused score (0 for must-haves).
    pub score: f32,
    pub tokens: u32,
    /// The record's version (write sequence of its last put).
    pub version: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pack {
    pub items: Vec<PackItem>,
    pub tokens: u32,
    pub budget: u32,
    /// Candidates that did not fit (budget, share or class cap).
    pub dropped: u32,
    /// (collection, dropped id, collection, the id it duplicates)
    pub dups: Vec<(String, u64, String, u64)>,
    /// The must-haves alone exceed the budget.
    pub over: bool,
    /// SHA-256 over (collection, id, version) of the items in order: equal packs gave the same context.
    pub hash: [u8; 32],
}

struct Cand {
    src: usize,
    coll: String,
    id: u64,
    kind: String,
    node: String,
    class: Class,
    rrf: f32,
    lists: u32,
    why: Why,
    tokens: u32,
    version: u64,
    vec: Option<Vec<f32>>,
    sim: Option<u64>,
    /// The highest cosine to a chosen item (kept up to date as items are chosen).
    msim: f32,
}

fn norm(v: &[f32]) -> Option<Vec<f32>> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    (n > 0.0).then(|| v.iter().map(|x| x / n).collect())
}

fn cos(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// A 64-bit SimHash of the lower-cased word 3-shingles of `text` (words when shorter).
pub fn simhash(text: &str) -> Option<u64> {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    if words.is_empty() {
        return None;
    }
    let mut acc = [0i32; 64];
    let n = if words.len() >= 3 { 3 } else { 1 };
    for w in words.windows(n) {
        // FNV-1a, then a 64-bit finalizer (splitmix64): cheap and well spread
        let mut x: u64 = 0xcbf2_9ce4_8422_2325;
        for (j, word) in w.iter().enumerate() {
            if j > 0 {
                x = (x ^ b' ' as u64).wrapping_mul(0x100_0000_01b3);
            }
            for b in word.bytes() {
                x = (x ^ b as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        for (b, a) in acc.iter_mut().enumerate() {
            *a += if x >> b & 1 == 1 { 1 } else { -1 };
        }
    }
    Some(acc.iter().enumerate().fold(0u64, |s, (b, a)| if *a > 0 { s | 1 << b } else { s }))
}

fn val_str(v: &Val) -> String {
    match v {
        Val::Int(i) => i.to_string(),
        Val::Str(s) => s.to_string(),
    }
}

impl Store {
    /// The context pack of ADR 0006 (see the module).
    pub fn pack(&self, q: &PackQuery) -> Result<Pack, Error> {
        if !(0.0..=1.0).contains(&q.mmr_lambda) {
            return Err(Error::Invalid("pack: mmr_lambda in [0, 1]".into()));
        }
        let scope: HashMap<&Val, Class> = q.scope.iter().map(|(v, c)| (v, *c)).collect();
        let scope_vals: Vec<Val> = q.scope.iter().map(|(v, _)| v.clone()).collect();
        let class_of = |node: Option<&Val>| -> Option<Class> {
            if scope.is_empty() {
                return Some(Class::Own);
            }
            node.and_then(|n| scope.get(n).copied())
        };
        // the query's vector once for every source
        let wants_vec = q.sources.iter().any(|s| s.vector);
        let qv = match (&q.vector, wants_vec) {
            (Some(v), _) => Some(v.clone()),
            (None, true) if self.has_embedder() && !q.text.trim().is_empty() => Some(self.embed(&q.text)?),
            _ => None,
        };

        // rankings, outside the store's lock (each search takes it)
        let mut lists: Vec<(usize, Why, Vec<u64>)> = Vec::new();
        for (si, s) in q.sources.iter().enumerate() {
            let k = if s.k == 0 { 30 } else { s.k };
            let mut filters = s.filters.clone();
            if !scope_vals.is_empty() {
                filters.push(Filter::In(q.node_field.clone(), scope_vals.clone()));
            }
            if s.text && !q.text.trim().is_empty() {
                let hits = self.search(&s.coll, &Query { text: Some(q.text.clone()), filters: filters.clone(), k, ..Default::default() })?;
                lists.push((si, Why::Text, hits.into_iter().map(|h| h.id).collect()));
            }
            if s.vector {
                if let Some(v) = &qv {
                    let hits = self.search(&s.coll, &Query { vector: Some(v.clone()), filters: filters.clone(), k, ..Default::default() })?;
                    lists.push((si, Why::Vector, hits.into_iter().map(|h| h.id).collect()));
                }
            }
            if let Some(ext) = &s.external {
                lists.push((si, Why::External, ext.clone()));
            }
        }

        let g = self.lock();
        let now = now_ms();
        let tokens_of = |coll: &str, d: &crate::Doc| -> u32 {
            if let Some(f) = &q.tokens_field {
                if let Some((_, Val::Int(t))) = d.fields.iter().find(|(n, _)| &**n == f.as_str()) {
                    return (*t).clamp(0, u32::MAX as i64) as u32;
                }
            }
            let chars: usize = d.text.iter().map(|(_, t)| t.chars().count()).sum();
            let _ = coll;
            if chars > 0 {
                chars.div_ceil(4) as u32
            } else {
                q.default_tokens
            }
        };
        let node_of = |d: &crate::Doc| d.fields.iter().find(|(n, _)| &**n == q.node_field.as_str()).map(|(_, v)| v.clone());
        let text_of = |d: &crate::Doc| d.text.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(" ");

        // must-haves, in the order given, then by id
        let mut items: Vec<PackItem> = Vec::new();
        let mut chosen: Vec<(Option<Vec<f32>>, Option<u64>, String, u64)> = Vec::new();
        let mut seen: HashSet<(String, u64)> = HashSet::new();
        let mut used: u64 = 0;
        for m in &q.must {
            let Some(c) = g.coll(&m.coll) else { continue };
            let cf = Compiled::new(&m.filters);
            let mut ids: Vec<u64> = c.docs.iter().filter(|(id, d)| c.alive(**id, now) && cf.matches(d)).map(|(id, _)| *id).collect();
            ids.sort_unstable();
            if m.limit > 0 {
                ids.truncate(m.limit);
            }
            for id in ids {
                if !seen.insert((m.coll.clone(), id)) {
                    continue;
                }
                let d = &c.docs[&id];
                let node = node_of(d);
                let t = tokens_of(&m.coll, d);
                used += t as u64;
                chosen.push((c.vec.get(id).and_then(|v| norm(&v)), simhash(&text_of(d)), m.coll.clone(), id));
                items.push(PackItem { coll: m.coll.clone(), id, kind: m.kind.clone(), node: node.as_ref().map(val_str).unwrap_or_default(), class: class_of(node.as_ref()).unwrap_or(Class::Task), why: Why::Must, score: 0.0, tokens: t, version: d.version });
            }
        }
        let over = used > q.budget_tokens as u64;

        // fusion: score = w_class · Σ 1 / (60 + rank) over the rankings that found the item
        let mut cands: HashMap<(String, u64), Cand> = HashMap::new();
        let mut text_of_cand: HashMap<(String, u64), String> = HashMap::new();
        for (si, why, ids) in &lists {
            let s = &q.sources[*si];
            let Some(c) = g.coll(&s.coll) else { continue };
            let mut filters = s.filters.clone();
            if !scope_vals.is_empty() {
                filters.push(Filter::In(q.node_field.clone(), scope_vals.clone()));
            }
            let cf = Compiled::new(&filters);
            let mut rank = 0usize;
            for id in ids {
                // external rankings are checked here like the store's own (live, the source's filters, the scope)
                let Some(d) = c.docs.get(id).filter(|d| c.alive(*id, now) && cf.matches(d)) else { continue };
                rank += 1;
                if rank > if s.k == 0 { 30 } else { s.k } {
                    break;
                }
                let key = (s.coll.clone(), *id);
                if seen.contains(&key) {
                    continue;
                }
                let node = node_of(d);
                let Some(class) = class_of(node.as_ref()) else { continue };
                let e = cands.entry(key.clone()).or_insert_with(|| Cand {
                    src: *si,
                    coll: s.coll.clone(),
                    id: *id,
                    kind: s.kind.clone(),
                    node: node.as_ref().map(val_str).unwrap_or_default(),
                    class,
                    rrf: 0.0,
                    lists: 0,
                    why: *why,
                    tokens: tokens_of(&s.coll, d),
                    version: d.version,
                    vec: c.vec.get(*id).and_then(|v| norm(&v)),
                    sim: None,
                    msim: 0.0,
                });
                e.rrf += 1.0 / (60.0 + rank as f32);
                e.lists += 1;
                if e.lists == 1 && e.vec.is_none() {
                    text_of_cand.insert(key, text_of(d));
                }
                if e.lists > 1 {
                    e.why = Why::Fused;
                }
            }
        }
        drop(g);
        let mut cands: Vec<Cand> = cands.into_values().collect();
        for c in &mut cands {
            c.rrf *= q.class_weights[c.class as usize];
            match &c.vec {
                Some(v) => c.msim = chosen.iter().filter_map(|(w, _, _, _)| w.as_ref()).map(|w| cos(v, w)).fold(0.0f32, f32::max),
                // SimHash only for the candidates without a vector
                None => c.sim = text_of_cand.get(&(c.coll.clone(), c.id)).and_then(|t| simhash(t)),
            }
        }
        // a deterministic order before the greedy steps
        cands.sort_by(|a, b| b.rrf.total_cmp(&a.rrf).then_with(|| a.coll.cmp(&b.coll)).then(a.id.cmp(&b.id)));
        let top = cands.first().map_or(1.0, |c| c.rrf.max(f32::MIN_POSITIVE));

        let budget = q.budget_tokens as u64;
        let mut src_used = vec![0u64; q.sources.len()];
        let mut class_n = [0usize; 4];
        let mut dropped = 0u32;
        let mut dups = Vec::new();
        let mut left: Vec<Cand> = cands;
        while !left.is_empty() {
            // MMR: λ · fused (scaled to the best) − (1 − λ) · the closest chosen item
            let mut best = 0;
            let mut best_v = f32::NEG_INFINITY;
            for (i, c) in left.iter().enumerate() {
                let v = q.mmr_lambda * (c.rrf / top) - (1.0 - q.mmr_lambda) * c.msim;
                if v > best_v {
                    best_v = v;
                    best = i;
                }
            }
            let c = left.remove(best);
            let dup = match &c.vec {
                Some(v) if c.msim >= q.dedupe_cos => chosen.iter().find(|(w, _, _, _)| w.as_ref().is_some_and(|w| cos(v, w) >= q.dedupe_cos)),
                Some(_) => None,
                None => c.sim.and_then(|s| chosen.iter().find(|(w, h, _, _)| w.is_none() && h.is_some_and(|h| (h ^ s).count_ones() <= q.dedupe_bits))),
            };
            if let Some((_, _, dc, di)) = dup {
                dups.push((c.coll.clone(), c.id, dc.clone(), *di));
                continue;
            }
            let share_ok = q.sources[c.src].share.map_or(true, |sh| (src_used[c.src] + c.tokens as u64) as f64 <= sh as f64 * budget as f64);
            let cap = q.class_caps[c.class as usize];
            if used + c.tokens as u64 > budget || !share_ok || (cap > 0 && class_n[c.class as usize] >= cap) {
                dropped += 1;
                continue;
            }
            used += c.tokens as u64;
            src_used[c.src] += c.tokens as u64;
            class_n[c.class as usize] += 1;
            if let Some(v) = &c.vec {
                for o in left.iter_mut() {
                    if let Some(w) = &o.vec {
                        o.msim = o.msim.max(cos(v, w));
                    }
                }
            }
            chosen.push((c.vec.clone(), if c.vec.is_none() { c.sim } else { None }, c.coll.clone(), c.id));
            items.push(PackItem { coll: c.coll, id: c.id, kind: c.kind, node: c.node, class: c.class, why: c.why, score: c.rrf, tokens: c.tokens, version: c.version });
        }
        let mut h = Sha256::new();
        for it in &items {
            h.update((it.coll.len() as u32).to_le_bytes());
            h.update(it.coll.as_bytes());
            h.update(it.id.to_le_bytes());
            h.update(it.version.to_le_bytes());
        }
        Ok(Pack { tokens: items.iter().map(|i| i.tokens).sum(), items, budget: q.budget_tokens, dropped, dups, over, hash: h.finalize().into() })
    }
}
