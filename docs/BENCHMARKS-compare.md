# KurwaDB against LanceDB, Chroma, sqlite-vec and Qdrant (measured 2026-12-26)

The agent-memory workload of devops-operator ("dop"): the facts and document chunks of one workspace, searched before
every model call, plus the small durable writes around it (budget counters). Five engines, each in its natural local
mode, given the same data, the same vectors, the same queries and the same k. Scripts, Dockerfiles and how to rerun:
[bench/compare/](../bench/compare/README.md); the JSON of every run: `bench/compare/results/`.

**In one paragraph.** At dop's size (about a thousand items) KurwaDB answers every kind of search 2.6–37× faster than
the others and writes a fsync'd budget counter as fast as SQLite in WAL mode (5–60× faster than Qdrant and Chroma;
LanceDB made no fsync at all), with SQLite's memory and the smallest files. It pays for its 8-bit vectors
with recall@10 of 0.97–0.99 where exact scans give 1.000, and SQLite opens 1.7× faster. At ×10 it ties a Qdrant
server on vectors but loses filtered and hybrid searches to Qdrant and sqlite-vec; at ×100 it loses almost
everything except exact-scan comparisons: no vector index, per-vector filtering and an in-RAM index make it 1.6–55×
slower than the indexed engines and 30× SQLite's memory. Tables and the per-workload verdict below.

