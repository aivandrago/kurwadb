# Performance

## The rule

Speed is part of the contract, not a side effect of it.

**A release that is slower than the one before it is a broken release.** The
regression is the bug; it gets fixed before the release ships, rather than
recorded as the new baseline.

A promise like that is only worth making if it can be checked, so:

* every number here comes from a script in [`bench/`](bench), committed to the
  repository — no figure in the docs or on the site is hand-written;
* every version gets its own column, measured the same way on the same machine;
* [`docs/index.html`](docs/index.html) (the site) carries the current numbers,
  and is updated in the same commit as this file.

## Reproducing

```sh
KURWA_DATA_DIR=tmp/bench mix run bench/local.exs   # footprint, layer costs, single node
MIX_ENV=test mix run --no-start bench/cluster.exs  # three real nodes, quorum
bench/http.sh                                      # the HTTP gateway, via ApacheBench (CLIENTS=4 by default)
bench/lsm_http.sh                                  # both engines over HTTP, 1M keys, hits on disk
MIX_ENV=test mix run --no-start bench/quorum_parts.exs  # a quorum read, timed in parts
bench/client_ceiling.sh                            # is the load generator the ceiling?
REDIS_DIR=... bench/versus.sh                      # against Redis: HTTP, and RESP with RESP
```

Measured on Apple M4, 10 cores, Elixir 1.20.4 / OTP 29. All three cluster nodes
share that one machine, so the cluster figures are pessimistic: on separate
hosts they trade CPU contention for real network latency. Each figure is a
single run unless stated. Measured variance, so that "noise" is a number rather
than a shrug: `Store.put` moves ±10% between runs and `Kurwa.add` ±3%, while the
HTTP figures move ±7% - the 0.3.0 HTTP column is the midpoint of two runs. Treat
a change inside those bands as noise.

**Run them on a quiet machine, one at a time.** The HTTP benchmark reads about
30% low when it starts within a minute of the cluster benchmark, which is how
the 0.1.0 reconnect figure came to be wrong. Both scripts now warm up and
discard first, and `bench/http.sh` warns if another BEAM is already running.

## Storage footprint

A key carries four fixed metadata fields and no value, so the cost per key does
not grow with the cluster or with write history.

| | 0.1.0 | 0.2.0 | 0.3.0 | 0.4.0 |
|---|---|---|---|---|
| 13-byte key | 120 B | 128 B | 128 B | 128 B |
| 36-byte key | 144 B | 152 B | 152 B | 152 B |
| 100M keys, projected | 11.2 – 13.4 GB | 12.0 – 14.2 GB | 12.0 – 14.2 GB | 12.0 – 14.2 GB |

0.2.0 gave every record an expiry field, which is one machine word per key
whether or not the key uses it. That is the price of per-key TTL; it buys back
the memory of every key that now deletes itself instead of being swept by hand.

## Single node, in-process

| | 0.1.0 | 0.2.0 | 0.3.0 | 0.4.0 | 0.5.0 | 0.6.0 | 0.8.0 | 0.9.0 | 0.11.0 |
|---|---|---|---|---|---|---|---|---|---|
| `Clock.tick` | 26 ns | 26 ns | 26 ns | 26 ns | 26 ns | 26 ns | 33 ns | 31 ns | 37 ns |
| `Placement.targets` | 322 ns | 316 ns | 311 ns | 301 ns | 304 ns | 320 ns | 292 ns | 320 ns | 329 ns |
| `Store.get` (ETS only) | 382 ns | 361 ns | 366 ns | 369 ns | 349 ns | 364 ns | 339 ns | 361 ns | 374 ns |
| `Store.put` (shard + WAL) | 1.51 µs | 1.55 µs | 1.59 µs | 1.53 µs | 1.62 µs | 1.54 µs | 1.60 µs | 1.59 µs | 1.74 µs |
| `Quorum.run`, one target | 1.86 µs | 1.84 µs | 1.87 µs | 1.80 µs | 1.83 µs | 1.88 µs | 1.78 µs | 1.90 µs | 1.93 µs |
| `Kurwa.add` | 5.25 µs | 5.39 µs | 5.44 µs | 5.07 µs | 5.21 µs | 5.31 µs | 5.08 µs | **4.52 µs** | **3.28 µs** |
| `Kurwa.member?` | 3.15 µs | 3.08 µs | 3.12 µs | 2.94 µs | 2.87 µs | 3.04 µs | 2.86 µs | **2.23 µs** | **1.24 µs** |

A key with no expiry answers `member?` without reading the clock at all - the
`:never` case is a separate function head - so TTL costs the keys that do not
use it nothing. Every difference in this table up to 0.8.0 is inside run-to-run
variance. 0.9.0 is not: `Kurwa.add` and `Kurwa.member?` now go through
`Quorum.request`, which starts one process instead of two. The `Quorum.run` row
is the old function, still used for `count` and the set registry. Mean of two
runs.

0.11.0 again, and for a smaller reason: when the only replica is the node
itself - one node, or `n=1` - `Quorum.request` answers inline instead of
starting a collector to wait for nobody. In a cluster nothing changes, because
there is always a remote replica to wait for. `Store.put` reads 9% higher, and
is inside its ±10%: nothing on that path changed.

## Three nodes, quorum (n=3 r=2 w=2)

| | 0.1.0 | 0.2.0 | 0.3.0 | 0.4.0 | 0.4.0, re-run | 0.8.0 | 0.9.0 | 0.11.0 |
|---|---|---|---|---|---|---|---|---|
| `add`, single client | 46.6 µs | 45.7 µs | 45.3 µs | 41.5 µs | — | 48.4 µs | **38.0 µs** | 39.6 µs |
| `member?`, single client | 46.8 µs | 46.4 µs | 47.3 µs | 45.7 µs | — | 50.9 µs | **40.8 µs** | 40.6 µs |
| `add`, 64 clients | 54 300 ops/sec | 56 000 ops/sec | 55 200 ops/sec | 56 900 ops/sec | 46 500 ops/sec | 46 200 ops/sec | **64 600 ops/sec** | 63 800 ops/sec |
| `member?`, 64 clients | 59 100 ops/sec | 58 400 ops/sec | 59 000 ops/sec | 60 900 ops/sec | 44 300 ops/sec | 48 000 ops/sec | **68 600 ops/sec** | 67 700 ops/sec |
| local ETS read, 64 clients | 1 974 000 ops/sec | 1 962 000 ops/sec | 1 865 000 ops/sec | 1 959 000 ops/sec | 1 710 000 ops/sec | 1 859 000 ops/sec | 1 645 000 ops/sec | 1 543 000 ops/sec |

