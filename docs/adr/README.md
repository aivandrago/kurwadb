# Architecture decision records

Numbers in every ADR are marked *measured* (a script in `bench/` or the live store, with a date), *estimate* or
*target* (a pass/fail line still to be met). Where the product stands as a whole: [../POSITIONING.md](../POSITIONING.md).

| ADR | title | status | decision in one line |
|---|---|---|---|
| [0004](0004-kurwadb-for-dop.md) | An embedded agent-memory store for dop | accepted; phase 2: double write live, read switch built (`DOP_STORE_READ`) | one Rust core in dop's process: records, BM25, vectors, TTL cache, fail-closed counters, hash chains; no frontends |
| [0005](0005-read-only-inspection.md) | Read-only inspection (`kurwa` CLI) | accepted | open a live store without a lock or a write; stats, ls, get, search, verify |
| [0006](0006-context-pack.md) | Context pack | proposed | one call: hybrid retrieval with external rankings, RRF by scope class, dedupe, MMR, budget packing with ids |
| [0007](0007-semantic-answer-cache.md) | Semantic answer cache | proposed | answers keyed by prompt + exact context hash; exact then semantic tier; invalidated when a record it depended on changes |
| [0008](0008-episodic-task-memory.md) | Episodic task memory | proposed | one redacted episode per finished task (problem, actions, outcome, cost), retrievable as "similar past tasks" |
| [0009](0009-vector-quantization-mmap.md) | Vector tiers | proposed | flat int8 for small N; binary pre-filter + int8 rescoring from a memory-mapped segment; HNSW only beyond N |
| [0010](0010-temporal-facts.md) | Temporal facts | proposed | validity intervals, supersedes, as-of queries, confidence decay with a floor |
| [0011](0011-graph-traversal.md) | Graph traversal | proposed | nodes and edges as records; one `traverse` / `neighbourhood` call gives a scope with classes |
| [0012](0012-embedding-versioning.md) | Embedding model versioning | proposed | a model id per collection, refusal on mismatch, compatibility probe, two-slot background re-embed |
| [0013](0013-change-feeds.md) | Change feeds | proposed | every write has a sequence; pull from a position or subscribe after durability; no gaps, `FeedTruncated` instead |
| [0014](0014-usage-feedback-ranking.md) | Usage-feedback ranking | proposed | shown / cited / opened counters with decay → a bounded ±20% weight; misses feed the gaps view |
| [0015](0015-secret-guard.md) | Write-time secret guard | proposed | dop's 13 detectors + exact values in the store, shared test vectors; refuse by default, mask for the audit |
| [0016](0016-distributed-mode.md) | Distributed mode for Kubernetes | proposed | Raft (openraft) over the same command frames; StatefulSet of 3; one async API for embedded and cluster |
| [0017](0017-phase-3-whole-dop-state.md) | Phase 3: the whole dop state | in progress: step 0 done, step 1 (`pollers`) built | every remaining SQLite table and JSON file into collections, lowest risk first, with the phase-2 dual-write pattern; txn, unique, TTL, migrations; SQLite kept only as an export format |
| [0019](0019-access-policies-and-atomic-operations.md) | Access policies and atomic operations | proposed | record-level policies over indexed fields and a principal context, deny by default, audited bypass; a fixed catalogue of atomic operations (debit, reserve, claim, state-machine step, CAS, unique-reserve, take, once, append-if-head) instead of stored procedures |
| [0020](0020-vector-index.md) | The vector index | accepted (2026-12-26) | from 5 000 vectors binary codes (sign of vector − mean, 4-bit asymmetric query) pre-filter and int8 rescores; recall measured on the searches made and widened to hold 0.95; HNSW only on request, saved in `KWS5` |
| [0021](0021-claims.md) | Claims | accepted (2026-12-29); step 1 built in `kurwa ui` | a fact also says who said it, what it rests on and when it was true; code checks the ground and puts a claim in doubt when it is gone |
| [0022](0022-known-already.md) | Known already? | accepted (2026-12-30); step 1 built | the store answers which records share the most words with a new text, rare words weighing more; it never refuses, merges or deletes by that score |
| [0023](0023-exact-vectors.md) | As exact as the vectors that were given | accepted (2026-12-30); built | 8 more bits a number in a mapped file score the best few again; the file is optional, so older builds open the store; a large hybrid search runs its halves at the same time |
| [0024](0024-connectors.md) | Connectors | accepted (2026-12-31) for steps 1 to 3, built in `kurwa ui` | knowledge from others as signed packs and feeds (`kurwa.connector/v1`), data and never code; kept on a shelf of its own as "borrowed"; a catalogue searched by problem, built only if the first package measurably helps |

Order of work: [POSITIONING.md § Roadmap order](../POSITIONING.md#roadmap-order).
