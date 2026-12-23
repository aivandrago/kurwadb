# ADR 0012: Embedding model versioning and background re-embedding

* **Status:** proposed (2026-12-22)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 §2.3 (the static model in the process), [ADR 0009](0009-vector-quantization-mmap.md)
  (segments carry the model id), [ADR 0013](0013-change-feeds.md) (progress events).

## 1. Context

* The store embeds with one static model, `potion-base-8M` (model2vec, 256 numbers, 30 MB f32 file, memory-mapped),
  loaded by `loadEmbedder(dir)`; ~5.8 µs a text (measured, ADR 0004 §3). Parity with the reference library: cosine
  1.000000 on 14 test texts (measured).
* In progress (branch `feat/embed-memory`, 2026-12-22): an **f16 copy** of the same model (14.4 MB, cosine 1.00000
  against f32 on the parity texts, measured there) and the build preferring it when present.
* Live: 321 fact vectors and chunk vectors in the store (measured 2026-12-22).

**Nothing records which model made a vector.** Load another model (a better static model, another dimension, a
transformer later — ADR 0004 §6 names that option) and the store compares vectors of two spaces: a different
dimension is refused by the index, but **the same dimension silently returns nonsense**. And there is no way to move
an existing store to a new model without a full stop-and-rebuild.

## 2. Decision

### 2.1 A model identity

`ModelId = { name, dim, normalization, digest }`, where `digest` = SHA-256 over the model's weight file(s), tokenizer
and config, as loaded. `loadEmbedder` returns it; `stats` shows it.

**Compatible models.** Two models with different digests may be declared compatible by a **parity probe**: the store
embeds a fixed probe set (the parity texts of `bench/dop/embed_parity.py` plus 200 texts sampled from the store) with
both and accepts the pair when the minimum cosine is ≥ 0.9999. f16 vs f32 of the same model passes (measured: 1.00000);
the pair is recorded and vectors are not re-made.

### 2.2 Per-collection model, and a second slot while re-embedding

* Every collection with vectors records the `ModelId` of its vectors (in the snapshot and in the segment header of
  ADR 0009). The first vector written fixes it.
* A query vector made by a model that is not the collection's (nor compatible with it) is **refused for that
  collection** with `Error::ModelMismatch`; `search` with `embed: true` then falls back to text only and the hit list
  says so (`vector: "skipped: model mismatch"`). Never a silent comparison across spaces.
* **Re-embedding** keeps two vector slots per collection: `active` (the old model, serving queries) and `building`
  (the new model). New and changed records are embedded with both while building. When `building` covers every record,
  one log frame switches `active` to it and drops the old slot. Queries never see a mixed index.

### 2.3 Background work, bounded

* A low-priority worker thread (the store's second thread, idle when there is no job) takes records in id order, a
  batch at a time (default 256), embeds their text and writes the vectors with group commit. Between batches it yields
  for `pause_ms` (default 5) and stops when the store is closed or the job cancelled; progress `(done, total)` is kept
  in the store, so a restart continues.
* **Text the store does not hold** (chunks under option 1 live in SQLite; `indexOnly` records): the caller provides a
  fetcher. In the Node binding the job runs *on the caller's thread* in slices: `reembedStep(coll, fetch, budgetMs)`
  embeds as many records as fit in `budgetMs` with the texts `fetch(ids)` returns, so no N-API callback crosses
  threads.
* Cost at today's sizes is small: ×10 (~6 600 vectors) ≈ 40 ms of CPU, ×100 (~66 000) ≈ 0.4 s at the measured 5.8 µs
  a text (*estimate* from the measured rate; reading chunk text back from SQLite will dominate). "Background" is about
  never blocking a step and surviving a restart, not about hours of work. A transformer model (1–5 ms a text,
  *estimate*) would make it minutes at ×100 — the same mechanism covers it.

### 2.4 API sketch

```rust
pub struct ModelId { pub name: String, pub dim: u32, pub normalization: String, pub digest: [u8; 32] }
impl Store {
    pub fn load_embedder(&self, dir: impl AsRef<Path>) -> Result<ModelId, Error>;          // was: Result<usize>
    pub fn collection_model(&self, coll: &str) -> Option<ModelId>;
    pub fn probe_compatible(&self, other_dir: impl AsRef<Path>) -> Result<ProbeReport, Error>; // min/mean cosine
    pub fn reembed_start(&self, coll: &str, to: &ModelId) -> Result<(), Error>;
    pub fn reembed_step(&self, coll: &str, fetch: &dyn Fn(&[u64]) -> Vec<Option<String>>, budget_ms: u32) -> Result<Progress, Error>;
    pub fn reembed_cancel(&self, coll: &str) -> Result<(), Error>;
}
```

```ts
const m = store.loadEmbedder('/app/models/potion-base-8M');       // { name, dim, digest }
store.reembedStart('rec.chunks', newModel);
const p = store.reembedStep('rec.chunks', (ids) => sqlite.chunkTexts(ids), 20);   // { done, total, active, building }
```

Two models may be loaded at once only during a re-embed (`loadEmbedder(dir, { slot: 'building' })`); memory: a second
memory-mapped file (14–30 MB, mostly page cache) and a second vector slot (the collection's vector memory, again).

### 2.5 On-disk impact

* Snapshot: `ModelId` per vector collection; optional `building` slot with its progress. The format change rides with
  the record-version change (ADR 0006 §2.3); an older snapshot opens with the model unknown: its vectors are accepted
  only by a model that the caller confirms (`assumeModel` once), as today's stores were all made by potion-base-8M.
* Segment header (ADR 0009) carries the model id.
* Log: one frame kind `model` (set / switch / compatible pair).

## 3. How dop uses it

* `DOP_EMBED_MODEL` stays the switch. At start dop loads the model, compares with each collection's model and:
  same or compatible → nothing; different → starts a re-embed and shows "Re-embedding knowledge: 40%" in Health;
  queries run on the old vectors (still loaded) or text only if the old model is gone from the image.
* The phase-2 `serve` look (every 30 s) calls `reembedStep` for the chunks with a 20 ms budget.
* Upgrades of the image that swap f32 for f16 do nothing visible (compatible).

## 4. Measurement plan (pass/fail)

| what | pass |
|---|---|
| mismatch safety | a store opened with a different 256-number model refuses vector queries (test), and search returns text hits |
| compatibility | f16 vs f32 potion-base-8M: probe min cosine ≥ 0.9999 → compatible, no re-embed |
| no downtime | during a re-embed of ×10, search p99 ≤ 1.5 × its p99 without the job; never a result from a mixed index (test) |
| restart | kill during a re-embed, reopen: continues from its last committed batch (test) |
| CPU bound | the job never takes more than its budget per step (p99 ≤ budget + 5 ms) |
| idle | 0 ms CPU over 60 s when no job runs |

## 5. Risks

* **Old vectors kept too long** (memory ×2 during a long re-embed). Bounded by the rate; shown in Health.
* **Probe false positive** (two different models agreeing on the probe set). The threshold is strict and the probe
  includes texts from the store itself.

## 6. Rollout order

1. Model id + per-collection record + mismatch refusal (small, safe; first).
2. Compatibility probe (the f16 switch needs it).
3. Two slots + `reembed_step`; dop's Health line.

## 7. Not doing

* Several active models per collection for different query types (one space per collection).
* Fine-tuning or training models in the store.
* Fetching models from the network: model files are provided by the image or the user.
