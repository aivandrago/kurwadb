# KurwaDB — positioning

*Written 2026-12-22, together with ADRs 0006–0016: what KurwaDB is for, what it deliberately is not, and the order of
work.*

## One line

**An embedded memory engine for AI agents**: the context, answer cache, task history, budgets and audit an agent needs,
in one library inside the agent's own process — and, when the agent runs in Kubernetes, the same engine as a small
replicated cluster.

## Who it is for

* **Builders of operational AI agents** (the first user is devops-operator, "dop") that run unattended, spend money
  on model calls, act on real systems and must be able to show what they knew and did.
* **Single-process deployments** (a laptop, one container, one pod): the embedded engine, no server, no port.
* **Kubernetes deployments with several pods** (dop: core, three pollers, a receiver): the cluster mode of
  [ADR 0016](adr/0016-distributed-mode.md), with the same API.
* Not for: analytics, general-purpose OLTP, multi-tenant SaaS vector search at billions of vectors.

## What it is now (2026-12-22)

* `kurwa-core` (Rust) + `@kurwa/core` (N-API), in dop's process behind `DOP_STORE` (ADR 0004). Phase 2 step A
  (knowledge) and step B (spend) are live in double-write mode since 2026-12-22; SQLite is still the record and answers
  reads; knowledge reads are eligible to move from 2026-12-29.
* Read-only CLI `kurwa` for live inspection (ADR 0005).
* The Elixir key-only cluster (ADR 0001, tag `v0.18.0`) stays in the repository, not maintained for dop.

## The primitives

The first seven exist (ADR 0004); the rest are the ADRs of this series.

