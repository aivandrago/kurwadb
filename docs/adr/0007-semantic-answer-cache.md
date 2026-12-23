# ADR 0007: Semantic answer cache with dependency invalidation

* **Status:** proposed (2026-12-22); build after [ADR 0006](0006-context-pack.md)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 (TTL cache, vectors), ADR 0006 (the pack hash), [ADR 0013](0013-change-feeds.md) (changes
  drive invalidation), [ADR 0015](0015-secret-guard.md) (nothing secret is cached).

## 1. Context

What dop caches today:

* **Drafts** — model output for review items (quick-answer wording, learn and vacuum drafts), keyed by the item and
  checked by the content stamp they carry; a changed item asks again. Since phase 1 they live in the store's TTL cache
  (`drafts:<ws>:<item>`); a hit costs 2.4 µs (measured, ×10).
* **Nothing else.** Every other model call is made again even when the same question meets the same context: the
  calls without tools that the model router serves (`learn`, `wording`, `review`, summaries, `triage`, `plan`,
  `report`) and chat questions about the knowledge.

What it costs (measured on one install with the live store counters `spend:day:*`, micro-dollars, read with
`kurwa-dop <workspace> ls counters`): model spend of a few dollars a day or less over five days in December 2026.

So the money a cache can save on this install is small: dollars a day. The reasons to build it anyway are
**latency** (a repeated chat answer in microseconds instead of seconds), **the same answer to the same question**
(two people asking "how is billing deployed?" get one answer, with the facts it relied on), and installs with more
users than this one. The measurement plan (§4) has to show the hit rate before it is turned on by default.

The hard part is not the lookup, it is **staleness**: an answer that relied on fact F12 is wrong the moment F12 is
corrected. A TTL alone either serves stale answers or expires good ones.

## 2. Decision

A cache of model answers keyed by **what was asked and what the model was shown**, where every entry records the ids
and versions of the records its context contained (and those the answer cited), and is **invalidated when any of
them changes**.

### 2.1 Key and lookup

1. **Exact tier**: `sha256(route, model, system-prompt hash, normalized prompt, pack hash)`. Normalized: Unicode NFC,
   whitespace folded, trailing punctuation dropped, case kept. A hit here is served.
2. **Semantic tier**: candidates are entries with the same `(route, model, system-prompt hash, pack hash)` whose prompt
   vector has cosine ≥ `min_cos` (default 0.95, *target*, tuned in §4) with the query's. The **context must match
   exactly** (same pack hash): a paraphrase is only accepted against the same facts. Best candidate above the line is
   served.
3. A cached answer is never served to a call **with tools**, nor to any call whose route is not on the caller's
   allow-list. In dop: only calls without tools, and the first list is `chat` questions answered from knowledge,
   `triage`, `wording`, summaries.

### 2.2 Dependency invalidation

Each entry stores `deps: Vec<(coll, id, ver)>` — the pack's items and the ids the answer cited (dop already asks the
model to name the ids it relied on). A reverse index `(coll, id) → entries` is kept in memory. On a put, delete or
supersede of a record (ADR 0013 change event, applied in the same write path) every entry depending on it is removed.
Also removed: entries older than their TTL (default 7 days), entries of a dropped collection, and entries of a model or
system prompt that changed (their key no longer matches; they expire by TTL and by LRU).

### 2.3 Accounting

* Each entry carries `cost_micro_usd` (what the call cost when made). A hit adds that amount to counters
  `cache:saved:day:<d>` and `cache:saved:route:<r>` (ADR 0004 counters, group-committed, not fsynced per hit: a lost
  hit count is harmless).
* Stats: hits / misses per tier and route, invalidations by cause (change, TTL, LRU), entries, bytes.

### 2.4 API sketch

Rust (`core/src/answers.rs`):

```rust
pub struct AnswerKey<'a> { pub route: &'a str, pub model: &'a str, pub system_hash: [u8; 32],
                           pub prompt: &'a str, pub pack_hash: [u8; 32] }
pub struct AnswerIn { pub answer: Vec<u8>, pub deps: Vec<(String, u64, u64)>, pub cited: Vec<(String, u64)>,
                      pub cost_micro_usd: i64, pub ttl_ms: i64 }
pub struct AnswerHit { pub answer: Vec<u8>, pub tier: Tier /* Exact | Semantic(cos) */, pub age_ms: i64,
                       pub saved_micro_usd: i64 }
impl Store {
    pub fn answer_get(&self, k: &AnswerKey, min_cos: f32) -> Result<Option<AnswerHit>, Error>;
    pub fn answer_put(&self, k: &AnswerKey, a: AnswerIn) -> Result<(), Error>;   // refused by the secret guard (ADR 0015)
    pub fn answer_invalidate(&self, coll: &str, id: u64) -> Result<usize, Error>; // also called by the store itself
    pub fn answer_stats(&self) -> AnswerStats;
}
```

