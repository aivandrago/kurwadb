# ADR 0017: Phase 3 — the whole dop state in the store

* **Status:** in progress (2026-12-22: phase 3 = all of dop's state in the store, needed for cluster HA in
  Kubernetes); step 0 done 2026-12-23, step 1 built 2026-12-25 (§5.1: three parts, each off unless named; none live)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 §5 (the dual-write → side-by-side → flip pattern, used again for every step here),
  [ADR 0016](0016-distributed-mode.md) (cluster mode; what must be linearizable), ADR 0015 (secret guard),
  ADR 0010 (TTL/validity), ADR 0013 (feeds).

## 1. Why

Phases 1–2 move knowledge, spend and audit. Everything else dop keeps stays in SQLite files and JSON files on
`dop-core`'s volume. As long as any of it does, a second core replica or a core pod on another node cannot run: the
state is on one PVC, written by one process. Cluster HA (ADR 0016) is only real when **all** of dop's state is in the
replicated store, and SQLite is no longer on the write path.

## 2. Inventory

Row counts from the **bench copy** `dop-perf-src/state.db` and `config.db` on the build server (a copy taken for the
performance runs on 2026-12-22; counts only, no content read). Tables from dop `packages/state/src/sqlite.ts`,
`config.ts`, `connections.ts` (main `d3ae2f7`). JSON files from `packages/core/src` (their sizes were not in the bench
copy; counted at the start of their step).

### 2.1 `state.db` (one per workspace)

