# ADR 0020: The vector index — binary pre-filter with int8 rescoring by default, HNSW on request, recall measured on the searches made

* **Status:** accepted (2026-12-26); built
* **Date:** 2026-12-26
* **Extends:** [ADR 0009](0009-vector-quantization-mmap.md) (vector tiers): its tier B is built here, in RAM; its
  memory-mapped segment is not (§6). Follows the comparative benchmark ([BENCHMARKS-compare.md](../BENCHMARKS-compare.md)).

## 1. Context

The benchmark of 2026-12-26 found the full int8 scan the slowest part of KurwaDB past ~10 000 vectors: ×100 (106 000
vectors of 256 numbers) vector top-10 4.09 ms against Qdrant's 392–496 µs, and the vector side is most of a hybrid
search once filtering and fusion are fixed (steps 1 and 2 of the same work). The request was a
vector index, HNSW or IVF / binary codes with rescoring if justified, built only past ~5 000 vectors per collection,
recall@10 ≥ 0.95 at ×100, incremental, and saved or rebuilt at open (whichever is cheaper).

What the benchmark also shows: **on its synthetic set no graph index reaches 0.95**. Qdrant's HNSW gets recall@10
0.70 at ×100, tuned LanceDB 0.611, Chroma 0.325 (0.836 tuned, at 2.75 ms). The set's vectors (word chains over the
design documents, embedded by the static 256-number model dop uses) have cosines bunched closely together: the
"nearest" ten are barely nearer than the next thousand, which is exactly what a greedy graph walk does worst.

## 2. Measured before deciding (×100, build server, 3 CPUs at low priority; ×10 where said)

HNSW, built for this ADR (`core/src/hnsw.rs`: Malkov's algorithm, neighbour heuristic with fill-up, M 16, level 0
2M, efConstruction 100, tombstones, row ids as nodes):

