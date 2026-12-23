# ADR 0003: kurwa-core — a Rust core for AI-agent workloads

* **Status:** superseded by [ADR 0004](0004-kurwadb-for-dop.md) (2026-12-20), which builds its embedded mode for devops-operator and drops the server mode, the wire protocols and the conformance suite.
* **Date:** 2026-12-04
* **Relates to:** ADR 0001 (the data model is kept), ADR 0002 (valued sets — built in kurwa-core first)
* **Driver:** devops-operator (dop): AI agents on a laptop, written in TypeScript

As with ADR 0002, a number marked *measured* comes from a script in `bench/`. A number marked *target* is an acceptance criterion
that is still to be met. A *estimate* is a guess.

## 1. Context

kurwadb 0.18 is an Elixir cluster built for "have I seen this key", at scale. devops-operator uses it in a different shape:

* **One node on a laptop that idles most of the day.** It gets bursts when a ticket arrives and long waits for a human approval.
* **Crash-prone workers.** Each task runs a Claude agent in a container that can die mid-step and be restarted.
* **Effects that must not repeat.** `terraform apply`, a secret rotation or a Jira comment must happen exactly once.
* **A single writer per task** (the coordinator), plus many readers (the UI, the agents).
* **TypeScript in the same process** that would like to ask "seen?" in microseconds, not over a socket.

Measured on 0.18 (ADR 0002 §9.1, one idle node): **145 MB RSS, 3.6% CPU**. The BEAM flags of `KURWA_PROFILE=laptop` bring the CPU to
1.05% and the RSS to 122 MB. A write-driven WAL sync and a lazy metrics sampler come in branch `perf/idle-footprint`, and their numbers are in that PR.
What remains, ~120 MB, is the runtime and loaded code. Redis idles at 12 MB and PostgreSQL at 24 MB on the same VM.
On a laptop the store is a guest, so its idle cost should round to zero.

The agent workload also needs operations that are patterns today, assembled from keys by every user:
claim a step with a lease, remember the result of a tool call, wait for an approval without polling, meter a quota, keep a tamper-evident audit.

## 2. Decision

Build **kurwa-core**, a Rust library and server with the same data model, and two ways to run it:

| mode | what | for |
|---|---|---|
| **embedded** | `@kurwa/core`, a Node addon (napi-rs) and a C ABI; the store lives in the caller's process and files | one operator on one laptop: no extra process, no port, no container |
| **server** | `kurwad`, one static binary (tokio), HTTP + Redis protocol | several processes on one machine, the team UI, tests |

The **Elixir edition stays** the clustered product: replication, every wire protocol, the dashboard. kurwa-core v1 is a single node.
Section 8 shows how the two meet later.

## 3. What is kept from ADR 0001 and 0002

* The record: `{key, lamport, node, alive?, wall, expires_at}`, plus `value` for valued sets (ADR 0002). Merge is LWW on `{lamport, node}`, a total order.
* Plain sets: no values, no scans. Valued sets: values, listing by prefix or range with a cursor, bounded size.
* TTL per key. Tombstones with a TTL.
* **Fail closed:** an error is never read as "not seen". In embedded mode an I/O error raises; it does not return `false`.
* The same HTTP and Redis surface for everything the two editions share, so `clients/js`, `clients/go` and `test/drivers` run against both.

## 4. Agent primitives (new in kurwa-core; the Elixir edition may adopt them later)

Each one is one call in TypeScript, a Redis command (`KURWA.*`, RESP3) and an HTTP route.

### 4.1 Lease claim: exactly one worker runs a step, and a dead one lets go

```ts
const c = await db.claim("step:PLAT-101:3", { owner: "worker-7", ttl: 60_000 });
// { ok: true, token: 4711n }  |  { ok: false, owner: "worker-3", expiresAt }
await db.renew("step:PLAT-101:3", c.token, 60_000);       // heartbeat
await db.complete("step:PLAT-101:3", c.token, result);    // the step is done for good: later claims get { done, result }
await db.release("step:PLAT-101:3", c.token);             // give up without completing
```

The `token` is a **fencing token**: it is the record's Lamport stamp, so it only grows. Every later write that carries a token (`renew`,
`complete`, and the ledger below) is refused if a newer claim exists. A worker that was paused past its lease cannot overwrite
the one that took over. This is the step from `SET NX` (once) to "once, even when workers die".

