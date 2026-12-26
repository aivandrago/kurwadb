# ADR 0006: Context pack — one call from a question to a cited, budgeted context

* **Status:** accepted; core, Node binding and cluster API built 2026-12-26 (§5a); dop's use (§3, shadow packs) after
  the phase-2 read flip of [ADR 0004 §5.4](0004-kurwadb-for-dop.md#54-shadow-reads-and-the-switch-of-reads)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 (records, BM25, vectors, rank fusion), [ADR 0011](0011-graph-traversal.md) (scopes as a
  traversal), [ADR 0014](0014-usage-feedback-ranking.md) (feedback weights). Feeds [ADR 0007](0007-semantic-answer-cache.md)
  (the pack's hash is part of the cache key) and [ADR 0008](0008-episodic-task-memory.md) (episodes are one more source).

Numbers marked *measured* come from `bench/dop` on the build server in
[PERFORMANCE.md](../../PERFORMANCE.md#devops-operator-embedded-store) or from the read-only `kurwa` CLI on the live
store; *estimate* is a guess; *target* is a pass/fail line.

## 1. Context: how dop builds a context today

`assembleKnowledge` (`packages/core/src/knowledge.ts` in dop, main `d3ae2f7`) runs before every agent step:

1. `listFacts({nodes: [task], status: confirmed})` — the task's scratchpad facts, all of them, must-have;
2. `alwaysOn([...own, ...ancestors])` — always-on facts of the service subtree and the nodes above, must-have;
3. three `search` calls: the service subtree (top 20, weight 1.0), the ancestors (top 3, weight 0.8), the dependencies
   (top 3, weight 0.6); every hit's score is multiplied by its weight and the union is sorted;
4. a greedy fill to a token budget (`DEFAULT_KNOWLEDGE_TOKENS` = 2 000; tokens estimated as characters / 4), dedupe by
   item id only, one line per item with its id (`F12`, `D40`) so the model can cite it;
5. `markRead` for every item that went in.

That is **five store calls and three rankings that are not comparable**: a BM25 score depends on the query's terms and
the collection searched, so "0.8 × the best ancestor hit" against "1.0 × the tenth own hit" orders by accident. Nothing
removes near-duplicates (two chunks of the same README section, a fact and the chunk it was learned from), so a budget
of 2 000 tokens can be half spent on one thing said twice. Scopes (`scopesOf`) are computed in TypeScript from the tree
every time.

Live sizes (measured with `kurwa-dop hs stats`, 2026-12-22): 321 facts with 256-number vectors, 61 learned items,
551 document chunks (2026-12-20). Phase 2 keeps chunk text and its full-text index in SQLite
([ADR 0004 §5.1](0004-kurwadb-for-dop.md#51-document-chunks-option-1-2026-12-22)), so the store has chunk
**vectors** only, and the chunk BM25 ranking comes from SQLite.

Measured cost of the parts today (option 1, 2026-12-22): search top-8 facts + chunks over all nodes 1.50 ms at ×1 and
22.3 ms at ×10 (text), 2.13 / 26.6 ms hybrid; most of it is SQLite's chunk query (22 of 24 ms at ×10).

## 2. Decision

Add **`pack`**: one call that takes a question, a scope and a token budget and returns the items to put in the prompt,
in order, with their ids, why each was chosen, and the tokens used. The store does retrieval, fusion, dedupe,
diversity and packing; the caller only renders lines.

### 2.1 Pipeline (all in the store, one call)

1. **Scope** → a set of node ids with a distance class: `task`, `own` (the service subtree), `ancestor`, `dependency`.
   Given by the caller, or computed by `traverse` (ADR 0011) from a start node.
2. **Must-have** items: records matching caller filters that are always included first (dop: task facts, always-on
   facts). If they alone exceed the budget, the result says `over: true` (as today) and packs them anyway in order.
3. **Candidates**, per source: BM25 over the record collection's text index, vector cosine over its vectors (the query
   embedded once for all sources), and **external rankings** passed in by the caller (dop: SQLite FTS5 chunk ids in
   rank order). Each source gives at most `k_source` candidates (default 30).
4. **Fusion**: reciprocal rank fusion over all rankings, `score = Σ w_class / (60 + rank)`, where the class weight
   replaces today's score multiplication (defaults: own 1.0, task 1.0, ancestor 0.8, dependency 0.6). Ranks, not
   scores, so the sources are comparable.
5. **Feedback weight** (ADR 0014, optional): × a bounded factor in [0.8, 1.2].
6. **Dedupe**: an item whose vector has cosine ≥ 0.92 (target, tuned on the eval set) with an already chosen item is
   dropped; items without a vector are deduped by a 64-bit SimHash of their text shingles (distance ≤ 3).
   The dropped item's id is reported as `dupOf`.
7. **Diversity (MMR)**: greedy, `λ · fused − (1 − λ) · max cos(item, chosen)`, λ = 0.7 by default.
8. **Packing**: greedy by MMR order into the budget; an item that does not fit is skipped and the next tried (a
   smaller one may fit). Token count per item is the record's `tokens` field when present (dop stores it for chunks
   already), else characters / 4 of the text the store holds, else a caller-supplied estimate.
9. **Accounting**: optional `shown` feedback (ADR 0014) for the packed items; dop's `markRead` maps onto it.

### 2.2 API sketch

Rust (`core/src/pack.rs`):

```rust
pub struct PackSource {
    pub coll: String,                 // e.g. "rec.facts", "rec.chunks", "rec.episodes"
    pub kind: String,                 // label returned with each item: "fact", "chunk", "episode"
    pub text: bool,                   // use the collection's BM25 index
    pub vector: bool,                 // use its vectors
    pub external: Option<Vec<u64>>,   // a ranking computed by the caller (ids in rank order)
    pub filters: Vec<Filter>,         // e.g. status = confirmed, exp >= now
    pub k: usize,                     // candidates from this source (default 30)
    pub share: Option<f32>,           // at most this fraction of the budget (episodes: 0.15)
}
pub struct PackQuery {
    pub text: String,
    pub scope: Scope,                 // nodes with a class, or Scope::Traverse(TraverseQuery) (ADR 0011)
    pub node_field: String,           // the field holding the node id ("node")
    pub must: Vec<(String, Vec<Filter>)>, // per collection: always included, in this order
    pub sources: Vec<PackSource>,
    pub budget_tokens: u32,
    pub class_weights: [f32; 4],      // task, own, ancestor, dependency
    pub dedupe_cos: f32, pub mmr_lambda: f32,
    pub feedback: bool, pub mark_shown: bool,
    pub as_of: Option<i64>,           // ADR 0010
}
pub struct PackItem { pub coll: String, pub id: u64, pub kind: String, pub node: String, pub class: Class,
                      pub why: Why /* must | text | vector | external | fused */, pub score: f32, pub tokens: u32 }
pub struct Pack { pub items: Vec<PackItem>, pub tokens: u32, pub budget: u32, pub dropped: u32,
                  pub dups: Vec<(u64, u64)>, pub over: bool, pub hash: [u8; 32] /* of (coll, id, ver) in order */ }
impl Store { pub fn pack(&self, q: &PackQuery) -> Result<Pack, Error>; }
```

Node (`@kurwa/core`):

```ts
const p = store.pack({
  text: query, budget: 2000,
  scope: { traverse: { start: `service:${svc}`, down: 8, up: true, follow: ['depends_on'] } },  // or { nodes: {...} }
  must: [{ coll: 'rec.facts', filters: { node: task, status: 'confirmed' } },
         { coll: 'rec.facts', filters: { always: 1, status: 'confirmed' } }],
  sources: [{ coll: 'rec.facts', kind: 'fact', text: true, vector: true, filters: { status: 'confirmed', exp: { gte: now } } },
            { coll: 'rec.chunks', kind: 'chunk', vector: true, external: sqliteChunkIds }],
});
// p.items: [{ coll, id, kind, node, class, why, score, tokens }], p.tokens, p.over, p.dups, p.hash (hex)
```

The `hash` is over the packed items' ids and record versions (the write sequence of their last put): two packs with the
same hash gave the model the same context. ADR 0007 keys the answer cache on it.

### 2.3 Data model and on-disk impact

* **Record version.** Each record gets `ver: u64`, the store's write sequence at its last put (already the order of
  the log; today not kept per record). Stored in the snapshot's record entry; the snapshot format version goes from
  the current one to the next, and an older snapshot opens with `ver` = its log position at load. Shared with ADR
  0007, 0010 and 0013 — one format change for all four, done once.
* **`tokens`**: an ordinary integer field, indexed only if asked; no format change.
* **SimHash**: computed at put time for records with text and no vector, 8 bytes in memory, not stored (recomputed on
  load from the text; for `indexOnly` records the caller passes it, or dedupe is by vector only).
* Nothing else is persisted: a pack is a read.

## 3. How dop uses it

* `assembleKnowledge` keeps its signature and its output (`Assembled`: text, items, tokens, budget, dropped, over).
  Its body becomes: compute the SQLite chunk ranking (the FTS5 query it runs today, ids only — the full rows are read
  back only for the packed chunk ids), call `store.pack`, render `factLine` / `chunkLine` for the items in order.
* The weights 1 / 0.8 / 0.6 and the per-scope top-k (20 / 3 / 3) become `class_weights` and per-class caps, so the
  first release is the same policy expressed in ranks.
* `scopesOf` stays the source of truth until ADR 0011 lands; then the scope is a traversal.
* `search_knowledge` (the agent tool) keeps calling `search`; it can later use `pack` with a small budget, which
  gives it the same dedupe.
* Behind `DOP_STORE_PACK=1` (off by default), with shadow packs: both paths run at most once every 10 s per task
  kind, the item sets are compared (Jaccard), and the numbers go to Health next to the phase-2 shadow reads.

## 4. Measurement plan (pass/fail)

Script `bench/dop/pack.js` on the synthetic corpus (×1, ×10, ×100) and `bench/dop/real.js` on a copy of a live
`state.db` (never the live file).

| what | how | pass |
|---|---|---|
| latency | p50 / p99 of `pack` with SQLite chunk ranking, against today's `assembleKnowledge` (both in the same process) | p50 ≤ today at ×1 and ×10; p99 ≤ 1.2 × today |
| store-side cost | `pack` alone with the external ranking given | ≤ 1 ms at ×10, ≤ 5 ms at ×100 (target) |
| relevance | an eval set built from the audit: steps whose result cited item ids (`F…`, `D…`); cited ids are the labels. Recall of cited items within the same 2 000-token budget | ≥ today's recall (no regression); goal +10% |
| waste | share of the budget spent on items with cosine ≥ 0.92 to another packed item | ≤ 5% (today: measured first, in the same script) |
| budget | tokens used ≤ budget in 100% of packs where must-haves fit | 100% |
| equivalence in shadow | Jaccard of item sets, one week of shadow packs on live dop | median ≥ 0.6 and no task kind below 0.4 (different on purpose; reviewed by hand if lower) |
| idle | idle CPU over 60 s | 0 ms |

The eval set is small today (dop has run tens of tasks). The relevance line is therefore checked again when the
episode count passes 100; the first release is judged on latency, waste and the shadow comparison.

## 5. Risks

* **Different context, different behaviour.** A better-ranked context can still change what an agent does. Shadow
  packs first; switch per task kind.
* **External ranking contract.** The caller's ranking must be ids of records the store knows (chunk vectors); unknown
  ids are returned as items without a vector (no dedupe for them) rather than dropped.
* **Dedupe drops the one that mattered.** The `dupOf` pairs are returned and shown in the step's context view, so a
  person sees what was folded.
* **Token estimate.** characters / 4 is dop's own estimate; a tokenizer is not in scope (§7).

## 5a. As built (2026-12-26)

Steps 1 and 2 of the rollout are done: record versions were already there (the write sequence of a record's last put,
`Doc::version`), and `Store::pack` is in `core/src/pack.rs`, in the Node binding (`store.pack(q)`, the same shape on
`open({ dir })` and `open({ cluster })`) and on the cluster's client port (`pack`, answered by a replica from its
state like other reads). Differences from §2:

* **Scope** is given by the caller as nodes with a class (`scope: { node: class }`); the traversal form waits for
  ADR 0011. With no scope, every record is a candidate of class `own`.
* **Feedback weights, `mark_shown` and `as_of`** are not there (ADR 0014, ADR 0010 are not built).
* **Per-class caps** (`classCaps`) express today's per-scope top-k; `share` caps a source's part of the budget.
* **SimHash** is computed at pack time for the candidates without a vector (not kept at put time); records stored
  `indexOnly` have no text in the store, so they are deduplicated by vector only.
* **Token count**: an integer field (`tokensField`, default `tokens`), else the text's characters / 4, else
  `defaultTokens` (50).
* The rankings are read before the store's lock is taken for the candidates' records: a write between the two can
  change a candidate's version; the hash names the versions that were packed.

Tests: `core/tests/pack.rs` (must-haves first, scope, filters, duplicates by vector and by SimHash, external
rankings, class weights, budget, share, caps, `over`, determinism, the hash following record versions; a property
test that the budget holds whenever the must-haves fit). Measured at ten times dop's live sizes:
[BENCHMARKS-cluster.md](../BENCHMARKS-cluster.md#context-pack-at-dop-10).

## 6. Rollout order

1. Record versions (shared format change, §2.3) with ADR 0007/0010/0013, in one core release.
2. `pack` in core + binding, with property tests (budget never exceeded; must-haves first; deterministic order for
   equal input) and the bench.
3. dop: shadow packs behind `DOP_STORE_PACK`, one week, then the switch per task kind.
4. ADR 0014 weights, after feedback has data.

## 7. Not doing

* A tokenizer per model: dop's character estimate stays; a pack reports its estimate, not the model's count.
* A learned re-ranker (cross-encoder, LLM re-rank): costs a model call or a large model per step.
* Summarising items to fit the budget: that is a model call; packing only selects.
* Packing chunk text the store does not hold: the store returns ids, the caller reads text from SQLite.