**Read the last two columns together, not against the ones before them.** The
cluster and HTTP benchmarks were not re-run for 0.5.0 – 0.7.0, which broke this
file's own rule, and when they were run again on 2026-10-05 every concurrent
figure came out 10–20% below the 0.4.0 column. Before calling that a regression,
0.4.0, 0.5.0, 0.6.0 and 0.7.0 were each checked out and measured the same day:
all of them landed at 44 000 – 51 000 ops/sec, 0.4.0 included. The code did not
get slower; the machine did, for multi-core work (the OS was updated in between,
and three nodes on one CPU feel that first). Single-threaded figures reproduce to
within a few percent, so the table above is unaffected.

0.8.0 is the median of three runs; on the same day the same three runs spread
from 43 400 to 49 600 for `add`, wider than the ±7% quoted above. The re-run
0.4.0 column is a single run. 0.9.0 is the median of three, measured on
2026-10-06 on the same machine - see [What 0.9.0 changed](#what-090-changed).
0.11.0 is the median of three the same day; every row is within 4% of 0.9.0,
and the local ETS read - which no change since 0.8 touches - is the one that
moved most, 6%, which is a fair measure of the noise.

## HTTP gateway, one node

| | 0.1.0 | 0.2.0 | 0.3.0 | 0.4.0 | 0.4.0, re-run | 0.8.0 | 0.9.0, four clients |
|---|---|---|---|---|---|---|---|
| `GET /k/:key`, keep-alive, 64 conn | 113 000 req/sec | 126 000 req/sec | 123 000 req/sec | 119 000 req/sec | 103 000 req/sec | 106 000 req/sec | **130 700 req/sec** |
| `GET /k/:key`, new connection each | ~~5 900~~ req/sec | 32 500 req/sec | 31 700 req/sec | 33 400 req/sec | 28 200 req/sec | 30 000 req/sec | 28 500 req/sec (one client) |
| `POST /batch`, 100 keys per request | 3 891 req/sec — 389 100 keys/sec | 4 084 req/sec — 408 400 keys/sec | 3 956 req/sec — 395 600 keys/sec | 3 967 req/sec — 396 700 keys/sec | 3 782 req/sec — 378 200 keys/sec | 3 962 req/sec — 396 200 keys/sec | **4 460 req/sec — 446 000 keys/sec** |

Same story as the cluster: 0.4.0 measured on 2026-10-05 is slower than 0.4.0
measured in September, and 0.8.0 is at or above it on every row. Single runs.

**The last column is measured differently, and most of its gain is that.** Up to
0.8.0 a single `ab` produced the load, and `ab` is one thread. Split across
processes at the same 64 connections in total, against the same 0.8.1 node:

| `ab` processes | req/sec |
|---|---|
| 1 | 96 900 |
| 2 | 119 200 |
| 4 | **133 900** |
| 8 | 131 300 |

So every keep-alive figure before 0.9.0 was the client's ceiling, not the
server's. `bench/http.sh` now runs four (`CLIENTS`, in `bench/ab_parallel.sh`)
and sums them; past four the sum stops growing because the clients and the
server share ten cores. The new-connection row stays on one client on purpose:
it measures TCP setup in the kernel, and more clients only contend for that
(four read 25 000). 0.9.0 is the median of three runs for keep-alive, two for
the others.

The struck-through figure is a bad measurement, not a slow release. It was taken
by hand before `bench/http.sh` existed, immediately after a 30 000-request run,
so it was measuring sockets stuck in TIME_WAIT rather than the gateway. Corrected,
connection reuse is worth about 4×, not 19× - still enough that a client which
reconnects per request is benchmarking TCP.

`POST /batch` is the pipelining equivalent and remains the right tool above a few
thousand keys per second.

## The SQL and MongoDB frontends (removed)

The PostgreSQL, MySQL, SQL Server and MongoDB frontends were removed after
0.18.0, with their benchmarks. Their measurements, and the scripts that took
them, are in tag `v0.18.0`. In short: every wire format landed within its
noise of the others (HTTP 124-132k, RESP 125-129k, PostgreSQL 136-147k, MySQL
127-133k requests a second on one node), which is why none of them was what
a request cost.

## SET NX: one winner, two round trips

`Kurwa.add_new/2` - `SET NX` - asks the
first replica in a key's preference list alone, then the rest (see
ARCHITECTURE.md, "One winner without a leader"). `bench/cluster.exs`, three
nodes, 0.12.0, two runs:

| | `add` | `add_new` |
|---|---|---|
| single client | 40.5 – 41.3 µs | 47.1 – 47.8 µs |
| 64 clients | 61 900 – 66 400 ops/sec | 58 200 – 59 900 ops/sec |

The second round trip costs less than a whole one because a third of the time
the coordinator is itself the first replica and phase one is local.

## The Redis frontend, against Redis

0.11.0 answers RESP, so `redis-benchmark` can drive both servers the same way:
the same client binary, the same command, four client threads, 64 connections,
one node each. `bench/versus.sh`, two runs on 2026-10-06:

| `SISMEMBER` | Redis 8.0.3 | kurwadb, RESP | kurwadb, HTTP |
|---|---|---|---|
| one request at a time | 142 800 – 159 900 /sec | 124 900 – 128 800 /sec | 123 600 – 131 800 /sec |
| pipelined, 16 per round trip | **1 640 000 – 1 830 000 /sec** | 735 000 – 820 000 /sec | — |

Three things in that table.

**The protocol was not the gap.** kurwadb answers RESP at the same rate it
answers HTTP with a JSON body, and pgbench saw the same again. What Redis is
ahead by, 15-20% one request at a time, is the cost of a request inside the
server - a BEAM process per connection, a placement lookup, a quorum call even
when the quorum is one - not the bytes on the wire.

**Pipelined, Redis is 2.2 times faster.** A pipeline is where an event loop
over an in-memory dictionary is at its best: sixteen lookups and one write,
all on one thread. kurwadb runs the sixteen in order through the same path as
one, at about 1 µs each. That is the price of the path being the same one a
replicated read takes, and the honest summary is that Redis is the faster
single server by a clear margin.

**Latency is level.** p50 is 0.30 ms for kurwadb and 0.28-0.32 ms for Redis
one request at a time.

## What 0.18.0 changed

A read used to ask all n replicas and take the first r answers. Any r of
them overlap every write's w (r + w > n), so asking the rest bought nothing
but traffic: at n=3 r=2 a third of every read's messages. 0.18.0 asks r -
this node first when it holds a copy, since it answers inline - and the
others only if those have not answered within `read_hedge_ms` (10 ms), so a
replica that stalls costs a read the hedge rather than the 2 s timeout.
`KURWA_READ_FANOUT=all` puts the old behaviour back, which is how the two
were compared: `bench/cluster.exs`, three runs of each, alternating, on
2026-10-11.