**After (2026-12-26, three changes from this benchmark, section [After](#after-search-speed-work-2026-12-26)).**
Step 1, filter first through the field index: ×100 filtered search 12.7 ms → 38 µs (now 6× faster than
sqlite-vec's partition key, 8× tuned Qdrant), ×100 vector 4.1 → 2.0 ms, full text 1.5 ms → 0.46 ms; answers identical.
Step 2, hybrid fusion of each side's top N from 5 000 records: ×10 hybrid 1.42 ms → 282 µs (beats tuned Qdrant's
525 µs), ×100 16.8 → 2.56 ms; below 5 000 records the answers are unchanged.
Step 3, the vector index (ADR 0020): ×100 vector top-10 4.09 ms → 788 µs at recall@10 0.985 (Qdrant 392 µs at
0.70; at recall ≥ 0.95 nothing else in the table is faster), ×10 394 → 102 µs (Qdrant 400 µs), ×100 hybrid 1.42 ms.

**After (2026-12-30, [ADR 0023](adr/0023-exact-vectors.md), section [Exact vectors](#exact-vectors-2026-12-30)).** The best
results are scored again with 8 more bits a number: recall@10 1.000 at ×1 and ×10, 0.985 at ×100. A large hybrid search runs
its halves at the same time: ×100 1.27 → 0.80 ms (Qdrant 588 µs). The tables below are from before.

**Again (2026-12-31):** all five engines measured on one machine on one day with module 0.3.0:
[All five again](#all-five-again-module-030-2026-12-31).

## Fairness rules

1. **Same data**: one dataset file set per run (`bench/compare/data.js`), read by every engine: items (id, kind, node,
   text), their vectors, the queries, the exact answers.
2. **Same embeddings**: vectors made once with dop's static model potion-base-8M (256 dimensions, unit length) and given
   to every engine; no engine embeds anything in the main runs. Each engine's own default embedding is a side note at
   the end, not mixed into the tables.
3. **Same queries, same k**: the real search-eval query set (`bench/dop/search-eval.js`: the fixed 66 searches + task
   titles, steps, work items and chat questions of the profile; 362 queries on the copy of 2026-12-26 — the profile has
   grown since the 245 of 2026-12-22); on synthetic sets the same 66 + 179 task-like sentences = 245. k = 10 everywhere.
   Filtered searches filter on one node, the nodes taken in turn (from the 376-item node to 2-item ones).
4. **Natural local mode**: KurwaDB embedded (Node N-API addon), LanceDB embedded (Node SDK), sqlite-vec inside SQLite
   (`node:sqlite`, the SQLite dop uses; also Python's sqlite3 to show the runtime's share), Chroma `PersistentClient`
   (Python) and its own server (`chroma run`, HTTP client), Qdrant as a local server process (gRPC and HTTP clients,
   one localhost hop) and the Python client's local mode. Node engines are timed from Node, Python engines from Python:
   the sqlite-vec pair shows that the Python binding adds 10–40% to the same SQLite work.
5. **Defaults first, then each engine's documented best setting for this size** (both shown):
   * KurwaDB: no knobs (flat 8-bit scan, BM25, rank fusion) — one row.
   * LanceDB: default = no vector index (exact scan) + the FTS index full-text search needs; tuned = the docs' advice
     ("around 100K rows or fewer … a vector index is usually unnecessary"): no vector index below 100 000 rows, IVF_PQ
     (dimension ≤ 256, filtered searches) with refine factor 10 at ×100, and a BITMAP index on `node`.
   * sqlite-vec: default = `vec0(embedding float[256])`, rollback journal; tuned = `node text partition key`,
     `distance_metric=cosine`, WAL. Both `synchronous = FULL`.
   * Chroma: default HNSW (l2; ef_search 100, ef_construction 100, max_neighbors 16); tuned = cosine, ef_search 500,
     ef_construction 400, max_neighbors 32 (raised until recall@10 passed 0.99 on ×1; 200/200 gave 0.90).
   * Qdrant: default = dense 256 cosine, Qdrant's HNSW defaults (built only past the 10 000 KB indexing threshold per
     segment), no payload index; tuned = keyword payload index on `node` + scalar int8 quantization in RAM with
     rescoring. Full text = BM25 sparse vectors with the IDF modifier made by FastEmbed `Qdrant/bm25` in the client
     (Qdrant's advice for self-hosted); hybrid = server-side prefetch of dense and sparse top-40 fused by RRF.
6. **Measured**: ingest; vector, filtered, full-text and hybrid top-10 p50/p99; recall@10 against exact cosine
   (filtered: against the exact top 10 of that node); for full text, the share of SQLite FTS5's top 10 (what dop ranks
   with today) an engine returns — agreement, not quality; cold open + first query in a new process; RSS added by the
   import and by open + one pass of queries (server RSS apart); disk; a durable small write and the fsync-family calls
   it makes (strace on the process, or on the server); CPU over 60 s idle.
7. **Repetition**: 30 untimed calls, then every query 5 times (a slow operation stops after 30 s, at least one pass);
   every run in a new container; 5 runs a config (3 for the two slowest configs at ×100). Tables: median of the runs,
   the spread (lowest–highest run) in brackets when it is over 5%. Idle CPU: run 1 of each default config only.
8. **No fake numbers**: what an engine does not have is "—", and the features only some engines have are a table of
   supported / not / how, below.

## Machines

* **Real copy** — the build server that hosts dop (KVM guest, AMD EPYC 7K62, 6 vCPU, virtio disk); every container
  capped at 3 CPUs and 6 GB at low CPU and I/O priority, next to production services: treat ±20% as noise there and
  its fsync times as this disk's. The copy (the latest pre-deploy `VACUUM INTO` file of the live profile) was read in a
  0700 temp dir and deleted after; only numbers left it, node names relabelled.
* **Synthetic ×1, ×10, ×100** — a MacBook Air M4 (10 cores, 32 GB), Docker in a colima VM (6 CPUs, 12 GB), every
  container capped at 4 CPUs and 8 GB. The VM's disk acknowledges fsync from the host's cache: count the fsync calls
  there, take the latency from the real-copy run. ×1 = the live profile's shape (430 facts of ~210 characters and
  630 chunks of ~1 900 on 27 nodes; texts from a word chain over this repository's design documents), ×10 and ×100 new
  items in the same shape.

Versions (pinned in `bench/compare/docker/`): kurwa-core 0.1.0 (main 51e8da9 on the Mac; addon of 7ab4b8c, the same core,
on the build server), `@lancedb/lancedb` 0.42.1 with apache-arrow 21.2.0, sqlite-vec 0.1.9 in SQLite 3.54.1
(`node:sqlite`, Node 22.24.0) and SQLite 3.40.1 (Python 3.12.16), chromadb 1.5.9, Qdrant 1.21.0 with qdrant-client
1.21.0 and FastEmbed 0.10.0.

## Results: real copy (×1)

<!-- report:real -->
Machine: build server: KVM guest, AMD EPYC 7K62, 6 vCPU, containers 3 CPUs at low priority. Versions: @lancedb/lancedb 0.42.1 (apache-arrow 21.2.0); chromadb 1.5.9 (PersistentClient); chromadb 1.5.9 (chroma run server, HttpClient); kurwa-core 0.1.0 (7ab4b8c); qdrant-client 1.21.0, local mode (no server), fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25), gRPC; sqlite-vec v0.1.9 (npm 0.1.9) in SQLite 3.54.1 (node:sqlite, Node 22.24.0); sqlite-vec v0.1.9 in SQLite 3.40.1 (Python sqlite3).

Baseline node v22.24.0 alone: RSS 42.5 MB, idle CPU 0 ms in 60 s.  
Baseline python 3.12.16 alone: RSS 24.7 MB, idle CPU 40 ms in 60 s.  

| engine | vector p50 | vector p99 | recall@10 | filtered p50 | filtered p99 | filtered recall@10 | full text p50 | full text p99 | same top-10 as FTS5 | hybrid p50 | hybrid p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 210 µs (209–239) | 292 µs (279–356) | 0.990 | 166 µs (163–208) | 318 µs (280–331) | 0.999 | 42.3 µs (40.3–47.8) | 100 µs (85.9–113) | 0.89 | 371 µs (365–384) | 523 µs (490–588) |
| LanceDB (Node, embedded) | 2.62 ms (2.37–2.78) | 7.14 ms (7.02–13.8) | 1.000 | 3.60 ms (3.18–3.82) | 8.21 ms (7.60–18.4) | 1.000 | 1.56 ms (1.37–1.68) | 4.92 ms (4.36–5.06) | 0.88 | 4.70 ms (4.40–4.81) | 10.9 ms (10.8–16.7) |
| LanceDB tuned | 2.84 ms (2.40–3.13) | 8.45 ms (6.84–13.3) | 1.000 | 2.64 ms (2.43–2.95) | 7.22 ms (6.43–7.68) | 1.000 | 1.53 ms (1.45–1.71) | 5.60 ms (4.22–5.86) | 0.88 | 4.60 ms (4.35–4.99) | 11.7 ms (10.5–13.6) |
| sqlite-vec + FTS5 (Node) | 1.06 ms (1.03–1.15) | 1.71 ms (1.29–2.46) | 1.000 | 895 µs (821–911) | 1.30 ms (1.18–1.47) | 1.000 | 753 µs | 2.09 ms (2.03–2.14) | 1.00 | 2.10 ms (2.07–2.19) | 3.83 ms (3.50–3.97) |
| sqlite-vec tuned | 11.6 ms | 17.4 ms (16.9–18.8) | 1.000 | 490 µs (451–531) | 727 µs (659–858) | 1.000 | 732 µs (727–796) | 2.04 ms (1.99–2.33) | 1.00 | 13.8 ms (13.5–14.3) | 20.2 ms (19.6–21.3) |
| sqlite-vec + FTS5 (Python) | 1.21 ms (1.16–1.27) | 1.78 ms (1.55–1.87) | 1.000 | 998 µs | 1.63 ms (1.42–1.85) | 1.000 | 920 µs | 2.36 ms (2.28–2.61) | 1.00 | 2.47 ms (2.45–2.61) | 4.22 ms (4.00–4.72) |
| Chroma persistent (Python) | 1.06 ms (1.03–1.11) | 3.27 ms (2.64–4.47) | 0.989 | 1.68 ms (1.60–1.79) | 5.78 ms (4.55–7.12) | 1.000 | — | — | — | — | — |
| Chroma persistent tuned | 1.19 ms (1.16–1.27) | 3.33 ms (3.09–5.34) | 1.000 | 1.64 ms (1.54–1.72) | 4.64 ms (4.25–6.24) | 1.000 | — | — | — | — | — |
| Chroma server (HTTP) | 2.33 ms (2.21–2.59) | 6.88 ms (6.18–7.38) | 0.989 | 3.11 ms (2.96–3.69) | 9.62 ms (9.58–17.2) | 1.000 | — | — | — | — | — |
| Qdrant server (gRPC) | 957 µs (948–1021) | 2.79 ms (2.43–3.35) | 1.000 | 2.18 ms | 5.51 ms (5.26–8.76) | 1.000 | 987 µs (926–1115) | 3.42 ms (2.50–5.60) | 0.80 | 1.28 ms (1.24–1.35) | 4.43 ms (2.89–5.86) |
| Qdrant server tuned (gRPC) | 970 µs (889–1001) | 2.43 ms (2.24–3.77) | 1.000 | 921 µs (887–953) | 3.29 ms (2.54–4.93) | 1.000 | 951 µs (874–982) | 3.12 ms (2.37–4.68) | 0.80 | 1.34 ms (1.28–1.49) | 4.53 ms (3.61–4.88) |
| Qdrant server (HTTP) | 1.63 ms (1.56–1.70) | 4.63 ms (4.01–4.84) | 1.000 | 2.96 ms | 8.94 ms (6.63–13.4) | 1.000 | 1.50 ms (1.41–1.59) | 4.53 ms (3.95–6.92) | 0.80 | 1.82 ms (1.77–1.99) | 5.03 ms (4.54–11.0) |
| Qdrant local mode (Python) | 691 µs (672–720) | 1.02 ms (0.98–1.06) | 1.000 | 14.3 ms (14.1–14.9) | 23.0 ms (22.5–26.5) | 1.000 | 4.30 ms (4.20–4.46) | 9.91 ms (9.31–11.7) | 0.80 | 7.06 ms | 13.7 ms (13.0–16.2) |

| engine | ingest | index build after | import | open + first query | RSS: import | RSS: open + queries | disk | durable write p50 | durable write p99 | fsync-family calls a write | idle CPU, 60 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 199 ms (196–226) | — | 2.42 ms (2.39–2.64) | 11.2 ms (10.8–11.7) | 2.02 MB | 12.0 MB | 2.08 MB | 155 µs (146–170) | 443 µs (220–792) | 1 fdatasync | 10.0 ms |
| LanceDB (Node, embedded) | 59.4 ms (58.2–61.7) | 103 ms (91.3–118) | 133 ms (121–148) | 23.8 ms (22.2–45.8) | 31.8 MB | 113 MB (110–117) | 9.52 MB | 3.09 ms (2.75–3.18) | 9.29 ms (8.41–12.5) | 0 | 50.0 ms |
| LanceDB tuned | 62.2 ms (59.1–64.4) | 101 ms (96.8–108) | 134 ms (125–146) | 26.5 ms (22.6–34.7) | 31.8 MB | 108 MB | 9.54 MB | 3.10 ms (2.67–3.31) | 12.1 ms (9.18–14.3) | 0 | — |
| sqlite-vec + FTS5 (Node) | 122 ms (115–129) | — | 5.66 ms (5.54–11.2) | 6.69 ms (6.41–14.5) | 1.63 MB (1.62–1.70) | 11.6 MB | 4.33 MB | 1.33 ms (1.27–1.42) | 2.85 ms (2.46–3.87) | 4 fsync | 0.00 ms |
| sqlite-vec tuned | 307 ms (296–319) | — | 5.89 ms (5.71–12.3) | 19.5 ms (18.7–19.9) | 1.63 MB | 11.7 MB | 29.6 MB | 202 µs (184–228) | 933 µs (683–1376) | 1 fsync | — |
| sqlite-vec + FTS5 (Python) | 141 ms (134–188) | — | 6.40 ms (5.39–11.4) | 5.35 ms (4.70–37.2) | 1.29 MB (1.25–1.35) | 3.97 MB | 4.33 MB | 1.03 ms (0.95–1.14) | 2.29 ms (1.87–2.57) | 4 fdatasync | 0.00 ms |
| Chroma persistent (Python) | 1026 ms (942–1122) | — | 896 ms (853–1074) | 101 ms (86.3–120) | 49.3 MB | 33.7 MB (33.1–36.6) | 14.6 MB | 9.64 ms (8.35–10.8) | 22.8 ms (20.8–33.1) | 8 fsync | 0.00 ms |
| Chroma persistent tuned | 1143 ms (1012–1145) | — | 853 ms (818–985) | 90.7 ms (84.5–94.7) | 49.2 MB | 36.0 MB (33.4–37.3) | 14.7 MB | 8.64 ms (8.19–10.3) | 25.0 ms (18.4–35.9) | 8 fsync | — |
| Chroma server (HTTP) | 1120 ms (929–1362) | — | 901 ms (825–966) | 1248 ms (1175–1430) | 49.4 MB | 9.37 MB + server 124 MB | 14.6 MB | 11.2 ms (10.1–11.7) | 28.0 ms (26.2–45.1) | 8 fsync | 0.00 ms + server 0.00 ms |
| Qdrant server (gRPC) | 827 ms (783–862) | 2.18 ms (1.86–4.09) | 1694 ms (1663–1758) | 210 ms (197–258) | 105 MB | 10.1 MB + server 163 MB | 6.60 MB | 1.02 ms (0.94–1.17) | 3.85 ms (2.69–4.18) | 0.03 fsync, 1 msync | 20.0 ms + server 50.0 ms |
| Qdrant server tuned (gRPC) | 875 ms (799–902) | 2.75 ms (2.03–3.92) | 1694 ms (1618–1805) | 221 ms (210–248) | 104 MB | 10.1 MB + server 172 MB | 6.73 MB | 1.06 ms (0.98–1.20) | 3.19 ms (2.52–5.92) | 0.03 fsync, 1 msync | — |
| Qdrant server (HTTP) | 902 ms | 8.47 ms (8.13–10.6) | 1736 ms (1716–1821) | 200 ms (188–239) | 104 MB | 6.25 MB + server 159 MB | 6.60 MB | 1.62 ms (1.59–1.69) | 4.15 ms (3.61–12.9) | 0.03 fsync, 1 msync | — |
| Qdrant local mode (Python) | 2646 ms (2564–2910) | — | 1691 ms (1632–1850) | 140 ms (136–147) | 104 MB | 32.9 MB | 5.87 MB | 1.21 ms (1.16–1.26) | 2.07 ms (1.82–2.86) | 4 fdatasync | 0.00 ms |
<!-- /report -->

## Results: synthetic ×1

<!-- report:mac-x1 -->
Machine: MacBook Air M4 (10 cores, 32 GB), Docker in a colima VM: 6 CPUs, 12 GB; containers 4 CPUs, 8 GB. Versions: @lancedb/lancedb 0.42.1 (apache-arrow 21.2.0); chromadb 1.5.9 (PersistentClient); chromadb 1.5.9 (chroma run server, HttpClient); kurwa-core 0.1.0 (51e8da9); qdrant-client 1.21.0, local mode (no server), fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25), gRPC; sqlite-vec v0.1.9 (npm 0.1.9) in SQLite 3.54.1 (node:sqlite, Node 22.24.0); sqlite-vec v0.1.9 in SQLite 3.40.1 (Python sqlite3).

Baseline node v22.24.0 alone: RSS 42.6 MB, idle CPU 0 ms in 60 s.  
Baseline python 3.12.16 alone: RSS 24.5 MB, idle CPU 280 ms in 60 s.  

| engine | vector p50 | vector p99 | recall@10 | filtered p50 | filtered p99 | filtered recall@10 | full text p50 | full text p99 | same top-10 as FTS5 | hybrid p50 | hybrid p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 50.7 µs | 65.5 µs (61.3–103) | 0.971 | 53.0 µs (50.8–77.4) | 69.2 µs (67.0–93.1) | 0.998 | 19.4 µs (19.0–20.0) | 30.6 µs (27.6–38.6) | 0.79 | 138 µs | 162 µs (161–203) |
| LanceDB (Node, embedded) | 763 µs | 1.17 ms (1.08–1.25) | 1.000 | 966 µs | 1.12 ms (1.11–1.22) | 1.000 | 503 µs | 599 µs (586–616) | 0.75 | 1.25 ms | 2.08 ms (2.07–2.63) |
| LanceDB tuned | 767 µs | 1.15 ms (1.05–1.19) | 1.000 | 756 µs | 897 µs (862–1074) | 1.000 | 504 µs | 587 µs | 0.75 | 1.25 ms | 2.11 ms |
| sqlite-vec + FTS5 (Node) | 295 µs | 322 µs (313–340) | 1.000 | 192 µs | 291 µs | 1.000 | 282 µs | 591 µs | 1.00 | 702 µs | 1.03 ms |
| sqlite-vec tuned | 4.12 ms | 4.62 ms (4.48–5.55) | 1.000 | 155 µs | 228 µs | 1.000 | 283 µs | 590 µs | 1.00 | 4.75 ms | 5.66 ms (5.39–6.26) |
| sqlite-vec + FTS5 (Python) | 343 µs (322–353) | 365 µs (353–398) | 1.000 | 244 µs | 376 µs | 1.000 | 348 µs | 668 µs | 1.00 | 869 µs | 1.20 ms |
| Chroma persistent (Python) | 432 µs | 462 µs | 0.756 | 649 µs | 1.08 ms | 0.949 | — | — | — | — | — |
| Chroma persistent tuned | 551 µs | 588 µs (578–614) | 0.995 | 666 µs | 1.25 ms | 1.000 | — | — | — | — | — |
| Chroma server (HTTP) | 820 µs | 922 µs (902–1066) | 0.769 | 1.05 ms | 1.59 ms (1.48–1.60) | 0.978 | — | — | — | — | — |
| Qdrant server (gRPC) | 263 µs | 329 µs (307–338) | 1.000 | 557 µs (556–589) | 635 µs (621–657) | 1.000 | 274 µs | 313 µs | 0.66 | 360 µs | 405 µs (395–433) |
| Qdrant server tuned (gRPC) | 266 µs | 331 µs (306–342) | 1.000 | 252 µs | 297 µs | 1.000 | 271 µs | 319 µs (298–342) | 0.66 | 363 µs | 402 µs (398–443) |
| Qdrant server (HTTP) | 454 µs | 561 µs | 1.000 | 770 µs | 883 µs (873–1123) | 1.000 | 426 µs | 532 µs (526–554) | 0.66 | 517 µs | 624 µs (614–802) |
| Qdrant local mode (Python) | 270 µs | 289 µs (283–405) | 1.000 | 4.05 ms | 4.28 ms (4.16–4.38) | 1.000 | 1.07 ms | 1.57 ms | 0.66 | 1.66 ms | 2.17 ms |

| engine | ingest | index build after | import | open + first query | RSS: import | RSS: open + queries | disk | durable write p50 | durable write p99 | fsync-family calls a write | idle CPU, 60 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 65.5 ms (63.9–76.9) | — | 3.10 ms (2.67–3.34) | 4.76 ms (4.25–10.9) | 1.90 MB | 6.54 MB | 2.32 MB | 49.4 µs (44.2–60.1) | 76.4 µs (56.4–94.0) | 1 fdatasync | 0.00 ms |
| LanceDB (Node, embedded) | 18.2 ms (17.7–28.1) | 41.5 ms (40.7–47.4) | 38.8 ms (37.6–61.3) | 8.39 ms (8.25–16.5) | 39.2 MB | 144 MB | 9.40 MB | 966 µs | 1.04 ms (1.02–1.30) | 0 | 80.0 ms |
| LanceDB tuned | 18.2 ms (17.9–19.8) | 43.3 ms | 38.6 ms | 8.07 ms | 39.2 MB | 141 MB | 9.41 MB | 950 µs | 1.03 ms (1.01–1.06) | 0 | — |
| sqlite-vec + FTS5 (Node) | 33.7 ms (32.2–37.5) | — | 4.85 ms (4.20–5.23) | 3.31 ms (3.22–3.53) | 1.64 MB | 10.5 MB | 4.54 MB | 326 µs (318–500) | 1.62 ms (0.58–4.46) | 4 fsync | 0.00 ms |
| sqlite-vec tuned | 77.5 ms (74.2–105) | — | 4.63 ms (4.27–4.66) | 8.91 ms (8.72–10.1) | 1.63 MB | 10.5 MB | 29.8 MB | 55.6 µs (54.3–58.8) | 166 µs (160–218) | 1 fsync | — |
| sqlite-vec + FTS5 (Python) | 67.9 ms (50.1–82.0) | — | 5.26 ms (2.39–5.66) | 2.65 ms (1.45–2.93) | 1.32 MB | 3.68 MB | 4.54 MB | 337 µs (326–406) | 1.76 ms (1.11–3.32) | 4 fdatasync | 0.00 ms |
| Chroma persistent (Python) | 413 ms | — | 282 ms (272–301) | 26.4 ms (26.1–27.6) | 49.0 MB | 26.2 MB | 14.5 MB | 2.48 ms (2.44–2.63) | 3.29 ms (3.21–4.33) | 8 fsync | 0.00 ms |
| Chroma persistent tuned | 445 ms | — | 287 ms (267–305) | 26.3 ms | 49.0 MB | 26.3 MB | 14.7 MB | 2.50 ms (2.42–2.61) | 3.33 ms (3.22–3.43) | 8 fsync | — |
| Chroma server (HTTP) | 421 ms | — | 280 ms (271–304) | 408 ms (372–437) | 49.0 MB | 8.57 MB (7.86–8.59) + server 119 MB | 14.5 MB | 2.81 ms | 3.75 ms (3.73–4.03) | 8 fsync | 0.00 ms + server 0.00 ms |
| Qdrant server (gRPC) | 239 ms | 0.63 ms (0.57–0.80) | 518 ms (486–527) | 94.2 ms (89.8–115) | 104 MB | 10.2 MB + server 181 MB | 7.27 MB | 264 µs | 634 µs (622–713) | 0.03 fsync, 1 msync | 20.0 ms + server 70.0 ms |
| Qdrant server tuned (gRPC) | 250 ms (246–282) | 0.70 ms (0.64–0.88) | 500 ms (482–518) | 90.5 ms (88.3–98.3) | 104 MB | 10.2 MB + server 193 MB | 7.34 MB | 264 µs (263–277) | 630 µs (615–722) | 0.03 fsync, 1 msync | — |
| Qdrant server (HTTP) | 260 ms | 2.67 ms (2.57–2.72) | 515 ms (485–538) | 67.3 ms | 104 MB | 6.05 MB + server 178 MB | 7.42 MB | 429 µs | 806 µs (795–1341) | 0.03 fsync, 1 msync | — |
| Qdrant local mode (Python) | 829 ms (751–890) | — | 520 ms (486–525) | 42.3 ms (41.9–44.7) | 104 MB | 34.2 MB | 6.33 MB | 334 µs (321–340) | 1.08 ms (0.36–1.64) | 4 fdatasync | 10.0 ms |
<!-- /report -->

## Results: synthetic ×10

<!-- report:mac-x10 -->
Machine: MacBook Air M4 (10 cores, 32 GB), Docker in a colima VM: 6 CPUs, 12 GB; containers 4 CPUs, 8 GB. Versions: @lancedb/lancedb 0.42.1 (apache-arrow 21.2.0); chromadb 1.5.9 (PersistentClient); chromadb 1.5.9 (chroma run server, HttpClient); kurwa-core 0.1.0 (51e8da9); qdrant-client 1.21.0, local mode (no server), fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25), gRPC; sqlite-vec v0.1.9 (npm 0.1.9) in SQLite 3.54.1 (node:sqlite, Node 22.24.0); sqlite-vec v0.1.9 in SQLite 3.40.1 (Python sqlite3).


| engine | vector p50 | vector p99 | recall@10 | filtered p50 | filtered p99 | filtered recall@10 | full text p50 | full text p99 | same top-10 as FTS5 | hybrid p50 | hybrid p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 394 µs | 416 µs | 0.978 | 491 µs | 691 µs | 0.991 | 144 µs | 231 µs | 0.76 | 1.42 ms | 1.58 ms |
| LanceDB (Node, embedded) | 3.37 ms | 4.01 ms (3.93–4.14) | 1.000 | 3.07 ms | 4.13 ms (4.06–4.51) | 1.000 | 565 µs | 850 µs | 0.70 | 3.38 ms | 4.70 ms (4.57–5.54) |
| LanceDB tuned | 3.36 ms (3.01–3.40) | 3.93 ms (3.56–4.39) | 1.000 | 796 µs (788–841) | 1.78 ms (1.58–2.02) | 1.000 | 574 µs | 862 µs (855–1015) | 0.70 | 3.40 ms (3.15–3.42) | 4.74 ms (4.20–5.18) |
| sqlite-vec + FTS5 (Node) | 2.11 ms (2.10–2.80) | 2.25 ms (2.23–2.96) | 1.000 | 1.25 ms | 2.36 ms (2.32–2.77) | 1.000 | 1.99 ms | 4.93 ms | 1.00 | 4.44 ms (4.42–5.12) | 7.48 ms (7.46–8.26) |
| sqlite-vec tuned | 7.29 ms | 8.62 ms (7.90–9.66) | 1.000 | 190 µs (186–197) | 1.84 ms (1.81–1.92) | 1.000 | 1.99 ms | 4.90 ms | 1.00 | 11.0 ms | 14.1 ms |
| sqlite-vec + FTS5 (Python) | 2.53 ms | 2.88 ms (2.83–3.01) | 1.000 | 1.55 ms | 2.84 ms | 1.000 | 2.83 ms | 6.23 ms | 1.00 | 5.61 ms | 9.14 ms |
| Chroma persistent (Python) | 539 µs | 617 µs | 0.430 | 2.95 ms | 10.1 ms | 0.918 | — | — | — | — | — |
| Chroma persistent tuned | 1.09 ms | 1.23 ms (1.21–1.35) | 0.898 | 3.17 ms | 10.9 ms | 0.984 | — | — | — | — | — |
| Chroma server (HTTP) | 956 µs | 1.10 ms (1.07–1.32) | 0.467 | 3.49 ms | 9.86 ms | 0.909 | — | — | — | — | — |
| Qdrant server (gRPC) | 400 µs | 435 µs (431–671) | 1.000 | 3.52 ms | 3.77 ms | 1.000 | 310 µs | 346 µs | 0.54 | 530 µs | 613 µs (556–683) |
| Qdrant server tuned (gRPC) | 402 µs | 442 µs | 1.000 | 297 µs | 403 µs | 1.000 | 294 µs | 347 µs | 0.54 | 525 µs | 589 µs |
| Qdrant server (HTTP) | 587 µs | 731 µs (706–743) | 1.000 | 3.71 ms | 3.99 ms (3.93–4.72) | 1.000 | 455 µs | 564 µs (555–588) | 0.54 | 671 µs | 822 µs (791–855) |
| Qdrant local mode (Python) | 2.20 ms | 39.5 ms | 1.000 | 82.3 ms | 102 ms | 1.000 | 12.2 ms | 18.5 ms | 0.54 | 23.2 ms | 68.0 ms |

| engine | ingest | index build after | import | open + first query | RSS: import | RSS: open + queries | disk | durable write p50 | durable write p99 | fsync-family calls a write | idle CPU, 60 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 614 ms | — | 2.23 ms | 24.4 ms | 1.90 MB | 41.6 MB | 22.4 MB | 50.3 µs (46.6–52.7) | 69.2 µs (56.4–73.8) | 1 fdatasync | — |
| LanceDB (Node, embedded) | 92.5 ms | 255 ms (245–270) | 38.3 ms | 13.7 ms (13.2–14.2) | 39.2 MB | 384 MB (381–442) | 26.3 MB | 960 µs | 1.02 ms | 0 | — |
| LanceDB tuned | 92.7 ms | 259 ms | 37.6 ms | 13.3 ms (13.1–15.4) | 39.2 MB | 386 MB (349–398) | 26.3 MB | 957 µs | 1.01 ms | 0 | — |
| sqlite-vec + FTS5 (Node) | 297 ms | — | 4.90 ms (4.53–5.29) | 6.43 ms (6.33–7.58) | 1.64 MB | 12.0 MB | 34.6 MB | 341 µs | 1.53 ms (0.55–4.34) | 4 fsync | — |
| sqlite-vec tuned | 405 ms | — | 4.52 ms (3.22–4.66) | 13.1 ms (11.0–13.3) | 1.64 MB | 11.9 MB | 58.8 MB | 56.6 µs (55.6–60.1) | 170 µs (166–178) | 1 fsync | — |
| sqlite-vec + FTS5 (Python) | 350 ms | — | 5.15 ms (4.65–5.25) | 7.73 ms (7.50–8.09) | 1.32 MB | 3.63 MB | 34.6 MB | 320 µs (305–336) | 1.17 ms (0.39–1.71) | 4 fdatasync | — |
| Chroma persistent (Python) | 4862 ms | — | 300 ms (269–308) | 32.5 ms | 49.0 MB | 47.4 MB | 117 MB | 2.52 ms | 3.62 ms (3.33–4.02) | 8 fsync | — |
| Chroma persistent tuned | 5610 ms | — | 284 ms (265–300) | 34.4 ms (33.2–36.7) | 49.0 MB | 48.7 MB | 118 MB | 2.51 ms | 3.66 ms (3.21–5.33) | 8 fsync | — |
| Chroma server (HTTP) | 4947 ms | — | 272 ms (262–309) | 404 ms (377–411) | 49.0 MB | 8.57 MB (7.87–8.60) + server 143 MB (142–150) | 117 MB | 2.89 ms (2.87–3.02) | 3.75 ms (3.69–4.50) | 8 fsync | — |
| Qdrant server (gRPC) | 1577 ms | 0.64 ms (0.59–0.68) | 496 ms (491–528) | 179 ms | 104 MB | 10.2 MB + server 262 MB | 68.6 MB | 276 µs (272–300) | 651 µs (619–783) | 0.03 fsync, 1 msync | — |
| Qdrant server tuned (gRPC) | 1587 ms | 0.75 ms (0.72–0.84) | 493 ms (489–529) | 310 ms (301–337) | 104 MB | 10.2 MB + server 279 MB | 68.2 MB | 267 µs | 632 µs (605–650) | 0.03 fsync, 1 msync | — |
| Qdrant server (HTTP) | 1717 ms | 2.47 ms (2.43–3.11) | 493 ms (484–517) | 74.9 ms (73.8–78.1) | 104 MB | 6.09 MB + server 248 MB | 68.6 MB | 440 µs | 866 µs (818–888) | 0.06 fsync, 1 msync | — |
| Qdrant local mode (Python) | 7605 ms (7221–7641) | — | 500 ms (483–553) | 411 ms (404–435) | 104 MB | 302 MB | 62.4 MB | 321 µs (308–329) | 779 µs (668–1342) | 4 fdatasync | — |
<!-- /report -->

## Results: synthetic ×100

<!-- report:mac-x100 -->
Machine: MacBook Air M4 (10 cores, 32 GB), Docker in a colima VM: 6 CPUs, 12 GB; containers 4 CPUs, 8 GB. Versions: @lancedb/lancedb 0.42.1 (apache-arrow 21.2.0); chromadb 1.5.9 (PersistentClient); chromadb 1.5.9 (chroma run server, HttpClient); kurwa-core 0.1.0 (51e8da9); qdrant-client 1.21.0, local mode (no server), fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25); qdrant-client 1.21.0, qdrant 1.21.0, fastembed 0.10.0 (Qdrant/bm25), gRPC; sqlite-vec v0.1.9 (npm 0.1.9) in SQLite 3.54.1 (node:sqlite, Node 22.24.0); sqlite-vec v0.1.9 in SQLite 3.40.1 (Python sqlite3).

