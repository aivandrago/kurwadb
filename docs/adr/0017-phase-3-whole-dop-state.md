# ADR 0017: Phase 3 — the whole dop state in the store

* **Status:** proposed (2026-12-22: phase 3 = all of dop's state in the store, needed for cluster HA in
  Kubernetes)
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

## 4. Mapping (table → collection)

* One collection per table, prefixed by area: `task.tasks`, `task.plans`, `task.steps`, `task.approvals`,
  `task.checkpoints`, `task.tags`; `claim.once_step`, `claim.leases`, `claim.watches`; `fx.seen`, `fx.once_post`,
  `fx.deny`; `people.asks`, `people.decisions`, `people.work_items`; `find.findings`, `find.mutes`, `find.links`;
  `chat.messages`, `chat.about`, `chat.tags`; `agent.sessions`; `tele.machines`, `tele.machine_gauge`,
  `tele.poller_hour`, `tele.poller_day`; `kn.chunks`, `kn.files`, `kn.repos`, `kn.combines`, `kn.distinct`;
  `cfg.versions`, `cfg.meta`, `cfg.connections`; `auth.users`, `auth.tokens`, `auth.devices`, `auth.jwks`;
  `host.profiles`, `host.prefs`, `host.licence`.
* **Append-only tables become chains** where order and tamper-evidence matter: `work_events`, `session_events`,
  `machine_events`, `poller_run` (the last with `keep_last`, not a chain — telemetry need not be tamper-evident).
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