### 4.2 Effect ledger: a tool call is executed once, and its result is replayed

```ts
const e = await db.effect("PLAT-101", "terraform.apply", argsHash, { token, ttl: "90d" });
if (e.state === "run")  { const r = await apply(); await db.effectDone(e, r); }
if (e.state === "done") { return e.result; }              // replay, no second apply
if (e.state === "running") { /* another worker holds it: wait or watch */ }
```

The key is `(scope, tool, hash(args))`. It is built on 4.1 and a valued set. A crash between "run" and "done" leaves `running`
until the lease expires, and the next worker then sees `run` again. That is the honest answer: whether the first attempt reached
the outside world cannot be known, so the playbook decides, and the ledger records which way it went.

### 4.3 Watch: wait for a change instead of polling

```ts
for await (const ch of db.watch({ prefix: "approvals:PLAT-102" , since: version })) { … }
```

Embedded mode gives an async iterator. The server sends RESP3 push messages (`KURWA.WATCH`) or HTTP server-sent events (`GET /watch?prefix=`).
Every change carries its `version`, which is the record stamp, so a client that reconnects resumes from `since` and misses nothing.
History for `since` is kept for `watch_window` (default 10 minutes). Further back, the client is told to reload.
This lets an agent wait for approval, and the UI update live, with zero load in between.

### 4.4 Scoped documents with text search

Valued sets as in ADR 0002, plus an optional **in-memory inverted index (BM25)** per set, built on open and updated on write.
It is for small sets: memory facts, runbooks, task notes, up to ~100 k documents. `search(sets[], query, limit)` runs across scopes.
It has no external engine. Vector search is out of v1, and an embedding column can come later.

### 4.5 Quota counters

```ts
await db.take("claude:window", 1, { capacity: 45, refillEvery: "5h" });   // { ok } | { waitMs }
```

Token-bucket and sliding-window counters as a first-class type. Their state is persisted, so a restart does not reset a quota.
They replace "rate slots" built from `SET NX` keys.

### 4.6 Audit log: append-only and tamper-evident

```ts
const { seq, hash } = await db.append("audit:2026-12", entry);   // entry.prev = hash of seq-1
await db.verify("audit:2026-12");                                // walks the chain
db.read("audit:2026-12", { from: seq, limit: 500 })              // and by time
```

One stream per name, split by month. Each entry stores the SHA-256 of the previous one, and `verify` reports the first break.
The streams export to JSONL.

### 4.7 Blobs for checkpoints

`putBlob(bytes) → sha256`, `getBlob(sha)`, reference counting through the keys that name them, and GC of unreferenced blobs after a grace period.
Agent checkpoints and attachments are stored once however often they are referenced. Blobs are files under `blobs/aa/bb…`, not records.

## 5. Inside

* **Memory layout.** Keys and records sit in a sharded open-addressing table (hashbrown) with keys stored inline up to 24 B and in an
  arena beyond that. Metadata is packed: a 64-bit Lamport, a 16-bit node id, a 1-bit flag and two 48-bit times. **Target ≤ 80 B per plain key**
  (ETS measured: 128–185 B). Valued sets keep an ordered index (B-tree) for listing.
* **Durability.** A WAL with **group commit**: writes in a window (default 20 ms) share one fsync. A caller that must not lose a write
  (approvals, claims) passes `durable: true` and returns only after its fsync. Snapshots are taken when the WAL passes a size threshold.
* **Idle means idle.** There are no periodic timers when nothing happens. The WAL flush is armed by a write; TTL expiry is lazy on read plus a
  timer wheel that sleeps until the next expiry; there are no metrics sampled unless someone asks. **Target: 0.0% CPU when idle**, measured as
  cgroup CPU time over 10 minutes.
* **Concurrency.** Per-shard `RwLock`s; reads take no global lock. The server is a tokio runtime with a small worker pool (2 by default).
* **One process per data directory.** The embedded store takes an exclusive file lock. A second process gets a clear error telling it to use the
  server mode, and it never corrupts the data.

## 6. Targets (acceptance, measured with `bench/operator_footprint.sh` extended)