Baseline node v22.24.0 alone: RSS 42.6 MB, idle CPU 0 ms in 60 s.  
Baseline python 3.12.16 alone: RSS 24.5 MB, idle CPU 320 ms in 60 s.  

| engine | vector p50 | vector p99 | recall@10 | filtered p50 | filtered p99 | filtered recall@10 | full text p50 | full text p99 | same top-10 as FTS5 | hybrid p50 | hybrid p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 4.09 ms | 4.26 ms (4.20–4.62) | 0.987 | 12.7 ms (12.6–15.0) | 18.4 ms (17.7–22.5) | 0.991 | 1.51 ms | 2.38 ms | 0.72 | 16.8 ms | 18.4 ms |
| LanceDB (Node, embedded) | 34.7 ms | 39.0 ms (37.6–39.6) | 1.000 | 32.8 ms | 41.2 ms | 1.000 | 973 µs | 3.15 ms (3.06–3.29) | 0.66 | 33.9 ms | 38.0 ms (36.7–38.7) |
| LanceDB tuned | 1.83 ms | 2.59 ms (2.50–2.77) | 0.611 | 1.41 ms | 2.14 ms (2.12–2.25) | 0.842 | 978 µs | 3.10 ms | 0.66 | 1.53 ms (1.46–1.54) | 3.84 ms |
| sqlite-vec + FTS5 (Node) | 24.1 ms (23.1–25.6) | 25.1 ms (24.2–27.1) | 1.000 | 15.0 ms | 27.0 ms (26.9–28.4) | 1.000 | 19.2 ms | 45.9 ms | 1.00 | 45.2 ms (44.2–47.4) | 72.0 ms (68.8–72.5) |
| sqlite-vec tuned | 33.6 ms (33.2–35.3) | 35.1 ms (34.9–37.2) | 1.000 | 229 µs (227–265) | 16.7 ms (16.5–17.6) | 1.000 | 19.2 ms | 45.9 ms | 1.00 | 56.0 ms | 83.6 ms |
| sqlite-vec + FTS5 (Python) | 32.6 ms (27.3–33.8) | 36.1 ms (30.0–38.7) | 1.000 | 19.5 ms (18.9–20.1) | 33.1 ms | 1.000 | 27.9 ms | 59.5 ms | 1.00 | 58.2 ms | 89.6 ms |
| Chroma persistent (Python) | 729 µs | 948 µs (909–975) | 0.325 | 39.6 ms | 103 ms | 0.842 | — | — | — | — | — |
| Chroma persistent tuned | 2.75 ms | 3.88 ms (3.80–4.03) | 0.836 | 48.9 ms | 109 ms | 0.969 | — | — | — | — | — |
| Chroma server (HTTP) | 1.19 ms | 1.43 ms (1.39–1.47) | 0.303 | 40.3 ms | 94.4 ms | 0.835 | — | — | — | — | — |
| Qdrant server (gRPC) | 496 µs | 602 µs (573–691) | 0.705 | 63.7 ms | 66.2 ms (65.1–68.6) | 0.886 | 380 µs (362–382) | 504 µs | 0.45 | 664 µs | 861 µs |
| Qdrant server tuned (gRPC) | 392 µs | 451 µs (424–580) | 0.700 | 313 µs | 488 µs (475–505) | 0.910 | 395 µs | 513 µs | 0.45 | 588 µs | 735 µs (722–951) |
| Qdrant server (HTTP) | 681 µs | 844 µs (828–896) | 0.709 | 62.3 ms | 67.3 ms (63.9–67.6) | 0.886 | 534 µs | 687 µs (671–752) | 0.45 | 836 µs | 1.05 ms (1.03–1.15) |
| Qdrant local mode (Python) | 54.6 ms (52.5–55.8) | 77.8 ms | 1.000 | 439 ms | 603 ms (588–626) | 1.000 | 130 ms | 187 ms | 0.45 | 200 ms | 261 ms |

