# ADR 0009: Vectors — binary pre-filter, int8 rescoring from a memory-mapped segment, HNSW only beyond N

* **Status:** proposed (2026-12-22); build after [ADR 0008](0008-episodic-task-memory.md)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 §2.2 (flat int8 index), §4 (memory at scale), §5.1 (chunks as vectors only).
* **Extended by:** [ADR 0020](0020-vector-index.md) (2026-12-26): tier B built in RAM (codes of vector − mean, 4-bit
  asymmetric query, recall measured on the searches made); HNSW built, on request only; the mapped segment not yet.

## 1. Context: what the index is today and what it costs

`core/src/vector.rs`: a flat index of unit vectors, **8 bits a number with one f32 scale per vector**, scanned in full
with an 8-lane dot product; filters apply during the scan; the query stays f32. Cosine moves by < 0.01 against f32
(measured in the tests). Everything is in RAM and in the snapshot.

Measured:

* live store 2026-12-22 (`kurwa-dop hs stats`): 321 vectors of 256 numbers, vector index **84.0 KiB** → ~268 bytes
  a vector (256 data + scale + id + slot map);
* scan cost < 0.5 µs a vector (ADR 0004 §2.2: hybrid at ×10, 6 600 vectors, adds 3.2 ms over BM25);
* memory over bare Node, anonymous, whole store: **phase 1** (chunk text index in the store) +2.9 MB at ×1,
  **+16.4 MB at ×10, +156 MB at ×100**; SQLite +0.3 / +0.6 / +2.3 MB for the same data (it pages from the file
  cache). **Phase 2 option 1** (chunk text in SQLite, only vectors in the store): +1.7 MB at ×1, **+8.3 MB at ×10**
  (+10.8 MB with the model). ×100 was not re-measured for option 1.

So the text postings, not the vectors, were most of the phase-1 memory, and option 1 removed them. What is left grows
with the vectors: ~268 B × 66 000 vectors at ×100 (11 000 facts + 55 000 chunks) ≈ **17.7 MB** (*estimate*), and a
full int8 scan of them ≈ 33 ms (*estimate* from the measured per-vector cost) — above what a step should spend before a
model call. Episodes (ADR 0008) and a second model during re-embedding (ADR 0012) add to both.

## 2. Decision

Three tiers, chosen by size, behind the same `search` call:

| tier | when | in RAM | on disk | scan |
|---|---|---|---|---|
| **A: flat int8** (today) | N ≤ 20 000 per collection (*default*, measured again in §4) | int8 + scale + ids | in the snapshot | full int8 scan |
| **B: binary + int8 rescoring** | 20 000 < N ≤ 500 000 (*estimate*, §4 decides) | 1 bit a number (32 B for 256 numbers) + ids; the int8 rows of the segment are memory-mapped | `vec-<coll>-<gen>.seg` | Hamming distance over all binary codes (popcount), top `oversample × k` (default 10 × k) rescored with int8 from the map, then exact f32 query × int8 |
| **C: HNSW over binary codes, int8 rescoring** | N > 500 000 (*estimate*) | the graph (M = 16) + binary codes | graph in the segment | graph search, then rescoring as in B |

A collection moves up a tier at compaction (when its size crosses the line) and never down until the next
compaction finds it smaller. The query API does not change; `Hit` gains nothing; `stats` reports the tier.

### 2.1 The segment file (tiers B and C)

Written at snapshot time, immutable, one per collection with vectors above the tier-A line:

```
header  magic "KVSG", version, dim, count, model id (ADR 0012), flags, offsets
ids     u64[count]                      sorted, so id → row is a binary search (no hash map in RAM)
scale   f32[count]
int8    i8[count × dim]                 row-major, 64-byte aligned rows
binary  u64[count × ceil(dim / 64)]     sign bits of the int8 row
tomb    bitmap[count]                   rows deleted since the segment was written (in RAM only; persisted via the log)
graph   (tier C) adjacency lists, u32 row numbers
crc     crc32 per 1 MiB block
```

* Opened with `mmap(PROT_READ)` and `MADV_RANDOM` for the int8 part (the same advice the embedding model already gets
  in branch `feat/embed-memory`). The binary part is read into anonymous memory (it is scanned in full every query; a
  page fault per query would cost more than 2 MB of RAM).
* **Writes after the segment** go to the in-RAM tier-A delta (int8, as today), which is scanned in full and merged
  with the segment's candidates. Deletes and overwrites mark the segment row in the tombstone bitmap. The next
  compaction folds the delta into a new segment.
