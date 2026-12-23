# ADR 0014: Usage-feedback ranking — cited versus ignored, and the gaps signal

* **Status:** proposed (2026-12-22)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 (records, counters), [ADR 0006](0006-context-pack.md) (the pack applies the weight),
  [ADR 0010](0010-temporal-facts.md) (decay is a separate factor).

## 1. Context

What dop already knows about how its knowledge is used:

* **Shown**: `markRead` increments `reads` (and `last_read` for facts) for every item that goes into a prompt or that
  an agent reads (`assembleKnowledge`, `search_knowledge`, `read_doc`).
* **Asked to cite**: the context header says "name the ids you relied on in your result"; the chat already parses
  `[F12]` / `[D40]` references out of model text (`knowledge-chat.ts`). Step results are **not** parsed for citations
  today, so "shown and used" and "shown and ignored" look the same.
* **Searched for**: the audit has `knowledge.search` rows with the query (first 200 characters) and the hit ids.
* **Gaps**: `knowledgeGaps` (`task-knowledge.ts`) counts, per node, the questions tasks asked people (`ask_person`)
  and how many are still open.

So the signals exist, but ranking (BM25, cosine, fusion) ignores them: a fact shown in 40 contexts and never cited
ranks exactly like one cited every time; and "agents searched billing for 'rollback' five times, found nothing, then
asked a person" is not connected to the gaps view.

## 2. Decision

The store keeps **per-record feedback counters** and applies a **bounded, prior-smoothed weight** in ranking; and
it records **misses** (searches with no good hit) per scope, which dop joins with its gaps.

### 2.1 Events

`feedback(coll, ids, event)` with `event ∈ { shown, cited, opened, ignored }`:

* `shown` — went into a prompt (dop: what `markRead` does today for packs);
* `cited` — the result named it (dop: parse `[F…]`/`[D…]` from step results and chat answers);
* `opened` — the agent read it on purpose (`read_doc`, a search hit it followed);
* `ignored` — a person marked it unhelpful in a step's context view (explicit, rare).

Counters are kept per record in memory with **exponential decay** (half-life default 60 days, applied lazily on
update and read), persisted with group commit (losing the last 20 ms of feedback is harmless). They are not part of
the record's version (a feedback event does not invalidate caches, ADR 0007).

### 2.2 Weight

```
p      = (cited + opened·0.5 + α) / (shown + α + β)        α = 1, β = 4   (prior: 20% of shown items get used)
weight = clamp(1 + γ · (p − prior) / prior, 1 − δ, 1 + δ)   γ = 0.5, δ = 0.2
weight = 1                                                  while shown < 5 (no penalty before there is evidence)
```

Applied after fusion (and after decay, ADR 0010): `final = fused × weight`. Bounded to ±20% so feedback reorders
neighbours and never buries a strong text or vector match; new items are not penalised (exploration).

### 2.3 Misses and gaps

`search` and `pack` record a **miss** when the best hit's fused score is below a threshold (or there is no hit): a
counter per (scope node, normalized query terms hash) and a small ring of the last 100 missed queries per node
(terms only, after the secret guard, ADR 0015). `misses(node)` returns them. dop's gaps view shows, next to "questions
asked", "searched and not found" with the top missed terms — the same signal from the agents' side: a missing fact is
proposed by evidence, not guessed.

### 2.4 API sketch

```rust
pub enum Feedback { Shown, Cited, Opened, Ignored }
impl Store {
    pub fn feedback(&self, coll: &str, ids: &[u64], ev: Feedback) -> Result<(), Error>;
    pub fn feedback_of(&self, coll: &str, id: u64) -> FeedbackStats;   // decayed counts and the weight
    pub fn misses(&self, coll: &str, node: &str, limit: usize) -> Vec<Miss>;
}
// Query / PackQuery gain: pub feedback: bool (apply the weight), pub record_miss: Option<f32> (threshold)
```

```ts
store.feedback('rec.facts', citedFactIds, 'cited');
store.search('rec.facts', { text, k: 8, feedback: true });
store.misses('rec.facts', 'service:billing', 20);   // [{ terms: 'rollback helm', count: 5, last }]
```

### 2.5 On-disk impact

A log frame kind `feedback` (coll, ids, event, at) and per-record counters in the snapshot (four f32 and a time: 20
bytes a record; 66 000 records at ×100 → 1.3 MB, *estimate*). Misses: a counter per key plus a bounded ring.

## 3. How dop uses it

* After each step: parse cited ids from the step's result (the same regex the chat uses) → `cited`; packed ids →
  `shown` (replacing `markRead` for packs; `reads` stays as a column during the double write and is compared).
* `read_doc` → `opened`. A thumbs-down on an item in the step's context view → `ignored`.
* Gaps view: "searched and not found" per node, with the terms.
* Vacuum (the knowledge clean-up step): facts shown ≥ 30 times and never cited are offered for review ("still
  useful?"), not removed.
* Flag: weights off until the replay (§4) passes; feedback is recorded from the first release.

## 4. Measurement plan (pass/fail)

**Offline replay** (`bench/dop/feedback_replay.js`, on a copy of live data): walk the audit in time order; at each
step re-rank its candidates with the feedback known *before* that step; measure whether the items the step cited
rank higher.

| what | pass |
|---|---|
| cited@8 on replay (share of cited items in the top 8) | ≥ +5% relative with weights on; no task kind worse by more than 2% |
| new items' exposure | items with < 5 shows are packed as often as without weights (± 5%) |
| ranking stability | median Kendall τ between rankings with and without weights ≥ 0.8 (it reorders, it does not reshuffle) |
| cost | `feedback` call ≤ 20 µs; ranking with weights ≤ +5% over without |
| idle | 0 ms over 60 s (decay is lazy) |

The replay needs citations to exist: dop starts parsing them in the first release; the replay runs after ≥ 300 steps
with citations (*estimate*: a few weeks on this install).

## 5. Risks

* **Feedback loops** (shown more → cited more → shown more). Bounded weight, the no-penalty threshold and decay limit
  it; the stability line measures it.
* **Models cite badly** (forget ids, cite what they did not use). Cited is a noisy label; the prior and the bound keep
  noise from dominating.

## 6. Rollout order

1. Counters + events in core; dop records `shown` / `cited` / `opened`.
2. Misses + the gaps view.
3. Replay; weights on in `pack` if it passes.

## 7. Not doing

* Learning-to-rank models or per-user personalisation.
* Feedback across workspaces.
* Deleting knowledge automatically on low usage.
