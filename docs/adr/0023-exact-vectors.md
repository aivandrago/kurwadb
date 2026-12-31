# ADR 0023: As exact as the vectors that were given

* **Status:** accepted (2026-12-30); built
* **Date:** 2026-12-30
* **Builds on:** [ADR 0020](0020-vector-index.md) (codes, then 8-bit rows), [ADR 0009](0009-vector-quantization-mmap.md)
  (more precise rows in a mapped file)

## 1. Context

A vector is kept in 8 bits a number, a quarter of f32. Two vectors closer to each other than that rounding change
places, so recall@10 against exact f32 was 0.97 to 0.99 where an exact scan gives 1.000. Keeping f32 in memory would
cost four times the memory of the vectors, and memory is where the store is weak already.

Measured (2026-12-30, the synthetic sets of `bench/compare`): the right ten are nearly always among the best 20 of the
8-bit scores. Scoring only those again is enough.

## 2. Decision

**Keep what the rounding lost, 8 more bits a number, on disk; score the best few again with it.**

* The 8-bit row stays as it is. The rest, `x − row`, is kept in steps of 1/254 of the row's scale: together about 16
  bits a number, for a quarter of what an f32 copy would take. A row without it is simply the 8-bit row.
* A search finds a few more rows than asked as before (scan, codes or graph) and scores the best `k + max(10, min(k, 50))`
  again; a complete list of at most 128 (a filter's candidates) as a whole. In a hybrid search the ranks further down
  stay those of the 8 bits: a changed place there moves the fused score by a rank.
* A lowest cosine asked by the caller is checked against the exact score.
* The rows are in a file next to the snapshot, `exact-<generation>.seg`, mapped and read a row at a time. Rows written
  since the last compaction are in memory.

## 3. The file is optional

The snapshot does not name it, and its own format did not change:

* **An older build opens the store**, ignores the file and searches by 8 bits. After it compacts, the file belongs to
  another generation and is not used; a newer build removes it.
* **A store of an older build opens**, and searches by 8 bits. Its vectors get the finer half when they are written again:
  what was rounded away is not in the store.
* The file names the generation and the checksum of its snapshot; one that does not match is not used. Every row has a
  checksum with the record's id, checked when it is read, so an open does not read the file. A damaged row is scored by
  its 8 bits. `stats().vectorExactBytes` is 0 when there is no file.
* It is written and synced before the snapshot is renamed into place, as the body segment is. A replica's snapshot
  bundle takes every file of the store, this one included.

## 4. Two halves at the same time

A hybrid search ran its two halves one after the other. From 20 000 vectors on, and with more than one CPU, the word half
runs on a thread of its own for the length of the search. Below that a thread costs more than it saves. The answers are
the same bit for bit (a test compares them).

**Not done:** scoring fewer rows after the codes. At 106 000 vectors those rows are what is left between 0.985 and
1.000; fewer of them would save time and lose recall.

## 5. Measured

| | recall@10 | vector p50 | hybrid p50 | open | memory of its own |
|---|---:|---:|---:|---:|---:|
| ×1 (1 060), before | 0.980 | 28 µs | 128 µs | 2.1 ms | 8 MB |
| ×1, after | **1.000** | 33 µs | 134 µs | 2.4 ms | 8 MB |
| ×10 (10 600), before | 0.984 | 124 µs | 192 µs | 34 ms | 29 MB |
| ×10, after | **1.000** | 128 µs | 195 µs | 29 ms | 29 MB |
| ×100 (106 000), before | 0.969 | 668 µs | 1.27 ms | 350 ms | 337 MB |
| ×100, after | **0.985** | 676 µs | **0.80 ms** | 338 ms | 340 MB |

2026-12-30, the release build of the commit before against this one, taking turns in one container on the machine of the
synthetic runs; the median of three runs, each three times over the set's queries. "Memory of its own" is anonymous
memory; at ×100 the mapped file adds up to 30 MB of pages the system can take back. p99 at ×100 was too noisy to compare.

## 6. What it costs

* Disk: dimension + 4 bytes a vector (260 at 256 numbers); at ×100 27.6 MB next to a 240.6 MB snapshot.
* Memory: the pages of the file that searches touch, which the system can take back, and the rows since the last compaction.
