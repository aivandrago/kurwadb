# ADR 0016: Distributed mode for Kubernetes — a Raft-replicated store

* **Status:** accepted, built (2026-12-26). Proposed 2026-12-22 (a distributed cluster is needed, because the agent
  will run in Kubernetes); built ahead of the phase-2 read flip of ADR 0004. The embedded store stays the default.
  What the build changed against this design: §13. Measurements: [BENCHMARKS-cluster.md](../BENCHMARKS-cluster.md).
* **Date:** 2026-12-22
* **Relates to:** ADR 0004 (the embedded core, §5.5 step D),
  ADR 0005 (read-only inspection), ADR 0009 (segments), ADR 0012 (model ids), ADR 0013 (change feeds).
* **Access:** who may call what, and the atomic operations (claims, state steps, debits) commands carry — [ADR
  0019](0019-access-policies-and-atomic-operations.md): principals checked at the leader, write policies at apply.
* **Reverses:** the "no distributed cluster for now" line of ADR 0004 §2.1 and of the first draft of
  [POSITIONING.md](../POSITIONING.md).

Numbers marked *measured* come from `bench/` or the live store as in the other ADRs; *target* is a pass/fail line;
*estimate* is a guess.

## 1. Why

* **dop already runs as several pods** in one namespace (dop repository, `kubernetes/`): `dop-core`
  (a Deployment, 1 replica, a PVC with `state.db` and, since phase 2, the store directory), the pollers
  `dop-pollers-intakes`, `dop-pollers-sources`, `dop-pollers-checks` (1 replica each) and `dop-receiver` (2 replicas).
  Today only core holds state; the others reach it over its internal API (port 8771). Every poller question ("was this
  event seen?", "may I take this step?") is a round trip to one process that is also the UI, the API and the agent
  runner.
* **Multi-replica core later.** One core pod is one failure domain: a restart, an upgrade or a node drain stops intake,
  approvals and running tasks.
* **Step D needs one consistent store** (ADR 0004 §5.5): step claims with fencing tokens, the effect ledger ("posted
  once"), credential leases and watches. With more than one writer process they need a linearizable store; the
  Unix-socket design of §5.5 (a) works on one host only.
* **HA for the namespace**: the store must survive the loss of one pod (and of one node where the cluster has ≥ 3
  nodes) without losing an acknowledged write.

What it must keep from the embedded store: fail-closed counters, one hash chain per stream byte-for-byte with dop's
audit hash, the same on-disk files per replica, zero idle work beyond heartbeats, and the same API for dop.

## 2. Options

| | (a) Raft-replicated log | (b) single writer + async log shipping | (c) leaderless (Dynamo-style quorums) |
|---|---|---|---|
| writes | one leader; acknowledged after a majority has the entry durable | one primary; replicas apply shipped log later | any node; quorum w of n; last-writer-wins on `{lamport, node}` |
| acknowledged write lost on a node loss | **never** (RPO 0 while a majority survives) | yes, the shipping lag (RPO > 0), unless shipping is synchronous — then it is Raft without elections | no for sets, but concurrent writes resolve by LWW, not by order |
| fail-closed counters with limits | yes: the limit check runs in the replicated state machine, in log order | yes on the primary only | **no**: two coordinators can both pass a limit; counters need consensus or CRDT counters without limits |
| one hash chain | yes: one log order = one chain | yes on the primary | **no**: no total order of appends |
| failover | automatic election (seconds) | manual or an external lock (a Kubernetes Lease) — split-brain risk on a partition | none needed |
| reads | linearizable via read index on the leader, or bounded-stale on followers | stale on replicas | quorum reads |
| complexity | a consensus library + membership | small, but failover is the hard part and it is left out | well known, but the primitives dop needs do not fit |

**Decision: (a)**, Raft. (c) suits a key-only set and is the wrong one for budgets,
chains, claims and leases — they need a total order. (b) is either lossy or reinvents (a) without elections.

### 2.1 Library

**openraft** (Rust, async on tokio; storage, network and state-machine traits implemented by the user; dynamic
membership with joint consensus; snapshots; linearizable reads —
[docs.rs/openraft](https://docs.rs/openraft/latest/openraft/), v0.10.2 at the time of writing). Its docs say "Openraft
API is currently unstable" before 1.0; so the version is pinned, the library sits behind a thin internal trait
(`core/src/cluster/consensus.rs`), and **raft-rs** (the TiKV implementation) is the fallback if an upgrade costs more
than the wrap. Qdrant, for comparison, uses Raft for cluster topology and collection metadata only
([docs](https://qdrant.tech/documentation/guides/distributed_deployment/)); we replicate every write, because
counters and chains must be ordered.

## 3. Design

### 3.1 The replicated state machine is the store

* A **command** is what the embedded store already writes as a log frame payload: a put batch, delete, cache set,
  counter add (with limits), chain append, temporal operation (ADR 0010), model switch (ADR 0012), lease operation
  (§7). Commands carry everything apply needs to be **deterministic**:
  - **time**: the leader stamps `at = max(leader_now, last_committed_at)` into the command; apply never reads a clock
    (TTL expiry, lease expiry, chain row `at`, decay are computed from command time);
  - **vectors**: the leader embeds (`embed: true` is resolved before proposing) and the command carries the int8
    vector, so followers produce bit-identical indexes and need the model only to serve vector queries
    (a model mismatch, ADR 0012, cannot make replicas diverge);
  - **chain rows**: the hash is computed in apply from the previous row, so every replica's chain is the same chain
    and `chainLast` agrees everywhere.
* **One sequence**: the Raft log index of a command is the store's write sequence (ADR 0006 record versions, ADR 0013
  feed positions). A feed position means the same on every replica.
* Apply = the embedded store's existing write path, minus its own fsync policy (durability is the Raft log's).

### 3.2 On disk, per replica

A replica directory is an **ordinary store directory** (snapshot, log, segments, chain files) plus `raft/`:

```
<dir>/snapshot-<gen>, log-<gen>, vec-*.seg, chains/…   as embedded (ADR 0004 §2.4, ADR 0009)
<dir>/raft/vote                                        current term and vote (fsync on change)
<dir>/raft/log-<first>.raft                            Raft entries [term, index, command frame], same frame format
                                                       ([u32 len][u32 crc][payload]), grown ahead in zeroed 1 MiB steps
<dir>/raft/membership                                  last committed membership
```

* An entry is acknowledged by a follower after its `raft/` log fsync; the leader answers the client after a majority
  acknowledged and the entry was applied locally.
* The `kurwa` CLI (ADR 0005) opens any replica read-only, as today; `kurwa raft status` reads `raft/`.
* A replica can be **detached** (`kurwa cluster detach <dir>`: writes a marker, drops `raft/`) and opened as an
  embedded store — the way back from cluster to embedded, and the way to inspect a copy offline.

### 3.3 Snapshots and log compaction

* Each replica snapshots **independently** at its applied index when its Raft log passes 64 MB (*default*): the
  store's own compaction (snapshot + segments) is the Raft snapshot; the Raft log is purged up to the snapshot index
  minus a keep window (default 10 000 entries, so a briefly lagging follower catches up from the log, not a snapshot).
* **Install snapshot** to a new or far-behind follower streams the snapshot file, the segments and the chain files in
  1 MiB chunks with CRCs; the follower verifies chains (`chainVerify`) and the snapshot checksum before it switches.
  Chains are never trimmed (dop's audit grows ~0.5 MB a day at 1 200 rows × 436 B, *measured* rate), so a snapshot of a
  year of audit is ~190 MB (*estimate*) — acceptable for a new replica, and the keep window makes it rare.
* Text and vector **indexes are rebuilt by apply** on followers (they are derived from the commands); after an
  install snapshot they come from the shipped snapshot and segments (no re-tokenising, ADR 0004 §4 cold-start fix).

### 3.4 Membership

* openraft joint consensus. A new pod starts as a **learner** (non-voting), catches up (snapshot + log), and is
  promoted to voter when its applied index is within 1 000 entries of the commit index (*default*).
* Bootstrap: ordinal 0 of the StatefulSet initialises a one-voter cluster if `raft/` is empty **and** no peer answers;
  ordinals 1..n ask the leader (any peer forwards) to add them as learners. A pod that finds a `raft/` with another
  cluster id refuses to start (never joins the wrong cluster).
* Scale-down: a `preStop` hook asks the leader to remove the pod from membership (and transfer leadership first if it
  is the leader); `kurwa cluster remove <id>` for a pod that is gone for good.
* Voters: 3 (default) or 5. Learners may be added for read capacity (§5.3).

### 3.5 Failure handling

* **No quorum → no writes, no linearizable reads.** A write without a majority returns `Error::Unavailable` after
  `write_timeout` (default 5 s); **never "ok"**. Counters stay fail closed: the limit check runs at apply on the
  committed log, so two clients can never both pass a limit, and a counter add is either committed or reported failed
  (an ambiguous timeout is reported as `Error::Unknown { idempotency_key }`: the client retries with the same key and
  the state machine returns the first result — commands carry a client id + sequence for deduplication).
* **Leader loss**: election timeout 1–2 s (randomised), heartbeat 250 ms (*defaults*, tuned by the failover gate).
* **Damaged replica** (CRC failure, chain verify failure): it stops serving, reports in readiness, and is rebuilt by
  install snapshot from the leader after an operator (or the controller, §4) removes its data.

## 4. Kubernetes shape

```yaml
StatefulSet kurwa          replicas: 3, podManagementPolicy: Parallel, updateStrategy: RollingUpdate (partition used for staged upgrades)
  volumeClaimTemplates     data: ReadWriteOnce, 2 Gi (default; ×10 fits in < 100 MB, chains grow ~190 MB a year)
  containers               kurwad (static binary, ~5 MB image layer on distroless), ports 7700 (clients), 7701 (peers), 7702 (metrics, health)
  affinity                 podAntiAffinity on kubernetes.io/hostname — required when the cluster has ≥ 3 schedulable nodes, preferred otherwise
  readinessProbe           /ready: has a leader, applied index ≥ commit index − 100, no damage flag
  livenessProbe            /live: the process answers (never tied to quorum: a minority pod must not be killed in a loop)
  preStop                  transfer leadership if leader; leave membership only on scale-down (not on restarts)
  resources                requests 20m CPU / 64 Mi, limits 500m / 256 Mi (targets, §9)
Service kurwa-peers        headless, publishNotReadyAddresses: true (peers find each other before they are ready)
Service kurwa              ClusterIP for clients: any ready pod; followers forward writes to the leader
PodDisruptionBudget        maxUnavailable: 1
NetworkPolicy              7700 only from dop pods (core, pollers, receiver); 7701 only between kurwa pods; 7702 from the monitoring namespace
```

* **Single-node clusters.** dop's own cluster today is a k3s VM. There, 3 replicas protect against a process crash, a
  damaged volume and a rolling upgrade, **not** against the loss of the node. Said in the docs and in Health
  ("replicas on 1 node").
* **Rolling upgrades with version gates.** Every binary declares `min_command_version` / `max_command_version`. The
  cluster has an `active_command_version` raised only by an explicit committed command (`kurwa cluster
  enable-version N`) after **all** voters report `max ≥ N`; a leader never proposes commands above the active version.
  So an upgrade is: roll pods one by one (PDB, leadership transferred away from the pod being stopped), check, then
  enable the new version; a rollback before enabling is just rolling back the image. Snapshot format changes follow the
  same gate.

## 5. Client side

### 5.1 One API, two engines

`@kurwa/core` gets an **async interface** that both engines implement:

```ts
const store = await Kurwa.open({ dir: '/data/kurwa' });                        // embedded (as today, wrapped)
const store = await Kurwa.open({ url: 'kurwas://kurwa.dop.svc:7700',
                                 tls: { ca, cert, key }, consistency: 'linearizable' }); // cluster
await store.counterAdd([...]); await store.pack({...}); store.subscribe(filter, cb);
```

The embedded engine's sync calls stay (`Store`), and `Kurwa.open({dir})` wraps them in already-resolved promises.
**One change in dop**: its store adapter (`packages/state/src/kurwa.ts`, `store-mirror.ts`, `knowledge-dual.ts`) moves
to the async interface once, before cluster mode is offered. After that, embedded → cluster is configuration
(`DOP_STORE_URL` set or not), not code.

### 5.2 Wire

One internal protocol: length-prefixed frames carrying the same command encoding as the log, request ids, streaming
for `subscribe` and snapshot install; TCP with **mTLS** (rustls). Certificates: from cert-manager when the cluster has
it, else a small CA generated at install into a Secret (client certs for dop's pods, peer certs for kurwa pods; 90-day
certs, rotated by the controller). No public wire protocol, no compatibility promise outside the binding (ADR 0004
dropped the frontends; this does not bring them back).

### 5.3 Reads

Per call (default per connection): `linearizable` (read index on the leader: one heartbeat round, no clock reliance),
`lease` (leader lease, faster, depends on bounded clock drift — off by default), `stale(ms)` (any replica whose
applied time is within `ms` of the leader's last heartbeat; for search and `pack`, where a few hundred ms do not
matter). Counters, leases and chain tails default to `linearizable`.

**In-process learner (later, optional):** dop core can run an embedded **learner** replica in its own process: reads
are local and synchronous (microseconds, as today, `stale` by definition), writes go to the leader. This keeps the
hot read path of ADR 0004 §3 inside the process while the cluster holds the truth.

## 6. Backups, restore, disaster recovery

* **Backups**: a CronJob asks a follower (never blocks the leader) for a consistent snapshot at its applied index;
  `kurwa backup` uploads snapshot + segments + chains to S3-compatible object storage, encrypted with age to the
  operator's recipient (the scheme dop's backups use already). Default daily, kept 30 days. Each backup records the
  cluster id, the applied index and the last hash of every chain.
* **Restore**: `kurwa cluster init --from-backup <url>` creates a new one-voter cluster (new cluster id) from the
  backup; the other pods join as learners. Restore is tested monthly by a job that restores into a scratch namespace
  and runs `chainVerify` plus record counts.
* **Disaster recovery** (majority lost for good): `kurwa cluster force-new --from <surviving replica>` makes a new
  one-voter cluster from the most advanced survivor; writes that the survivor did not have are lost — that can only be
  writes that were **not** acknowledged (an acknowledged write was on a majority, and the operator picks the replica
  with the highest applied index). Documented as unsafe, audited, never automatic.
* **Migration from embedded**: `kurwa cluster init --from <embedded dir>` (the same path as a backup), with the copy
  verified like ADR 0004 §5.3 (counts, chain last hashes, sample searches).

## 7. Step D on the cluster

| step D primitive (ADR 0004 §5.5) | cluster mapping |
|---|---|
| `leaseAcquire(key, owner, ttl) → {fence}` | a command; the fence is the Raft index of the acquiring entry (monotonic across leaders); expiry from command time; linearizable |
| `leaseRenew` / `leaseRelease` | commands checked against `(owner, fence)` at apply; a stale fence is refused |
| effect ledger `effectOnce(key)` | a command on a set with expiry; the first committed wins, the rest get `already` with the first result |
| watches `watch(prefix)` | the change feed (ADR 0013) streamed from any replica at a position; a watcher on another pod resumes from its saved `seq` after a failover |
| the Unix socket for other processes (§5.5 (a)) | not needed in Kubernetes: every pod is a client; kept for laptops (embedded) |

Fencing tokens from the log index are what makes a claim safe across a leader change: a worker that lost its lease
cannot write with an old fence, wherever the request lands.

## 8. dop in cluster mode

* `dop-core`, the pollers and the receiver connect to `kurwa` with their own client certificates. Pollers ask
  "seen?" (`effectOnce`) and claim steps directly instead of through core's internal API.
* SQLite stays dop's store for what has not moved yet — on core's PVC, as today. [ADR 0017](0017-phase-3-whole-dop-state.md)
  (phase 3) moves the rest of dop's state into the store, which is what makes a multi-replica core possible.
* Health shows: leader, voters, learners, lag per replica, last snapshot, last backup, "replicas on N nodes".

## 9. Measurement plan (pass/fail)

On a 3-node test cluster (k3d on the build server, and a real 3-node cluster before production), dop's workloads from
`bench/dop` driven remotely plus a new `bench/cluster/` driver:

| what | target (pass line) |
|---|---|
| counter add p99, 3 replicas, same zone | ≤ 10 ms (embedded fsync add measured 137–149 µs p50) |
| record put (batch of 1) p99 | ≤ 10 ms |
| failover: leader killed → first successful write | p99 < 5 s over 50 kills |
| RPO for acknowledged writes | **0** in every fault test (every acknowledged counter add, chain row and put is present after recovery) |
| linearizable read p50 / p99 | ≤ 2 ms / ≤ 10 ms |
| stale read (`stale(500)`) on a follower p50 | ≤ 0.5 ms over the network; the in-process learner within 2× embedded |
| `pack` remote p50 at ×10 | ≤ embedded p50 + 2 ms |
| idle CPU per replica | ≤ 0.5% of one core (heartbeats only) |
| RAM per replica at ×10 | ≤ 40 MB RSS (the embedded store at ×10 adds 8.3–10.8 MB over Node; the server process has no Node) |
| install snapshot of ×10 | ≤ 10 s |
| rolling upgrade under load | 0 failed writes beyond the documented retry window; 0 version-gate violations |
| chain identity | the last hash of every chain is equal on all replicas after every test; `chainVerify` ok |

### 9.1 Fault tests (Jepsen-style)

* **Deterministic simulation** in `cargo test`: the cluster on a simulated network and clock (**turmoil** for tokio, or
  **madsim** — chosen when the harness is built; both run real tokio code under a seeded scheduler), with partitions,
  message loss and reordering, node crashes at every await point, disk fsync failures, clock jumps. Thousands of
  seeded runs per CI job; a failing seed is a reproducible bug.
* **Real faults** on k3d: **Chaos Mesh** — `NetworkChaos` (partition leader from majority, one-way partitions, 30%
  loss, 200 ms latency), `PodChaos` (kill leader, kill two of three, kill during snapshot install), `TimeChaos` (clock
  skew ±10 s on one pod; the leader's command time must stay monotonic, no linearizable read may be stale),
  `IOChaos` (fsync errors, slow disk).
* **Checkers**: client histories recorded per test (invoke/ok/fail/unknown with times) and checked for
  linearizability with **Porcupine** (a linearizability checker for operation histories) on counters and leases; the
  chain is its own checker (one hash chain, verified on every replica); counter limits checked as "never above the
  limit in any committed state".
* Gate: 0 violations in 100 hours of chaos runs and in the simulation suite before cluster mode is offered.

## 10. Risks

* **Consensus is where databases lose data.** Hence the library choice, the deterministic simulation, the chaos
  hours, and the embedded default until the gates pass.
* **openraft's pre-1.0 API.** Pinned and wrapped (§2.1).
* **Latency for counters** rises from ~0.15 ms (local fsync) to milliseconds (network + majority fsync). dop's spend
  check runs once per model call — milliseconds are fine there; hot reads use `stale` or the in-process learner.
* **Operations burden** (certificates, PVCs, upgrades) — mitigated by the version gate, PDB, and a small controller
  in the binary itself (no separate operator in the first release).
* **Single-node Kubernetes** gives no node-loss protection (§4) — stated, not hidden.

## 11. Rollout order

1. Phase-2 read flip of the embedded store (ADR 0004 §5.4; knowledge eligible from 2026-12-29).
2. dop's adapter on the async interface (embedded engine; no behaviour change).
3. `kurwad` + Raft + deterministic simulation suite; `bench/cluster`.
4. k3d cluster + Chaos Mesh + checkers; the §9 gates.
5. A staging namespace with a copy of dop's data (migrated from an embedded copy, §6).
6. dop's namespace: 3 replicas, pollers first for "seen?"/claims (step D), core's reads last.
7. The embedded store stays the default for laptops and single-pod installs, permanently.

## 12. Not doing

* Sharding / multi-Raft (one Raft group holds everything; dop's data is megabytes). Revisit only past one group's
  write throughput, measured.
* Multi-region or WAN replication.
* Leaderless writes or multi-leader merge (§2 (c)).
* Public wire protocols (PostgreSQL, Redis, …): dropped by ADR 0004 and not brought back.
* A separate Kubernetes operator in the first release (the binary's controller and a Helm/kustomize manifest).

## 13. As built (2026-12-26)

Code: `cluster/` (crate `kurwa-cluster`: consensus, state machine, server, client, checkers, simulation),
`bindings/node/cluster.js` (the Node client), `deploy/kurwa-cluster/` (image and Helm chart, runbook in its README),
`bench/cluster/` (the k3d and Chaos Mesh driver). Measured §9 values: [BENCHMARKS-cluster.md](../BENCHMARKS-cluster.md)
— every measured gate passes; `pack` remote and RAM at dop's ×10 are not measured yet, and the 100 hours of chaos
runs (§9.1 gate) are not done (two k3d runs of ~25 minutes each, and a simulation sweep of 1 000 seeds per cluster size).

What differs from the design above:

* **Names and layout.** A separate crate `cluster/` on top of `kurwa-core`, not a module in core. The binary is
  `kurwa-server`, not `kurwad`; cluster operations are its subcommands (`kurwa-server cluster init|restore|export|
  force-new`, `member add|promote|remove`, `backup`, `enable-version`, `status`, `prestop`, `transfer-leader`),
  because the `kurwa` CLI stays read-only (ADR 0005). `raft/membership` is not a separate file: membership lives in
  the log and the snapshot meta.
* **Wire (§5.2).** Framed TCP (`[u32 len][u32 crc32][payload]`) as designed, but client bodies are JSON (method,
  arguments, client id + sequence, consistency) and peer bodies postcard; no streaming `subscribe` yet.
  **Mutual TLS** (rustls, TLS 1.3 only) on 7700 and 7701 with `--tls-dir` (a TLS Secret: ca.crt, tls.crt,
  tls.key): both sides present a certificate of the CA, and a replica checks the other side's certificate names
  against an allow list per port (`--tls-peers`: the replicas' wildcard; `--tls-clients`: the client names). The
  files are read again when they change: renewals and CA rotations need no restart (new connections use the new
  certificates, pooled peer connections are dropped). Certificates come from cert-manager (`tls.source:
  certManager`) or from `kurwa-server certs` (a hook Job before install/upgrade and a daily CronJob, Secrets
  through the Kubernetes API; the CA key stays in a Secret no replica mounts; a CA is rotated in two steps, the
  next CA joining the trust bundle a day before certificates move to it). **Client tokens** (`--client-tokens`,
  `name token` lines from a Secret, reloaded on change): every client connection calls `auth` first; the name is
  the connection's principal. 7702 stays plain HTTP (probes, metrics, admin with its bearer token) inside the
  NetworkPolicy. Measured on k3d (`bench/cluster/tls-k3d.sh`): a 240 s checked workload over TLS with a token, the
  certificates rotated in the middle of it — 113 733 acknowledged writes, no violation, every replica on the new
  certificate 30 s after the Secret changed, no restart; a plain client and a wrong token refused.
* **Client API (§5.1).** `open({ dir })` / `open({ cluster: ['host:7700', …], tls, token })` in `@kurwa/core`,
  not `Kurwa.open({ url, tls })`; both return the same async store; `clusterFeatures` lists what the cluster
  client supports beyond the embedded calls. Cluster-only calls: `leaseAcquire/Renew/Release`,
  `lease`, `fenced`, `effectOnce`, `clusterStatus`, `pack` (ADR 0006, a read). Command version 2 adds `setDrop` and `chainCheckpoint`
  over the network (and the reads `setScan`, `chainCheckpoints`): a signed checkpoint names a key id and the key's
  fingerprint, the key itself stays in the replicas' key file (`--checkpoint-keys`); a replica with another key
  for the id stops applying instead of signing a different checkpoint. `--auto-enable-version` (the chart's
  default) lets the leader raise the version once every voter applies it.
* **Vectors (§3.1).** Commands carry the leader's f32 vector, not int8; every replica applies the same vector, so
  indexes are still identical.
* **Snapshots (§3.3).** A snapshot every 10 000 applied entries or 32 MiB of log after the last one (defaults);
  the Raft log is purged up to the snapshot. An install ships the store as one bundle (snapshot, segments, chains) in 1 MiB chunks
  with CRCs; the whole bundle's checksum is verified before the switch (no separate `chainVerify` at install; the
  chain identity is checked by the store digest in the k3d runs).
* **Formation (§3.4).** Ordinal 0 bootstraps only when **every** peer answers and none has a cluster (not "no peer
  answers"): a pod that cannot see its peers never starts a second cluster. A member asking to join with an empty
  directory while the cluster still lists it is refused (its data was lost; an operator removes it first, then it
  rejoins as a learner). `cluster init --from <embedded dir or bundle>` seeds the base; joins wait until the base is
  sealed into a snapshot.
* **Backups (§6).** Built into the server instead of a CronJob: with `--backup-to s3://…` the voter with the lowest
  id that is not the leader takes a consistent bundle every period, encrypts it with age (the `age` crate, X25519
  recipients) and uploads it with a small SigV4 client (any S3-compatible endpoint, path-style or virtual-host,
  multipart above a size), keeping the newest N per cluster id plus, optionally, the newest of each of the last N
  UTC days and ISO weeks (`--backup-keep-daily` / `--backup-keep-weekly`; names that do not parse are never
  deleted). The outcome is a replicated command (version 3,
  `BackupDone`), so every replica reports `lastBackup` and the schedule survives restarts and leader changes.
  Restore: `cluster init --from-backup s3://…` or `--init-from s3://…` on the bootstrapping replica (only that one:
  a joiner ignores `--init-from`); the chart's restore drill CronJob restores the newest into a scratch volume. The
  drill checks that the backup opens and counts records; it does not run `chainVerify` yet. Bundles hold the chains,
  so their last hashes are in every backup.
* **Detach (§3.2)** is `cluster export <dir> <bundle>` (a bundle that opens as an embedded store), not an in-place
  `detach`.
* **Watches (§7)**: the change feed over the network is `changes(since, filter, waitMs)` on the client port, positions
  = Raft log indexes (ADR 0013 §2.2 with the replicated log as the feed): events derived from the committed
  commands (no values), a long poll instead of a server push (the consumer pulls the next page when it is ready:
  backpressure without a protocol for it), `truncated: oldest` for purged positions, per-principal prefixes
  (`--feed-acl`). Node `watch(filter, onEvents, { since })` follows it. `effectOnce`, leases with fences and
  counters with limits are built.
* **Simulation (§9.1).** The real openraft and state machine on paused tokio with a seeded in-memory network
  (`cluster/src/sim.rs`), not turmoil or madsim: partitions, one-way cuts, loss, delays, crashes, restarts, clock
  skew, and storage faults: fsync errors injected into the Raft log (a failed append is rolled back, the replica stops
  and starts again from its disk), a follower killed while a snapshot is being installed (the install stops half
  way), a replica killed again right after it restarted. No crash "at every await point".
* **Checkers (§9.1).** A purpose-built linearizability checker for the increment-only counter (O(n log n)) and a lease
  checker (exclusive grants, growing fences) in `cluster/src/check.rs`, not Porcupine; the general case is not needed
  for these two objects.
* **Faults on k3d.** Chaos Mesh partition, loss, delay, clock skew, I/O latency and pod kills as designed, and in
  the long run (`bench/cluster/chaos-long.sh`) also IOChaos fsync/fdatasync errors (EIO on half the calls) and a
  follower that loses its volume and is killed twice during the snapshot install. A replica that meets a storage
  error stops applying and exits (`exit 70`), the container restarts it from its disk. The 100-hour gate is
  running (progress in BENCHMARKS-cluster.md).
* **Resources (§4).** The chart's 256 Mi limit fits dop's data, not large stores: the store keeps its indexes in
  memory. A reopen used to need ~1.7 × the running process (the snapshot file in memory next to the state, and the
  whole log after the snapshot in one batch), so a limit sized for the running process made the restarted pod
  OOM-kill itself in a loop (seen in the first k3d run). Fixed: the snapshot is mapped and released as it is read
  and written as it is encoded, and replicas snapshot by log size too (`--snapshot-bytes`, 32 MiB); a reopen now
  peaks at 1.06–1.24 × the steady memory. The chart sizes memory from the expected snapshot size (`sizing.dataMi`);
  its README has the rule and the measured table.