| | asks all n | asks r (0.18.0) | |
|---|---|---|---|
| `member?`, single client | 39.7 µs | 36.7 µs | −8% |
| `member?`, 64 clients | 63 900 ops/sec | 98 600 ops/sec | **+54%** |
| `add`, single client | 45.7 µs | 41.3 µs | noise |
| `add`, 64 clients | 60 000 ops/sec | 54 700 ops/sec | noise |

Writes still go to all n replicas and wait for w, as they must, so they
move only with the noise - which that day was wide: the same configuration
spread 54 300 – 67 900 for `add`. The read gain is outside it in every run.
Read repair now happens only on the replicas a read asked; the others are
caught up by anti-entropy (`Kurwa.Repair`) as before.

With the clients' ring-aware routing on top - five local nodes, 64
goroutines, `clients/go/bench/throughput` - reads go from 44 500 a second
(all n, no routing) to 55 400 (r, routed).

## What 0.17.0 changed

0.17.0 put a dashboard on every node, and a dashboard needs numbers: every
request now bumps counters on its way through - its frontend, the
coordinator, the replica layer, the shard. That is work on every request,
and measured against 0.16.0 the first cut of it was a regression, so this
release was held until it was not. Both versions were measured on
2026-10-09, alternating A B A B so that the machine's drift lands on both:

| | 0.16.0 | 0.17.0 | |
|---|---|---|---|
| `Kurwa.add` | 3.25 µs | 3.09 µs | −5% |
| `Store.get` (ETS only) | 377 ns | 350 ns | −7% |
| `Store.put` (shard + WAL) | 1.60 µs | 1.56 µs | −3% |
| `Placement.targets` | 324 ns | 302 ns | −7% |
| `GET /k/:key`, keep-alive, 64 conn | 135 000 req/sec | 136 500 req/sec | +1% |
| `POST /batch`, 100 keys | 5 340 req/sec | 5 440 req/sec — 544 000 keys/sec | +2% |
| 3 nodes, `add`, single client | 38.6 µs | 38.7 µs | 0% |
| 3 nodes, `add`, 64 clients | 65 300 ops/sec | 65 200 ops/sec | 0% |
| 3 nodes, `member?`, 64 clients | 69 100 ops/sec | 67 800 ops/sec | −2% |
| 3 nodes, `add_new`, 64 clients | 61 100 ops/sec | 61 200 ops/sec | 0% |
| PostgreSQL, one client, simple query | 49.7 µs | 50.0 µs | +1% |
| SQL Server, one client, batch | 50.4 µs | 48.8 µs | −3% |
| SQL Server, one client, `sp_executesql` | 53.4 µs | 55.6 µs | +4% |
| Redis protocol, `SISMEMBER` | 110 700 req/sec | 113 900 req/sec | +3% |

Medians: two runs of the single-node and HTTP rows, three of the cluster
rows; the one-client frontend rows are the minimum of seven rounds, median of
three runs each (`bench/frontend_latency.exs`, in tag `v0.18.0`). The machine was busy that
day - load average 5 to 15, a video call - and every figure sits inside
the noise bands above except the ones that moved because of a change below.

What the first cut cost, and what paid for it:

* **Counters on the request path.** Three atomic adds per request, but the
  first version also looked up each counter's position at runtime. Positions
  are now compile-time constants, so a count is a `:persistent_term` read and
  an add.
* **Per-peer counts were one ETS row.** "Requests sent to node B" was a
  counter every concurrent request on the node wrote, and under 64 clients
  they queued on it: writes in the cluster read 7–9% low. Peers now get a slot
  in a `:counters` array, and the regression is gone.
* **A failed update was an exception.** Counting a request against its client
  connection raised and rescued for every process that was not a registered
  connection - 167 µs. It asks the process dictionary first now: 0.08 µs.
* **`:binary.match/2` given a list compiles it every call.** The check that
  sends catalog queries to the catalog was 13 µs on every PostgreSQL query,
  which pgbench showed as 20% fewer simple-protocol transactions. The pattern
  is compiled once now, and parsing a query is 1.7 µs, against 2.2 µs in
  0.16.0, because the catalog regex no longer runs on queries that cannot be
  catalog queries.
* **Regex literals are compiled on every use since OTP 28.** The ones on
  request paths - the catalog check, `USE` in T-SQL, MySQL's column naming -
  are compiled once through `Kurwa.Re` (removed with those frontends); a set name is checked by a byte walk
  instead of a regex (690 ns before).
* **Settings were read with `Application.get_env/3`**, five or six times per
  request at about 45 ns each. They are copied into `:persistent_term` at
  boot (`Kurwa.Config.load/0`) - this is where the single-node gains come
  from, and it more than pays for the counters.
* **SSMS's catalog answers** are looked up by a normalised prefix first; a
  query that is not one costs 0.5 µs to rule out instead of 5.7.

Not measured this time: pgbench and tedious throughput. On that day the same
version moved by ±40% between runs, which says nothing about a 5% change;
they go back into the table on a quiet machine.

## What 0.9.0 changed

A quorum read took 52 µs on three nodes. Timed in parts, from inside a node of a
real three-node cluster (`n=3 r=2`, one client):

| | |
|---|---|
| `Kurwa.fetch`, whole | **52.5 µs** |
| a bare send and receive to a process on another node | **29.9 µs** |
| `:erpc.call` to another node, doing nothing | 40.3 µs |
| `:erpc.call` to another node, `Replica.get` | 43.3 µs |
| `Quorum.run`, three local targets doing nothing | 4.4 µs |
| `Placement.targets` / local `Store.get` | 2.1 / 1.7 µs |

Thirty of the fifty-two are one distribution round trip: two trips through the
kernel's TCP stack on loopback. Nothing in this repository can shorten that, and
on separate hosts it becomes the network instead. Of the rest, 10-13 µs was
`:erpc`, which spawns a process on the remote node for every call, and 4-5 µs
was the quorum, which started a collector and then a worker per replica.

So the hot path no longer uses either. `Kurwa.Replica.Endpoint` is sixteen
long-lived processes per node, registered by name; `Quorum.request/4` sends a
read or a write straight to the endpoint on each remote node, runs the local one
inline, and starts only the collector - sending is asynchronous, and the workers
existed only to wait. Late replies still land in the collector and die with it.

The first version was **slower** than what it replaced, 56 µs and 36 000 reads a
second: it put a process monitor on each remote endpoint, and monitoring a remote
name is a signal over the wire to set up and another to take down, on top of the
request and the reply. Without them it was 40 µs. What the monitors were for -
answering at once when a node drops mid-request, rather than at the deadline -
now comes from `:erlang.monitor_node/2`, which is bookkeeping in the local
distribution layer and sends nothing. It costs about 1 µs. A cluster test kills
two replicas and asserts a request needing them returns in under three seconds
against a ten-second timeout; with `monitor_node` removed, it fails.