| engine | ingest | index build after | import | open + first query | RSS: import | RSS: open + queries | disk | durable write p50 | durable write p99 | fsync-family calls a write | idle CPU, 60 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 7117 ms | — | 2.24 ms (2.05–2.34) | 258 ms (256–299) | 1.90 MB | 381 MB | 233 MB | 51.2 µs (44.8–57.2) | 75.7 µs (58.4–97.7) | 1 fdatasync | 0.00 ms |
| LanceDB (Node, embedded) | 699 ms | 1831 ms | 37.0 ms (35.7–44.4) | 45.2 ms (43.6–47.0) | 39.1 MB | 869 MB (826–913) | 194 MB | 979 µs (717–986) | 1.05 ms | 0 | 90.0 ms |
| LanceDB tuned | 711 ms (703–772) | 7220 ms | 38.1 ms (37.1–39.4) | 11.8 ms (11.1–12.5) | 39.4 MB | 139 MB (135–142) | 196 MB | 988 µs | 1.05 ms | 0 | — |
| sqlite-vec + FTS5 (Node) | 3847 ms (3816–4046) | — | 4.53 ms (3.02–4.61) | 27.9 ms (25.5–28.8) | 1.62 MB | 12.3 MB | 337 MB | 344 µs (336–367) | 1.45 ms (0.57–4.28) | 4 fsync | 0.00 ms |
| sqlite-vec tuned | 4307 ms | — | 4.48 ms (3.55–4.58) | 39.1 ms (38.2–40.4) | 1.64 MB | 12.3 MB | 354 MB | 60.0 µs (50.0–61.8) | 1.48 ms (0.16–1.49) | 1 fsync | — |
| sqlite-vec + FTS5 (Python) | 4674 ms (4578–4865) | — | 4.67 ms (3.63–5.56) | 43.2 ms (33.3–80.1) | 1.32 MB | 4.00 MB | 337 MB | 333 µs (321–343) | 1.29 ms (0.37–1.52) | 4 fdatasync | 0.00 ms |
| Chroma persistent (Python) | 60114 ms | — | 298 ms (282–305) | 90.1 ms (86.6–126) | 49.0 MB | 197 MB (197–214) | 1076 MB | 2.66 ms (2.50–3.87) | 3.78 ms (3.32–6.16) | 8 fsync | 0.00 ms |
| Chroma persistent tuned | 88288 ms | — | 289 ms (263–307) | 92.7 ms (90.7–96.4) | 49.0 MB | 210 MB (208–220) | 1089 MB | 2.60 ms | 3.65 ms (3.49–4.40) | 8 fsync | — |
| Chroma server (HTTP) | 60817 ms | — | 312 ms (267–315) | 453 ms (426–474) | 49.0 MB | 7.86 MB (7.86–8.60) + server 305 MB | 1076 MB | 2.99 ms | 3.82 ms (3.77–4.69) | 8 fsync | 0.00 ms + server 0.00 ms |
| Qdrant server (gRPC) | 16768 ms (16320–17193) | 5030 ms (4103–6935) | 525 ms (500–543) | 141 ms (131–152) | 104 MB | 10.2 MB + server 452 MB | 423 MB | 269 µs | 677 µs (663–948) | 0.03 fsync, 1 msync | 40.0 ms + server 80.0 ms |
| Qdrant server tuned (gRPC) | 16438 ms (16031–17155) | 2545 ms (2307–3272) | 528 ms (494–576) | 165 ms (122–1810) | 104 MB | 10.2 MB + server 391 MB (355–1798) | 453 MB (452–1844) | 267 µs | 944 µs (645–972) | 0.03 fsync, 1 msync | — |
| Qdrant server (HTTP) | 17966 ms | 5585 ms | 519 ms (486–540) | 139 ms (128–144) | 104 MB | 6.10 MB + server 446 MB | 423 MB | 433 µs | 1.12 ms (1.04–1.18) | 0.03 fsync, 1 msync | — |
| Qdrant local mode (Python) | 118014 ms (90411–134078) | 0.53 ms (0.38–0.56) | 529 ms (503–535) | 5277 ms | 104 MB | 2857 MB | 622 MB | 345 µs | 1.19 ms (1.10–1.22) | 4 fdatasync | 0.00 ms |
<!-- /report -->

