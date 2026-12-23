# ADR 0002: Valued sets — small, listable, replicated records

* **Status:** superseded by [ADR 0004](0004-kurwadb-for-dop.md) (2026-12-20). The clustered valued sets are not built: devops-operator gets typed records in an embedded store instead. Kept for its measurements (§9.1). The PostgreSQL, MySQL, MongoDB and SQL Server frontends it extends (§6.3, steps 7 and 9) were removed by [ADR 0018](0018-remove-sql-and-mongo-frontends.md) (2026-12-23).
* **Date:** 2026-12-04
* **Supersedes:** nothing. ADR 0001 stays in force for every set that is not a valued set.
* **Driver:** devops-operator (dop) wants to run on kurwadb alone, without PostgreSQL.

Unlike ADR 0001, this record argues both sides, because it bends the rule that ADR 0001 rests on.
The numbers marked *measured* come from this codebase or from bench runs named here.
Numbers marked *estimate* are still to be measured, and §9 lists how.

## 1. Context

devops-operator is an AI DevOps engineer that runs on a laptop. It already uses kurwadb for what kurwadb is built for:

| set | job |
|---|---|
| `seen.jira`, `seen.slack` | each external event is handled once (TTL 30 d) |
| `once.step` | each plan step is executed once: `SET NX` picks the single winner |
| `once.post`, `deny`, `facts.hash`, `rl.*` | no double posts, a fast blocklist, duplicate checks, rate slots |

It also keeps state that needs **values and listing**. Today that state would go to PostgreSQL:

| data | shape | size after a year (estimate) |
|---|---|---|
| shared memory facts per scope (`team`, `repo:x`, `aws:y`…) | ~200 B JSON each; "all facts of scopes X, Y" before every agent step | 2–5 k facts |
| fact history | append-only, read by id | 10–20 k entries |
| tasks, plans, approvals | a JSON document per task; listing by state | 1–5 k |
| audit log | append-only; read by task and by time range | 0.5–2 M entries |

It was decided on 2026-12-04 to extend kurwadb so that the operator needs no PostgreSQL. The same feature also gives kurwadb a second
job it is good at: small replicated tables such as configuration, feature flags, sessions or job state, which today make people run a
second database next to it.

## 2. Decision

Add a second **kind** of named set, the **valued set**. A plain set keeps every property of ADR 0001: no values, no scans, the same
paths and the same numbers. A valued set differs in four ways:

1. **Each member carries a value.** The value is an opaque binary of at most 64 KiB by default (`valued_max_value`).
2. **It is placed by the name of the set, not by the key.** All members live on the same `n` replicas and in the same local shard.
3. **It can be listed.** A listing is ordered by key, takes a prefix or a range, a limit (at most 1000) and a cursor, and is a quorum read.
4. **Its size is bounded.** It holds at most `valued_max_members` keys, 1 M by default. A write beyond the bound is refused with an error
   that says so.

Everything else is unchanged: Lamport-stamped LWW merge on `{lamport, node}`, TTL per key, tombstones, hinted handoff, read repair,
anti-entropy and both engines.

## 3. Data model

### 3.1 The record

```elixir
# today (6-tuple; also the literal ETS object)
{key, lamport, node, alive?, wall, expires_at}
# valued sets (7-tuple)
{key, lamport, node, alive?, wall, expires_at, value}     # value :: binary()
```

Plain sets keep the 6-tuple, so their RAM per key, WAL frames and SSTable frames stay exactly as they are (measured today: ETS 128 B per key,
LSM 3 B per key). Only `Kurwa.Record` and `Kurwa.Handoff` pattern-match the 6-tuple directly; there are 11 sites. The accessors get a
7-tuple clause, and every other caller goes through the accessors.

**The merge does not change.** `newer?/2` compares `{lamport, node}`, and the value travels with its stamp, so the order is still total
and merging is still commutative, associative and idempotent. The convergence argument of ADR 0001 carries over word for word.

**What changes is what LWW costs.** With values, two concurrent writes to one key are two different values, and the lower stamp is lost
silently. This is the cost ADR 0001 avoided, and here it is accepted on purpose. Valued sets are for data with **one writer per key**
(devops-operator: the coordinator writes facts and tasks) or with **write-once keys** (audit entries keyed by `ts:seq:node`). Two
tools are offered for everything else:

* `put_new` (`HSETNX`, `INSERT … ON CONFLICT DO NOTHING`), which claims a key once with the same single-winner path as `add_new`.
* `put_if(key, value, expected_stamp)`, a compare-and-set on the stamp, checked by a majority. It is *optional* and can come in a later step.