| | 0.18 Elixir (measured) | kurwa-core server (target) | kurwa-core embedded (target) |
|---|---|---|---|
| RSS idle | 145 MB (122 MB laptop profile) | **≤ 15 MB** | **≤ 5 MB** added to the host process |
| CPU idle | 3.6% (1.05%) | **0.0%** | **0.0%** |
| RAM per plain key | 128–185 B | ≤ 80 B | ≤ 80 B |
| `EXISTS` | p50 0.12 ms (RESP) | p50 ≤ 0.05 ms (RESP) | ≤ 2 µs (in-process) |
| claim / `SET NX` | p99 6–10 ms, max 419 ms | p99 ≤ 1 ms (not durable) | p99 ≤ 0.2 ms (not durable) |
| image / binary | 253 MB image | ≤ 15 MB static binary | addon ≤ 5 MB per platform |

## 7. Non-goals for v1

Replication and clustering, the PostgreSQL/MySQL/MongoDB/SQL Server/9P frontends, vector search and multi-tenant auth beyond a token
all stay in the Elixir edition or come later.

## 8. How the two editions meet

* **Shared conformance tests.** `test/drivers` and a new `conformance/` suite (HTTP + RESP) run against `kurwad` and the Elixir node in CI.
  The editions agree on every shared command.
* **Same records.** Export and import as frames or JSONL in the same layout. A laptop store can be pushed into a cluster.
* **Later, one of two:**
  - (a) **kurwa-core as an engine of the Elixir edition.** `Kurwa.Store.Engine` is already a behaviour, so a `Kurwa.Store.Core` NIF engine
    would bring the per-key memory and the agent primitives to the cluster, while BEAM keeps replication and the protocols.
  - (b) **Replication in Rust.** This is decided by measurement after v1, not now.

## 9. Plan (estimates)

| phase | content | estimate |
|---|---|---|
| 1 | storage (plain sets, TTL, tombstones), WAL with group commit, snapshots; `@kurwa/core` embedded with the `clients/js` interface | 1.5–2 weeks |
| 2 | valued sets (ADR 0002 semantics), listing, the BM25 index | 1 week |
| 3 | primitives 4.1–4.3 (claim, ledger, watch) | 1 week |
| 4 | primitives 4.5–4.7 (quotas, audit, blobs) | 0.5–1 week |
| 5 | `kurwad` server: HTTP + RESP + RESP3 push; the conformance suite against both editions | 1 week |
| 6 | bench against 0.18, Redis, PostgreSQL and SQLite; docs; prebuilt addons for linux-x64/arm64 and macOS-arm64 | 0.5 week |

**5–7 weeks** in total. devops-operator can start on the Elixir node (with `KURWA_PROFILE=laptop`) and switch to embedded mode
when phase 3 lands, with no code change beyond `connect()` → `open()`.

## 10. Risks

* **Two codebases.** The editions can drift apart. The shared conformance suite is the guard, and a feature lands in one edition with a conformance test or not at all.
* **Native addons.** Prebuilds are needed per platform. Windows is not in v1, and the server mode covers it.
* **Embedded means sharing a process.** A store bug can crash the operator. Rust's safety, no `unsafe` outside the napi boundary and fuzzing of the WAL reader reduce this.
* **The ledger cannot make an outside effect atomic.** It is documented honestly (4.2), and the playbook decides the retry policy.

## 11. Alternatives

* **Keep tuning the Elixir edition** (laptop profile, lazy timers). This is measured and worth doing anyway (PR `perf/idle-footprint`), but it stops at ~120 MB
  of runtime.
* **SQLite in the operator.** It is small and proven, but it has no claim, lease, watch or ledger semantics, no network mode with the same API and no path to a cluster.
* **Redis or Valkey.** At 12 MB it is small, but it is a separate process, has no fail-closed semantics for the agent primitives (those would be Lua scripts),
  and is not our product.

## 12. Open questions

1. Names: `kurwa-core` / `kurwad` / `@kurwa/core`?
2. The license of the core (the same as the Elixir edition?).
3. Should option 8(a) (core as a NIF engine) be planned right after v1?
4. The default for `durable`: off (group commit, ≤ 20 ms at risk) or on for claims and approvals only (proposed)?