| 3 nodes, `n=3 r=2 w=2` | 0.8.1 | 0.9.0 |
|---|---|---|
| `add`, single client | 48.4 µs | **38.0 µs** |
| `member?`, single client | 50.9 µs | **40.8 µs** |
| `add`, 64 clients | 46 200 ops/sec | **64 600 ops/sec** (+40%) |
| `member?`, 64 clients | 48 000 ops/sec | **68 600 ops/sec** (+43%) |

What is left above the round trip is about 10 µs, and most of it is the
remote endpoint and the collector waking up from sleep.

### A write that said ok and did nothing

The faster quorum made a flaky cluster test fail more often, and the test was
right. A write is stamped by its coordinator's Lamport clock. If that clock is
behind a version some replica already holds - a delete another node just
repaired onto it, say - the write loses the merge on every replica, and every
replica still answers `{:ok, winner}`. The coordinator counted those as
acknowledgements and told the client `:ok`. The key stayed deleted.

The coordinator now compares each winner with the record it sent. If any
replica kept something else, the clock is raised past it and the write goes
again, once - the stamp it would have had if this node had heard of that version
first. It costs nothing on the common path, where every winner is the record
just sent. A deterministic cluster test sets up exactly this; it failed before
the change, and the flaky one has passed twenty runs in a row since, on both
engines.

## Where an on-disk read actually goes

0.8.0 is the result of profiling the parts instead of the whole, and it is the
most useful thing in this file.

After the Bloom filter went native, an on-disk read of a key that *is* present
still cost 11 µs. Timing the pieces of that read:

| | |
|---|---|
| `:file.pread` of the block | 7.2 µs — **83%** |
| everything else (decode, index search, calls) | 1.4 µs — 16% |
| the Bloom filter | 0.05 µs — **1%** |

The filter that had just been made sixty times faster was one percent of the
read. What cost everything was the file handle: it was opened without `:raw`,
so that any process could use it, and a non-raw handle is a message round trip
to the process that owns the file. Same 1 KB read, measured both ways: **6.41 µs
shared, 1.46 µs raw.**

So a table now holds no handle at all - it is plain data, which is also what you
want in `:persistent_term` - and each reading process opens its own raw handle
on first use and keeps it (`Kurwa.Store.SSTable.Fd`, capped, so a compacted-away
table cannot pin inodes forever).

The other change is the frame format: the key moved out of the `term_to_binary`
payload into the frame header, so scanning a block for a key compares bytes and
decodes exactly one record instead of every record on the way past. Worth 9% and
a slightly smaller file, since the key is no longer stored twice.

| on-disk `get`, key present | |
|---|---|
| 0.6.0 | 11.8 µs |
| 0.7.0, Bloom in Rust | 11.0 µs |
| 0.8.0, key out of the payload | 10.0 µs |
| 0.8.0, raw file handles | ~~3.6 µs~~ — **28.7 µs** as a request saw it |
| 0.8.1, a pool of readers that own the handles | **3.4 µs** |

0.8.0 was meant to be three times faster and was, in the benchmark. On the path
a request actually takes it was **two and a half times slower** than 0.7.0, which
makes it a broken release by the rule at the top of this file.

## What 0.8.1 fixed

A raw handle belongs to the process that opened it, and 0.8.0 cached one per
process. `bench/engines.exs` reads from a single process, so it opened each file
once and measured 3.6 µs. A real read never runs in a process that lives:
`Kurwa.Quorum` gives every replica call a fresh worker, and a call from another
node arrives through `:erpc`, which spawns one too. So every read opened the
file, read one block, and closed it as the worker died:

| on-disk `get`, key present, 0.8.0 | |
|---|---|
| from a process that already holds the handle | 2.55 µs |
| from a fresh process - the real path | **28.7 µs** |
| of which the spawn itself | 0.7 µs |

Nothing caught it because nothing measured the real path. `bench/versus.sh`
writes one key into the default engine, and the HTTP benchmark never touched the
on-disk engine at all. `bench/lsm_http.sh` now does: a million keys into each
engine through `POST /batch`, eight tables flushed (the script checks the log
rather than assuming it), then a key from the first batch and a key that was
never written:

| `GET /k/:key`, 1M keys, 64 clients | ETS | LSM, 0.8.0 | LSM, 0.8.1 |
|---|---|---|---|
| key present (on disk for LSM) | 96 500 – 104 400 req/sec | 47 800 req/sec | **69 700 – 71 500 req/sec** |
| key absent | 96 600 – 102 000 req/sec | 81 500 req/sec | **101 400 – 105 500 req/sec** |

The same script on 0.9.0 with four clients instead of one, two runs - so these
are the server's figures rather than `ab`'s:

| `GET /k/:key`, 1M keys, 64 clients, 0.9.0 | ETS | LSM |
|---|---|---|
| key present (on disk for LSM) | 124 300 – 127 700 req/sec | **92 900 – 93 000 req/sec** |
| key absent | 120 400 – 124 200 req/sec | **118 300 – 120 200 req/sec** |

A hit from disk is 75% of the in-memory engine's rate; a miss is level.

These replace figures 2-3% lower that this table first carried for 0.9.0. Those
were measured with the Elixir Bloom filter, not the Rust one: `cargo` was not on
the path when the project recompiled, and `Kurwa.Native` falls back silently by
design - which is right for a build and wrong for a benchmark. The four
`BloomTest` cases that compare the two paths failed and said so; the benchmark
did not. Check `Kurwa.Native.available?()` before measuring the on-disk engine.

The fix: `Kurwa.Store.SSTable.Readers`, one long-lived process per scheduler that
owns the raw handles. A read sends the path and the range to the reader for the
caller's scheduler and gets the block back - a reference-counted binary, so no
copy. One message each way instead of an `open` and a `close`. The handle cap
went from 16 to 256 so a reader can hold every table of every shard, and a table
removed by compaction is released in every reader.

`bench/engines.exs` now starts the pool and also reports the read from a fresh
process, so the number in this file is the one a request pays. The ~30% left
between the engines on a hit is the `pread` itself; on a miss there is nothing
left - the filter answers from memory and the two engines are level.

The dataset is ~70 MB on disk and sits in the OS page cache, so a "present" read
here is a syscall answered from memory, not an SSD seek. That is the steady state
for a set that fits in page cache and the best case for one that does not.

## The native Bloom filter

0.7.0 moved one function into Rust: Bloom membership, which is the read path of
the on-disk engine. 100 000 keys, 7 probes over a 117 KB filter:

| | Elixir | Rust |
|---|---|---|
| key present | 2 728 ns | **45 ns** |
| key absent | 789 ns | **62 ns** |

Sixty times faster in the case that has to check every probe. What that bought
end to end is the more useful number, and it is smaller: an LSM `get` of an
absent key went from 380 ns to 280 ns, about 26%, because the filter was no
longer most of the cost once it stopped being slow. A present key barely moved,
at 11.8 µs to 11.0 µs - that path is a `pread` and a term decode per record in
the block, and neither is in Rust.

Which is the point of measuring rather than asserting: a 60× improvement to a
function is a 26% improvement to the operation, and the next thing worth
touching is now somewhere else.

`cargo` is optional. Without it the project compiles, the Elixir implementation
is used, and the suite passes - and a test asserts the two implementations agree
bit for bit, since a filter that disagrees with itself is a filter that says no
to a key it holds.

## What 0.6.0 changed

Durable hints. A hint is now written to the local store as it is taken, in the
*caller's* process rather than in the handoff process - a replica that is away
during heavy writing would otherwise make that one process the bottleneck for
every write that misses it. Nothing on the path of a write that reaches all its
replicas, and the column above is unchanged within variance.

## The two engines

0.5.0 added `Kurwa.Store.Lsm`, for when the keys stop fitting in memory. Both
engines answer the same contract - the whole test suite runs against either:

```sh
mix test                        # the ETS engine
KURWA_TEST_ENGINE=lsm mix test  # the on-disk one
```

200 000 keys with 13-byte names, everything flushed to disk
(`MIX_ENV=test mix run --no-start bench/engines.exs`):

| | ETS | LSM |
|---|---|---|
| resident, per key | 128.1 B | **3.01 B** |
| resident, total | 24.4 MB | 0.57 MB |
| on disk | — | 13.5 MB |
| `get`, key present, from a fresh process | 1.14 µs | **3.4 µs** |
| `get`, key absent | 1.14 µs | **0.20 µs** |

Two things to read out of that table. The same machine holds **43× more keys**,
because what stays in RAM is a Bloom filter and a sparse index rather than the
keys. And a miss is *faster* than the ETS engine, because the filter answers it
from memory without a seek - which is the common case for the jobs this store is
for, where the question is usually "no, not seen".

The `get` figures here are random keys over a 200k table, so they include cache
misses; the 349 ns in the table above is the same key read repeatedly, which is
the hot path, not the whole story.

## What 0.5.0 changed

The LSM engine, and nothing on the ETS path: the shard now passes two more
options that the ETS engine ignores. The column above is unchanged within
variance.

## What 0.4.0 changed

The set registry. System keys now route to a shard of their own, which adds one
prefix check per operation and one more shard to the supervision tree - both
free at this resolution, and the column above is unchanged or slightly better.
Registering a set name is a second quorum write, so it happens off the caller's
path and only once per set per node.

## What 0.3.0 changed

Active anti-entropy (`Kurwa.Repair`). It costs nothing on the request path by
construction: digests are computed by folding the ETS tables from a background
process, never maintained incrementally on write, and the tables are
`:protected` so reading them does not touch the shards. Every figure above is
unchanged within variance, which is the point.

A round is real work, though: it folds the whole local store once per peer. The
default interval is ten minutes and one peer per tick.

## Against Redis, measured here

Redis's own guide is blunt that comparing one benchmark tool's output to
another's and extrapolating is pointless. So this is not that: both servers were
built and run on this machine, one at a time, asked the same question by a
client with the same concurrency. `REDIS_DIR=... bench/versus.sh` reproduces it.

Redis 8.0.3, one million 13-byte members in a `SET`. Re-measured 2026-10-05, three
runs of each server, medians:

| | bytes per key |
|---|---|
| redis `SET`, hashtable encoding | **30.2 B** |
| kurwadb, ETS engine | 128.1 B |
| kurwadb, LSM engine | **3.0 B** |
| a Bloom filter on its own | 1.2 B (false positives, no deletes) |

Membership over the wire, one node, no replication on either side, 64 clients:

| | 2026-09-30 | 2026-10-05 | 2026-10-06, four client threads |
|---|---|---|---|
| redis `SISMEMBER` (RESP) | 142 600 req/sec, p50 0.24 ms | 102 400 req/sec, p50 0.33 ms | **142 800 req/sec**, p50 0.31 ms |
| kurwadb `GET /k/:key` (HTTP/1.1 + JSON) | 115 000 – 123 000 req/sec | 103 300 req/sec | **118 900 req/sec** |
| kurwadb, same question across a 3-node quorum | 59 000 /sec | 48 000 /sec | 68 600 /sec |

The same Redis binary lost 28% between the first two dates, which is the clearest
evidence that the drop in the cluster and HTTP tables above is the machine: Redis
did not change. On the second date the two servers looked tied, within 2% on
every run - **and that tie was the clients, not the servers.** `redis-benchmark`
is single-threaded by default exactly as `ab` is, and both had hit their own
ceiling. On the third date each side gets four client threads
(`redis-benchmark --threads 4`, four `ab` summed) and a million requests rather
than 200 000 - at 200 000 a Redis run lasts about a second and its rate comes
out quantised (160 000, 133 333). Medians of three: **Redis is about 20%
faster.** The range was 137 900 – 153 800 for Redis and 117 600 – 121 300 for
kurwadb.

`bench/versus.sh` measures kurwadb with one key in the default engine, so its
throughput line is the in-memory engine only. The site used to show the same
figure against the on-disk engine; that was never measured, and is now marked so.

### Reading that honestly

**Redis is four times more memory-efficient than our in-memory engine**, and an
earlier version of these docs guessed they were in the same league. They are
not. Some of the gap is what we store: a kurwadb record carries a Lamport stamp,
the node that issued it, a tombstone flag, a wall clock and an expiry - about 40
bytes of logical content against Redis's 13 - because those five fields are what
make it replicate and expire. The rest is BEAM term overhead, and Rust would
recover maybe half of it.

**The LSM engine uses ten times less memory than Redis**, which is the more
interesting direction and is not a language question at all: what is in RAM is a
Bloom filter, not the keys.

**Redis is about 20% faster** on throughput, measured with clients that are not
the bottleneck. This paragraph used to call that the cost of HTTP and JSON and
say a binary protocol would close it; with RESP built, kurwadb answers RESP no
faster than HTTP, so it is the cost of a request inside the server. See
"The Redis frontend, against Redis" above. An earlier version still called it a
tie; it was a tie between two clients.

Two caveats on the Redis side: it was built here without jemalloc (`malloc=libc`),
which usually costs it a little memory, and a single Redis node is not doing the
replication the three-node row is.