## After: search speed work (2026-12-26)

Three changes the ×100 rows asked for, one PR each, each measured again on the same datasets (the synthetic sets are
regenerated byte for byte from the design documents of e21accf, the commit this benchmark was run on; recall@10 of
the unchanged scans matches the tables above to three digits), on the same machines, 5 runs. Only KurwaDB is run
again; the other engines' numbers are those above. JSON: `bench/compare/results/after-<step>-*`.

**Step 1 — filter first**: a filtered search takes the ids that can pass from the field index (an `In` or
range filter is a range of the `(field, value, id)` index), intersects them across filters, and scores only those
rows: sorted into memory order when few, marked in a bitmap over the rows when many. Full text skips the postings of
records outside the set before scoring them. One side alone keeps its best k in a heap instead of sorting every
score. Answers are identical to the per-record check (tests compare both on 3 000-record collections with node,
range and combined filters, TTL, deletes and moves).

| KurwaDB, p50 | vector | recall@10 | filtered | filtered p99 | full text | hybrid | open + first query | RSS: open + queries |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| real copy, before (above) | 210 µs | 0.990 | 166 µs | 318 µs | 42.3 µs | 371 µs | 11.2 ms | 12.0 MB |
| real copy, step 1 | 172 µs | 0.990 | **53.8 µs** | 138 µs | 29.0 µs | 366 µs | 11.4 ms | 11.6 MB |
| ×1, before | 50.7 µs | 0.971 | 53.0 µs | 69.2 µs | 19.4 µs | 138 µs | 4.76 ms | 6.54 MB |
| ×1, step 1 | 37.7 µs | 0.971 | **14.7 µs** | 38.1 µs | 11.5 µs | 134 µs | 5.69 ms | 6.23 MB |
| ×10, before | 394 µs | 0.978 | 491 µs | 691 µs | 144 µs | 1.42 ms | 24.4 ms | 41.6 MB |
| ×10, step 1 | 216 µs | 0.978 | **18.9 µs** | 197 µs | 50.6 µs | 1.37 ms | 35.7 ms | 37.8 MB |
| ×100, before | 4.09 ms | 0.987 | 12.7 ms | 18.4 ms | 1.51 ms | 16.8 ms | 258 ms | 381 MB |
| ×100, step 1 | 2.04 ms | 0.987 | **38.4 µs** | 2.51 ms | 461 µs | 16.8 ms | 290 ms | 345 MB |