* The read-only CLI (ADR 0005) maps the same file; segments are never written in place, so a reader can map one
  while the writer compacts (it keeps the old file open until it closes it; the writer unlinks, never truncates).

### 2.2 Recall control

* `oversample` per query (default 10), and `exact: true` for a full int8 rescoring when a caller needs it (the
  duplicate check of a proposed fact uses it: there the threshold matters more than speed).
* `min_cos` is applied **after** rescoring, never on Hamming distance.

### 2.3 API sketch

```rust
pub struct VectorOptions { pub tier: Tier /* Auto | Flat | Binary | Graph */, pub flat_max: usize,
                           pub graph_min: usize, pub oversample: usize, pub hnsw_m: usize, pub ef_search: usize }
impl Store { pub fn set_vector_options(&self, coll: &str, o: VectorOptions) -> Result<(), Error>; }
// Query gains: pub oversample: Option<usize>, pub exact: bool
```

```ts
store.search('rec.chunks', { vector, k: 8, oversample: 10 });   // tier chosen by size
store.search('rec.facts', { vector, k: 3, minCos: 0.86, exact: true });
store.stats().collections['rec.chunks'].tier   // 'flat' | 'binary' | 'graph'
```

## 3. Memory targets

Whole store, anonymous memory over bare Node, phase-2 layout (chunk text in SQLite), with the model loaded:

| size | measured now | target after this ADR | pass line |
|---|---|---|---|
| ×1 | +4.5 MB | unchanged (tier A) | ≤ +5 MB |
| ×10 | +10.8 MB | unchanged (tier A) | ≤ +12 MB (and ≤ 15 MB, ADR 0004's goal) |
| ×100 | not measured for option 1 (phase 1: +156 MB) | vectors ≈ 2.1 MB binary + ~1 MB ids/scales in RAM; int8 in the page cache | ≤ +30 MB |
| ×1 000 (660 000 vectors, a stress size) | — | binary 21 MB + graph ~40 MB (*estimate*) | ≤ +100 MB, reported, not a gate |

The page cache is not counted as anonymous memory, but RSS is reported too (an int8 row read for rescoring is a page
in the cache; under memory pressure it is dropped and read again).

## 4. Measurement plan (pass/fail)

Script `bench/dop/vectors.js` (new) on the synthetic corpus at ×1, ×10, ×100, ×1 000, on the same build server as
PERFORMANCE.md, and `bench/dop/real.js` on a copy of a live state file.

| what | pass |
|---|---|
| recall@10 against exact f32 search, tier B, oversample 10 | ≥ 0.98 at ×100 (*target*) |
| recall@10, tier C, ef 64 | ≥ 0.97 at ×1 000 |
| duplicate check (`exact: true`, top-3, min_cos) | identical result set to tier A in 100% of 1 000 queries |
| p50 top-8 vector search, ×100 | ≤ 5 ms (int8 full scan estimate: 33 ms) |
| p50 top-8 vector search, ×10 | not slower than tier A today (tier A stays below the line) |
| cold open + first search, ×100 | ≤ 100 ms (*target*; phase 1 measured 549 ms) |
| anonymous memory | the table in §3 |
| idle CPU, 60 s | 0 ms |
| crash and damage | a segment cut at any byte or with a flipped bit is refused by its CRC and rebuilt from the snapshot + log; tests like ADR 0004 §2.4 |

**The tier lines are set from the measurement**: tier A's limit is the N where its p50 crosses 5 ms; tier C's is the N
where tier B's p50 crosses 10 ms. The 20 000 / 500 000 above are starting estimates.

## 5. Risks

* **Recall loss of binary codes at 256 dimensions.** Binary quantization is known to work best at high
  dimensions; a 256-number static model is low. That is why rescoring is mandatory and oversampling is tunable; if
  recall@10 stays below 0.98 at oversample 20, tier B uses 4-bit codes instead (2× the RAM of binary, still 4× less
  than int8) — decided by the bench, not up front.
* **mmap and the read-only reader.** Mitigated by immutable segments and unlink-not-truncate.
* **Complexity.** Three tiers is more code than one. Tier C is built only if a real install (not the synthetic ×1 000)
  needs it; until then it stays designed.

## 6. Rollout order

1. Segment format + tier B + delta merge + CRC; bench at ×100 and recall gates.
2. Cold-open improvement (segments are mapped, not decoded).
3. Tier lines set from measurements; dop needs no change (same `search`).
4. Tier C only on demand.

## 7. Not doing

* Product quantization (better compression, worse recall and much more code; not needed below millions).
* GPU search.
* Moving the chunk text index back into the store: option 1 (2026-12-22) stands; a memory-mapped text segment
  would be its own ADR.