## devops-operator embedded store

The embedded edition ([ADR 0004](docs/adr/0004-kurwadb-for-dop.md)) against what devops-operator uses today: SQLite
through `node:sqlite`, with its schema, pragmas (`synchronous=FULL`, WAL) and statements copied from its state package.
The data is synthetic (`bench/dop/corpus.js`) in the shape measured on a live install on 2026-12-20: ×1 = 110 facts,
551 document chunks, 4 575 audit rows, 25 nodes; ×10 = a busy year; ×100 = far beyond it.

```sh
cargo build -p kurwa-node --release && cp target/release/libkurwa_node.so target/kurwa.node
export KURWA_ADDON=$PWD/target/kurwa.node KURWA_MODEL=<dir of minishlab/potion-base-8M>
node bench/dop/workloads.js 1 10            # operations: ops/s, p50, p99
node bench/dop/footprint.js 10 60 $KURWA_MODEL   # RSS, idle CPU over 60 s, cold open + first search
node bench/dop/embed_dump.js $KURWA_MODEL > /tmp/ours.json && python3 bench/dop/embed_parity.py $KURWA_MODEL /tmp/ours.json
node bench/dop/real.js <a copy of a state.db> $KURWA_MODEL [xN]   # the same rows on real data (never a live file)
```

Measured 2026-12-20 on a shared build server (KVM guest, AMD EPYC 7K62, 3 of 6 vCPUs for the container at low
priority, virtio disk), Node 26.15, kurwa-core 0.1.0, one run each; the server runs production services, so treat
±20% as noise and the fsync rows as this disk's numbers. Both stores run in the same Node process; "embedded" includes
the N-API call and the JSON a caller parses, the same work dop does with SQLite rows.

### Operations (p50, lower is better)

| workload | ×1 SQLite | ×1 embedded | ×10 SQLite | ×10 embedded |
|---|---|---|---|---|
| insert a fact (dup check + record + index), fsync per write | 770 µs | **313 µs** | 694 µs | **218 µs** |
| insert a fact, group commit (≤ 20 ms at risk) | — | **72 µs** | — | **64 µs** |
| similar top-3 on a node (duplicate check), BM25 | 498 µs | **57 µs** | 682 µs | **119 µs** |
| similar top-3, vector (query embedded) | — | 124 µs | — | 253 µs |
| similar top-3, hybrid (BM25 + vector, rank fusion) | — | 103 µs | — | 280 µs |
| embed one query text (model only) | — | 6.3 µs | — | 5.8 µs |
| search top-8 facts + chunks over all nodes (context assembly), BM25 | 2.10 ms | **0.35 ms** | 24.3 ms | **1.47 ms** |
| the same, hybrid | — | 0.71 ms | — | 4.70 ms |
| list the facts of a service | 123 µs | **37 µs** | 154 µs | **51 µs** |
| answer-cache hit (a review draft) | 6.7 µs | **2.5 µs** | 6.7 µs | **2.4 µs** |
| budget: add spend, check task and day totals (fsync) | 215 µs | **137 µs** | 217 µs | **149 µs** |
| audit append (fsync) | 314 µs | **176 µs** | 471 µs | **201 µs** |
| verify the whole audit chain | 41.6 ms (4 925 rows) | **19.7 ms** | 403 ms (46 100 rows) | **195 ms** |
| migrate the audit chain from SQLite, every hash checked | — | 81 ms (4 575 rows) | — | 613 ms (45 750 rows) |