The real copy was taken again for the run (the live profile has grown: 1 069 items, 364 queries; recall and
agreement of the store's ranking with SQLite FTS5 in `bench/dop/search-eval.js` unchanged: 1.000 with SQLite's terms,
0.901 / 0.909 with its own analyzer, the same as the live addon on the same copy). The filtered p99 is the largest
node (52% of the records at ×100): its rows are read through a bitmap, as fast as the unfiltered scan. Open time and
RSS moved within run-to-run noise (search does not touch them).

Against the four engines after step 1: **filtered** — wins at every size (×10: 18.9 µs vs sqlite-vec partition key
190 µs and tuned Qdrant 297 µs; ×100: 38 µs vs 229 µs and 313 µs); **full text** — ×100 461 µs vs Qdrant 380 µs
(1.2× slower; was 4×), LanceDB 973 µs; **vector** ×100 still 4–5× slower than the indexes (step 3); **hybrid** ×10/×100
unchanged (step 2).

**Step 2 — top-N fusion**: a hybrid search fuses each side's best `N = max(4k, 50)` (option
`fusionDepth`) instead of every record that has a score, in collections of at least 5 000 records; below that the
complete lists are fused as before, so dop's answers (1 069 records) do not change. Full text takes its top N by
selection over the accumulated scores (a MaxScore-style pruning of the postings was tried and measured no faster
on these sets: ×100 427 vs 437 µs, ×10 59 vs 50 µs; not kept).

| KurwaDB, p50 | hybrid | hybrid p99 | top-10 agreement with complete fusion |
|---|---:|---:|---:|
| real copy, step 1 | 366 µs | 534 µs | — |
| real copy, step 2 | 372 µs | 536 µs | 1.000 (complete fusion below 5 000) |
| ×1, step 1 / step 2 | 134 / 134 µs | 234 / 159 µs | 1.000 |
| ×10, step 1 | 1.37 ms | 1.58 ms | — |
| ×10, step 2 | **282 µs** | 336 µs | 0.611 (N 50), 0.778 (N 100), 0.891 (N 200) |
| ×100, step 1 | 16.8 ms | 19.1 ms | — |
| ×100, step 2 | **2.56 ms** | 3.18 ms | 0.698 (N 50), 0.803 (N 100), 0.876 (N 200) |

What the agreement means: RRF over complete lists and over top-N lists are different functions, not an exact one
and an approximate one: with complete lists a record ranked 50th by both sides outscores one ranked 1st by one side
and absent from the other; top-N fusion (what Qdrant, LanceDB and Elasticsearch do) drops it. Neither is "the right
answer", so the table states how often the two agree. A caller that wants the old behaviour at any size sets
`fusionDepth: 0` (complete lists); `fusionDepth: 200` agrees ~0.88–0.89 at ×10/×100 for ~2× the time of N 50.

Against the four engines after step 2: **hybrid ×10** 282 µs vs tuned Qdrant 525 µs and LanceDB tuned 3.40 ms — now the
fastest; **hybrid ×100** 2.56 ms vs Qdrant 588 µs: 4× slower, the vector side's full scan (2.0 ms)
is the rest (step 3). Recall of the single sides and every other row: unchanged (bench JSON `after-2-*`).

**Step 3 — the vector index** ([ADR 0020](adr/0020-vector-index.md)): from 5 000 vectors a collection
keeps a binary code of each vector (the sign of vector − mean, 32 B at 256 numbers); a search scores the codes
against the query at 4 bits, rescores the best `max(100 × depth, rows / 32)` rows with the 8-bit rows, and measures
its own recall on one search in 256 (answered by the full scan), widening the rescored set if recall@10 drops below
0.95. The rescoring and the full scan use an i8 × i16 integer dot (×1 and the real copy, which have no codes, gain
from that alone). An HNSW graph was built and measured too: on these sets recall@10 0.33 at ef 96, 0.43 at ef 300
(×100) — like every graph index in the tables above — so it is built only on request (ADR 0020 §2).

| KurwaDB, p50 | vector | vector p99 | recall@10 | filtered | filtered p99 | hybrid | hybrid p99 | open + first query | RSS: open + queries | ingest |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| real copy, step 2 | 176 µs | 346 µs | 0.990 | 56.8 µs | 153 µs | 372 µs | 536 µs | 11.7 ms | 11.7 MB | 213 ms |
| real copy, step 3 | **91.2 µs** | 158 µs | 0.990 | 56.7 µs | 126 µs | 296 µs | 537 µs | 10.7 ms | 11.7 MB | 202 ms |
| ×1, step 2 | 37.9 µs | 56.5 µs | 0.971 | 14.8 µs | 36.5 µs | 134 µs | 159 µs | 5.45 ms | 6.23 MB | 67.2 ms |
| ×1, step 3 | **28.2 µs** | 40.2 µs | 0.971 | 14.5 µs | 30.5 µs | 125 µs | 150 µs | 4.34 ms | 6.25 MB | 64.2 ms |
| ×10, step 2 | 216 µs | 242 µs | 0.978 | 18.8 µs | 194 µs | 282 µs | 336 µs | 33.4 ms | 37.8 MB | 627 ms |
| ×10, step 3 | **102 µs** | 117 µs | 0.964 | 18.4 µs | 152 µs | **184 µs** | 231 µs | 34.1 ms | 38.1 MB | 627 ms |
| ×100, step 2 | 2.11 ms | 2.85 ms | 0.987 | 40.8 µs | 2.87 ms | 2.56 ms | 3.18 ms | 333 ms | 345 MB | 8.46 s |
| ×100, step 3 | **788 µs** | 936 µs | 0.985 | 31.6 µs | 1.90 ms | **1.42 ms** | 2.01 ms | 368 ms | 348 MB | 8.02 s |

Recall is against exact f32 search, as in the tables above (the 8-bit scan itself is 0.971 / 0.978 / 0.987). Open
time at ×100 grows by ~35 ms: the codes are not saved but made again at open (and the first searches after are the
recall samples). RSS grows by the codes (3.4 MB at ×100); the rest of ×100's 348 MB is the records and the full-text
index, not the vectors (27 MB of int8) — ADR 0020 §6 says why the memory-mapped segment of ADR 0009 is not part of
this step. The filtered p99 at ×100 is the largest node (52% of the records): its candidates go through the codes
now, and building their row bitmap from 55 000 ids is most of the 1.9 ms.

Against the four engines after step 3, ×100: **vector** 788 µs at recall 0.985 — Qdrant 392 µs at 0.700, tuned
LanceDB 1.83 ms at 0.611, tuned Chroma 2.75 ms at 0.836, sqlite-vec 24 ms at 1.000 (exact): the fastest at recall
≥ 0.95, 2× slower than Qdrant at a recall Qdrant does not reach; ×10: 102 µs vs Qdrant 400 µs (recall 0.964 vs
1.000). **Hybrid** ×100 1.42 ms vs Qdrant 588 µs (2.4× slower; was 29×), ×10 184 µs vs 525 µs. **Filtered** and
**full text** as after step 1.

## Exact vectors (2026-12-30)

[ADR 0023](adr/0023-exact-vectors.md): what the 8 bits lost is kept on disk and scores the best results again; from 20 000
vectors a hybrid search runs its halves at the same time. The other engines were not run again.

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

## Verdict per workload

Ratios are p50 of the median run; "faster" means lower latency. The real copy is the number that matters for dop
today; ×10 and ×100 say where the design stops paying.

