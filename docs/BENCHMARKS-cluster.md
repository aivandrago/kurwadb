# Cluster mode: measurements (ADR 0016 §9)

Measured 2026-12-26 on a throwaway k3d cluster: k3s v1.31.4, one server and two agent nodes, all three in one arm64
Linux VM (8 vCPU, 20 GB) on one machine; three `kurwa-server` replicas from `deploy/kurwa-cluster` (one per node,
hard anti-affinity), image `deploy/kurwa-cluster/Dockerfile` (11 MB, distroless); Chaos Mesh 2.7.2 for the faults;
the driver `bench/cluster/k3d.sh` and the clients `kurwa-bench` (`cluster/src/bin/kurwa-bench.rs`) in pods of the
same cluster. Synthetic data only. The cluster was deleted after each run.

All three nodes share one machine and one disk: network latency between replicas is a virtual bridge, not a real
network, and fsyncs of the three replicas go to the same disk. Latencies on a real three-node cluster are higher by
the network round trips; the failure behaviour is the same. Two runs: **run 2** is the reference (memory limit
1 GiB, 30 leader kills); **run 1** (memory limit 256 MiB as in the chart, 50 leader kills) is reported where it
adds something.

## §9 table

| what | target | measured | |
|---|---|---|---|
| counter add p99, 3 replicas | ≤ 10 ms | p50 0.43 ms, p99 **1.88 ms** (run 1: 0.45 / 1.55 ms) | pass |
| record put (batch of 1) p99 | ≤ 10 ms | p50 0.37 ms, p99 **1.35 ms** | pass |
| chain append p99 | — | p50 0.35 ms, p99 0.95 ms | |
| counter add sent to a follower (forwarded) | — | p50 0.38 ms, p99 0.64 ms | |
| linearizable read p50 / p99 | ≤ 2 / ≤ 10 ms | counter **0.12 / 0.15 ms**, record get 0.13 / 0.17 ms | pass |
| stale read (`stale:500`) on a follower p50 | ≤ 0.5 ms | **0.054 ms** (p99 0.073 ms) | pass |
| failover: leader killed → writes again | p99 < 5 s over 50 kills | longest gap between acknowledged writes around a kill: run 2 (30 kills) p50 0.30 s, p90 0.59 s, max **0.92 s**; run 1 (50 kills) p50 0.38 s, p90 1.68 s, max **4.84 s** | pass |
| RPO for acknowledged writes | 0 in every fault test | **0**: every acknowledged counter add, put, chain row and key-set mark present after every run (5.6 M acknowledged writes over the two runs) | pass |
| linearizable (counter, leases) | 0 violations | **0** in every history (counter checker and lease checker, `cluster/src/check.rs`) | pass |
| chain identity | equal last hash, `chainVerify` ok | the same store digest (records, counters, chain head, key set) on all three replicas at the same applied index after every run; `chainVerify` ok on each | pass |
| install snapshot | ≤ 10 s at ×10 | an emptied follower rejoined and was ready in **6.2 s** with a store of 510 000 records and 365 000 chain rows (far above ×10 of dop) | pass |
| rolling upgrade under load | 0 failed writes beyond the retry window; 0 version-gate violations | `rollout restart` of all three pods in 14 s under 4 writing clients and a 50/s writer: **0 failed, 0 unknown** of 500 186 writes; longest gap between acknowledged writes 3.2 s | pass |
| idle CPU per replica | ≤ 0.5% of a core | 2–4 millicores (0.2–0.4%) | pass |
| RAM per replica | ≤ 40 MB RSS at ×10 | 5 MB idle and empty; 10–11 MB with 2 000 records and 2 000 chain rows; 226–385 MB with 237 000–510 000 records plus 160 000–365 000 chain rows (the stress data of these runs). Not measured with dop's ×10 data: at the ~600 bytes per item seen here, 40 MB holds about 60 000 records and chain rows | open: measure with `bench/dop` ×10 |
| `pack` remote at ×10 | ≤ embedded p50 + 2 ms | not measured: `pack` is not served over the network yet | open |

## Fault runs

Each run drives a mixed workload from 4 clients without pauses (35% counter adds, 15% linearizable counter reads,
15% record puts, 10% chain appends, 10% counter adds against a limit, 8% key-set marks, 7% lease acquires with a
1.5 s lease) and checks its own history afterwards (`kurwa-bench run --check`): counter linearizability, lease
exclusivity and growing fences, every acknowledged write present, the same digest on every replica, chains verified
on every replica.