### 3.2 Addressing: the kind is part of the storage key

The storage key of a named set today is `<<byte_size(name), name>> <> key`. `name` is at most 255 bytes, so the length byte has no
free bit. User names must start with `[a-zA-Z0-9]` (`Key.valid_name?/1`), so a valued set is stored under a reserved first byte:

```
<<byte_size(name) + 1, ?~, name::binary>> <> key       # valued set "facts.team" → internal name "~facts.team"
```

`~` can never start a user's name, so the two kinds cannot collide, and the kind of any record is known from its key alone. That
matters because placement, sharding, engines and repair all see raw storage keys and never consult the registry. Valued set names are
limited to 254 bytes.

Which kind a request means is decided by **how it addresses the set**, never by a lookup:

| frontend | plain set (unchanged) | valued set |
|---|---|---|
| HTTP | `/sets/:set/k/:key` | `/records/:set/k/:key`, `/records/:set?prefix=&after=&limit=` |
| Redis | `SADD/SISMEMBER/SREM`, string keys | `HSET/HGET/HDEL/HEXISTS/HSETNX/HSCAN/HLEN*`, `HEXPIRE` for TTL per field |
| PostgreSQL | a table with one column `key` | a table with columns `key text, value text|bytea` (see §6.3) |
| 9P | `/sets/<set>/<key>` (listing refused) | `/records/<set>/<key>`: the file content is the value, and **listing is allowed** |
| MySQL, MongoDB, SQL Server | unchanged | step 9 (§8); until then valued sets are not visible there |

\* `HLEN` is approximate, as `count` is today.

## 4. Placement and local layout

* **Ring.** `Placement.targets/2` gets the placement key instead of the storage key. For plain sets that is the storage key itself, so nothing
  moves. For valued sets it is the `<<len, ?~, name>>` prefix, so every member of a valued set has the same preference list.
* **Shards.** `Store.shard_for/1` uses the same placement key, so a valued set lives in one local shard. Its writes are serialised through
  one shard process. That is fine for the sizes in §1, and it is why the size is bounded.
* **Hot spot.** A busy valued set loads one replica group instead of the whole ring. This is the price of listing without scatter-gather,
  and it is the second reason for the bound. Spreading a big table over several valued sets (`audit.2026-12`, `audit.2027-01`) is the
  documented answer.

### 4.1 Listing in each engine

* **LSM.** SSTables and the memtable are already ordered by storage key, so a listing is a seek on the sparse index to the set prefix (+ `after`),
  then a merged walk of the memtable and the tables until `limit` live records are found. The Bloom filters are not used on this path.
  This is the natural fit.
* **ETS.** Tables are `:set` (hash), and a fold would scan the whole shard. A valued set therefore gets a companion `:ordered_set` index
  in its shard that holds storage keys only, and is updated in the same `put`. A listing walks it with `:ets.next/2` from the prefix and
  reads each record from the main table. Plain sets do not pay for this index (estimate: +40–60 B per *valued* member).

### 4.2 Quorum listing

`Coordinator.list(set, prefix | after, limit)` asks `r` replicas of the set's preference list for a page. It merges the pages key by key
with `Record.merge/2`, drops tombstones and expired keys, and returns at most `limit` keys together with a cursor (the last key). Replicas
that returned an older record for a key get **read repair**, the same as on a point read. Pages from replicas can end at different keys,
so the coordinator returns a key only if it is below the smallest "last key" among the replicas that sent a full page. That keeps a page
correct without a second round trip.

`503` rules from ADR 0001 apply: if fewer than `r` replicas answer, the listing fails and never returns a short page as if it were complete.

## 5. Replication details that change

* **Anti-entropy.** `Repair.record_digest/1` must include `:erlang.phash2(value)` for valued records. Otherwise two replicas with the
  same stamp but different values would look equal. Equal stamps with different values cannot happen with a single coordinator stamping
  a write once, but the digest must not rely on that. Bucket swaps carry values, so a swap is bounded by `valued_max_value ×` keys per bucket.
* **Hinted handoff** stores the 7-tuple as it is.
* **WAL and SSTable frames.** The key is already in the frame header. The value goes into the `term_to_binary` payload, so scanning a block
  still compares bytes and decodes only the matching record.
* **Extractor cache.** Plain keys only. Valued reads bypass the cache in v1.

## 6. Frontends

### 6.1 HTTP

