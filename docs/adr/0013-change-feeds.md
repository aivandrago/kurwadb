# ADR 0013: Change feeds and subscriptions

* **Status:** proposed (2026-12-22)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 §5.5 (step D names `watch(prefix)`), ADR 0006 §2.3 (record versions = the write sequence).
  Used by [ADR 0007](0007-semantic-answer-cache.md) (invalidation), [ADR 0012](0012-embedding-versioning.md) (progress)
  and [ADR 0016](0016-distributed-mode.md) (the replicated log is the feed).

## 1. Context

How dop learns that something changed, today:

* **Polling a watermark.** Phase 1's index checks `COUNT(*)` and `MAX(updated)` of facts and chunks on every read
  (`packages/state/src/kurwa.ts`, `refresh()`); phase 2's mirror applies `store_outbox` "right after its own writes,
  before every shadow read, and in a look every 30 s" (ADR 0004 §5.2; `setInterval(…, 30_000)` in `store-mirror.ts`).
* **Watches** in SQLite with a next-look time (an ask's answer wakes a waiting step), checked by a loop.
* **Running tasks never hear** that a fact on their service was corrected while they ran: the context was assembled at
  step start; the next step sees the new fact only if search finds it again.
* The UI refreshes by polling the API.

Each consumer re-implements "what changed since I last looked". Inside one process the store knows exactly when a
durable write happened; it should say so, once, in order, with a position a consumer can resume from.

## 2. Decision

Every write the store makes gets a position in **one ordered change stream** (the write sequence that ADR 0006 adds as
the record version). Consumers **pull** from a position or **subscribe** with a filter and get callbacks after the
write is durable.

### 2.1 Events

```
Change { seq: u64, at: i64, kind: Put | Delete | Supersede | Retire | Drop | CacheSet | CacheDel | Counter | ChainAppend | Model,
         coll_or_key: String, id: Option<u64>, ver: Option<u64>, fields: Vec<(String, Val)> /* indexed fields only */ }
```

No bodies, no text, no values: an event says *what* changed; the consumer reads it if it cares. That keeps the feed
small and keeps secrets out of it by construction.

### 2.2 Pull

`changes(since_seq, filter, limit) → (Vec<Change>, next_seq)` — answered from an in-memory ring of recent events
(default 64 k events or 8 MB) and, for older positions, from the log frames since the last snapshot. Before the
snapshot's position, the answer is `Error::FeedTruncated { oldest }`: the consumer must resynchronise (read the state)
— never a silent gap.

**Retention across compaction**: compaction keeps the last `feed_keep_bytes` (default 4 MB) of change events in a
small `feed-<gen>.log` next to the snapshot, so a consumer that was minutes behind can still resume.

### 2.3 Subscribe (in-process)

`subscribe(filter, callback) → handle`. Callbacks run **after** the write is durable (after its fsync for counters and
chains; after the group commit for records and cache), on the store's flusher thread in Rust, and are delivered to
Node through a thread-safe function (napi `ThreadsafeFunction`), batched per commit. A slow subscriber never blocks
writers: each has a bounded queue (default 10 000 events); on overflow it receives one `Lagged { from, to }` event and
must pull. Idle cost: none (no timers; the flusher already sleeps on a condition variable).

### 2.4 Filters

`Filter { kinds, colls (or cache/counter key prefixes), fields: Vec<(String, Vec<Val>)>, scope: Option<TraverseQuery> }`
— a scope (ADR 0011) is compiled to the set of node keys at subscribe time and recompiled when node/edge collections
change.

### 2.5 API sketch

```rust
impl Store {
    pub fn changes(&self, since: u64, f: &FeedFilter, limit: usize) -> Result<(Vec<Change>, u64), Error>;
    pub fn subscribe(&self, f: FeedFilter, cb: Box<dyn Fn(&[Change]) + Send + Sync>) -> Result<SubId, Error>;
    pub fn unsubscribe(&self, id: SubId) -> Result<(), Error>;
    pub fn feed_head(&self) -> u64;
}
```

```ts
const sub = store.subscribe({ colls: ['rec.facts'], fields: { node: scopeNodes } }, (evs) => notifyTask(task, evs));
const { events, next } = store.changes(lastSeq, { colls: ['rec.facts'] }, 1000);
sub.close();
```

### 2.6 On-disk impact

The sequence number is the record version (shared change, ADR 0006 §2.3); the feed tail file is new and optional (a
store without it answers `FeedTruncated` for positions before the snapshot). No change to existing frames.

## 3. How dop uses it

* **Answer cache invalidation** (ADR 0007) is an internal subscriber (synchronous, inside the write path, not a
  callback).
* **Running tasks**: a step's context lists the fact ids it was given; dop subscribes to changes of those ids and of
  facts on the task's scope. Between steps, if any changed, the next step's prompt starts with "Changed since your last
  step: F12 corrected (…)", and the audit records `knowledge.changed`.
* **Health and UI**: Server-sent events from a subscriber replace the 2–5 s polls of the knowledge pages (dop's API
  layer).
* **Watches of step D** (ADR 0004 §5.5): an ask's answer is a record or chain row; the waiting step is a subscription
  instead of a next-look loop (in the same process; across processes see ADR 0016).
* **The phase-2 mirror** keeps its SQLite outbox (the triggers are in SQLite, not the store); the store-side feed is
  what consumers of the *store* use after the read flip.

## 4. Measurement plan (pass/fail)

| what | pass |
|---|---|
| latency, durable write → callback (in-process, Node) | p99 ≤ 1 ms after the commit (*target*) |
| write overhead with 10 subscribers | ≤ 5% on the fsync insert row of ADR 0004 §3 |
| idle CPU with 10 subscribers | 0 ms over 60 s |
| completeness | property test: random writes, crashes and reopens; a consumer resuming from its saved `seq` sees every event after it exactly once or gets `FeedTruncated` — never a gap |
| overflow | a stalled subscriber gets `Lagged` and writers are not slowed (test) |
| memory | ring at defaults ≤ 8 MB; ≤ 1 MB at dop's write rates (estimate: ~1 200 audit rows + a few hundred record writes a day) |

## 5. Risks

* **Callbacks into Node from another thread.** napi thread-safe functions are the supported way; a callback that throws
  is caught and counted, never propagated into the writer.
* **Consumers that assume exactly-once.** The contract is "every event after `seq`, in order"; a consumer that crashes
  after acting and before saving its `seq` sees events again. Documented; dop's consumers are idempotent (they read the
  current state).

## 6. Rollout order

1. Sequence numbers (shared format change) and `changes` from the ring + log.
2. `subscribe` in core and binding; cache invalidation on it (ADR 0007).
3. Feed tail file across compaction.
4. dop: running-task notices, SSE for the UI, watches (step D).

## 7. Not doing

* A network protocol for the feed in embedded mode (ADR 0016 provides remote feeds through the cluster).
* Event bodies in the feed (a consumer reads the record).
* Exactly-once delivery or consumer groups.