| run | faults | acknowledged writes | unknown outcome | failed | violations |
|---|---|---|---|---|---|
| 2 | 30 leader kills (SIGKILL, no preStop), one every ~13 s | 1 335 320 | 0 | 0 | 0 |
| 2 | Chaos Mesh, one after the other: leader partitioned from both followers 30 s; 30% packet loss on all pods 40 s; 200 ms ± 50 ms delay on all pods 40 s; leader clock −10 s 40 s; 50 ms latency on every file operation of a follower's volume 40 s; two of three pods killed | 1 254 897 | 19 | 0 | 0 |
| 2 | rolling restart of the StatefulSet | 500 186 | 0 | 0 | 0 |
| 1 | 50 leader kills | 1 530 584 | 46 | 0 | 0 |
| 1 | the same Chaos Mesh sequence | 228 039 | 121 | 0 | 0 * |

"Unknown" is a write the client gave up on after its retry window (10 s) without an answer: it may or may not have
been applied, and the checkers allow both. * Run 1's chaos history was flagged by the first version of the checker
because its counter carried the adds of the run before; the values (largest acknowledged value = the counter) show
no loss. Fixed in the driver (a new counter for each run) before run 2.

The deterministic simulation (`cluster/tests/sim.rs`: 3 and 5 replicas on a simulated network and clock with
partitions, one-way cuts, loss, reordering delays, crashes, restarts and ±10 s clock skew) passes 1 000 seeds per
size in a sweep (`KURWA_SIM_SEEDS=1000`, 17 minutes, release build) and 12 per size in every `cargo test`.

Storage faults in the simulation (2026-12-26, `KURWA_SIM_SEEDS=100`: 100 seeds × 3 and 5 replicas, 200 runs):
fsync errors injected into the Raft log 250 times (149 of them stopped a replica: the failed append is rolled back,
the replica stops and is restarted from its disk), 90 snapshot installs set to stop half way with the follower
killed, 322 kills right after a restart; 193 snapshot installs completed. No violation: every acknowledged write
present, counters and leases linearizable, the same digest and verified chains on every replica.

### The long run (§9.1 gate: 100 hours)

`bench/cluster/chaos-long.sh`: a k3d cluster capped to a background share of one machine (three nodes of 1.2 CPU,
CPU shares 128), cycles of 30 minutes with a checked workload (4 clients, `--pause-ms 8`), a fault every 25–60 s
drawn from: kill leader, kill follower, kill two, partition the leader, one-way partition, 30% loss, 200 ms delay,
±10 s clock skew, slow disk, fsync/fdatasync EIO on half the calls (IOChaos), a follower that loses its volume and
is killed twice during the snapshot install. A new release (fresh volumes) every 4 cycles. One JSON line per cycle
in `progress.jsonl`; `bench/cluster/chaos-status.sh <out>` sums it up. Started 2026-12-26; hours are added here as
they accumulate.

| as of | checked cycles | checked hours | acked writes | problems | faults |
|---|---|---|---|---|---|
| 2026-12-26 | 1 | 0.5 | 482 731 | 0 | 26: 6 fsync EIO, 5 kills during a snapshot install, 4 leader partitions, 3 kill-two, 2 kill-leader, 2 slow disk, 1 each of kill-follower, one-way partition, 30% loss, 200 ms delay |

The cycle's checker found no problem in its history (21 writes timed out during faults with an unknown outcome;
the checker accepts either outcome for those; 0 failed writes). ADR 0016 §9.1 stays open until the run reaches 100
checked hours.

## What these runs found