```
PUT    /records/:set/k/:key           body = value (any content type, stored as bytes); ?ttl= as today
PUT    /records/:set/k/:key?new=1     only if absent: 201, or 409 if the key exists
GET    /records/:set/k/:key           200 + value | 404 | 503
DELETE /records/:set/k/:key
GET    /records/:set?prefix=p&limit=100            {"items":[{"key":..,"value":..}],"next":"<cursor>"}
GET    /records/:set?after=<cursor>&limit=100
GET    /records                       valued sets that exist (registry)
```

Values are returned base64url-encoded in JSON when they are not valid UTF-8, with `"b64":true` on the item, the same rule as keys today.

### 6.2 Redis

A valued set is a Redis **hash**: `HSET set key value`, `HGET`, `HDEL`, `HEXISTS`, `HSETNX` (single winner), `HMGET`,
`HSCAN set cursor MATCH prefix* COUNT n` (only `prefix*` patterns are accepted, because anything else would be a scan of the set), and
`HEXPIRE` / `HTTL` for TTL per field, as in Redis 7.4. `HGETALL` is refused on sets larger than one page, with a message that points to `HSCAN`.

### 6.3 PostgreSQL

* `CREATE TABLE facts_team (key text PRIMARY KEY, value text)` creates a **valued** set. A table with one `key` column stays a plain set, as today.
  The kind is fixed at creation.
* `INSERT … ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value` (upsert), `ON CONFLICT DO NOTHING` (claim), `UPDATE … WHERE key = …`.
* `SELECT key, value FROM t WHERE key = $1 | key = ANY($1) | key LIKE 'p%' | key > $1 ORDER BY key LIMIT n`, with `n ≤ 1000`.
  A `SELECT` with no key predicate and no `LIMIT` is refused, with the reason, as today.
* `value` is `text` or `bytea`, chosen at `CREATE TABLE`. JSON is stored as text, and there are no operators on it.
* **Open:** how the pg catalog knows the kind of a table whose set was created over HTTP. Proposed: the registry records the kind next to
  the name (`_sets` member `~name`).

### 6.4 9P

`/records/<set>/<key>`: `read` returns the value, `write` sets it, `remove` deletes it, and **`ls` lists the set**, page by page,
because for a valued set a listing is no longer a lie.

## 7. What this costs, honestly

| cost | size |
|---|---|
| ADR 0001's "no values, no scans" no longer describes the whole product | real; the README and site need a second section, and plain sets keep the promise |
| LWW can drop a concurrent value write | by design; `put_new` and `put_if` are the answers; documented in big letters |
| a valued set is one replica group (hot spot) | bounded by `valued_max_members`; split by time or tenant |
| record arity changes in two modules, and frames carry an optional value | contained; plain-set frames are byte-identical (to be verified by a test) |
| ETS valued sets need an ordered index | only for valued members (estimate +40–60 B each) |
| plain-set performance | **must not regress by more than 2%** on the existing benches, otherwise the change does not merge |

## 8. Plan (each step is a PR with tests on both engines and the cluster suite)

1. `Kurwa.Record`: the 7-tuple and its accessors; WAL and SSTable frames carry the value; digest includes the value hash. Plain-set frames byte-identical (test).
2. `Kurwa.Key`: the `~` storage name, `placement_key/1`; `Placement` and `Store.shard_for/1` use it.
3. Engines: `list/4` in LSM (prefix seek + merged walk) and in ETS (the ordered companion index).
4. `Coordinator.put/get/list/put_new` for valued sets; quorum listing with merge, cursor and read repair; the size bound.
5. HTTP `/records`.
6. Redis hash commands (`HSET` … `HSCAN`, `HEXPIRE`).
7. PostgreSQL: valued tables, upsert, `LIKE 'p%'` / range / `LIMIT`; the catalog shows the `value` column.
8. 9P `/records`.
9. MySQL, MongoDB, SQL Server; the dashboard shows valued sets with member counts and the size of values.
10. Docs: README section, ARCHITECTURE section, PERFORMANCE rows, site.

Rough size: steps 1–4 are the core, about a week and a half; steps 5–8 about a week; step 9 depends on scope. **Estimate**, not a commitment.

## 9. How it will be measured (before *accepted*)

* `bench/valued.exs`: put, get and list (page of 100) p50/p99 at 1 k, 100 k and 1 M members, with 200-byte values, on ETS and LSM, one node and three nodes.
* RAM per valued member with 200-byte values (ETS, LSM) against plain keys.
* The existing `bench/local.exs`, `bench/cluster.exs`, `bench/versus.sh`: plain sets within 2% of 0.18.0.
* The cluster suite, extended: a listing after an outage, read repair of a value, anti-entropy converging two different values with equal keys,
  and LWW on concurrent `HSET` (the loser is the lower stamp and nothing else).