| ef | recall@10 | p50 | | for reference | recall@10 | p50 |
|---:|---:|---:|---|---|---:|---:|
| 16 | 0.190 | 206 µs | | int8 full scan | 0.987 | 4.5 ms (12.4 ms before §3's integer dot) |
| 96 | 0.328 | 482 µs | | ×10, ef 1000 | 0.950 | 731 µs (scan 413 µs) |
| 300 | 0.428 | 1.04 ms | | ingest with the graph | 72–93 s | (25 s without, same machine) |

A graph also costs +14 MB at ×100 and +1 s at open when read from the snapshot. On clustered vectors (60 centres,
`core/tests/vector_index.rs`) the same graph reaches ≥ 0.95 at the default ef: it is the data, not the code.

Binary codes, simulated in JS over the same ×100 set (`bench/compare` data, recall@10 against f32 truth):

| codes, then exact rescoring of the best R | R 300 | R 1 000 | R 2 000 | R 3 000 | R 5 000 |
|---|---:|---:|---:|---:|---:|
| sign bits, Hamming distance | 0.622 | 0.764 | — | 0.867 | — |
| sign of (vector − mean), Hamming | 0.727 | 0.853 | — | 0.936 | — |
| **sign of (vector − mean), query at 4 bits (asymmetric)** | 0.870 | 0.941 | 0.966 | 0.976 | 0.985 |

So the decision follows the numbers: the last row is the default index.

## 3. Decision

1. **Binary pre-filter, by default from 5 000 vectors** (`IndexOptions::prefilter_min`, `codes.rs`). Each row keeps
   one bit a number: the sign of (its vector − the mean of the collection's vectors). A search quantizes the query
   minus the mean to 4 bits (four bit planes), scores every code with `4 × dim/64` AND + popcount (hardware popcount
   on x86-64 when the CPU has it, picked at run time), takes the best `R = max(100 × depth, rows / 32)` by a
   4 096-bucket histogram (no heap, no sort), and rescores only those with the 8-bit rows. 32 B a vector at 256
   numbers (3.4 MB at ×100). Codes are a pure function of the rows and the mean: **not saved**, made again at open
   (×100: within the open time's noise) and when the collection has doubled or halved since the mean was taken.
2. **Integer rescoring**: the query is kept as 16-bit integers with one scale, a row's cosine is an i8 × i16 dot in
   32-bit integers (`dot16`; cosine within 1e-4 of the f32 query, tested). This alone made the full scan 2.6× faster on
   the build server.
3. **Recall is measured on the collection's own searches** (`Watch`): the first 32 searches after the codes are made
   and one in `sample_every` (256) after that are answered by the full scan, and the pre-filter's answer is compared
   with it. When 8 samples say recall@10 < `min_recall` (0.95), `R` doubles; when `4R` reaches the row count the
   search is the full scan. So a collection whose vectors the codes rank badly converges to the exact answer instead
   of returning wrong ones; `stats().prefilterRecall` reports the measured value.
4. **Filters**: a filtered search with ≤ `exact_max` (4 000) candidates from the field index (step 1) scans exactly
   those rows; with more, the codes are scored only for the candidate rows (a bitmap) and rescored as above.
5. **`exact: true`** on a query always scans (the duplicate check of a proposed fact uses it, ADR 0009 §2.2), and
   so does complete fusion (`fusionDepth: 0`, or a hybrid search below 5 000 records): a complete list cannot come
   from a pre-filter.
6. **HNSW on request only** (`graph_min`, default 0 = never). Kept because clustered real embeddings at much larger
   sizes are where a graph wins; it is incremental (insert; delete and overwrite as tombstones; rebuilt when a quarter
   of its nodes are dead or its parameters change; dropped below half its line), **saved in the snapshot**
   (reading it is cheaper than building it: ×100 build 60+ s, read ~1 s), and guarded by the same measured recall: it
   answers only once 16 samples say it reaches `min_recall`, and is **parked** (dropped, and not built again until the
   collection doubles) when 64 samples say it is more than 0.10 below. A query's `ef` forces the graph.
7. **Snapshot format**: unchanged unless a collection has a graph or a parked graph. Then the file is `KWS5`: the
   `KWS3` layout, a u32 of flags (bit 0: a body segment as in `KWS4`; bit 1: graphs) and after each collection's
   vectors its graph section (0 none, 1 a graph, 2 parked at N vectors). Older modules refuse `KWS5` as "not a snapshot
   of this version" (as with `KWS4`); this module refuses unknown flag bits. Rows in the snapshot are compacted, so the
   graph is renumbered on write.

## 4. What it costs and gives (measured 2026-12-26, Mac, 5 runs, `bench/compare/results/after-3-*`)

| p50 | vector before (step 2) | vector after | recall@10 | hybrid before → after | open + first query | RSS | ingest |
|---|---:|---:|---:|---:|---:|---:|---:|
| real copy (1 069 records, no codes) | 176 µs | 91.2 µs | 0.990 | 372 → 296 µs | 11.7 → 10.7 ms | 11.7 MB | 213 → 202 ms |
| ×10 (10 600) | 216 µs | 102 µs | 0.978 → 0.964 | 282 → 184 µs | 33.4 → 34.1 ms | 37.8 → 38.1 MB | 627 ms |
| ×100 (106 000) | 2.11 ms | 788 µs | 0.987 → 0.985 | 2.56 → 1.42 ms | 333 → 368 ms | 345 → 348 MB | 8.46 → 8.02 s |

Against the other engines: [BENCHMARKS-compare.md § After](../BENCHMARKS-compare.md#after-search-speed-work-2026-12-26).
`bench/dop/search-eval.js` on a copy of the live store: identical to the live module (no codes at that size).

## 5. Consequences

* dop needs no change. At its size (1 069 records) nothing is built: every search is the exact scan, as before.
  `vectorIndex` (open option), `exact`, `ef`, `fusionDepth` and the new `stats()` fields are additive.
* A collection past 5 000 vectors gets approximate answers by default (recall@10 ≥ 0.95 as measured, not as
  promised); a caller that needs the exact top k passes `exact: true` or sets `prefilterMin: 0`.
* Sampling costs one full scan every 256 searches (0.4%: below p99).

## 6. Not doing (now)

* **The memory-mapped segment of ADR 0009 §2.1.** The benchmark's ×100 RSS (345 MB) is mostly records and the
  full-text index (233 MB on disk, the vectors are 27 MB of int8); mapping the int8 rows would move ~27 MB out of
  anonymous memory at the price of page faults on every rescoring. ADR 0009 keeps it as a later step, measured then.
* IVF: the codes need no training and no re-clustering on insert; IVF's lists would, for a recall the asymmetric
  codes already reach.
* AVX2/AVX-512 paths: the build uses the baseline x86-64 target and NEON on arm64; a run-time AVX2 dot is a later,
  separate change.
