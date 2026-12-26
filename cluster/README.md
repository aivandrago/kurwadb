# kurwa-cluster

Cluster mode of KurwaDB (ADR 0016): the store as a Raft-replicated state machine (openraft, pinned), served by
`kurwa-server`. The embedded store stays the default; a program moves to a cluster by configuration.

## Running a replica

```
kurwa-server --id ordinal --dir /data --peers 'kurwa-{i}.kurwa-peers:7701' --replicas 3
```

| Port | What |
|------|------|
| 7700 | clients: framed JSON requests (below) |
| 7701 | peers: Raft messages (postcard), snapshots in 1 MiB chunks, joins, writes forwarded by followers |
| 7702 | HTTP: `GET /live`, `GET /ready`, `GET /metrics` (Prometheus), `GET /status`; admin `POST`s |

Formation: ordinal 0 starts a new cluster only when every peer answers and none has one; the others ask to join
as learners and the leader promotes learners with an id below `--voters` once they caught up. A replica with data
just starts. A member whose volume was lost is refused (its old vote could count twice): remove it first
(`POST /remove?id=N` on the leader), then it joins again.

Flags (each also `KURWA_<FLAG>` in the environment): `--read linearizable|lease|stale:MS` (the default read mode,
linearizable), `--lease-reads` (off by default: lease reads trust bounded clock drift), `--heartbeat-ms 250`,
`--election-ms 1000-2000`, `--snapshot-every 10000`, `--keep-after-snapshot 10000`, `--write-timeout-ms 5000`,
`--model DIR` (an embedding model: the leader resolves `embed: true` records into vectors before it proposes them),
`--threads 2`; backups: `--backup-to s3://BUCKET/PREFIX --backup-recipients FILE --backup-every-s 3600
--backup-keep 48 --backup-keep-daily 0 --backup-keep-weekly 0` (deploy/kurwa-cluster/README.md, "Backups"). `KURWA_ADMIN_TOKEN` (environment only): admin calls need `authorization: Bearer <token>`.

Admin (`POST` on 7702, on the leader unless noted): `/transfer-leader[?to=N]`, `/prestop` (any replica: hand
leadership on before a pod stops), `/snapshot` (any), `/add-learner?id=N&addr=host:7701`, `/promote?id=N`,
`/remove?id=N`, `/enable-version?v=N` (after every voter reports it applies version N), `/backup?name=NAME` (any
replica, a follower too: a verified bundle in `<dir>/backups/NAME`).

## Operations

```
kurwa-server cluster init --from <embedded dir | backup bundle> --dir <empty replica dir>   # or serve --init-from
kurwa-server cluster restore --from <backup bundle> --dir <empty replica dir>
kurwa-server cluster export --dir <stopped replica dir> --id N --out <bundle>
kurwa-server cluster force-new --from <stopped replica dir> --id N --dir <empty replica dir>
kurwa-server status | ready | prestop | snapshot | transfer-leader [N] | backup NAME | enable-version N
kurwa-server member add N HOST:7701 | member promote N | member remove N      (--to host:7702[,...])
```

`init` makes the first replica of a new cluster (new cluster id) whose state starts as an embedded store or a
backup: the base is a bundle outside the log, so the first replica puts it into a snapshot and purges the log
before anyone may join. `force-new` is for a quorum lost for good: the state one replica applied (its snapshot
and the entries it knew were committed) becomes a new cluster. The Kubernetes runbook is in
`deploy/kurwa-cluster/README.md`.

## The wire

Frames as in the store's log: `[u32 len][u32 crc32(payload)][payload]`, little-endian, `payload = [u8 kind][u64
request id][body]`. Client requests (kind 6) and answers (kind 7) carry JSON; many requests may be in flight on one
connection, answered by id in any order.

```
{"m": "counterAdd", "a": [[{"name": "budget", "delta": 1, "limit": 10}]], "r": [client, seq], "c": "stale", "ms": 500}
{"ok": {"ok": true, "values": [1]}}      {"err": {"code": "KURWA_CONFLICT", "msg": "..."}}
```

`m`/`a`: a method of the embedded `Store` with its arguments in the shapes the native binding takes. `r`: the
client id and a sequence number; a write retried with the same pair after an unknown outcome is applied once (the
replicas keep each answer for ten minutes). `c`: the read mode of this call. Counters, leases, sequences and chain
reads are linearizable unless the call says otherwise.

Why framed TCP and not gRPC: no protoc or HTTP/2 stack in the binary or the clients, the frame format the store
already uses for its log, and a client in a hundred lines of JavaScript.

Codes besides the store's: `KURWA_NOT_LEADER`, `KURWA_UNAVAILABLE` (no quorum, no leader: safe to retry),
`KURWA_UNKNOWN` (the write may or may not have committed: retry with the same `r`), `KURWA_FENCED` (a lease write
with a fence that no longer holds), `KURWA_VERSION`, `KURWA_STOPPED`.

## From Node

```js
const { open } = require('@kurwa/core');
const db = await open(process.env.KURWA_CLUSTER ? { cluster: process.env.KURWA_CLUSTER.split(',') } : { dir });
await db.put('tasks', { id: 1, body: { title: 'deploy' }, fields: { state: 'open' } });
const l = await db.leaseAcquire?.('controller', podName, 15_000);   // cluster only
```

`open({ dir })` wraps the embedded store, `open({ cluster })` connects to replicas (any of them: followers
forward); both give the methods of `Store` as promises (test/cluster.test.js runs the same calls on both and
compares the answers). Cluster only: `leaseAcquire/leaseRenew/leaseRelease/lease`, `fenced(lease, method, ...args)`,
`effectOnce(set, key, ttlMs)`, `call(method, args, readMode)`, `clusterStatus()`. Not over the network: the
embedder (`--model` on the server instead), chain import and checkpoints, `setScan`, `setDrop`.

## Tests

* `tests/sim.rs`: 3 and 5 replicas under partitions, crashes, loss, delay and clock skew on a simulated network
  (`KURWA_SIM_SEEDS=N`).
* `tests/storage.rs`: openraft's storage suite and the snapshot, lease and determinism checks.
* `tests/server.rs`: three `kurwa-server`s over TCP on localhost.
* `bindings/node/test/cluster.test.js` with `KURWA_SERVER=target/debug/kurwa-server`.
