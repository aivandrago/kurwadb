# ADR 0004: KurwaDB for dop — an embedded agent-memory store

* **Status:** accepted (decision, 2026-12-20: "start with agent memory and optimize KurwaDB itself fully for dop;
  the many connectors (psql, mysql and the other CLI protocols) are not needed any more; what matters most is the
  fastest and best fit for dop"); phase 2 started 2026-12-22 with document chunks as option 1 (§5)
* **Date:** 2026-12-20
* **Amended by:** [ADR 0018](0018-remove-sql-and-mongo-frontends.md) (2026-12-23): the PostgreSQL, MySQL, MongoDB and
  SQL Server frontends are removed from `main`; the "Nothing is deleted" bullet below no longer holds for them.
* **Supersedes:** the multi-frontend direction for devops-operator; [ADR 0002](0002-valued-sets.md) (valued sets in the
  cluster) and [ADR 0003](0003-kurwa-core-rust-for-agents.md) (kurwa-core with a server mode and wire protocols).
  [ADR 0001](0001-key-only-distributed-set.md) stays the record of the Elixir cluster.
* **Driver:** devops-operator ("dop"), a TypeScript process that keeps its state in SQLite today.

As in ADR 0002 and 0003, a number marked *measured* comes from a script in `bench/` (here `bench/dop/`), run on the
build server named in [PERFORMANCE.md](../../PERFORMANCE.md#devops-operator-embedded-store); *estimate* is a guess.

## 1. What dop stores and how it asks (measured on a live install, read-only, 2026-12-20)

| data | size now | shape of the questions |
|---|---|---|
| knowledge facts | 110 live (213 ids with retired ones), ~180 characters each, on 25 nodes of the knowledge tree | "the facts of these nodes" before every step; "confirmed facts close to this text on this node" (duplicate check of every proposal); "top 8 facts and chunks for this text, over all nodes" (context assembly); always-on facts by node |
| document chunks | 551, 1 870 characters on average (~1 MB), from 3 services' repositories | the same top-k search; replaced file by file on a repository sync |
| learned nodes and edges | ~100 | listed by status and time; looked up by key |
| review drafts (answers of the model) | tens; one per review item | the whole map of a workspace on every Quick view; one by item |
| audit chain | 4 575 rows in ~4 days (**~1 200 a day**), 436 bytes each on average, 1.6 kB at most | append (fsync); the tail ("last N"); by kind and time; a full walk to verify |
| model spend | per task and day | add after every model call; sum of the day and of the task before the next call |
| tasks | 14 | listed by state |

Two things follow. **N is small**: at 10× today's size (a busy year) it is ~1 000 facts and ~5 500 chunks, which fit in
memory many times over. And **the hot paths are reads** (search, list, drafts) that run before every model call, while
the writes that must not be lost (audit, spend) are a few a minute.

## 2. Decision

### 2.1 Scope: one embedded core, in dop's process

* **`kurwa-core`** ([`core/`](../../core)), a Rust library, and **`@kurwa/core`** ([`bindings/node`](../../bindings/node)),
  its N-API binding. dop loads it like any Node addon; there is no server, no port, no protocol, no container.
  Every call is synchronous: the data is in memory in the same process, so a call takes microseconds and a promise
  would cost more than the work.
* **Dropped for dop:** the Elixir server and its PostgreSQL, MySQL, MongoDB, SQL Server, Redis and 9P frontends, the
  HTTP gateway, the cluster. dop speaks none of them. ADR 0003's server mode (`kurwad`) and its conformance suite are
  not built.
* **Nothing is deleted.** The Elixir code stays in `main` and in tag `v0.18.0`; the README marks it "not maintained
  for dop". Removing it is a later, separate decision.
* **The pull requests:** #3 (idle CPU of the Elixir node 7× lower) is merged: it is finished, tested on both engines,
  and helps anyone who runs the server. #1 (ADR 0002) and #2 (ADR 0003) are folded into this change as superseded
  records, so their measurements (§9.1 of ADR 0002: the BEAM baseline of 120–145 MB) stay next to the decision they led to.

### 2.2 Primitives, from the questions in §1

| primitive | what | why this shape |
|---|---|---|
| **records** | a collection of typed documents (`id`, opaque body, named indexed fields with string or integer values, weighted text parts, a vector) | dop's facts, chunks and learned items are documents with a handful of fields it filters on: node, service, status, kind, time |
| **secondary indexes** | an ordered index per field: equality, ranges, descending; several values per field | "facts of these nodes", "by time", "by status" |
| **full-text** | an in-memory inverted index, BM25 with FTS5's constants (k1 1.2, b 0.75), Snowball stemming, weighted parts (heading 2, text 1) | the same ranking dop has from SQLite FTS5, without a second table to keep in step |
| **vectors** | a flat index of unit vectors (8 bits a number, a scale per vector), scanned in full with an 8-lane dot product; filters apply during the scan | N is small (§1): the hybrid search at ×10 (6 600 vectors of 256 numbers) costs 3.2 ms more than BM25 alone, under 0.5 µs a vector (measured); a graph index (HNSW) would add memory, build time and recall loss for nothing at this size. Revisit past ~20 000 vectors (~10 ms) |
| **hybrid search** | text and vector rankings fused by reciprocal rank (k = 60) | no score scales to reconcile; a fact worded differently from the question is still found |
| **embeddings** | in the store, from a static model (§2.3) | dop has none today; this makes them free |
| **TTL cache** | key → value with an expiry, prefix scan | the drafts the model made (quick-answer wording, learn and vacuum drafts): costly to make, cheap to make again, keyed by item and checked by the content stamp they carry |
| **counters** | integer counters with an optional limit and window end; several change in **one atomic, durable write or none does**; an add over a limit is refused, an I/O error throws | budgets per task, day and agent in micro-dollars; fail closed: never "ok" on an error |
| **chains** | append-only streams, SHA-256 hash-chained, **byte-for-byte dop's audit hash** (`canonicalJson({seq, at, task, actor, kind, data, prev})`); import with checks, verify, read by seq and by time | dop's audit chain moves over unchanged and both stores agree on every hash |

### 2.3 Embeddings: a static model in the process

dop has no embeddings. Three ways to get them were weighed:

| | static model (model2vec, `potion-base-8M`) | small transformer (ONNX MiniLM-L6) | provider API |
|---|---|---|---|
| cost a text | **~5 µs** on one core (measured, §3) | 1–5 ms (estimate) | a network round trip and money; the text leaves the machine |
| memory | 30 MB file, memory-mapped; only rows of word pieces that occur are read | +60–100 MB RSS for the runtime (estimate) | none |
| quality | below MiniLM on benchmarks; enough to catch paraphrases of short operational facts (§3) | better | best |
| dependencies | none: the tokenizer (BERT WordPiece) and mean pooling are ~250 lines in `core/src/embed.rs` | onnxruntime, a C++ library per platform | an account and a key |

**Decision: the static model**, optional (`DOP_EMBED_MODEL`; without it search is text only, as today). The embedded
tokenizer and pooling give the same vectors as the reference library: cosine 1.000000 on every non-empty test text,
including accents, CJK, Cyrillic, punctuation and very long input (`bench/dop/embed_parity.py`, measured). The model
file is MIT-licensed and is not shipped in this repository.

### 2.4 Durability and failure

* **Write-ahead log + snapshots.** Records and cache entries are logged and synced by **group commit** (one fsync per
  20 ms window): in phase 1 they are an index of SQLite and a cache of model answers, so the last 20 ms may be lost on
  a power cut and are rebuilt. **Counters and chain rows are synced before the call returns**, like dop's SQLite
  (`synchronous=FULL`). A snapshot of the whole state is written when the log passes 16 MB; the old log is then removed.
* **The log grows ahead in zeroed 1 MiB steps**, so a frame is written into space that is already part of the file and
  its fsync flushes data only, not the file size. Recovery stops at the first frame that is not whole; if only zeros
  follow, that is the end of the log (a torn write), if data follows, the file is refused as damaged — never silently
  shortened.
* **Fail closed.** An I/O error is returned to the caller, and the store then refuses every write until it is opened
  again; a counter add never answers "ok" without its fsync.
* **One process per directory** (an exclusive `flock`). A second process gets a clear error; dop's adapter then falls
  back to plain SQLite for that process.
* **Idle is idle.** The only thread is the group-commit flusher, which sleeps on a condition variable while nothing is
  written: no timers, no sampling (measured in §3).
* **Tests:** unit tests, property tests (counters against a model, through compaction and reopen; any change to any
  chain row is found at that row; a log cut at any byte opens with exactly the whole frames), a crash test that kills a
  writer with SIGKILL in the middle of durable writes three times and checks that every acknowledged counter add and
  chain row is there, a damaged-log test, the lock test, and the Node tests (dop's own hash function against the store).

### 2.5 How dop uses it in phase 1

`DOP_STORE=kurwa` (off by default) gives the knowledge store an embedded index and answer cache
(`packages/state/src/kurwa.ts` in dop). **SQLite stays the record.** The index follows it by a watermark checked on each
read (count and newest change of facts, count and newest id of chunks), so any writer — this process, a CLI command,
an older build — is seen, and the flag can be switched off and on. Drafts move to the cache (copied once; the SQLite
rows are left in place for a rollback).

## 3. Measured, against dop's SQLite

[PERFORMANCE.md](../../PERFORMANCE.md#devops-operator-embedded-store) has every row and the method. p50 at today's size
(×1) and at a busy year (×10); both stores in the same Node process, the embedded numbers include the N-API call:

| workload | ×1 SQLite → embedded | ×10 SQLite → embedded |
|---|---|---|
| search top-8 facts + chunks, all nodes (BM25) | 2.10 ms → **0.35 ms** | 24.3 ms → **1.47 ms** |
| duplicate check: similar top-3 on a node | 498 µs → **57 µs** (hybrid 103 µs) | 682 µs → **119 µs** (hybrid 280 µs) |
| list the facts of a service | 123 µs → **37 µs** | 154 µs → **51 µs** |
| answer-cache hit | 6.7 µs → **2.5 µs** | 6.7 µs → **2.4 µs** |
| insert a fact, fsync per write | 770 µs → **313 µs** | 694 µs → **218 µs** |
| budget add + check (fsync) | 215 µs → **137 µs** | 217 µs → **149 µs** |
| audit append (fsync) | 314 µs → **176 µs** | 471 µs → **201 µs** |
| verify the whole audit chain | 41.6 ms → **19.7 ms** | 403 ms → **195 ms** |
| embed a text (no SQLite equivalent) | 6.3 µs | 5.8 µs |
| cold open + first search | **1.7 ms** → 9.4 ms | **2.9 ms** → 54 ms |
| memory over bare Node (anonymous) | **+0.3 MB** → +2.9 MB | **+0.6 MB** → +16.4 MB |
| idle CPU over 60 s | 0 → 0 | 0 → 0 |

The addon is 0.98 MB. At ×100 (11 000 facts, 55 000 chunks) the store needs 156 MB and opens in 0.55 s, where SQLite
needs 2 MB and 8 ms.

## 4. Where SQLite wins, and what is done about it

* **Cold start** (SQLite 2–8 ms, the store 9–549 ms from ×1 to ×100). The store loads its indexes from the snapshot
  instead of tokenizing again (that alone took ×10 from 1.0 s to 54 ms) and folds a long log into a snapshot on close.
  dop opens its state once per process start, so 10–60 ms is paid once a deployment; it is not on a request path.
* **Memory at scale.** Everything the store searches is in RAM; SQLite pages it in. At ×1 the cost is 3 MB, at ×10
  16 MB (the ADR 0003 target of 15 MB is met at today's size, missed by 1.4 MB at ×10), at ×100 156 MB. Most of it is
  the text index of the **document chunks**. So:
  - chunks are indexed **without a copy of their text** (`indexOnly`): SQLite keeps the chunk and a hit is read from it
    by id (measured in the search rows above);
  - vectors are 8-bit (a quarter of f32; cosine within 0.01);
  - phase 2 keeps facts, learned items, the cache, counters and chains in the store. **Document chunks: decided
    2026-12-22, option 1** — a chunk's text and its full-text index stay in SQLite FTS5; the store keeps only
    its vector (8 bits a number, 256 numbers) and its id. The chunk postings leave the store's memory, so memory grows
    with the vectors only (§5.1).
* **Multi-process access.** SQLite lets the CLI open `state.db` next to `serve`; the store has one owner. Phase 1 falls
  back to SQLite in the second process; phase 2 decides between a local socket owned by `serve` and leases.
* **Maturity.** SQLite is tested by billions of deployments; this store by its own tests (§2.4). That is why phase 1
  leaves SQLite as the record and the default, and phase 2 keeps double writes for a release.

## 5. Phase 2: the switch

Live dop stays on SQLite for reads until the steps below are done and measured on a copy of the live data.

### 5.1 Document chunks: option 1 (2026-12-22)

A chunk's text and its full-text index stay in SQLite FTS5; the store keeps only the chunk's vector (and its id, with
the chunk's content hash as the body, so a changed chunk under a reused id is told apart). Chunk search is SQLite's
BM25; with an embedding model it is fused by rank (k = 60) with the store's vector ranking. Measured with
`bench/dop` (same server and method as §3; ×1 = today, ×10 = a busy year):

| | ×1 | ×10 |
|---|---|---|
| memory over bare Node, store without model (anonymous) | **+1.7 MB** (was +2.9) | **+8.3 MB** (was +16.4) |
| the same with the embedding model (vectors for facts and chunks) | +4.5 MB | +10.8 MB |
| cold open + first search, without / with model | 7.9 / 13.2 ms | 33 / 39 ms |
| search top-8 facts + chunks, all nodes: SQLite | 2.07 ms | 23.6 ms |
| — store facts (BM25) + SQLite chunks | **1.50 ms** | **22.3 ms** |
| — hybrid (store vectors, chunk rankings fused) | 2.13 ms | 26.6 ms |
| idle CPU over 60 s | 0 | 0 |

The ≤ 15 MB target is met at ×10 with room. The price is search time: with chunks in SQLite most of a search is
SQLite's chunk query (22 of 24 ms at ×10), so the store's 6–16× gain on search (§3) is gone, and the hybrid search is
3–13% *slower* than SQLite alone (the query embedding, the vector scan and the chunk rows read back). The text-only
search is not slower. So when reads move (§5.4), search keeps the text ranking unless the hybrid is made at least as
fast (a smaller chunk query from SQLite — the rows come back whole today —, or fewer chunk candidates).

### 5.2 The double write (one release)

`DOP_STORE=kurwa-dual` with `DOP_STORE_DUAL=<parts>`; each part is its own pull request and its own flag value, in
this order. SQLite stays the record and answers every read during this release.

1. **knowledge** — facts and learned nodes and edges become records (`rec.facts`, `rec.learned`): the SQLite row as
   canonical JSON is the body, the fields dop filters on are indexed (`ws`, `node`, `status`, `always`, `exp`, `kind`,
   `key`, `updated`), fact text is indexed (and embedded with a model). The history tables become two chains per state
   file, `knowledge.facts` and `knowledge.learned` (not one per workspace, as first planned: history rows carry no
   workspace, and a profile rename moves rows between workspaces; a state file is one profile anyway). A history row
   is a chain row `{at, actor: by, kind: fact.<action> | learned.<action>, data: the row}`, hashed exactly like the
   audit chain, so a history row changed later is found. Chunks, files, repos, drafts, combines and distinct pairs
   stay in SQLite (chunks by §5.1; the rest are small and read with them).
2. **spend** — counters in micro-dollars `spend:task:<task>` and `spend:day:<day>`, and the quota buckets as
   `quota:<name>:tokens` (micro-tokens) and `quota:<name>:at`. Every change is applied as one atomic durable add of
   all counters it touches, together with the outbox position (below), so a repeated apply is impossible. During the
   double write the limits stay SQLite's (the check is still a sum there); the fail-closed add with limits replaces it
   when reads move. Day counters carry no expiry in this release, so every day can still be compared.
3. **audit** — the chain `audit`, imported row by row with `chainImportMany`: the store checks each row's hash against
   dop's own and its link to the row before, so continuity across the migration is verified on every row. The API's
   "last N" reads the tail directly (`ORDER BY seq DESC LIMIT N` in SQLite, `chainRead` from `chainLast - N` in the
   store; it read the whole chain before).

**How the two stay in step.** SQLite triggers on the mirrored tables (`knowledge_facts`, `knowledge_learned`, `spend`,
`quota`) write each change into `store_outbox` (id `AUTOINCREMENT`, so ids never repeat) in the same transaction as the
change. Whoever writes the file — `serve`, a CLI command next to it, an older build — the change is queued; only the
process that holds the store applies it: right after its own writes, before every shadow read, and in a look every
30 s. The append-only tables (both history tables, `audit`) need no trigger: they are followed by their last id.
Applying is idempotent: records are put again (with one `sync` per batch), counters carry the outbox position in the
same atomic add, chains continue after their last row. The outbox is trimmed in the 30 s look.

**Fail safe for dop.** An error of the store never fails a SQLite write or read: it is counted, logged, shown in Health
and raised on the production bell, and the store is not written again until the process starts again (SQLite is
complete, so nothing is lost; the next start verifies and copies again).

### 5.3 Migration (`devops-operator migrate-store`, and `serve` at start)

1. **Writers stop:** the copy runs inside one SQLite `BEGIN IMMEDIATE` transaction; other writers of the file wait on
   the busy timeout, and the triggers are created in the same transaction, so no change falls between the copy and the
   double write.
2. **Copy:** records are put with their SQLite ids; a chain the store already has must be the start of the file's
   (the hash of its last row is computed from the file and compared), and the copy continues after it; counters are set
   to the file's values as an add of the difference.
3. **Verify:** per table and stream, counts and a SHA-256 over the canonical rows (SQLite) against the bodies (store);
   for chains the count, the last hash and `chainVerify`; 20 sample searches (the first words of confirmed facts) must
   return the same set of facts from both text indexes (ties may order differently).
4. **Record:** a random token in both (`store_sync` in SQLite, `meta:migrated:<part>` in the store) and an audit row
   `store.migrate` with the counts. A later start finds both tokens equal and only verifies; a difference found then
   (one side restored from a backup) counts as a difference and the part is copied again.
5. **Dry run** (`--dry-run`) reads both sides and reports what would be copied; it writes nothing.

A copy cut short (the store fails in the middle) rolls back the SQLite transaction (no triggers, no token) and leaves a
partial store that the next run completes. A store whose chain is *ahead* of the file (an older `state.db` restored
under a newer store) is refused with a message to move the store directory aside; dop runs on SQLite meanwhile.

**Rollback:** unset `DOP_STORE` (the next start drops the triggers, the outbox and the tokens; turning it on again
copies again) and, if wanted, restore the `VACUUM INTO` copy of `state.db` and the store directory taken before the
deploy. During the double-write release SQLite is complete, so the flag alone is a full rollback.

### 5.4 Shadow reads and the switch of reads

Every read of a mirrored part is answered by SQLite and, at most once per kind of read every 2 s, also asked of the
store; both answers are compared as canonical JSON (facts, a fact, always-on facts, a fact's history, learned items by
id, by key and by list, a learned item's history; spend totals; audit rows and the tail). Differences are counted per
kind, the last ten are named (kind and id, no content), and the counts are kept in the store across restarts. Health
shows "side-by-side reads N, differences: M", the calls per second with p50 and p99, the memory added at start, the
records, vectors and chain rows, the age of the last snapshot and what waits in the outbox; the production bell raises
a signal (at the environment of the cluster dop runs in) when the store fails or a read differed in the last 24 hours.
Searches are compared too, as a separate count: a different ranking is not a different record.

**One text ranking (decided 2026-12-22).** The store's own analysis (Snowball stemmer, stop words dropped from the
documents, a Lucene-style IDF) ranked the facts of a real state file differently from FTS5: recall@10 against SQLite
0.915 over 202 queries, 41 queries below 0.9. Rather than defend a second ranking, the store takes SQLite's: dop gives
it each fact as the **terms FTS5's own tokenizer makes** (`porter unicode61 remove_diacritics 2`, read from an
in-memory FTS5 table and its `fts5vocab`), and a query as the terms of the words SQLite is asked; the store indexes
them as given and scores a query of terms as FTS5 scores an OR of phrases (k1 1.2, b 0.75, every term as often as it
is given, FTS5's IDF `ln((N − n + 0.5) / (n + 0.5))`, 1e-6 when not above 0, ties by id). dop also splits search
words where FTS5's tokenizer splits (`runbook_url` is two words, as it is two terms in the index; it was one quoted
phrase in FTS5 and two terms in the store). On the same file: recall@10 1.000, all 215 top-10 sets identical (0.997
and one query at 0.70 before the split). Ranking by the store's analysis stays available to other users of the store; dop does not use it.

**Search agreement.** Over a fixed set of 66 queries written after real task contexts (in the dop repository, no
names of hosts or people) and the profile's own task titles, step names, work items and chat questions (never leaving
the profile), dop compares the top 10 confirmed facts of each workspace from SQLite and from the store, at the first
copy and every 6 hours: mean recall@10 of the store against SQLite, queries below 0.9, and the facts a past task's
result or a chat answer cited (`F12`) that SQLite ranks in the top 10 for that task's text and the store does not.
Health shows it beside the differences.

**Audit reads may move too (2026-12-25).** `/api/audit?last=N` reads `ORDER BY seq DESC LIMIT N` (447–493 µs for 300
rows on a real file, was 14.6 ms reading the whole chain). The store's chain tail was 1.1–1.2 ms for the same (an
object a row made in native code), so audit reads stayed on SQLite. With the rows packed across N-API and the newest
rows kept by the binding (chain rows never change; PERFORMANCE.md "The audit tail, again") the same tail
is 2 µs read again, 18–20 µs while the chain grows and 214–271 µs for the first read after an open, ×1 and ×10: "not
slower" holds, and the audit part flips like the others (the chain is checked row by row as it is taken; appends
4.6× and a whole verification 13× faster than SQLite's).

**Reads move to the store** (a later pull request per part, behind the same flags) when, on a copy of the live data:
the moved path is not slower than SQLite in any row it touches (§3, §5.1, and `bench/dop/real.js` on a real state
file), idle CPU stays at zero, memory stays within 15 MB over Node, a week of shadow reads shows no difference, and
(for knowledge) the search agreement holds: recall@10 at least 0.9 and no cited fact dropped.
Health shows the date that week ends (`flipEligibleAt`: seven days after the copy or after the last difference).
SQLite is then kept written for one more release, and `export-store` (the copy in reverse; chain rows keep their
hashes) is the way back after it.

**The read switch (built 2026-12-25, dop).** `DOP_STORE_READ=<parts>` (among the parts written double) moves a part's
reads once that part had seven days since its copy and since its last difference (kept per part from now on; a
difference recorded before counts for every part), and for knowledge while the search agreement holds. The store then
answers, after it applied what the outbox holds (one indexed look a read; audit: the newest seq); SQLite is still
written first and asked beside it at most once a kind every 2 s. A difference returns SQLite's answer and sends the
part back to SQLite until dop starts again (and its week starts again); any error of the store returns SQLite's
answer and stops the store as in the double write. Searches keep SQLite's ranking and quota checks stay on SQLite.
Health shows "Reads from the store": the parts the store answers, the reads it answered, those that went back, and
why a part is held. Rollback: unset `DOP_STORE_READ` (nothing to copy back).

### 5.5 Step 4 (design only): leases, claims, watches and more than one process

Not built in this phase; written down so the read switch does not paint it into a corner.

* **What exists in SQLite today:** step claims with a lease and a fencing token (`once_step`), credential leases with
  revocation (`leases`), watches with a next-look time (`watches`), and a token bucket per caller (`quota`). Only
  `serve` writes them in Kubernetes; on a laptop a CLI command may open the file next to it.
* **Primitives (ADR 0003 §4.1–4.3, narrowed):** `leaseAcquire(key, owner, ttlMs) → {fence} | held`, `leaseRenew(key,
  owner, fence, ttlMs)`, `leaseRelease(key, owner, fence)` — fencing tokens from one counter per key, durable before
  the call returns, so a claim survives a crash exactly like a counter; an **effect ledger** (`effectOnce(key)`), a
  durable set with expiry for "posted once" and "seen" dedup; a **change feed** (`watch(prefix)`: an in-process
  callback after a durable write, with the outbox position, so pollers in the same process need no polling).
* **More than one process.** The store has one owner per directory. Two ways were weighed: (a) a small local socket
  owned by `serve` (a Unix socket in the profile directory, one request per line, the same calls as the binding) that
  CLI commands and same-host pollers use; (b) leases on records so that each process owns a part. (a) is chosen for
  the design: it keeps one writer (no distributed locking inside a file), it is what the SQLite outbox already assumes
  (the owner applies, others only queue), and a CLI command without `serve` simply opens the store itself. Pollers in
  Kubernetes already reach `serve` over its internal API and need nothing new.
* **Order:** claims and the effect ledger first (they are on the path of every step), watches last; each behind its
  own `DOP_STORE_DUAL` part with the same double write, shadow reads and week of zero differences.

## 6. Risks

* **A native addon in the operator's process.** A bug in it can crash dop. The core has `unsafe` only for `flock` and
  the model's memory map; every decoder is bounds-checked and returns an error on bad input; the property tests feed it
  cut and damaged logs. Prebuilt addons are needed per platform (linux x64/arm64, macOS arm64); until then dop builds
  with the flag off.
* **State in memory.** Records and the full-text and vector indexes are in RAM. At dop's sizes this is a few MB (§3);
  documents of very large repositories would grow it. The chain is not in memory (16 bytes a row).
* **The static model is weaker than a transformer.** It is optional and can be swapped for a better static model
  without a code change; a transformer stays a later option behind the same `embed` call.
* **Two indexes in phase 1.** Search goes through the store while SQLite keeps its FTS tables; the watermark keeps them
  in step, at the cost measured in §3.