Node:

```ts
const k = { route: 'chat', model, systemHash, prompt, packHash: pack.hash };
const hit = store.answerGet(k, { minCos: 0.95 });
if (hit) return hit.answer;                       // hit.tier, hit.savedMicroUsd
const r = await model.structured(...);
store.answerPut(k, { answer: r.text, deps: pack.items.map(i => [i.coll, i.id, i.ver]), cited, costMicroUsd, ttlMs: 7 * 864e5 });
```

### 2.5 Data model and on-disk impact

* A new log frame kind `answer` (key, prompt vector int8, deps, cost, expiry, body); entries are part of the snapshot.
  Group commit, like the TTL cache: an entry lost on a power cut is a model call made again.
* The prompt vector uses the store's model (ADR 0012 records which); entries of another model are skipped by the
  semantic tier.
* Bounded: at most `max_entries` (default 20 000) and `max_bytes` (default 32 MB, *target*); LRU beyond.
* Requires record versions (ADR 0006 §2.3).

## 3. How dop uses it

* A small wrapper in `model-router.ts` around calls without tools whose route is on the cache list: look up before the
  call, store after a successful call, record the cost from the usage dop already computes (`recordUsage`).
* The kill switch and the daily budget still apply to the call that is made; a hit costs nothing and is audited as
  `model.cached` with the route, tier, age and saved amount (no prompt text).
* Drafts stay where they are (keyed by stamp, not by prompt): they are a cache of a different shape and already right.
* UI: Spend shows "saved by the answer cache" per day next to the spend.
* Flag `DOP_ANSWER_CACHE=shadow|on|off`, default `shadow` first (§4).

## 4. Measurement plan (pass/fail)

1. **Shadow week** on live dop: every eligible call looks up, never serves; a would-be hit records the cached answer's
   hash and the real answer's hash and, for semantic hits, both answers are kept for review (redacted, 30 days).
2. **Judged sample**: a person reviews up to 100 would-be semantic hits ("would the cached answer have been right?").

| what | pass |
|---|---|
| wrong answers served in the sample (semantic tier) | ≤ 1 of 100; otherwise raise `min_cos` and repeat; if no setting passes, only the exact tier ships |
| stale answers (an entry served after a dependency changed) | 0 in the property test (random puts/deletes against a model of deps) and 0 in shadow |
| lookup p50 at 10 000 entries | ≤ 0.3 ms including the prompt embedding (*target*; embedding alone 5.8 µs measured) |
| memory at 10 000 entries | ≤ 12 MB anonymous (*target*; ~1 KB a short answer, estimate) |
| hit rate in the shadow week | reported per route; the cache goes `on` by default only for routes with ≥ 5% would-be hits |
| idle CPU | 0 ms over 60 s (expiry is lazy, on lookup and at compaction) |

## 5. Risks

* **A plausible wrong answer.** The worst failure mode of semantic caching. Mitigated by: same pack hash required,
  high `min_cos`, no tool calls, route allow-list, the judged sample, and `model.cached` in the audit so a served
  answer can be traced.
* **Deps the answer did not name.** An answer may rely on something outside its context (the model's own knowledge);
  that cannot be invalidated. TTL bounds it.
* **Prompt text persisted.** The cache holds prompts and answers; the secret guard (ADR 0015) refuses entries with
  secret-shaped values, and dop already redacts before a model call.

## 6. Rollout order

1. Record versions (shared with ADR 0006/0010/0013).
2. Exact tier + dependency invalidation + accounting; property tests.
3. Semantic tier.
4. dop wrapper in shadow; judged sample; per-route switch.

## 7. Not doing

* Caching calls with tools or any call with side effects.
* A cache shared across workspaces or installs.
* Partial answer reuse (stitching a new answer from old ones).
* Provider prompt caching: that is the model provider's feature and dop can use it independently.