| workload | at dop's size (real copy, 1 066 items) | ×10 (10 600, synthetic) | ×100 (106 000, synthetic) |
|---|---|---|---|
| vector top-10 | **wins**: 210 µs vs Qdrant gRPC 957 µs (4.6×), sqlite-vec 1.06 ms (5×), Chroma 1.06 ms (5×), LanceDB 2.6 ms (12×) — but recall@10 **0.990** vs 1.000 (8-bit vectors) | ties Qdrant (394 vs 400 µs); 5–9× faster than sqlite-vec and LanceDB; 1.4× faster than Chroma (539 µs, recall 0.43) | **loses to every index**: 4.1 ms vs Qdrant 0.39–0.50 ms (8–10×), Chroma 0.73 ms, LanceDB IVF_PQ 1.8 ms — at recall 0.987 vs their 0.33–0.71 on this set; still 6–13× faster than the exact scans (sqlite-vec 24 ms, LanceDB flat 35 ms, Qdrant local 54 ms) |
| filtered by node | **wins**: 166 µs vs sqlite-vec partition key 490 µs (3×), Qdrant with payload index 921 µs (5.5×), Chroma 1.6 ms (10×), LanceDB 2.6 ms (16×) | **loses** to sqlite-vec partition key (190 µs, 2.6×) and tuned Qdrant (297 µs, 1.7×); beats the defaults | **loses badly**: 12.7 ms (slower than its own unfiltered scan: every vector is checked against the filter) vs sqlite-vec 0.23 ms (55×), tuned Qdrant 0.31 ms (40×), LanceDB 1.4 ms (9×) |
| full text | **wins**: 42 µs vs FTS5 753 µs (18×), Qdrant BM25 987 µs (23×), LanceDB 1.5 ms (36×); Chroma has none locally. Same top 10 as FTS5: 0.89 (LanceDB 0.88, Qdrant 0.80) | wins: 144 µs vs Qdrant 294 µs (2×), LanceDB 565 µs (4×), FTS5 2.0 ms (14×) | **loses** to Qdrant (380 µs, 4×) and LanceDB (973 µs, 1.6×); beats FTS5 (19 ms, 13×) |
| hybrid | **wins**: 371 µs vs Qdrant 1.28 ms (3.4×), sqlite-vec + FTS5 2.1 ms (5.7×), LanceDB 4.6 ms (12×) | **loses** to Qdrant (525 µs vs 1.42 ms, 2.7×); beats LanceDB (2.4×) and sqlite (3.1×) | **loses**: 16.8 ms vs Qdrant 0.6 ms (25×), LanceDB 1.5 ms (11×); beats sqlite (45 ms) — it fuses the complete BM25 and vector lists, the others fuse top-40s |
| durable small write | **wins or ties**: 155 µs, 1 fdatasync, vs SQLite WAL 202 µs (1.3×), Qdrant 1.0 ms (6.6×, one msync), Chroma 9.6 ms (62×, 8 fsyncs); LanceDB 3.1 ms with **no** fsync observed | the same (no data-size effect) | the same |
| cold open + first query | **loses to SQLite**: 11.2 ms vs 6.7 ms (1.7×); beats LanceDB 24 ms, Chroma 101 ms, Qdrant ~210 ms (server start included) | loses to SQLite (24 vs 6.4 ms) and LanceDB (14 ms) | **loses**: 258 ms vs LanceDB tuned 12 ms, SQLite 28 ms, Chroma 90 ms, Qdrant 141 ms — it loads its whole index |
| memory (RSS added: import / open + queries) | ties SQLite: 2.0 / 12.0 MB vs 1.6 / 11.6 MB; LanceDB 32 / 113 MB, Chroma 49 / 34 MB, Qdrant client 104 / 10 MB + server 163 MB | 1.9 / 42 MB vs SQLite 12 MB, LanceDB 384 MB, Chroma 47 MB, Qdrant server 262 MB | **loses to SQLite**: 381 MB vs 12 MB (text and indexes in RAM); LanceDB 139–869 MB, Chroma 197 MB, Qdrant server 452 MB |
| disk | **wins**: 2.1 MB vs Qdrant 6.6, SQLite 4.3, LanceDB 9.5, Chroma 14.6 MB | 22 MB, the smallest | 233 MB, second after LanceDB 194 MB (SQLite 337, Qdrant 423, Chroma 1 076) |
| ingest | loses to LanceDB (59 ms) and SQLite (122 ms) at 199 ms; beats Qdrant (0.8 s) and Chroma (1.0 s) | same order | 7.1 s vs LanceDB 0.7 s (+ 1.8–7.2 s index), SQLite 3.8 s, Qdrant 17 s, Chroma 60 s |
| idle CPU, 60 s | all within noise (0–90 ms a minute; the Qdrant server 50–80 ms) | | |

**Plain verdict.** For what dop is — one agent's memory of about a thousand items, searched in-process before each
model call, with budget counters that must be on disk before the answer — KurwaDB is the fastest of the five on every
search (2.6–37×), as fast as SQLite in WAL mode on fsync'd writes and 5–60× faster than Qdrant and Chroma, and as small as
SQLite in memory. What it costs there: recall@10 0.97–0.99 instead of 1.000, and a cold start 1.7× SQLite's. The design
holds to about ×10 (10 000 items): it ties a Qdrant server on vectors and still wins full text, but already loses
filtered and hybrid searches to Qdrant and sqlite-vec's partition keys. At ×100 (100 000 items) it is the wrong
engine as built: no vector index, a filter checked vector by vector, full-list fusion and everything in RAM make it
1.6–55× slower than the indexed engines and 30× SQLite's memory. Those are the known items of ADR 0009 (vector tiers,
mmap) plus two new ones from this run: an index-driven pre-filter for selective filters and top-N (not complete-list)
fusion for hybrid search.

## What only some engines have