* **Memory follows the data, and a restart needed more than the running process** (fixed since, see
  [Reopen](#reopen)). The store keeps its records, indexes and key sets in memory, so RSS grows with the data (about
  500–700 bytes per small record, chain row or key in these runs). In run 1, with the chart's 256 MiB limit, the
  replicas held ~250 MB of stress data; the rolling restart then OOM-killed them while they reopened the store, and
  the StatefulSet stayed down until the run ended.
* Most leader kills cost a few hundred milliseconds of writes: the clients keep their connections to the followers,
  which forward to the new leader once it is elected. The longer gaps (1.5–4.8 s in run 1) came with the replicas
  near their memory limit.
* `kubectl top` reports 1 MiB for an idle replica (the cgroup's working set right after start); `/metrics` has the
  process RSS (`kurwa_process_resident_bytes`), used above.

## Reopen

`bench/cluster/reopen.sh` (2026-12-26, one replica in a container on the same machine): fill a replica with records
of a 600-byte body, 300 characters of text and two indexed fields, take a snapshot, write 10% more (a restart
applies them again from the Raft log), stop it, start it again under a memory limit, and read its peak resident
memory until it is ready (`kurwa_ready_peak_resident_bytes`, the process's VmHWM at that moment).

What a reopen held before (the build of the runs above): the whole snapshot file read into memory next to the state
decoded from it, and the whole log after the last snapshot (up to 10 000 entries, no size bound) applied in one
batch. Now:

* the snapshot is mapped and read front to back, and the pages read are released as the read moves on (they stay in
  the page cache, which the kernel reclaims under the limit); a compaction writes the snapshot as it encodes it, in
  1 MiB steps, instead of building it in memory first (that peak was the snapshot's size too);
* a replica also snapshots once the log after its last snapshot holds `--snapshot-bytes` (32 MiB), so what a
  restart applies in one batch is bounded by size, not only by entry count;
* the store's own log is replayed frame by frame (it was collected whole first).

| records | snapshot | steady RSS | before: peak at reopen | now: peak at reopen | now: peak at a compaction |
|---|---|---|---|---|---|
| 200 000 | 253 MB | 444 MB | 747 MB (1.68 ×) | **470 MB (1.06 ×)** | 504 MB (was 701 MB) |
| 800 000 | 1 016 MB | 1 678 MB | 2 849 MB (1.70 ×) | **2 087 MB (1.24 ×)** | 1 912 MB (was 2 715 MB) |

Under a limit of 1.2 × the steady memory (540 MiB for 200 000 records, 2 050 MiB for 800 000), the replica of the
old build was OOM-killed while opening on every one of 5 restarts in both cases; this build opened at the first
start (3.4 s and 10.8 s). The 800 000-record reopen peak is above the 200 000 one in proportion because writes
continue while a 1 GB snapshot is being written (several seconds), so the log after it is longer than 32 MiB.

Lean records (schema options of the embedded store, nothing cluster-specific): steady memory is 363 / 1 155 MB with
`coldBodies` (bodies in a mapped segment) and 214 / 718 MB with `coldBodies`, `indexOnly` text and
`fieldIndex: false`, for 200 000 / 800 000 records. The sizing rule of the chart (its README) is from these rows:
steady ≈ 1.8 × the snapshot for records that keep their text, limit = 1.3 × steady + 64 Mi.

## Mutual TLS

`bench/cluster/tls-k3d.sh` (2026-12-26, k3d 1 server + 2 agents on one machine): the chart with
`tls.enabled=true`, `tls.clients={bench}` and a client token Secret; certificates from the chart's `certs` Job.
A 240 s checked workload (4 clients, `--pause-ms 5`) over TLS with the token; at 60 s the replicas' and the
client's Secrets are deleted and the CronJob is run by hand, which issues new ones.

| | |
|---|---|
| acknowledged writes, checker | 113 733, no violation (same digest and verified chains on every replica) |
| new certificate in use on every replica | 30 s after the Secret changed (kubelet sync + `tls.reloadSeconds` 5), no restart |
| the certs Job run again | "all certificates current" |
| a client without TLS; with TLS and a wrong token | refused (`kurwa_tls_refused_total`, `kurwa_client_denied_total`) |

## Backups

`bench/cluster/backup-k3d.sh` (2026-12-26, k3d 1 server + 2 agents on one machine, MinIO in the same cluster,
path-style): the chart with `backup.to=s3://kurwa-backups/prod`, every 60 s, keep 3, age recipients and the
restore drill CronJob; 20 000 records of 600 bytes + 200 characters of text.

| | |
|---|---|
| scheduled backups | taken by the first follower (replica 1; replica 0 took the one while it was alone, before the others joined); 21.4 MB encrypted each, 0.4–0.5 s for bundle, encryption and upload (in parts of 8 MiB) |
| retention | 3 objects kept under `<prefix>/<cluster id>/` after 4 backups |
| the record | `kurwa_cluster_backup_last_ok` 1 on all three replicas |
| storage unreachable (a NetworkPolicy in front of MinIO) | `backup now` answers 500 with "Connection refused"; the replicated record turns to ok 0, the last success time kept; the next backup after the policy is removed: ok 1 |
| restore drill (`kubectl create job --from=cronjob/…`) | the newest backup downloaded, decrypted and opened in 4 s: 20 000 records |
| restore (`initFrom: s3://kurwa-backups/prod`, a second release) | ordinal 0 restored the newest backup (20 000 records) and formed a new cluster of 3 with a new cluster id; 0 restarts |

In-process against MinIO (`backups_to_s3_and_restore`, `KURWA_TEST_S3_ENDPOINT`): a 3-replica cluster with
backups every 2 s and keep 2 (300 records of 28 KB: 10.5 MB, multipart in 5 MiB parts), the record replicated on
every replica, `clusterStatus().lastBackup`, the stored object begins with the age header, another identity cannot
read it, and `--init-from s3://…` restores the newest backup with the late records (310).


## Context pack at dop ×10

`bench/cluster/pack-dop.js 10` (2026-12-26, three local `kurwa-server` processes and an embedded store in one
container, 8 CPUs): ten times dop's data size (the synthetic corpus of `bench/dop`), written the same way to the cluster and to the embedded store.
That is 3 210 facts, 610 learned notes, 5 510 document chunks with 256-dimension vectors and text, and 45 750
chained audit rows. Then a snapshot (`compact`), and 256 packs on each side (64 queries: budget 2 000 tokens, text
and a query vector, a scope of 5 nodes in 4 classes, 2 musts, an external ranking of 30 chunks).

| | |
|---|---|
| RSS per replica: empty, after the fill, after the snapshot, after the packs | 6 MB, 77 MB, 77 MB, 77 MB (60.6 MB snapshot) |
| fill | cluster 24 s (records in batches of 100, audit rows one per call), embedded 3.5 s |
| the same pack from the cluster and the embedded store | 64 of 64 queries (same items, same order, same hash) |
| a pack (34 items, 2 000 tokens, 84 dropped) | embedded p50 0.61 ms / p99 0.74 ms; cluster linearizable 0.82 / 1.14 ms; stale 0.73 / 0.99 ms |
| a plain search, for comparison | cluster 0.11 / 0.42 ms |

The pack runs entirely on the replica that serves the read: one round trip, no data to the client except the chosen
items. Memory does not grow with packs. At this size a replica sits well inside the chart's 256 Mi limit, and the
reopen rule (§Reopen) gives about 1.3 × 77 + 64 ≈ 165 Mi. A first version re-computed the similarity of every
candidate to every chosen item in each MMR step and SHA-256 SimHashes of every candidate; it took 13 ms a pack.
Keeping the highest similarity per candidate, and SimHash only for candidates without a vector, brought it to
0.6 ms.


```
docker build -t kc-k3d -f bench/cluster/tools.Dockerfile bench/cluster
docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
  -e KILLS=30 -e MEM_LIMIT=1Gi kc-k3d bash bench/cluster/k3d.sh /w/results
# mutual TLS and tokens (an image kurwa-server:tls built from this tree)
docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
  -e IMG=kurwa-server:tls kc-k3d bash bench/cluster/tls-k3d.sh /w/results-tls
# backups against MinIO in k3d (an image kurwa-server:bk built from this tree; MINIO_IMG: a MinIO image)
docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
  -e IMG=kurwa-server:bk -e MINIO_IMG=<minio image> kc-k3d bash bench/cluster/backup-k3d.sh /w/results-backup
# the long run, detached, until 100 checked hours (or a STOP file in the out dir)
docker run -d --name kc-long --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
  -v $PWD/results-long:/out -e IMG=kurwa-server:long kc-k3d bash bench/cluster/chaos-long.sh /out
bench/cluster/chaos-status.sh results-long
# the context pack at dop x10 (release binaries and the Node addon built)
KURWA_SERVER=target/release/kurwa-server node bench/cluster/pack-dop.js 10 results-pack.json
# reopen: release binaries in target/release, on a Docker host
bench/cluster/reopen.sh target/release 200000 540m
```

The results directory gets `latency.json`, `failover.json` (with `failover-per-kill.txt`), `check-*.json`,
`upgrade.json`, `install-ms.txt` and the RSS snapshots (`*-top.txt`).