| # | primitive | status | ADR |
|---|---|---|---|
| 1 | typed records with secondary indexes | built | 0004 |
| 2 | full-text BM25 (FTS5's constants, Snowball stemming, weighted parts) | built | 0004 |
| 3 | vectors (int8, flat) + hybrid search (RRF, k = 60) + a static embedding model in-process | built | 0004 |
| 4 | TTL cache | built | 0004 |
| 5 | fail-closed counters (atomic multi-counter add, limits, durable) | built | 0004 |
| 6 | hash-chained streams, byte-for-byte dop's audit hash | built | 0004 |
| 7 | read-only inspection of a live store | built | 0005 |
| 8 | **context pack**: question + scope + budget → cited, deduped, diverse context | proposed | [0006](adr/0006-context-pack.md) |
| 9 | **semantic answer cache** with dependency invalidation | proposed | [0007](adr/0007-semantic-answer-cache.md) |
| 10 | **episodic task memory** | proposed | [0008](adr/0008-episodic-task-memory.md) |
| 11 | binary + int8 rescoring from memory-mapped segments; HNSW only beyond N | proposed | [0009](adr/0009-vector-quantization-mmap.md) |
| 12 | temporal facts (validity, supersedes, as-of, decay) | proposed | [0010](adr/0010-temporal-facts.md) |
| 13 | graph traversal (subtree + neighbours + their facts) | proposed | [0011](adr/0011-graph-traversal.md) |
| 14 | embedding model identity + background re-embed | proposed | [0012](adr/0012-embedding-versioning.md) |
| 15 | change feeds and subscriptions | proposed | [0013](adr/0013-change-feeds.md) |
| 16 | usage-feedback ranking and the gaps signal | proposed | [0014](adr/0014-usage-feedback-ranking.md) |
| 17 | write-time secret guard | proposed | [0015](adr/0015-secret-guard.md) |
| 18 | distributed mode for Kubernetes (Raft) | proposed | [0016](adr/0016-distributed-mode.md) |
| 19 | phase 3: all of dop's state (transactions, unique constraints, record TTL, sequences, migrations, sealed values) | proposed | [0017](adr/0017-phase-3-whole-dop-state.md) |

"The ten" of the brief are 0006–0015; 0016 adds the cluster and 0017 moves the rest of dop's state, so the cluster can hold all of it.

## What we have measured (and only that)

All from `bench/dop` on the build server described in [PERFORMANCE.md](../PERFORMANCE.md#devops-operator-embedded-store)
(shared KVM guest, one run each, ±20% noise), against dop's own SQLite usage, unless marked live.

| | measured | date |
|---|---|---|
| search top-8 facts + chunks, all nodes, ×1 / ×10 (phase 1, chunks in the store) | 0.35 / 1.47 ms vs SQLite 2.10 / 24.3 ms | 2026-12-20 |
| the same with chunks in SQLite (phase 2, option 1), text | 1.50 / 22.3 ms vs SQLite 2.07 / 23.6 ms; hybrid 3–13% slower than SQLite | 2026-12-22 |
| duplicate check (similar top-3 on a node) ×1 / ×10 | 57 / 119 µs vs 498 / 682 µs | 2026-12-20 |
| budget add + check, fsync ×1 / ×10 | 137 / 149 µs vs 215 / 217 µs | 2026-12-20 |
| audit append, fsync ×1 / ×10 | 176 / 201 µs vs 314 / 471 µs | 2026-12-20 |
| verify the whole audit chain ×10 (46 100 rows) | 195 ms vs 403 ms | 2026-12-20 |
| embed one text (static model) | 5.8–6.3 µs | 2026-12-20 |
| memory over bare Node, ×10: phase 1 / option 1 / option 1 + model | +16.4 / +8.3 / +10.8 MB (SQLite +0.6 MB) | 2026-12-20 / 22 |
| memory ×100, phase 1 | +156 MB (SQLite +2.3 MB) | 2026-12-20 |
| cold open + first search ×10, option 1 | 33 ms (SQLite 2.5 ms) | 2026-12-22 |
| idle CPU over 60 s | 0 ms (both) | 2026-12-20 / 22 |
| live store (dop, workspace hs) | 321 facts with 256-number vectors, 61 learned items, chains 642 + 137 rows verified; +2.3 MiB to hold it in the CLI | 2026-12-22 (live) |

**Where SQLite wins**, said plainly: cold start (5–66×), memory at scale (it pages from the file cache), maturity
(billions of deployments), and multi-process access to one file. Option 1 also gave back most of the phase-1 search
gain, because the chunk query in SQLite dominates.

Nothing in the comparisons below is a benchmark against another product: **we have not measured any of them**.

## How it differs

### From vector databases (Pinecone, Qdrant, pgvector, Chroma, LanceDB)

| | what their public docs say | where we differ |
|---|---|---|
| **Pinecone** | managed service; hybrid search with dense, sparse and full-text ranking clauses fused server-side by reciprocal rank fusion ([docs](https://docs.pinecone.io/guides/search/hybrid-search)) | in-process, no network hop, no account; small N by design; budgets, chains and caches next to the vectors |
| **Qdrant** | Rust server; scalar int8 (4×), binary (up to 32×), product (up to 64×) and newer low-bit quantization, rescoring with oversampling, originals on disk and quantized in RAM recommended ([docs](https://qdrant.tech/documentation/guides/quantization/)); Raft for cluster topology and collection metadata ([docs](https://qdrant.tech/documentation/guides/distributed_deployment/)) | ADR 0009 takes the same well-known quantization ideas for a much smaller N; we replicate every write through Raft (ADR 0016) because our counters and chains need a total order; we are not a general vector server |
| **pgvector** | PostgreSQL extension; HNSW and IVFFlat; `halfvec`, `bit`, `sparsevec`; binary quantization by expression index with re-ranking; iterative index scans for filtered queries ([README](https://github.com/pgvector/pgvector)) | no PostgreSQL to run; if a team already runs PostgreSQL, pgvector + its FTS is a strong alternative for the search part — say so |
| **Chroma** | "open-source data infrastructure for AI"; run locally, self-host, or Chroma Cloud; dense, sparse and hybrid search; keyword and regex search ([docs](https://docs.trychroma.com/docs/overview/introduction)) | closest in spirit for local use; we add agent primitives (pack, budgets, chains, episodes, temporal facts) and a write-time secret guard; Chroma's embedded internals were not checked for this document |
| **LanceDB** | embedded open-source retrieval library inside the application, plus an enterprise distributed lakehouse; Lance columnar format; vector, full-text and hybrid search; Python, TypeScript, Rust SDKs ([docs](https://docs.lancedb.com/)) | the closest embedded peer for retrieval; LanceDB is built for large multimodal data on columnar files, we for small, hot, durable agent state with fsync-before-ack counters and hash chains |

**Our claim**: for an agent with thousands to tens of thousands of items, retrieval is not the hard part; the hard
part is the context (what goes in, within a budget, cited), staleness (cache and facts that change), and safety
(budgets that fail closed, an audit that cannot be rewritten, no secrets stored). A vector DB solves retrieval and
leaves the rest to the application.

### From Redis and SQLite

* **Redis**: a server; RedisVL's `SemanticCache` keys LLM answers by prompt similarity with a `distance_threshold`
  (default 0.1, cosine distance 0–2), a TTL, and optional filterable fields
  ([API reference](https://redis.io/docs/latest/develop/ai/redisvl/api/cache/)). We found no dependency-based
  invalidation in that reference (not verified beyond it). ADR 0007 differs by requiring the same context (pack hash)
  for a semantic hit and invalidating on the change of any record the answer depended on. Redis is the better choice
  when a team needs a shared cache server and already runs Redis.
* **SQLite** (with FTS5, and sqlite-vec for vectors — a pre-v1 extension that warns of breaking changes,
  [README](https://github.com/asg017/sqlite-vec)): dop's store today and our baseline. We beat it on dop's hot paths
  (search with chunks in the store, duplicate check, fsync writes, chain verify) and lose on cold start and memory at
  scale (table above). SQLite remains dop's record until the read flip passes its gates.

### From agent-memory libraries (Mem0, Zep/Graphiti, Letta)

| | what their public docs say | where we differ |
|---|---|---|
| **Mem0** | a memory layer as a Python or Node library or a self-hosted server; an LLM in the loop by default (OpenAI `gpt-5-mini` as the default LLM); default vector store local Qdrant (library) or PostgreSQL + pgvector (server); history in SQLite ([docs](https://docs.mem0.ai/open-source/overview)) | Mem0 is a layer over other stores and uses a model to write memories; we are the store, write by code, and spend no model call on memory |
| **Zep / Graphiti** | Graphiti builds temporal knowledge graphs with "explicit bi-temporal tracking"; hybrid retrieval of vectors, BM25 and graph traversal "with no LLM-in-the-loop reranking"; runs on Neo4j, FalkorDB or Amazon Neptune; LLM calls build the graph; Zep is the managed product on it ([docs](https://help.getzep.com/graphiti/getting-started/overview)) | the closest in ideas (ADR 0010 temporal facts, ADR 0011 traversal). We keep a person in the loop for facts (dop confirms), need no graph database and no LLM to store; Graphiti extracts entities automatically, which we do not |
| **Letta** | agent memory as editable blocks pinned in-context, old messages retrievable after compaction, state persisted in a database behind the Letta API (server) ([docs](https://docs.letta.com/guides/agents/memory)) | Letta is an agent runtime with memory; we are a storage engine an agent runtime (dop) uses — complementary, not competing |

**Our claim**: these libraries decide *what to remember* with a model and store it somewhere else. We are the
somewhere else, with the agent primitives built in, and we let the agent's own code (and its people) decide what is
true.

## What we deliberately do not do

* **No multi-protocol frontends.** PostgreSQL, MySQL, MongoDB, SQL Server, Redis and 9P frontends were dropped for dop
  (ADR 0004, 2026-12-20); the PostgreSQL, MySQL, MongoDB and SQL Server ones are removed from the code (ADR 0018,
  2026-12-23). The cluster speaks one internal protocol through the binding (ADR 0016 §5.2).
* **No large-scale vector search.** HNSW only beyond N (ADR 0009); no product quantization, no GPU, no billions.
* **No model calls inside the engine** for memory extraction, summarisation or re-ranking; the only model in the
  engine is the static embedding model (≈ 6 µs a text).
* **No sharding, multi-region or multi-leader** — one Raft group (ADR 0016 §12).

## Roadmap order

Order, 2026-12-22:

1. **Phase 2 read flip** of the embedded store (ADR 0004 §5.4) — knowledge eligible **≥ 2026-12-29**, then spend and
   audit; step C (audit) is in progress.
2. **0006 context pack → 0007 semantic answer cache → 0008 episodic task memory** (with the shared record-version
   format change for 0007 / 0010 / 0013 done first).
3. **0016 cluster mode + [0017](adr/0017-phase-3-whole-dop-state.md) phase 3** (all of dop's state in the store), in
   parallel: phase 3's step 0 (transactions, unique constraints, TTL, sequences, migrations) is needed by both; the
   cluster is offered only after its fault-test gates, and dop's adapter moves to the async API first. The embedded
   engine stays the default for laptops and single-pod installs.
4. **The rest**, in this order unless a measurement says otherwise: **0009** vector tiers (pulled forward into phase 3
   step 3 if chunk text moves into the store), **0015** secret guard (small; its `count` mode can start earlier),
   **0013** change feeds, **0012** model versioning (before any model change), **0010** temporal facts, **0011** graph
   traversal, **0014** feedback ranking (needs citation data first).