| | KurwaDB | SQLite (+ sqlite-vec) | LanceDB | Chroma | Qdrant |
|---|---|---|---|---|---|
| fail-closed budget counter (add with a limit, refused over it, on disk before the answer) | built in: `counterAdd` with `limit`, one fdatasync | by hand: `UPDATE … SET v = v + ? WHERE v + ? <= ?` in a transaction, check `changes()` | not as one durable step: `update` with a SQL expression is one commit, but no fsync was observed | no: read, compare and `upsert` in the application, no transaction | no: `set_payload` overwrites; read-modify-write in the application, no compare-and-set |
| hash-chained append-only log with verify | built in: chains, `chainVerify`, signed checkpoints for retention | by hand: a table, the hash computed by the application, triggers against UPDATE/DELETE | by hand; table versions are immutable (time travel), not hash-linked | no | no |
| TTL / expiry | built in: per record, per schema, TTL cache | by hand: a column and a delete job | no (delete by predicate) | no | no point TTL in the docs (a scheduled delete by filter is the advice in a community discussion) |
| multi-operation transactions | built in: puts, deletes, counters and chain rows, with conditions | yes (ACID) | each write is one atomic commit; no multi-table transaction | no | no |
| unique keys, sequences | built in | yes | no | ids only | ids only |
| ranked full text | BM25 (own analyzer; or FTS5's terms) | FTS5 (BM25) | FTS index (BM25) | no (local `where_document` is a filter) | BM25 as sparse vectors (tokenized in the client) |
| hybrid in the engine | rank fusion (complete lists) | in the application | yes, rerankers (RRF) | no (local) | prefetch + RRF/DBSF |
| index for large N | none (flat scan by design) | none in sqlite-vec 0.1.9 | IVF_PQ, IVF_HNSW_*, IVF_RQ | HNSW | HNSW + quantization, on-disk |
| built-in embedding | static model (potion-base-8M) in-process | no (separate extensions) | registry: a provider must be chosen | default ONNX model | FastEmbed in the client; inference in the managed cloud |
| replicas / cluster | designed (ADR 0016), not built | no | enterprise product | distributed deployment | yes (Raft, shards) |
| durable write before the answer (observed) | yes: 1 fdatasync | yes: 4 fsyncs (rollback journal) or 1 (WAL) | **no fsync-family call seen** | yes: 8 fsyncs | 1 msync of the WAL (+ 0.03 fsync) |

## All five again, module 0.3.0 (2026-12-31)

After the exact vectors every engine was measured again on one machine on one day: the MacBook Air M4 above, a new
synthetic set of each size (same generator and seed, texts from the design documents as they are now), 5 runs a config at
×1 and 3 at ×100, medians. The configs are the ones that did best above, not all of them. Versions: kurwa-core 0.3.0,
Qdrant 1.21.0, Chroma 1.5.9, LanceDB 0.42.1, sqlite-vec 0.1.9. JSON: `bench/compare/results/0.3.0-mac-x1` and `-x100`.

* **×1 (1 060 records):** KurwaDB is first in every search: by meaning 31.7 µs against 288 µs (Qdrant), by words 10.7 µs
  against 267 µs, both 127 µs against 395 µs, filtered 14.8 µs against 143 µs. Recall@10 is 1.000.
* **×100 (106 000 records):** Qdrant answers sooner by meaning (393 µs against 683 µs), by words (384 against 425 µs) and
  both (590 against 891 µs), at recall@10 0.718 against 0.996. Settings that make Qdrant search harder were not measured in this run. Filtered
  searches are fastest in KurwaDB, 35 µs against 306 µs.
* **Cost at ×100:** 372 MB and 356 ms to open, where sqlite-vec takes 12 MB and 29 ms.
* Durable writes are in the table for completeness: fsync in the Mac's VM is not a device flush.

×1:

| engine | vector p50 | vector p99 | recall@10 | filtered p50 | filtered p99 | filtered recall@10 | full text p50 | full text p99 | same top-10 as FTS5 | hybrid p50 | hybrid p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 31.7 µs | 43.5 µs (40.8–50.1) | 1.000 | 14.8 µs | 33.8 µs (33.2–35.9) | 1.000 | 10.7 µs | 18.0 µs (17.5–18.7) | 0.80 | 127 µs | 150 µs (147–168) |
| LanceDB (Node, embedded) | 755 µs | 1.20 ms (1.14–1.25) | 1.000 | 969 µs (952–1007) | 1.15 ms (1.12–2.30) | 1.000 | 488 µs | 596 µs | 0.75 | 1.25 ms | 2.16 ms (2.06–2.71) |
| sqlite-vec + FTS5 (Node) | 295 µs (278–305) | 342 µs (311–1156) | 1.000 | 200 µs (193–221) | 306 µs (295–1189) | 1.000 | 273 µs (268–284) | 663 µs (651–829) | 1.00 | 706 µs (691–729) | 1.13 ms (1.11–1.76) |
| sqlite-vec tuned | 3.77 ms | 4.61 ms (4.47–5.88) | 1.000 | 143 µs (138–155) | 226 µs (220–257) | 1.000 | 267 µs | 654 µs | 1.00 | 4.43 ms | 5.18 ms (5.05–6.66) |
| Chroma persistent tuned | 583 µs (558–596) | 628 µs (598–796) | 0.993 | 697 µs | 1.29 ms | 1.000 | — | — | — | — | — |
| Qdrant server tuned (gRPC) | 288 µs (276–295) | 333 µs | 1.000 | 261 µs (256–270) | 330 µs (311–354) | 1.000 | 282 µs (275–292) | 337 µs (324–433) | 0.65 | 395 µs (372–400) | 455 µs (425–501) |

| engine | ingest | index build after | import | open + first query | RSS: import | RSS: open + queries | disk | durable write p50 | durable write p99 | fsync-family calls a write | idle CPU, 60 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 68.2 ms (66.3–74.0) | — | 8.51 ms (8.24–9.30) | 3.57 ms (3.29–4.21) | 4.84 MB | 6.35 MB | 2.48 MB | 52.5 µs (51.2–60.8) | 70.3 µs (67.8–73.0) | 1 fdatasync | 0.00 ms |
| LanceDB (Node, embedded) | 19.4 ms (18.0–25.1) | 41.0 ms (38.8–52.8) | 38.2 ms (37.1–47.8) | 7.89 ms (7.34–9.53) | 39.2 MB | 141 MB | 9.35 MB | 712 µs (689–727) | 808 µs (767–1072) | 0 | 80.0 ms |
| sqlite-vec + FTS5 (Node) | 40.5 ms | — | 4.88 ms | 3.37 ms (3.02–3.96) | 1.63 MB | 10.5 MB | 4.37 MB | 885 µs (829–934) | 3.31 ms (3.13–3.39) | 4 fsync | 0.00 ms |
| sqlite-vec tuned | 91.4 ms (84.4–108) | — | 4.98 ms (4.33–5.26) | 9.01 ms (7.47–11.1) | 1.62 MB | 10.4 MB | 29.6 MB | 58.0 µs (50.7–58.5) | 1.48 ms (1.35–1.51) | 1 fsync | — |
| Chroma persistent tuned | 440 ms (436–464) | — | 293 ms (271–305) | 26.9 ms (26.0–27.8) | 49.2 MB | 26.2 MB | 14.1 MB | 2.78 ms (2.62–2.91) | 4.54 ms (3.47–4.73) | 8 fsync | — |
| Qdrant server tuned (gRPC) | 250 ms (244–266) | 0.72 ms (0.62–0.92) | 511 ms (478–516) | 93.9 ms (86.0–112) | 104 MB | 10.2 MB + server 192 MB | 7.12 MB | 267 µs (264–284) | 699 µs (676–2446) | 0.03 fsync, 1 msync | — |

×100:

| engine | vector p50 | vector p99 | recall@10 | filtered p50 | filtered p99 | filtered recall@10 | full text p50 | full text p99 | same top-10 as FTS5 | hybrid p50 | hybrid p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 683 µs | 925 µs (825–954) | 0.996 | 35.0 µs (34.5–36.8) | 1.78 ms (1.69–2.10) | 1.000 | 425 µs | 841 µs | 0.70 | 891 µs (847–905) | 1.19 ms (0.99–1.27) |
| LanceDB tuned | 1.86 ms | 2.96 ms (2.36–3.26) | 0.629 | 1.40 ms | 2.21 ms | 0.836 | 1.01 ms | 2.64 ms | 0.64 | 1.55 ms | 3.26 ms |
| sqlite-vec + FTS5 (Node) | 22.1 ms | 25.3 ms (23.7–25.5) | 1.000 | 13.8 ms (13.3–14.4) | 25.9 ms (25.1–26.7) | 1.000 | 19.4 ms | 43.5 ms | 1.00 | 43.8 ms | 77.2 ms (69.6–77.3) |
| Chroma persistent tuned | 3.00 ms (2.85–3.07) | 4.32 ms (4.18–4.83) | 0.820 | 50.0 ms | 113 ms | 0.964 | — | — | — | — | — |
| Qdrant server tuned (gRPC) | 393 µs (384–421) | 478 µs (444–1908) | 0.718 | 306 µs | 490 µs (456–508) | 0.907 | 384 µs | 521 µs | 0.41 | 590 µs | 752 µs |

| engine | ingest | index build after | import | open + first query | RSS: import | RSS: open + queries | disk | durable write p50 | durable write p99 | fsync-family calls a write | idle CPU, 60 s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| KurwaDB (Node, embedded) | 8111 ms (7753–8230) | — | 7.57 ms (7.01–7.82) | 356 ms | 4.84 MB | 372 MB | 259 MB | 52.5 µs (51.2–55.4) | 73.0 µs (68.2–89.8) | 1 fdatasync | 0.00 ms |
| LanceDB tuned | 821 ms (751–895) | 7490 ms | 40.6 ms (39.1–44.3) | 12.3 ms (11.3–12.6) | 39.8 MB | 139 MB | 195 MB | 764 µs (727–789) | 1.06 ms (1.02–1.26) | 0 | — |
| sqlite-vec + FTS5 (Node) | 4150 ms | — | 4.33 ms (4.27–4.80) | 29.4 ms (27.6–31.0) | 1.63 MB | 12.2 MB | 336 MB | 923 µs (877–998) | 3.35 ms (3.19–3.86) | 4 fsync | 0.00 ms |
| Chroma persistent tuned | 92628 ms | — | 304 ms (293–310) | 158 ms (151–163) | 49.2 MB | 208 MB | 1087 MB | 4.00 ms (3.77–4.01) | 6.30 ms (6.19–6.54) | 8 fsync | — |
| Qdrant server tuned (gRPC) | 16995 ms (16951–17844) | 2355 ms (2309–6418) | 539 ms | 193 ms (132–246) | 104 MB | 10.2 MB + server 390 MB (347–391) | 440 MB | 266 µs | 910 µs (879–1005) | 0.04 fsync, 1 msync | — |

## Side note: each engine with its own default embedding

Not the main comparison: the models differ (a static model against two small transformers), so search quality is
not comparable and was not scored; this is what the default costs. ×1 synthetic (1 060 texts), Mac, 3 runs, medians.

| | model (default) | model on disk | ingest 1 060 texts incl. embedding | text query p50 / p99 incl. embedding | RSS added |
|---|---|---:|---:|---:|---:|
| KurwaDB | potion-base-8M, static, in-process, memory-mapped | 29 MB | 173 ms | 57 µs / 140 µs | 28 MB |
| Chroma | all-MiniLM-L6-v2 (ONNX), its default embedding function | 166 MB | 35.8 s | 92.8 ms / 102 ms | 172–217 MB |
| Qdrant | BAAI/bge-small-en-v1.5 (ONNX) via FastEmbed in the client, server over gRPC | 192 MB | 41.7 s | 3.8 ms / 6.3 ms | 349 MB (client) |
| LanceDB | none by default (an embedding function from its registry must be chosen) | — | — | — | — |
| sqlite-vec | none (separate extensions) | — | — | — | — |

Chroma's query time includes its ONNX runtime sizing its thread pool to the 6 CPUs it sees inside a 4-CPU quota;
treat it as an upper bound. The first run of each also downloaded the model (not counted above).

## Caveats

* **Synthetic vectors are harder for graph indexes than real ones.** The same Chroma HNSW gives recall@10 0.989 on the
  real copy and 0.759 on synthetic ×1 (texts from a word chain embed close together). Its ×10 and ×100 recall, and
  LanceDB's IVF_PQ recall at ×100, are therefore pessimistic; the exact scans (KurwaDB up to its 8-bit rounding,
  sqlite-vec, LanceDB without an index, Qdrant below its indexing threshold) are not affected.
* **Qdrant at ×1 and ×10 scans in full**: its HNSW is built only past 10 000 KB of vectors per segment, so recall 1.000
  there is an exact scan; at ×100 the index is built (see "index build after").
* **Two runtimes**: Node engines are timed through Node, Python engines through Python; the sqlite-vec pair measures
  what the runtime adds (10–40%). A Node client for Qdrant or Chroma would not change the server's share.
* **What "full text" agrees with**: FTS5's BM25 is dop's current ranking, not a relevance judgment; KurwaDB can also
  rank with FTS5's own terms (`terms`, recall 1.000 against FTS5 in PERFORMANCE.md) — not used here, its default
  analyzer is.
* **Durability is what strace saw**, not a crash test: LanceDB's update made no fsync-family call in 100 writes;
  Qdrant msyncs its memory-mapped WAL. The Mac VM's fsync is not a device flush.
* **Idle CPU** is counted in 10 ms ticks over one 60 s window; every engine is idle within noise (≤ 0.15% of a core),
  the Qdrant server 50–80 ms a minute. The bare Python baseline itself showed 30–320 ms in its window (numpy's
  thread start-up right after import), so do not read anything into the Python rows' zeros either.
* **Memory**: "RSS: open + queries" is the growth of the process from after the import to after one pass of queries;
  Node's heap and Python's allocator keep some of it. Servers' RSS is the whole server process.
* **Not measured**: concurrency (one client, one thread), updates and deletes under load, recall of filtered HNSW on
  many-tenant data, crash recovery.