* devops-operator's workload replayed: 25 k seen keys + 5 k facts + 2 k tasks + 500 k audit entries; idle RSS and disk against PostgreSQL 17 with the same data.

### 9.1 Baseline, measured 2026-12-04 (before any change)

`bench/operator_footprint.sh`, one run on a test VM (12 vCPU, Docker, otherwise idle). Single node each, defaults. 33-byte keys with a TTL
of 30 days. Redis uses string keys with `EX`, because set members have no TTL of their own.

| | kurwadb 0.18 ETS | kurwadb 0.18 LSM | Redis 8 | PostgreSQL 17 |
|---|---|---|---|---|
| RSS idle, empty | 145 MB | 144 MB | 12 MB | 24 MB |
| RSS, 300 k keys | 201 MB | 196 MB | 45 MB | 80 MB |
| CPU when idle | **3–4%** | **3–4%** | 0.2% | 0.04% |
| disk, 300 k keys | 29 MB | 29 MB | 14 MB | 156 MB |
| `EXISTS`, 8 clients | 48.9 k/s, p50 0.12 ms | 53.3 k/s, p50 0.10 ms | 69.2 k/s, p50 0.06 ms | 37.4 k/s |
| `SET NX EX`, 8 clients | 14.0 k/s, p99 6 ms, max 419 ms | 14.1 k/s, p99 10 ms | 51.0 k/s, p99 0.24 ms | 0.64 k/s (fsync) |

Three findings, recorded here because they matter to a laptop user more than throughput does:

1. **Idle CPU of 3–4%** on a node that does nothing. Redis and PostgreSQL stay below 0.2%. Suspects to measure one at a time: scheduler
   busy-wait (`+sbwt none +sbwtdcpu none +sbwtdio none` in `vm.args`), the metrics sampler (once a second), the anti-entropy tick and the sweeper.
   On a single node (`n=1`) anti-entropy has no peer and could be skipped.
2. **The BEAM baseline of ~145 MB** dominates at small data sizes. Candidates: start only the frontends that are configured (check that idle frontends
   cost nothing), a smaller allocator carrier size, and fewer shards when `n=1`.
3. **The tail of `SET NX`** on one node: p99 is 6–10 ms and the max is 240–420 ms, against a p50 of 0.16 ms. Since `w=1`, the single-winner
   path probably still takes a round meant for a majority. This is worth a profile.

**Follow-up, measured the same day** (`ERL_AFLAGS`, one idle node, 6 samples over 60 s after a 30 s settle):

| flags | idle CPU | RSS |
|---|---|---|
| defaults (12 schedulers on this VM) | 3.57% | 132 MB |
| `+sbwt none +sbwtdcpu none +sbwtdio none` | 2.28% | 144 MB |
| the same + `+S 2:2 +SDcpu 2:2 +SDio 2` | **1.05%** | 122 MB |
| the same + `KURWA_SHARDS=2` | 1.27% | 125 MB |

Busy-wait plus the number of schedulers explain two thirds of the idle CPU. The remaining ~1% is periodic work: the metrics sampler,
anti-entropy and the sweeper. RSS barely moves with flags, so ~120 MB is the runtime plus loaded code. Cutting it means loading fewer
applications or frontends, not changing flags.

LSM RSS equals ETS RSS here because 300 k keys still fit in the memtable. The 3 B per key of the LSM engine shows only after a flush.

## 10. Alternatives considered

* **Keep PostgreSQL for the operator's state.** This works and is boring, but it costs a second database on a laptop (and in a cluster) for a few MB of data, and kurwadb gains nothing.
* **SQLite inside the operator's core.** It has the smallest footprint, but it is not replicated, and kurwadb gains nothing.
* **Values in plain sets, and listing as a cluster-wide scatter-gather.** This keeps a single kind, but listing would touch every node and
  every shard, the hot path of plain sets would pay for values, and ADR 0001 would be broken for everybody instead of for those who opt in.
* **Encode the value into the key, and add only listing.** No arity change is needed, but values cannot be updated in place (delete + add is two
  writes with no atomicity), keys get large, and Bloom filters fill with payload.

## 11. Open questions

1. The default limits: 64 KiB per value, 1 M members per set, 1000 per page. Are they right for the targets beyond devops-operator?
2. Should `put_if` (CAS on the stamp) be in v1? devops-operator does not need it, because it has a single writer.
3. In the PostgreSQL catalog, should the kind be recorded in the registry (proposed) or derived from the table definition each time?
4. Should the extractor cache cover valued reads in v1?