| area | table | rows (bench copy) | access pattern | moves in |
|---|---|---|---|---|
| intake dedup | `seen` (source, id, expires) | **28 906** | point "seen?" on every polled event; TTL purge by `expires` | step 2 |
| effects once | `once_post` (key, expires) | 29 | point insert-if-absent; TTL | step 2 |
| | `deny` | 0 | point | step 2 |
| tasks | `tasks` (index workspace, state) | 28 | point by key; list by state; state transitions | step 5 |
| | `plans` (task, version, hash, steps) | 10 | by task, latest version | step 5 |
| | `steps` (task, step, plan_version, tier, state) | 51 | by task; state transitions | step 5 |
| | `approvals` (decision approved/rejected) | 4 | by task/step/plan version; **two-person rule** | step 5 |
| | `checkpoints` (task, expires) | 0 | point; TTL | step 5 |
| | `task_tags` | 58 | by task; by tag | step 4 |
| claims, leases, watches | `once_step` (claim + lease + fence) | 41 | claim/renew/complete by key | step 5 |
| | `leases` (credential leases, index task, status) | 233 | by task and status; revoke | step 5 |
| | `watches` (index status, next_at; task) | 0 | due list by time; by task | step 5 |
| | `asks` (index workspace, status) | 0 | list open; answer | step 4 |
| model spend | `spend` (task, day) | 43 | add; sum by day/task | **phase 2 step B (live)** |
| | `quota` (token buckets) | 5 | take tokens | phase 2 step B (live) |
| audit | `audit` (seq, index task) | 7 535 | append; tail; by task; verify | **phase 2 step C** |
| outbound | `outbox` (once UNIQUE, index status, task) | 23 | enqueue once; list pending; mark sent | step 5 |
| findings | `findings` | 41 | by key; list by status | step 4 |
| | `finding_mutes` | 16 | point by key | step 4 |
| | `finding_links` | 13 | point by key; by ticket | step 4 |
| people's work | `decisions` (once UNIQUE, index ws, status, updated) | 24 | list open; answer; revise | step 4 |
| | `work_items` (once UNIQUE, index ws, updated) | 75 | list by updated; point | step 4 |
| | `work_events` (index item) | 255 | append; by item | step 4 |
| chat | `chat` (index ws, by, chat) | 102 | by person and chat | step 4 |
| | `chat_about` (UNIQUE ws, by, context partial) | 15 | point | step 4 |
| | `chat_tags` | 8 | point | step 4 |
| agent sessions | `sessions` (index ws, updated) | 5 | by task; list recent | step 5 |
| | `session_events` (seq; index task, seq) | 305 | append; by task in order | step 1 |
| fleet telemetry | `machines` | 3 | latest report per node | step 1 |
| | `machine_events` | 25 | append; by node, time | step 1 |
| | `machine_gauge` | 1 320 | slot ring per node | step 1 |
| poller telemetry | `poller_run` (index component, id) | 758 | append; last N by component | step 1 |
| | `poller_hour` | 1 135 | upsert per hour; range | step 1 |
| | `poller_day` | 66 | upsert per day; range | step 1 |
| knowledge | `knowledge_facts`, `_hist`, `knowledge_learned`, `_hist` | 308, 619, 59, 130 | (phase 2 step A, live) | phase 2 |
| | `knowledge_chunks` + FTS | 573 | BM25 top-k; by file | step 3 |
| | `knowledge_files`, `knowledge_repos` | 49, 5 | by repo/path | step 3 |
| | `knowledge_drafts` | 271 | point (already in the store's cache since phase 1) | step 3 |
| | `knowledge_combines`, `knowledge_distinct` | 32, 1 | by run; point pair | step 3 |
| mirror plumbing | `store_outbox`, `store_sync` | 0, 1 | phase-2 machinery | removed in step 8 |

### 2.2 `config.db` (per workspace) and JSON files

| area | where | rows | access | moves in |
|---|---|---|---|---|
| resource versions (settings, policy, agents, playbooks; **proposals** are versions with status `proposed`) | `config.db` `versions` (index kind, workspace, name, status) | 106 | latest running by key; list proposed; approve = status change | step 6 |
| config meta | `config.db` `meta` | 3 | point | step 6 |
| connections (credentials, **encrypted**: key_id, nonce, data blob) | `config.db` `connections` | 6 | point by name | step 6 |
| people (sign-in users, TOTP code seeds) | `api-users.json` | — | point by user; list | step 7 |
| API, MCP, poller, machine, source tokens (**hashes**) | `api-tokens.json`, `mcp-tokens.json`, `poller-tokens.json`, `machine-tokens.json`, `source-tokens.json` | — | point by hash on every request; revoke | step 7 |
| device sign-ins | `device-sessions.json` | — | point; revoke; expiry | step 7 |
| signing keys (public set) | `jwks.json` | — | read at start; rotate | step 7 |
| profiles registry, UI prefs, licence, imports, prod marker, Hyperhands link | `profiles.json`, `ui-prefs.json`, `licence*.json`, `imports.json`, `prod.json`, `hyperhands.json` | — | read at start; rare writes | step 7 |
| task credentials (`credentials.json`, minted files) | per task workdir | — | **not moved**: short-lived files given to a worker, never state | — |

Total rows outside knowledge in the bench copy: ~41 000, of which `seen` is 70%. dop's state is small; the work is in
the semantics (constraints, transactions, linearizability), not the volume.

## 3. What the store must add

| need | used by | design |
|---|---|---|
| **multi-collection transactions** with preconditions | approval + step state + audit row; task + plan + audit; outbox + once; decision answer + audit | `txn(ops, conds)`: puts, deletes, counter adds and chain appends across collections in **one log frame** (one Raft command in cluster mode), applied all or nothing; conditions: record version equals (compare-and-set), record absent, field equals, counter ≤ limit |
| **unique constraints** | `outbox.once`, `decisions.once`, `work_items.once`, `knowledge_learned (ws, key)`, partial unique `chat_about` | per-collection unique index on a field tuple, optional partial predicate (field ≠ value); checked inside `txn` |
| **record TTL** | `seen`, `once_post`, `checkpoints`, `device-sessions`, telemetry retention | `expires_at` on a record; expired records invisible at read time, removed at compaction; no timer thread (idle stays zero) |
| **sequences** | INTEGER PRIMARY KEY tables (decisions, work_items, outbox, events) | `seq_next(name)` inside `txn`; ids never reused (as SQLite `AUTOINCREMENT`) |
| **secondary indexes on several fields** | (workspace, status, updated), (component, id), (status, next_at) | composite ordered indexes (today: one field per index) |
| **schema versions and migrations** | every collection | a `schema` record per collection (version, fields, indexes, unique keys); a migration is a named, versioned function in dop run once inside `txn`, recorded in the store; the cluster's version gate (ADR 0016 §4) applies to migrations too |
| **sealed values** | connections (already encrypted by dop), TOTP seeds | a field/body kind `sealed`: bytes the caller encrypted (envelope: `key_id`, nonce, ciphertext); the secret guard (ADR 0015) skips sealed values by design and refuses unsealed secret shapes; the data key stays in dop's keyring / a Kubernetes Secret, never in the store |
| **ring collections** | `machine_gauge` slots, `poller_run` last N | a collection option `keep_last: N` per key prefix, trimmed in the same write |

### 3.1 Step 0: where it stands

| feature | status | API (core / `@kurwa/core`) | tests |
|---|---|---|---|
| transactions | **merged** | `Store::txn(ops, conds)` / `txn(ops, conds)`; record versions (`Doc::version`, the write sequence `Stats::lsn`) | `core/tests/txn.rs`: SIGKILL at each point of a commit (frame appended, synced, between chain rows, before memory) and from outside, 12 rounds; a log cut at any byte holds whole transactions only; a model of random transactions through compaction and reopen; compare-and-set from 8 threads |
| unique constraints | **merged** | a collection schema (`Store::schema_set` / `schemaSet`) with unique keys over one or more fields, optionally partial (`unless` a field has a value); `get_unique` / `getUnique`; a duplicate is refused (`Conflict`, in a transaction `failed.kind = "unique"`), also a schema over records that break it | `core/tests/unique.rs`: keys in puts and transactions (swap two keys in one transaction, free and take a key in one), partial keys and schema checks; random transactions against a model through compaction and reopen (proptest); 8 threads × 300 transactions on 6 seeds checked as one serial history (never two holders of a key) |
| record TTL | **merged** | an expiry per record (`DocIn::expires_at` / `expiresAt` or `ttlMs`), in a transaction too; a default retention per collection (schema `ttl_ms` / `ttlMs`); no timer: expired records are skipped by every read and removed at compaction | `core/tests/ttl.rs`: expired records invisible to get, count, ids, list, search, composite/unique reads and conditions, their unique keys free; the format stays old until an expiry is used; random puts, expiries and clock ticks against a model through compaction and reopen (proptest) |
| sequences | **merged** | `Store::seq_next(name, n)` / `seqNext`, `seq_last` / `seqLast`; inside a transaction a put can take its id from a sequence (`TxnId::Seq` / `idFrom`), or a `seq` op takes values | `core/tests/seq.rs`: values from 1, in and out of transactions, a refused transaction gives its values back; 8 threads never get the same value; SIGKILL children at random points: after a restart no value acknowledged before is issued again |
| composite indexes | **merged** | schema `indexes: [{name, fields}]`; `Store::list_index(coll, index, prefix, lo, hi, limit, desc)` / `listIndex`: equality on the leading fields, a range on the next one, ascending or descending, expired records skipped | `core/tests/composite.rs`: (workspace, status, updated) reads; random puts, deletes and schema changes against a model with every prefix/range/direction/limit, through compaction and reopen (proptest) |
| schema and migrations | **merged** | `Store::migrate(name, version, f)` / `migrate(name, version, fn)`: the writes of `f` (records, schemas, counters, chain rows) and the mark that `name` ran commit as one transaction, on the condition that it has not run; `migration(name)`, `migrations()`; a refused migration is an error and is not marked | `core/tests/migrate.rs`: once per store across reopen and compaction, a refused one not marked, a schema change with a data change; 8 threads × 20 migrations run each once; a process running 24 migrations killed (SIGKILL) at each point of a commit over 8 restarts: every migration ran exactly once, in order, its writes whole |
| sealed values | **merged** | schema `sealed: true`: every body must be a sealed envelope `kurwa:sealed:v1:<key id>:<nonce>:<ciphertext>` (base64url), made by the caller, who holds the keys (`sealed::seal` / `seal`, `openSealed`); no text and no vector next to it; a schema over plain records is refused; the CLI shows `<sealed, key …, n bytes>`, never the value | `core/tests/sealed.rs`: plain, JSON and damaged bodies refused, also in a transaction, no text/vector, kept across reopen, the snapshot holds only the envelope; envelope round trip and refusals (unit) |
| rings | **merged** | schema `keep_last: {by, keep}` / `keepLast`: the newest `keep` records (by id) of each group of `by` stay; older ones are deleted in the same frame as the put that pushed them out (also several puts of a group in one transaction) | `core/tests/ring.rs`: last runs per component, several puts in one transaction, records outside every group kept, the ring rebuilt on open; random puts and deletes against a model through compaction and reopen (proptest) |

**Idle cost** (*measured* 2026-12-23, build server, release build, `core/tests/idle.rs`): a store open with every
step-0 feature in use (records that expire, a ring, a unique key, a sequence, group commit, a cache entry with a
TTL, a chain) used **0 ms CPU over 60 s** idle (process utime + stime, 10 ms clock tick). There is no timer: expiry,
rings and group commit act only when something is written or read.

The format check below was run again with all of step 0 in the new build (same digests, same results).

**On-disk format.** A store that never used a step-0 feature writes exactly what it wrote before (snapshot `KWS2`,
the same log frames), so an older build still opens it. The first transaction (or any later step-0 feature) logs a
format mark; from then on snapshots are `KWS3` (the write sequence and each record's version and expiry), and an
older build refuses the store (`not a snapshot of this version` / `unknown operation`) instead of misreading it.
Checked on **copies** of both live profiles' store directories (pre-deploy copies, 2026-12-23, *measured*): the
digest of everything a read-only open sees (records with bodies, fields, text and vectors; cache; counters; every
chain row hash) is the same from the old build and the new one; after the new build compacts the copy without using
a step-0 feature the file is still `KWS2` and the old build reads the same digest; after a transaction it is `KWS3`,
the new build's digest is unchanged and the old build refuses it. (Profile one: 391 facts, 67 learned items, 53
counters, chains of 10 447, 854 and 189 rows; profile two: chain of 178 rows.) Script: `core/tests/real_copy.rs`.

**Chain rows in a transaction** are logged in the transaction's frame, appended to their chain files after the frame
is synced, and appended again on open when a crash came in between; a row there already must have the same hash.

### 3.2 Later, not built: a separate audit-log store for other applications

An idea for after step 0: applications with a large audit trail (for example clinic applications) could write it
to a KurwaDB server instead of their main relational database, so audit rows no longer load it. Step 0 is designed
so this works without a new storage model; what it would still need:

* **Shape.** One chain per tenant (append-only, hash-chained rows, verified end to end) for the tamper-evident trail,
  and beside it a records collection with one small record per row (`actor`, `entity`, `at`, the chain's `seq`),
  written in the **same transaction** as the chain row (§3.1: chain rows in a transaction), so both exist or neither.
  Reads by actor, by entity or by time range are composite-index reads (`(actor, at)`, `(entity, at)`) on that
  collection; the chain gives the row and its proof.
* **Server-mode API.** Today chains and transactions are reached from the embedded API (Rust, Node). A server
  process needs them over a network API (the client port of ADR 0016) or a small client: append a row (with its index
  record) as one call, read a chain by `seq` and by time, verify a range, list by index; with authentication per
  tenant and one writer per chain (the chain is a total order).
* **Retention.** Index records can expire (TTL, §3.1). A chain today is never trimmed: retention for a chain needs a
  design of its own — segments closed with a signed checkpoint (last hash, count, time), so old segments can be
  removed or archived while the remaining chain still verifies from the checkpoint. Not in step 0.
* **Data residency.** The store and its backups must stay in the country of the clinics (e.g. Russia) where the law
  requires it: one server per jurisdiction, no replication or backup copy across borders.
* **Access:** tenants, the application's principal and the per-tenant chain policies are in
  [ADR 0019](0019-access-policies-and-atomic-operations.md) §7.2.
* **Load.** Group commit (one sync per window for many writers) and the composite indexes are what makes this
  cheaper than rows in the main database; to be measured on a copy of a real trail before anything is decided.

## 4. Mapping (table → collection)

* One collection per table, prefixed by area: `task.tasks`, `task.plans`, `task.steps`, `task.approvals`,
  `task.checkpoints`, `task.tags`; `claim.once_step`, `claim.leases`, `claim.watches`; `fx.seen`, `fx.once_post`,
  `fx.deny`; `people.asks`, `people.decisions`, `people.work_items`; `find.findings`, `find.mutes`, `find.links`;
  `chat.messages`, `chat.about`, `chat.tags`; `agent.sessions`; `tele.machines`, `tele.machine_gauge`,
  `tele.poller_hour`, `tele.poller_day`; `kn.chunks`, `kn.files`, `kn.repos`, `kn.combines`, `kn.distinct`;
  `cfg.versions`, `cfg.meta`, `cfg.connections`; `auth.users`, `auth.tokens`, `auth.devices`, `auth.jwks`;
  `host.profiles`, `host.prefs`, `host.licence`.
* **Append-only tables become chains** where order and tamper-evidence matter: `work_events`, `session_events`.
  Telemetry that SQLite deletes by age needs no chain (a chain cannot drop a row): `poller_run` is a ring
  (`keep_last`), `machine_events` records with an ordered index (step 1, §5.1). `session_events` is both: records
  (trimmed and swept with SQLite) and a chain of every event as it came, without its text (§5.1).
* Body = the row as canonical JSON (as phase 2 does); indexed fields = the SQLite indexes, as composite indexes.
* `seen` keys are `<source>\0<id>`; `seen?` is a point read; this is the effect ledger of ADR 0004 §5.5.

## 5. Migration order (lowest risk first)

Every step uses **phase 2's pattern**: SQLite triggers → `store_outbox` → mirror (double write); `migrate-store` copy
in one `BEGIN IMMEDIATE` with counts + SHA-256 per table; side-by-side reads compared as canonical JSON; Health and
the bell; **flip reads** after 7 days with zero differences; SQLite kept written one more release; then stop writing
SQLite for that part. Each step is its own `DOP_STORE_DUAL` part and its own pull requests.

| step | parts | why this place | size (weeks, *estimate*) |
|---|---|---|---|
| 0 | store features of §3 (txn, unique, TTL, sequences, composite indexes, schema/migrations, sealed, rings) + property/crash tests | everything below needs them | 3–4 |
| 1 | telemetry: `machines`, `machine_events`, `machine_gauge`, `poller_*`, `session_events` | loss is harmless; exercises rings, chains and composite indexes | 1 |
| 2 | dedup: `seen`, `once_post`, `deny` | simple shape, hot path for pollers, the biggest table (28 906); first win for pollers in cluster mode | 1 |
| 3 | rest of knowledge: chunks (text + full-text index — needs ADR 0009's segments **plus a memory-mapped text segment** so the ×10 memory goal holds; that design is part of this step), files, repos, combines, distinct, drafts | read-heavy, rebuildable from repositories if lost | 2–3 |
| 4 | people's work and collaboration: `decisions`, `work_items` + events, `asks`, `findings` + mutes + links, `chat*`, `task_tags` | person-facing, moderate risk, uses unique `once` | 2 |
| 5 | execution: `tasks`, `plans`, `steps`, `approvals`, `checkpoints`, `once_step`, `leases`, `watches`, `outbox`, `sessions` | highest risk: approvals, the two-person rule, claims; needs `txn` with conditions; step D primitives land here | 3 |
| 6 | `config.db`: `versions` (and proposals), `meta`, `connections` (sealed) | read at every start and every resource lookup; small | 1.5 |
| 7 | JSON files: users (seeds sealed), token hashes, device sessions, JWKS, profile registry, prefs, licence | auth path: every request; a mistake locks people out — last before removal | 1.5 |
| 8 | remove SQLite from the write path (§8) | after every part has been flipped for one release | 1 |

Total ≈ 16–18 weeks of work (*estimate*), not counting the cluster mode itself (ADR 0016).

### 5.1 Step 1: where it stands (2026-12-25)

Step 1 is split in three pull requests, one `DOP_STORE_DUAL` part each, every one off unless named:

| part | tables | status |
|---|---|---|
| `pollers` | `poller_run`, `poller_hour`, `poller_day` | **built** (dop, behind `DOP_STORE_DUAL=…,pollers`, off by default; not live) |
| `fleet` | `machines`, `machine_events`, `machine_gauge` | **built** (dop, `DOP_STORE_DUAL=…,fleet`, off by default; not live) |
| `sessions` | `session_events` (records + a chain) | **built** (dop, `DOP_STORE_DUAL=…,sessions`, off by default; not live) |

**Layout of `pollers`** (the phase-2 pattern: triggers → `store_outbox` → applied by the process that holds the
store; copy in one `BEGIN IMMEDIATE`; counts and SHA-256 per table; side-by-side reads in Health):

* `tele.poller_run`: the row as the body, id = SQLite's id, a **ring** (`keepLast: { by: ['component'], keep: 50 }`),
  so the store trims exactly as SQLite's `addPollerRun` does, in the same write as the run that pushes the oldest out.
* `tele.poller_hour`, `tele.poller_day`: a **unique key** `(component, hour | day)` (the SQLite primary key; the record
  id comes from a **sequence** and is found again by the key), **ordered indexes** both ways — `(hour | day, component)`
  for "every component since", `(component, hour | day)` for one component.
* `tele.poller_last`: the newest day row of each component (unique key `component`), kept in the same apply as the
  day rows, for the stats.
* Reads compared: the runs of a component, the hours and days since a time (all components or one), the poller stats
  (today's counts and the newest day of each component; now sorted by component, ties to the newer day).
* With `DOP_STORE_READ=pollers` the store answers them like the phase-2 parts (a week without a difference first).
* **Format:** the first copy sets schemas, so the store becomes `KWS3` (§3.1): an older store module refuses it.
  A store module without step 0 cannot hold the part (it is refused, named in Health, dop goes on with SQLite).

**Measured** (*measured* 2026-12-25, `bench/dop/pollers.js` on a copy of a live profile: 805 runs, 2 279 hours, 114
days, 17 components; ×10 = 170 components with the same rows; dop's image on the build server; p50 / p99; the second
of two runs, after `tele.poller_last` was added — the first run's other rows were within the noise of these):

| | ×1 SQLite | ×1 store | ×10 SQLite | ×10 store |
|---|---|---|---|---|
| runs of a component (50) | 107 / 226 µs | **92 / 203 µs** | 105 / 183 µs | 106 / **169** µs |
| 24 hours, every component | **535** / 1303 µs | 579 / **1043** µs | **5.57** / 11.9 ms | 6.67 / **11.2** ms |
| 24 hours of one component | 47 / 83 µs | **42 / 66 µs** | **43** / 93 µs | 51 / **89** µs |
| 30 days, every component | **215** / 485 µs | 222 / **350** µs | **2.19 / 4.12** ms | 2.49 / 4.17 ms |
| stats: every day record read | **103 / 241 µs** | 271 / 774 µs | **0.90 / 1.86** ms | 2.63 / 4.48 ms |
| stats: `tele.poller_last` (one record a component) | 103 / 241 µs | **67 / 122 µs** | 0.90 / 1.86 ms | **0.63 / 0.88 ms** |
| record a run (day + hour upsert, run, ring) | 590 / 2181 µs (fsync) | **240 / 703 µs** (applied, group commit) | 645 / 1391 µs | **321 / 886 µs** |
| copy | | 79 ms | | 675 ms |

The stats were 1.5–3.5× slower while the store read every day record to find each component's newest; with
`tele.poller_last` (the newest day row of each component, kept in the same apply as the day rows; the stats read it
and today's rows) they are faster than SQLite. The pass line of step 1 (§9: Health telemetry pages not slower at p99)
holds within the noise (30 days at ×10: +1%); at p50 the lists of every component are 4–20% slower (their bodies are
parsed in JavaScript; SQLite gives objects). The memory the copy adds (+20 MB at ×1, +100 MB at ×10, mostly the
benchmark's rows and JSON in JavaScript) is to be measured in dop as phase 2 did before the part goes live.

**Layout of `fleet`** (what skt-agent reports from plain machines; same pattern):

* `tele.machines`: the last report of each machine, unique key `(workspace, source, node)`, an ordered index of the
  same fields (a source's machines by node); the record id comes from a sequence.
* `tele.machine_events`: SQLite's id, an ordered index `(workspace, source, node, at)`; the newest 200 since a time
  are read descending (events of one time: the later id first; dop's SQLite query now orders the same way). Records,
  not a chain: SQLite deletes them after a year and when a machine is forgotten.
* `tele.machine_gauge_day`: the quarter-hour gauge as **one record per machine and UTC day** (`[slot, improvement]`
  pairs, up to 96), unique key and ordered index `(workspace, source, node, day)`; a changed slot is applied as its
  day made again from SQLite. One record a slot (the SQLite row) was measured first and lost (below).
* Reads compared: a source's machines, a machine's events and gauge since a time.

**Measured** (*measured* 2026-12-25, `bench/dop/fleet.js` on a copy of a live profile: 3 machines, 28 events, 2 286
gauge slots; ×10 and ×100 repeat every machine; dop's base image on the build server, the step-0 store module;
p50 / p99):

| | ×1 SQLite | ×1 store | ×100 SQLite | ×100 store |
|---|---|---|---|---|
| a source's machines (report parsed) | 36 / 76 µs | **17 / 43 µs** | **1.09** / 2.34 ms | 1.21 / 2.39 ms |
| 24 h of every machine of a source (dashboard) | 562 / 1197 µs | **183 / 467 µs** | 50.1 / 73.0 ms | **20.7 / 28.8 ms** |
| 24 h of one machine (server page) | 186 / 430 µs | **72 / 333 µs** | 152 / 245 µs | **60 / 96 µs** |
| 30 days of one machine | 873 / 2107 µs | **223 / 848 µs** | 861 / 2001 µs | **249 / 904 µs** |
| record a report (machine, gauge, 2 events, retention) | 783 / 1805 µs (fsync) | **251 / 1031 µs** (applied) | 20.9 / 31.5 ms | **0.43 / 1.24 ms** |
| copy | | 38 ms | | 1.25 s |
| store opened alone (RSS) | | +1.9 MB | | +15.4 MB |

At ×10 (30 machines in one source) the machines list is the one read where the store is slower at p99
(254 → 602 µs; p50 154 → 147 µs). With one record a gauge slot the store was 1.5–2× slower than SQLite on the 30-day
read (×1 1.30 ms p50 against 0.85) and held **+402 MB** opened alone at ×100 (228 600 records) against +15.4 MB with
day records: records are not free in memory (fields, unique key, two indexes each), so telemetry slots go in buckets.

**Layout of `sessions`** (the events of each task's worker session):

* `agent.session_events` records: SQLite's seq, the row as the body; ordered indexes `(task, seq)`,
  `(task, step, seq)`, `(seq)`. Old output that loses its text (the 5 MB a session limit) and swept sessions change and
  leave the records with SQLite.
* `agent.session_events` chain: one row per event as it came — kind, step, stream, ref, data, size and the SHA-256 of
  the text, not the text (trimmed later). dop applies the outbox right after it writes an event, so the hash is of the
  text the event had. A copy made again continues the chain and leaves out events it has (known by seq, time and task:
  SQLite gives a seq again once a sweep empties the table).
* `agent.session_heads`: the newest seq of each task (unique `task`, ordered index `(seq)`), kept with every event
  applied: the live view asks "which tasks changed since seq N" every few seconds.
* Reads compared: the events of a task (a page after a cursor, of one step), the heads, the newest seq.

**Measured** (*measured* 2026-12-25, `bench/dop/sessions.js`, same copy: 305 events of 5 tasks, 191 kB of text;
×10, ×100 repeat every task; p50 / p99):

| | ×1 SQLite | ×1 store | ×100 SQLite | ×100 store |
|---|---|---|---|---|
| events of a task (all) | 215 / 773 µs | 220 / **706** µs | **206 / 812** µs | 250 / 835 µs |
| a page of 500 after a cursor | **193 / 709** µs | 221 / 873 µs | **220 / 772** µs | 265 / 1225 µs |
| events of one step | 71 / **390** µs | **44** / 459 µs | 77 / **313** µs | **49** / 431 µs |
| heads (tasks changed since) | 23 / 44 µs | **5 / 11 µs** | 963 / 1526 µs | **5 / 12 µs** |
| newest seq | 7.5 / 20 µs | **2.5 / 3.5 µs** | 5.1 / 15 µs | **2.5 / 3.4 µs** |
| record an event (event + session row; record + chain row + head) | 581 / **1287** µs (fsync) | **391** / 1803 µs (applied) | **284 / 1103** µs | 392 / 1358 µs |
| copy | | 48 ms | | 1.95 s |
| chain: bytes a row on disk; verify | | 320 B; 1.3 ms | | 381 B; 34 ms (31 030 rows) |
| store opened alone (RSS) | | +3.1 MB | | **+73.6 MB** (19 MB of text) |

Pages of events are 15–60% slower at p99 in the store: every body is copied out of the store (`getBodies` clones the
whole record, body, fields and text, before it copies the body) and parsed in JavaScript. The heads and the newest seq
— what the live view polls — are 4–190× faster.

**What step 1 asks of the store module** (none of it blocks the double write; all of it before the reads move or the
parts go to cluster mode):

1. **Record bodies out of memory.** Records keep their bodies in RAM: 19 MB of session text costs +74 MB opened. The
   session bodies (and later chunk text, step 3) need ADR 0009's segments — bodies in a memory-mapped or read-on-demand
   file, the index in RAM.
2. **Body reads without a clone.** `getBodies` (Node) clones each record before it copies its body; a borrowed read of
   the body only, and the rows packed across N-API as the chain reads are since the audit-tail work, is what the page reads miss.
3. **Chain retention.** A chain is never trimmed (§3.2): the sessions chain grows by about 350 bytes on disk and 16 bytes
   in memory an event, forever. Segments closed by a signed checkpoint (last hash, count, time), so old segments can be
   archived and the rest still verifies, are needed before months of sessions.
4. All three parts need the step-0 module (schemas, unique keys, ordered indexes, sequences): the store becomes `KWS3` at
   the first copy, as for `pollers`.

**The three needs, built (2026-12-25; kurwadb, not in dop's image yet).** Measured on a read-only copy of the live
profile in dop's image on the build server (`bench/dop/sessions.js … cold`, `fleet.js`; PERFORMANCE.md, "Phase 3 store
needs"):

1. **Bodies out of memory:** schema option `coldBodies` (refused together with `sealed`). A compaction writes the
   bodies of such collections to `bodies-<gen>.seg` (`KBS1`, CRC-checked, memory-mapped, `MADV_RANDOM`); memory keeps
   their place (12 B a record). Bodies written since stay in memory until the next compaction, which starts by itself
   past 4 MiB of them. A snapshot with a cold collection is `KWS4` (older modules refuse it, the `KWS3` trap again);
   without one it stays `KWS3`. ×100 sessions opened alone: **+73.5 → +46.7 MB** (25 MB of bodies in the segment; after
   reading every body the anonymous memory is +48.7 MB, the rest is the file's page cache). The other 46 MB is the
   records' indexes (three composite indexes a record with the field names as strings): the next step if it matters.
2. **Borrowed body reads:** `bodies_each` / `list_index_bodies` visit each body in place; Node `getBodies` is one
   packed text, `getJson` / `listIndexJson` one JSON array parsed once. Pages p50 are now at SQLite's (210 vs 220 µs a
   task, 233 vs 220 µs a page of 500); **p99 is still 1.3–1.6× SQLite's** (1.0–1.2 ms vs 0.7–0.8 ms), from parsing a
   large array in one piece: the pass line "pages not slower at p99" is not met yet.
3. **Chain retention:** `chainCheckpoint(stream, upto, { keyId, key, archive })` closes rows ≤ `upto` with a checkpoint
   (seq, last hash, rows, time, previous checkpoint's id; HMAC-SHA-256 when a key is given) in `chain-<n>.ckpt`; the
   closed rows go to an archive file or away, the rest still verifies from the checkpoint (`chainVerify(stream, keys)`
   checks signatures). Crash-safe (the checkpoint is the commit point, the rewrite is redone at open). ×100: 30 030
   rows closed in 24 ms, chain file 11.5 MB → 331 kB, verify 40 → 1.3 ms.

**The index memory and the page p99 (2026-12-25, PERFORMANCE.md "Sessions: index memory and page p99").** Field names
and text values are shared (one copy each in the store), and a schema can leave the per-field index out
(`fieldIndex: false` / `no_field_index`; `list` then walks the records): ×100 sessions opened alone **+46.9 → +20.5
MB**. Pages are made as Latin-1 JSON in parts of ~48 kB: the step pages are under SQLite's p99 at ×100, the task pages
0.7–1.1× and the pages of 500 1.1–1.27× of SQLite's p99 (were 1.3–1.6×), p50 20–25% under SQLite's; at ×1 all under.
A store with a `fieldIndex: false` schema is refused by older modules (a new schema part), like `KWS4`. dop uses
`coldBodies`, `fieldIndex: false`, `listIndexJson` and signed checkpoints for the `sessions` part.

## 6. Linearizable in cluster mode

Must be **linearizable** (writes through Raft; reads `linearizable`, never `stale`), each as one `txn`:

* **Approvals and the two-person rule**: approving a step checks, in the same transaction, the plan version, the step
  state, that the approver is not the proposer (W1: never self-approve), and writes approval + step state + audit
  row. Two approvers racing on two pods: one commits, the other's condition fails.
* **Budgets**: spend and quota counters with limits (already fail-closed adds, ADR 0004).
* **Claims and leases**: `once_step`, `leases` with fencing tokens (ADR 0016 §7); credential lease revocation.
* **Effects once**: `seen`, `once_post`, `outbox.once` — "posted exactly once" across pods.
* **Task and step state transitions** (compare-and-set on version).
* **Decisions and proposals**: answer once; resource version approve (status `proposed` → `running`) once.
* **Auth revocation**: a revoked token or device session must stop working: token checks read with `lease` reads
  bounded to ≤ 1 s, or `linearizable` for W1 actions.

May be **stale** (`stale(500)`): telemetry, chat history, work-item lists, findings lists, knowledge search and pack.

## 7. Backup and restore

* Until step 8: dop's current backups (SQLite `VACUUM INTO` copies, age-encrypted) continue **and** the store's
  snapshot backup (ADR 0016 §6) runs next to them.
* After step 8: the store backup is the backup: snapshot + segments + chains to object storage, age-encrypted;
  `chainVerify` and per-collection counts recorded per backup; monthly restore drill into a scratch namespace (cluster)
  or a scratch directory (embedded).
* Restore of one workspace is a restore of its collections (a workspace prefix), not of the whole cluster.

## 8. Removing SQLite

* **Write path**: after the last flip plus one release, dop stops writing SQLite; the triggers, `store_outbox`,
  `store_sync`, the mirror and the SQLite read paths are deleted from dop.
* **Kept as an export format**: `devops-operator export-sqlite <dir>` writes a `state.db` / `config.db` with today's
  schema from the store (chains keep their hashes in the `audit` table), for offline analysis, for support, and as the
  way back for one release. `import-sqlite` (today's `migrate-store`) stays for installs that upgrade from an old
  version.
* **Laptop installs** run the embedded engine (no SQLite either); `node:sqlite` stays only in the export/import
  commands.

## 9. Pass/fail per step

| step | pass (all of) |
|---|---|
| 0 | property tests: `txn` all-or-nothing under SIGKILL at any point; unique never violated under concurrent `txn`s (model check); TTL records invisible after expiry; migrations run exactly once across restarts; idle CPU 0 ms / 60 s |
| 1 | 7 days of side-by-side, 0 differences; Health telemetry pages not slower (p99) |
| 2 | `seen?` p99 ≤ SQLite's p99 embedded; in cluster mode ≤ 5 ms p99 linearizable; 0 duplicate intakes in the side-by-side week; memory for 30 000 keys ≤ 4 MB (*target*) |
| 3 | search p50 not slower than SQLite at ×1 and ×10; memory at ×10 ≤ +15 MB over Node with the model (ADR 0004 goal); a full repository re-sync gives identical chunk sets |
| 4 | 7 days, 0 differences; unique `once` never duplicated (test with two writers on two pods in cluster mode) |
| 5 | 7 days, 0 differences; chaos tests of ADR 0016 §9.1 extended with racing approvals and claims: 0 double approvals, 0 self-approvals, 0 claims with a stale fence, 0 limit overruns |
| 6 | every resource lookup equal to SQLite for a week; a proposal approved on one pod is visible as running on all pods on the next linearizable read |
| 7 | sign-in, token and device checks equal for a week; revocation effective within 1 s on every pod (test); seeds never stored unsealed (guard + scan) |
| 8 | one release with SQLite not written and no rollback needed; `export-sqlite` → `import-sqlite` round trip gives identical counts and chain hashes |

## 10. Risks

* **Auth and approvals are the dangerous parts** — they come last (steps 5–7) after the mechanics are proven on
  harmless data.
* **Chunk text back in the store** (step 3) reopens the memory question that option 1 closed; the step does not
  flip until its memory line passes.
* **Long double-write period** (months): the mirror's cost and complexity stay; each part leaves it as soon as it
  flips.

## 11. Not doing

* Moving task credential files or worker workdirs (short-lived, per task, never state).
* A SQL layer over the store.
* Moving the model files or the image's static content.
