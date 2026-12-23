# ADR 0010: Temporal facts — validity intervals, supersedes, as-of queries, confidence decay

* **Status:** proposed (2026-12-22)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 (records, chains), ADR 0006 §2.3 (record versions — the same format change).

## 1. Context

A dop fact (`packages/state/src/knowledge.ts`) already has time in it, spread over several fields and tables:

* `status` (proposed / confirmed / rejected / archived …), `created`, `updated`, `expires` (optional), `replaces`
  (the older fact a confirmed one replaces), `reads` and `lastRead`;
* the history table, mirrored since phase 2 step A as the chain `knowledge.facts` (642 rows for 321 facts, measured
  2026-12-22): every change with who and when.

What cannot be asked today without reading the history by hand:

* "What did we believe about billing's deploy method **on 2026-12-10**?" — needed to explain why a past task did what
  it did (and for an episode, ADR 0008, to be read against the facts of its day).
* "Which facts have not been confirmed by anyone for a year?" — a fact that was true when written decays: an owner
  leaves, a deploy method changes. Ranking treats a two-year-old fact like yesterday's.
* "This fact replaced that one" is one link (`replaces`); the replaced fact is archived and drops out of search, so its
  interval of truth is implicit.

Agent-memory systems model this explicitly: Graphiti (behind Zep) describes "explicit bi-temporal tracking" of edges
([docs](https://help.getzep.com/graphiti/getting-started/overview)). dop needs a smaller version of the same idea, on
records, without a graph database.

## 2. Decision

Make validity a first-class part of records in a **temporal collection**: every record version has a validity interval
and a recorded time; replacing is a link; queries can be asked **as of** a time; ranking can **decay** by age since
last confirmation.

### 2.1 Model

| field | what |
|---|---|
| `valid_from` | when the statement became true (default: the put time) |
| `valid_to` | when it stopped being true (open = `i64::MAX`); set by a supersede, a retire, or an expiry known up front (dop's `expires`) |
| `recorded_at` | when the store learned this version (the put time; never changed) |
| `supersedes` | ids of records this one replaces (dop's `replaces`, generalised to several) |
| `confirmed_at` | the last time a person confirmed it (a re-confirm moves it; it does not create a version) |
| `confidence` | 0..1 at `confirmed_at` (dop: 1.0 for a person's confirmation, the learn step's confidence for proposals) |
| `half_life_days` | per record or per kind; decay of `confidence` with the time since `confirmed_at` |

This is **valid time + recording time** (bi-temporal in the usual sense), with one simplification: a correction of the
past (the store learns today that X was false since last week) is a new version with `valid_from` in the past; the old
version is kept and closed at the same time, so "what did we believe on day D" (by `recorded_at`) and "what was true on
day D" (by `valid_*`) are both answerable.

### 2.2 Operations

* `supersede(coll, old_ids, new_record)` — one atomic write: the new version is put, every old one gets
  `valid_to = new.valid_from`, a change event per id (ADR 0013).
* `retire(coll, id, at)` — closes the interval without a replacement.
* `confirm(coll, id, by, at)` — moves `confirmed_at`, keeps the version.
* Search and list take `as_of: Option<i64>` (valid time) and `known_at: Option<i64>` (recording time); default both
  "now", which returns exactly what a non-temporal collection returns today (current, valid versions).
* Ranking (search, pack): `score × decay`, `decay = max(floor, 0.5^(age_days / half_life))` with
  `age = now − confirmed_at`, floor default 0.5 (an old fact is ranked down, never hidden). Off unless the collection
  sets a half-life.
* `history(coll, id)` — all versions with their intervals, oldest first.

### 2.3 API sketch

```rust
pub struct Temporal { pub valid_from: i64, pub valid_to: i64, pub recorded_at: i64, pub confirmed_at: i64,
                      pub confidence: f32, pub half_life_days: Option<f32>, pub supersedes: Vec<u64> }
impl Store {
    pub fn make_temporal(&self, coll: &str, default_half_life_days: Option<f32>) -> Result<(), Error>;
    pub fn supersede(&self, coll: &str, old: &[u64], id: u64, d: DocIn, t: Temporal) -> Result<(), Error>;
    pub fn retire(&self, coll: &str, id: u64, at: i64) -> Result<bool, Error>;
    pub fn confirm(&self, coll: &str, id: u64, at: i64, confidence: f32) -> Result<bool, Error>;
    pub fn history(&self, coll: &str, id: u64) -> Result<Vec<(Doc, Temporal)>, Error>;
}
// Query gains: pub as_of: Option<i64>, pub known_at: Option<i64>, pub decay: bool
```

```ts
store.supersede('rec.facts', [12], { id: 57, body, fields, text, embed: true }, { validFrom: now, confidence: 1 });
store.search('rec.facts', { text: 'billing deploy', k: 8, asOf: Date.parse('2026-12-10'), filters: { node } });
store.history('rec.facts', 12);
```

### 2.4 Data model and on-disk impact

* A version is a record with the key `(id, version)`; the collection keeps a map `id → current version` in memory.
  Old versions keep their body and fields but **leave the text and vector indexes** when closed, unless the collection
  is set to `index_history` (off by default: as-of search over closed versions is then a filtered scan of their text,
  acceptable at dop's sizes — 642 history rows today).
* `valid_from`, `valid_to`, `confirmed_at` are reserved integer fields, indexed, so "facts not confirmed for a year"
  is a range list.
* The record-version format change of ADR 0006 §2.3 carries these fields; non-temporal collections pay nothing.
* Retention: closed versions older than `keep_history_days` (default: forever for facts; ADR 0008 sets 365 for
  episodes) are dropped at compaction. The chain `knowledge.facts` is unaffected (chains are never trimmed).

## 3. How dop uses it

* `rec.facts` becomes temporal at the phase-2 read flip of knowledge (or right after it):
  `replaces` → `supersedes`; `expires` → `valid_to`; confirmation by a person → `confirm`; archive → `retire`.
  `status` stays a field (proposed / rejected are not "versions of truth").
* Half-lives per fact kind are a dop setting (initial proposal, to be decided by the maintainers: ownership and on-call
  180 days, deploy and rollback method 365 days, change windows 90 days, everything else none).
* Knowledge → "Stale" view: confirmed facts with `decay < 0.6`, oldest first, with "Still true" (confirm) and
  "Retire" buttons — the vacuum step can propose them.
* Episodes and audit views can show "facts as of that task" (`as_of = task.started`).

## 4. Measurement plan (pass/fail)

| what | pass |
|---|---|
| current-time queries | identical results to the non-temporal collection on the bench corpus (100% of 1 000 queries) — the default path costs nothing new |
| p50 search with `as_of` in the past, ×10 with 3 versions per fact | ≤ 2 × the current-time search (*target*) |
| supersede atomicity | crash test: a kill during `supersede` leaves either both changes or neither (property + SIGKILL tests as in ADR 0004 §2.4) |
| memory | ×10 with 3 versions per fact (closed versions not indexed): ≤ +2 MB over the non-temporal collection |
| decay ranking | eval set of ADR 0006: recall of cited items not lower with decay on |

## 5. Risks

* **Wrong half-lives hide good facts.** The floor (0.5) means decay only reorders; the Stale view makes it visible.
* **Two notions of time confuse people.** UI shows one ("true since … / until …"); recording time appears only in
  history.

## 6. Rollout order

1. With the shared record-version format change.
2. Temporal collection + supersede/retire/confirm + as-of in search/list; tests.
3. dop mapping at (or after) the knowledge read flip; Stale view.
4. Decay on, after the eval set says it does not hurt.

## 7. Not doing

* Temporal edges in a graph store (ADR 0011 keeps edges as records; making edges temporal is the same mechanism and
  can be switched on per collection later).
* Automatic contradiction detection between facts (a model task; dop's duplicate/conflict review already covers it).
* Time-travel for counters or caches.