p99 is in the script output; the embedded store's p99 is below SQLite's in every row. The group-commit insert has the
widest spread (p99 2.7 ms at ×1: a write that waits behind the flusher's fsync).

### Footprint (one Node process holding the data; "bare" is Node alone)

| | cold open + first search | RSS | anonymous | idle CPU, 60 s | on disk |
|---|---|---|---|---|---|
| ×1 bare Node | — | 45.2 MB | 10.3 MB | 0 ms | — |
| ×1 SQLite | **1.7 ms** | 47.4 MB | 10.6 MB | 0 ms | 6.2 MB |
| ×1 embedded | 9.4 ms | 52.3 MB | 13.2 MB | 0 ms | 4.7 MB |
| ×1 embedded + model | 15.6 ms | 55.4 MB | 16.0 MB | 0 ms | 4.7 MB (+30 MB model) |
| ×10 SQLite | **2.9 ms** | 47.6 MB | 11.0 MB | 0 ms | 62 MB |
| ×10 embedded | 54 ms | 65.9 MB | 26.8 MB | 0 ms | 29 MB |
| ×10 embedded + model | 60 ms | 68.9 MB | 29.4 MB | 0 ms | 29 MB |
| ×100 SQLite | **8.3 ms** | 49.1 MB | 12.6 MB | 0 ms | 623 MB |
| ×100 embedded | 549 ms | 196 MB | 156 MB | 0 ms | 288 MB |

* **Idle is zero for both**: no CPU tick in 60 s. The store's one extra thread (group commit) sleeps on a condition
  variable.
* **Memory over bare Node:** the store adds 2.9 MB at ×1 (8.5 MB in the first build of this change, before vectors were
  quantized to 8 bits and the text index was compacted and saved in snapshots) and 16.4 MB at ×10 — just over the 15 MB target of ADR 0003. The text index of the document chunks is most of
  it (8-byte postings, ~150 distinct terms a chunk). SQLite keeps its pages in the file cache and adds ~1 MB.
* **Cold start:** the snapshot holds the indexes, so opening loads them instead of tokenizing again (the first build
  re-tokenized: 101 ms at ×1, 1.0 s at ×10). SQLite opens lazily and stays faster.
* **Binary:** the addon is 0.98 MB (Linux x64, LTO, stripped). `node:sqlite` is part of Node. The embedding model is a
  separate 30 MB file, memory-mapped (only the rows of word pieces in use are read).
* **Embedding parity:** the embedded tokenizer and pooling against the reference model2vec library on 15 texts
  (accents, CJK, Cyrillic, punctuation, URLs, a 4 000-character word, the empty text): cosine **1.000000** on all 14
  texts that have a vector; the empty text is a zero vector in both.

### Reading it

The embedded store is faster on every operation dop runs before a model call: 6–16× on search, 4–9× on the duplicate
check, 3× on listing and cache hits, and 1.5–3.2× on the fsync-bound writes (its log is grown ahead in zeroed steps,
so an fsync flushes data only). **SQLite wins on cold start (5–66×) and on memory at scale**: it reads pages on demand,
while the store holds its indexes in RAM. At today's size the difference is 7 ms and 3 MB; at ×100 (55 000 chunks)
it is half a second and 150 MB. ADR 0004 §4 says what is done about it.

### Phase 2, document chunks as option 1 (measured 2026-12-22)

Chunks keep their text and full-text index in SQLite; the store holds only their vectors (ADR 0004 §5.1). Same server,
method and scripts as above (`bench/dop/workloads.js 1 10`, `bench/dop/footprint.js 1|10 60 $KURWA_MODEL`), run in
dop's own image (Node 22.23, glibc 2.36), one run each.

| | ×1 SQLite | ×1 embedded | ×10 SQLite | ×10 embedded |
|---|---|---|---|---|
| search top-8 facts + chunks, all nodes, text (store facts + SQLite chunks) | 2.07 ms | **1.50 ms** | 23.6 ms | **22.3 ms** |
| the same, hybrid (chunk rankings fused with the store's vectors) | — | 2.13 ms | — | 26.6 ms |
| similar top-3 on a node, BM25 | 542 µs | **64 µs** | 697 µs | **105 µs** |
| list the facts of a service | 205 µs | **39 µs** | 260 µs | **53 µs** |
| budget add + check (fsync) | 236 µs | **155 µs** | 287 µs | **192 µs** |
| audit append (fsync) | 303 µs | **164 µs** | 469 µs | **193 µs** |
| verify the whole audit chain | 83.9 ms | **22.5 ms** | 697 ms | **199 ms** |
| memory over bare Node (anonymous), without / with the model | +0.1 MB | +1.7 / +4.5 MB | +0.4 MB | +8.3 / +10.8 MB |
| cold open + first search, without / with the model | 1.6 ms | 7.9 / 13.2 ms | 2.5 ms | 33 / 39 ms |
| idle CPU over 60 s | 0 | 0 | 0 | 0 |

Memory at ×10 halves (16.4 → 8.3 MB without the model) and meets the 15 MB target with the model too. Search loses
the gain of phase 1: SQLite's chunk query is most of the time, and the hybrid search is 3–13% slower than SQLite
alone; the text search is not slower.

### Phase 2 on a real state file (measured 2026-12-22)

`bench/dop/real.js` on a copy of a live devops-operator profile (303 facts, 573 chunks, 59 learned items, 7209 audit
rows, 31 spend rows; ×10 repeats facts and chunks with new ids), with the model, in dop's image. p50:

| | ×1 SQLite | ×1 store | ×10 SQLite | ×10 store |
|---|---|---|---|---|
| search top-8 facts + chunks, text | 1.74 ms | **1.08 ms** | 13.2 ms | **11.6 ms** |
| the same, hybrid (vectors fused) | — | 1.64 ms | — | 18.1 ms |
| similar top-3 on a node | 539 µs | **46 µs** | 1951 µs | **345 µs** |
| list the facts of a node | 94 µs | **27 µs** | 517 µs | **246 µs** |
| get a fact by id | 13.6 µs | **6.7 µs** | 11.0 µs | **7.3 µs** |
| list learned items | 358 µs | **297 µs** | 345 µs | **286 µs** |
| audit, last 300 rows: whole chain read (the API until now) | 14.6 ms | | 14.6 ms | |
| audit, last 300 rows: `ORDER BY seq DESC LIMIT` / chain tail | **492 µs** | 1224 µs | **469 µs** | 1087 µs |
| spend totals | 17.4 µs | **1.1 µs** | 11.5 µs | **1.2 µs** |
| spend add (fsync) | 574 µs | **168 µs** | 230 µs | **177 µs** |
| audit append (fsync) | 718 µs | **157 µs** | 342 µs | **209 µs** |
| verify the whole audit chain | 108 ms | **8.0 ms** | 107 ms | **8.3 ms** |

Chain reads are one read of the file span (they were two reads a row: tail of 300 1973 µs, verify 31 ms). The audit
tail of SQLite with `DESC LIMIT` is the fix the API takes now and stays the read: the store's tail is 2.3–2.5× slower
(an object a row across N-API; one JSON string instead measured the same), so audit reads do not move; the store's
chain is kept for appends (4.6× faster) and verification (13× faster). Hybrid search stays slower than text at ×10 and
is not what reads move to.

### The audit tail, again (measured 2026-12-25)

`bench/dop/tail.js` on a newer copy of the same live profile (12 486 audit rows, data 146 B a row on average; ×10:
124 860 rows, the real rows again with new seq, prev and hash), in dop's image on the build server, 2000 reads a line,
three rounds (the range over the rounds):

| last 300 rows | ×1 p50 | ×1 p99 | ×10 p50 | ×10 p99 |
|---|---|---|---|---|
| SQLite `ORDER BY seq DESC LIMIT 300` (the API today) | 447–474 µs | 1.08–1.18 ms | 454–493 µs | 0.95–1.26 ms |
| store, objects made in native code (eight properties a row; the read until now) | 1051–1097 µs | 1.6–2.2 ms | 1048–1060 µs | 1.6–2.9 ms |
| store, packed: one text and two typed arrays across N-API, sliced into objects in JavaScript | 506–526 µs | 4.4–6.0 ms | 463–533 µs | 3.9–4.2 ms |
| **store `chainRead`: packed + the window of newest rows** | **1.6–2.1 µs** | 3.7–8.9 µs | **2.0–2.8 µs** | 3.5–5.9 µs |
| the same, one row appended before each read (500 reads) | **20.1 µs** | 42.8 µs | **17.6 µs** | 45.4 µs |
| the same, the first read after the store opened (30 opens) | **214 µs** | max 248 µs | **271 µs** | max 409 µs |

Where the 4 µs a row went: the objects. Eight properties set one by one from native code cost about 3.5 µs a row;
reading the span and decoding the rows (now borrowed from the read buffer, no copy a frame and no string a field
until the binding) is a small part. Packing every string of the rows into one text with the end of each field in
UTF-16 units halves it, to SQLite's time, but not below. Chain rows never change once written, so the binding keeps
the newest rows it read (1024 a chain by default, `chainCache`; frozen objects shared by the reads) and a tail read
again asks the store only for the rows written since. Target (≤ 0.47 ms p50, ×1 and ×10): **met** — 2 µs
for a repeated tail, 18–20 µs while the chain grows, and 214–271 µs for the first read after an open.

**Memory** (`bench/dop/mem.js`, the same copy, the steps of the first copy in dop): addon 1.6–1.9 MB, model loaded
(vocabulary) 3.9 MB, facts and learned records with vectors +10.9 MB of which most are model pages read while
embedding, the two history chains +11.4 MB (mostly the benchmark's own hashing in JavaScript: OpenSSL's pages and the
rows read from SQLite). `Store.trim()` after the copy (the model's pages dropped, free heap returned) gives back
8–21 MB; added from the addon on: 20.3 MB right after a first copy, of which about 11 MB is the store. A start without
a copy adds 6.8 MB on the live profile. An f16 model (`scripts/model-f16.js`, 14.4 MB instead of 30 MB, lowest cosine
to the f32 vectors 1.00000) reads half the pages for the same texts and halves the model in the image.

**Search agreement** (`bench/dop/search-eval.js`, 149 confirmed facts, 237 queries: the fixed 66, 17 task titles, 51
steps, 69 work items, 34 chat questions; recall@10 of the store against FTS5, over the 215 queries FTS5 finds
anything for):

| store path | recall@10 | below 0.9 | lowest | same top-10 | cited facts kept |
|---|---:|---:|---:|---:|---:|
| FTS5's terms, scored as FTS5, words split as FTS5 splits them (what dop uses) | **1.000** | 0 | 1.00 | 215 | 2 of 2 |
| the same, a word joined by `_` kept whole (before) | 0.997 | 1 | 0.70 | 211 | 2 of 2 |
| the store's own analysis, the text as given | 0.913 | 44 | 0.57 | 79 | 2 of 2 |
| the store's own analysis, the words SQLite is given | 0.917 | 42 | 0.57 | 82 | 2 of 2 |


### Phase 3 store needs and the effect ledger (measured 2026-12-25, ADR 0017 §5.1 and step 2)

The same live profile copied read-only (305 session events, 66 670 `seen` keys), in dop's image on the build server,
one run each, before (main) and after (cold bodies, borrowed reads, chain checkpoints, key sets). p50 / p99:

| sessions ×100 (30 500 events, 19 MB of text) | before | after |
|---|---|---|
| events of a task: SQLite | 317 / 856 µs | 220 / 710 µs |
| events of a task: store | 287 / 1012 µs (`getBodies`) | **210** / 1041 µs (`listIndexJson`) |
| a page of 500: SQLite | 205 / 786 µs | 220 / 786 µs |
| a page of 500: store | 254 / 1033 µs | 233 / 1242 µs |
| events of one step: store vs SQLite | 52 / 444 vs 81 / 312 µs | **45** / 589 vs 94 / 331 µs |
| store opened alone (RSS) | +73.5 MB | **+46.7 MB** (bodies: 25 MB segment, mapped) |
| chain file; verify | 11.5 MB; 35 ms | after a checkpoint at 30 030: **331 kB; 1.3 ms** (24 ms to close the rows) |

At ×1 the store is within noise of before (+3.2 MB opened). Fleet ×1/×100 unchanged (no cold collections there).
Page p99 in the store stays 1.3–1.6× SQLite's: one large JSON array parsed per read. Pages p50 are at SQLite's.

**Key sets** (`bench/dop/dedup.js`, the live `seen` / `once_post` / `deny` as dop's `dedup` part lays them out):

| ×1 (66 670 seen keys, 65 B a key) | SQLite | store |
|---|---|---|
| seen? (there) | 15.6 / 48.4 µs | **4.6 / 7.1 µs** |
| seen? (not there) | 8.8 / 23.9 µs | **0.95 / 1.5 µs** |
| denied? (3 keys) | 11.1 / 28.0 µs | **1.5 / 2.6 µs** |
| mark seen, new key (fsync) | 315 / 2060 µs | **184 / 1258 µs** |
| mark seen, already there | 287 / 1392 µs | **152 / 392 µs** |
| memory | | **5.36 MB for 68 706 keys** (84 B a key; 30 000 keys ≤ 4 MB in the core test) |
| store opened alone | | +6.4 MB RSS |

Step 2's pass line for the embedded store (`seen?` p99 ≤ SQLite's; 30 000 keys ≤ 4 MB) is met. ×100 (6.7 million
keys) was not run: the benchmark reads the table into JavaScript at once and ran out of heap; dop has 66 670.

### Sessions: index memory and page p99 (measured 2026-12-25, ADR 0017 §5.1)

The same live profile copied read-only (305 session events, 191 kB of text; ×100 = 30 500 events, 19 MB), dop's base
image on the build server, the store opened alone in a second process. Page reads are timed **in turns** with
SQLite's (store, SQLite, store, …; 5 000 each), so both see the same load on the machine; p99 of a single run still
moves by 10–30% between runs, so three runs are shown.

**Memory** (×100, store opened alone, RSS added):

| layout | before (main 7ab4b8c) | after |
|---|---|---|
| bodies on disk (`coldBodies`) | +46.9 MB | **+27.6 MB** (names and text values shared) |
| bodies on disk, no field index (`fieldIndex: false`, what dop uses) | — | **+20.5 MB** |

What it took: every field name and text value is one shared copy (`Name = Arc<str>`, a table of distinct values
dropped of unused ones at compaction), so the record, the field index and each composite index hold a pointer, not a
string each; and a schema may leave out the per-field index (`list` then walks the records; the ordered indexes,
unique keys and filters are as before). About 650 bytes a record remain (the record, three composite index entries,
the body's place), from ~1 500.

**Page reads** (×100, bodies on disk, no field index; `listIndexJson`; p50 / p99, three runs):

| | SQLite | store before (main) | store after |
|---|---|---|---|
| events of a task (≤ 2 000) | 250–300 / 746–1 756 µs | 231 / 1 050 µs (SQLite 212 / 757 that run) | **191–231 / 799–1 232 µs** |
| a page of 500 after a cursor | 233–268 / 697–814 µs | 208 / 963 µs (SQLite 262 / 943) | **184–198 / 888–963 µs** |
| events of one step | 96–115 / 409–479 µs | 40 / 547 µs (SQLite 80 / 354) | **46–56 / 294–370 µs** |

At ×1 every page read is at or under SQLite's p99 (task 603 vs 628 µs, page 648 vs 653, step 298 vs 315). At ×100
the step pages are under SQLite's p99 in every run, the task pages within 0.7–1.1×, the pages of 500 1.1–1.27×
(before: 1.3–1.6×); p50 is 20–25% under SQLite's everywhere. What the tail was, found by timing the parts alone:
reading the ids is 40 µs at p99; the rest was making the text. Fixed: (1) the JSON text is Latin-1 — characters above
U+00FF are written as `\uXXXX` (they are only in JSON strings) — so a page with one Cyrillic letter is no longer a
two-byte string decoded from UTF-8 by N-API; (2) a page is cut into arrays of ~48 kB (a string over ~128 kB is a
large object: fresh pages from the kernel); (3) the buffer is kept between calls. Tried and dropped: UTF-16 parts made
in Rust and UTF-8 parts for non-Latin-1 bodies (both slower at p99), an external string (no gain). What is left at
×100 is `JSON.parse` of the largest pages (100–200 kB of output text): SQLite hands over the text as it is; the next
step would be to keep a large text field beside the JSON body instead of inside it.
