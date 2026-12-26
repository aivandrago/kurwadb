# kurwa-cluster chart

Three `kurwa-server` replicas (ADR 0016) as a StatefulSet: a headless `-peers` Service for Raft (every pod by
name, also while not ready), a client Service over the ready replicas, a PodDisruptionBudget of one, a
NetworkPolicy that keeps the Raft and admin ports between the replicas.

```
helm install kurwa deploy/kurwa-cluster      # image registry.hypersurgery.dev/public/kurwa-server:0.1.0 (amd64, arm64)
```

Your own build: `docker buildx build --platform linux/amd64,linux/arm64 -f deploy/kurwa-cluster/Dockerfile -t
<registry>/kurwa-server:0.1.0 --push .`, then `--set image.repository=<registry>/kurwa-server`.

## Sizing

The store keeps its records and indexes in memory, so a replica's memory follows its data. Measured with
`bench/cluster/reopen.sh` (records of a 600-byte body, 300 characters of text and two fields; one replica, a
restart that replays the log written after the last snapshot; [BENCHMARKS-cluster.md](../../docs/BENCHMARKS-cluster.md#reopen)):

| records | snapshot | steady resident | peak (compaction / reopen) | lean: `coldBodies`, `indexOnly`, `fieldIndex: false` |
|---|---|---|---|---|
| 200 000 | 253 MB | 444 MB | 504 / 470 MB | 214 MB steady, snapshot 192 MB |
| 800 000 | 1 016 MB | 1 678 MB | 1 912 / 2 087 MB | 718 MB steady, snapshot 770 MB |

* **Steady memory ≈ 1.8 × the snapshot** (`kurwa_snapshot_bytes` in `/metrics`) for records that keep their text;
  about 1.45 × with `coldBodies` (bodies in a mapped file), about 1.1 × with bodies on disk, text indexed but not
  kept (`indexOnly`) and no per-field index (`fieldIndex: false`) — schema and record options, see the store's
  README.
* **Limit = 1.3 × steady + 64 Mi.** A compaction (every snapshot) and a reopen need up to about 1.25 × the steady
  memory: the snapshot is written and read in steps, not held whole, and a restart applies the log after the last
  snapshot in one batch, which `raft.snapshotBytes` (32 MiB) bounds; writes that arrive while a large snapshot is
  being written add to it.
* With `sizing.dataMi` (the expected snapshot size in MiB) the chart sets both: request 1.8 × data + 64 Mi, limit
  1.3 × that + 64 Mi. Otherwise set `resources` with the same rule; the defaults (64 Mi / 256 Mi) fit about 80 MB of
  snapshot, many times dop's data.
* A limit below what a reopen needs makes the restarted replica get OOM-killed while it opens, again and again
  (the replica of the old reopen did, at 540 Mi for 444 MB steady; this one opens in 3 s). Watch
  `kurwa_process_resident_bytes` and `kurwa_ready_peak_resident_bytes` (the peak until the replica was ready after
  its last start) against the limit.
* Disk: the volume holds the replica's store files, two snapshot bundles and the Raft log (the entries after the
  last snapshot plus `raft.keepAfterSnapshot` entries before it) — plan 3 × the snapshot plus the log.

## Mutual TLS and client tokens

```
helm install kurwa deploy/kurwa-cluster --set tls.enabled=true --set 'tls.clients={dop-core}' \
  --set clientTokens.secret=kurwa-tokens
```

* `tls.enabled`: the client (7700) and peer (7701) ports speak TLS 1.3 only, with a certificate on both sides.
  The replicas mount Secret `<release>-tls` (ca.crt, tls.crt, tls.key) as a directory and read it again when it
  changes (`tls.reloadSeconds`): renewals need no restart. 7702 (probes, metrics, admin) stays plain HTTP inside the
  NetworkPolicy; set `adminTokenSecret` for its admin calls.
* `tls.source: job` (default): `kurwa-server certs` runs as a hook Job before install and upgrade and as a CronJob
  (`tls.renewSchedule`). It makes Secret `<release>-ca` (the CA and its key; mounted by no pod), `<release>-tls`
  and one `<release>-client-<name>` per `tls.clients` entry, and issues a certificate again when it is missing,
  due within `tls.renewDays`, carries other names or the trust bundle changed. Its service account may get and
  update only those Secrets. A CA due within `tls.caRenewDays` is rotated over two runs: the next CA joins the
  trust bundle first, certificates move to it a day later, the old CA stays trusted until it expires.
* `tls.source: certManager`: Certificates for the same Secrets from `tls.certManager.issuerRef` (a CA issuer, so
  that `ca.crt` is in the Secrets).
* Names: the replicas' certificate carries `*.<release>-peers.<ns>.svc.cluster.local` (what peers dial and what
  `--tls-peers` lets in), `<release>`, `<release>.<ns>[.svc[.cluster.local]]` and `tls.extraNames`. A client
  certificate carries its name; `tls.allowClients` (default `tls.clients`) is what the client port lets in.
* A client mounts its Secret and opens with
  `open({ cluster: ['kurwa:7700'], tls: { dir: '/kurwa-tls' }, token })` (Node) — files are read again for every
  new connection, so renewed certificates are picked up.
* `clientTokens.secret`: a Secret with key `tokens`, one `name token` line per client (tokens of 16 characters or
  more). Every client connection must call `auth` with a token first; a missing or wrong one is answered with
  `KURWA_DENIED` and the connection closed. Reloaded when the Secret changes. Works with and without TLS.
* Metrics: `kurwa_tls_cert_expiry_seconds`, `kurwa_tls_reloads_total`, `kurwa_tls_refused_total`,
  `kurwa_client_denied_total`. Alert when the expiry drops below the renew window: the CronJob failed.
* Turning TLS on in a running release: `helm upgrade` with `tls.enabled=true` rolls the pods one at a time; a
  replica with TLS cannot talk to one without, so writes pause for an election when the second pod comes back
  (the TLS replicas are then the majority). The clients must switch to TLS in the same window.

## Change feed

`changes(since, { colls?, prefixes?, kinds?, limit? }, waitMs)` (Node: `db.changes(...)`, `db.watch(filter, onEvents,
{ since })`): the events after position `since`. Positions are the cluster's Raft log indexes, the same on every
replica, so a consumer saves `next` and resumes on any replica. A page holds every write acknowledged before the
call, whichever replica answers (it first waits until it has applied what the leader had committed); a `stale` read
skips that wait. An event is `{ pos, at, kind, name, id? }` — what a
command wrote (put, delete, counter, chain, set, schema, cacheSet, lease, checkpoint, …), never bodies, texts,
values or set keys; a refused conditional write still shows (read the state to see what holds). A long poll
(`waitMs`, at most 30 s) answers at the first new event; the consumer pulls the next page when it is ready
(backpressure). A position the log no longer holds (purged `raft.keepAfterSnapshot` entries after a snapshot)
answers `truncated: <oldest>` (Node `watch`: KURWA_TRUNCATED, `e.oldest`): read the state again, then resume from
`oldest` — never a silent gap. `feed.aclSecret` limits what each principal reads (`kurwa_feed_events_total`,
refusals in `kurwa_client_denied_total`).

## Chain checkpoint keys

`chainCheckpoint(stream, upto, { keyId })` over the network signs with the replicas' key of `keyId`, from
`checkpointKeys.secret` (key `keys`: `keyId base64-key` lines, keys of 16 bytes or more). The key never travels: the
leader puts the key's fingerprint into the replicated command, and a replica whose key for that id is missing or
different stops applying (unready, `fatal` in `kurwa-server status`) instead of signing a different checkpoint; the
leader refuses a key id it does not hold. `chainVerify` checks checkpoint signatures with the same keys.

Rotation: add the new id to the Secret (keep the old ones), wait until every replica shows the new count in
`kurwa_checkpoint_keys`, then use the new id. Old ids stay in the file: a restart applies the commands after the
last snapshot again, and verifying old checkpoints needs their keys. To fix a stopped replica, correct the Secret
and delete its pod.

## Backups

With `backup.to: s3://bucket/prefix` one follower (the voter with the lowest id that is not the leader; the leader
only when it is the only voter) takes a backup every `backup.everySeconds`:

1. a consistent snapshot bundle at its applied index (the same as `kurwa-server backup <name>`; that replica's apply
   pauses while the bundle is written, the leader and the other follower go on);
2. encrypted with [age](https://age-encryption.org) for every recipient in `backup.recipientsSecret` (key
   `recipients`, `age1…` lines; backups are never stored unencrypted);
3. uploaded to `<prefix>/<cluster id>/<UTC time>-<applied index>.kbk.age` (in parts above `backup.partMi`), then
   retention runs over that cluster's prefix: an object stays when any rule keeps it, the others are deleted:
   * `backup.keep`: the newest N, any age (at least 1);
   * `backup.keepDaily`: the newest backup of each of the last N UTC days that have one (0: off);
   * `backup.keepWeekly`: the newest of each of the last N ISO weeks (Monday to Sunday, UTC; a week across New Year
     is one week) that have one (0: off).

   Days and weeks count those with a backup, not the calendar back from today, so when backups stop nothing more
   ages out. The newest object is never deleted, and an object whose name does not parse (a copy put there by hand)
   is left alone and logged. Hourly backups with `keep: 24`, `keepDaily: 7`, `keepWeekly: 4` hold the last day
   hour by hour, a week day by day and a month week by week: at most 24 + 7 + 4 = 35 objects, usually fewer
   (the rules overlap).

Any S3-compatible storage: `backup.endpoint` (empty: AWS S3 in `backup.region`), `backup.pathStyle: true` for
MinIO and most self-hosted ones, `backup.caSecret` for a private CA. Credentials: `backup.credentialsSecret` with
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` (optional `AWS_SESSION_TOKEN`); the replicas need write, list and
delete on the prefix. Keys: `kubectl run keygen --rm -it --image <image> --restart=Never -- backup keygen` prints an
identity and its recipient line; put the recipient into the recipients Secret and keep the identity outside the
cluster (it reads every backup); a second recipient (a break-glass key) is a second line.

The outcome of each backup is a replicated record (command version 3): `clusterStatus().lastBackup` on any replica
gives `{ at, target, bytes, index, by, ok, error, lastOkAt }`, the metrics give `kurwa_cluster_backup_last_ok` and
`kurwa_cluster_backup_last_success_timestamp_seconds` (alert when it is older than two periods) and, on the replica
that took them, `kurwa_backups_total`, `kurwa_backup_failures_total`, `kurwa_backup_last_bytes`. A failed backup is
retried after `min(everySeconds, 5 min)`. `kurwa-server backup now` takes one at once on the replica it runs on.

**Backups taken outside the cluster** (a host that runs `kurwa-server backup <name>` on a replica, copies the bundle
away and encrypts it itself): record each one with `kurwa-server backup-mark --ok --target <where it went>
[--at <seconds or ms since the epoch>] [--bytes N]` (or `--failed --error <text>`) on any replica. It becomes
`clusterStatus().lastBackup` like a scheduled one (the same record, command version 3, replicated, kept across
restarts), so a client can require a recent backup whichever way it was taken. A failed mark keeps `lastOkAt`.

**Hetzner Object Storage** (S3-compatible): create a bucket in the Hetzner Console (Object Storage, a location
such as `fsn1`, `nbg1` or `hel1`, private visibility) and an S3 credential (access key + secret key, shown once).
The endpoint is `https://<location>.your-objectstorage.com` and the region is the location; path-style and
virtual-hosted URLs both work there, so either `pathStyle` value does:

```sh
kubectl create secret generic kurwa-s3 \
  --from-literal=AWS_ACCESS_KEY_ID=<access key> --from-literal=AWS_SECRET_ACCESS_KEY=<secret key>
kubectl create secret generic kurwa-backup-age --from-file=recipients=recipients.txt   # age1… lines
```

```yaml
backup:
  to: s3://<bucket>/prod
  endpoint: https://fsn1.your-objectstorage.com
  region: fsn1
  pathStyle: true
  everySeconds: 3600
  keep: 24
  keepDaily: 7
  keepWeekly: 4
  credentialsSecret: kurwa-s3
  recipientsSecret: kurwa-backup-age
```

**Restore**: a new release (or empty volumes) with `initFrom: s3://bucket/prefix` (the newest backup under it, any
cluster id; or a whole object key), the same `backup.endpoint`/`pathStyle`/`credentialsSecret`, and
`restore.identitySecret` (key `identity`). Ordinal 0 downloads, decrypts and builds the base at its first start; the
others join it through a snapshot; the new cluster has a new cluster id; leases do not carry over. Outside
Kubernetes: `kurwa-server cluster init --from-backup s3://… --age-identity FILE --dir <empty dir> [--backup-endpoint
… --backup-path-style]`, then start that replica with `--bootstrap`.

**Restore drill**: `backup.verify.schedule` (with `restore.identitySecret`) adds a CronJob that restores the newest
backup into a scratch volume (`backup.verify.scratchMi`) and fails when it cannot; `kubectl create job drill
--from=cronjob/<release>-backup-verify` runs it now.

## Operations

All admin calls run inside a pod (`kubectl exec <pod> -- kurwa-server ...`, default `--to 127.0.0.1:7702`); the
membership calls go to the leader (`--to` takes a list and follows "not the leader"). With `adminTokenSecret` set,
`KURWA_ADMIN_TOKEN` is in every pod's environment and the calls use it.

| Task | How |
|------|-----|
| status | `kurwa-server status` (term, leader, voters, learners, indexes, lag per peer) |
| a new cluster from an embedded store | copy the store directory to ordinal 0's volume (`kubectl cp`, e.g. `/data/import/store`), install with `--set initFrom=/data/import/store`; ordinal 0 builds the base, the others join through a snapshot. The source must not be open by another process. Remove `initFrom` once the cluster runs. |
| backup | scheduled to object storage (section "Backups"); `kurwa-server backup now` for one at once; or `kubectl exec kurwa-1 -- kurwa-server backup <name>` on any replica, a follower too: a verified bundle in `/data/kurwa/backups/<name>`; copy it out with `kubectl cp`. |
| restore | from object storage: `initFrom: s3://…` (section "Backups"); from a bundle: a new release (or empty volumes) with `--set initFrom=/data/import/<bundle>` after copying the bundle to ordinal 0's volume; it gets a new cluster id. Leases do not carry over. |
| scale up | `--set replicas=5`: new pods join as learners and are promoted once caught up. |
| scale down | first `kurwa-server member remove <id>` for the highest ordinals, then lower `replicas`, then delete their PVCs. |
| a replica lost its volume | it is refused when it asks to join with the id of a member (its old vote could count twice): `kurwa-server member remove <id>`, then delete the pod; it joins again and is promoted. |
| the quorum is gone for good | scale to 0; on the volume of the replica with the newest data (a debug pod with its PVC): `kurwa-server cluster force-new --from /data/kurwa --id <ordinal> --dir /data/kurwa-new`, then move `/data/kurwa-new` to `/data/kurwa` on that volume and empty the others; scale up. Entries committed after the last one that replica knew of are lost. |
| leadership off a node | `kurwa-server transfer-leader [<id>]`; `preStop` does it before every pod stop. |
| a snapshot now | `kurwa-server snapshot` |

## Rolling upgrades and version gates

The StatefulSet updates one pod at a time (highest ordinal first); the PDB allows one down; `preStop` hands the
leadership on. A release that adds a command kind applies both versions; the cluster keeps proposing the old one
until every voter runs the new release:

1. `helm upgrade` to the new image; wait until every pod is ready.
2. With `autoEnableVersion: true` (default) the leader enables the newest version by itself once every voter
   reports it (checked every 2 s, no learners). Otherwise `kurwa-server enable-version <N>`: the leader asks every
   voter which versions it applies and refuses while one is behind. Until then the new calls answer
   `KURWA_VERSION`; until then a downgrade is still possible.

Command versions: 1 the first release; 2 adds `setDrop` and `chainCheckpoint`; 3 adds the replicated backup record
(`lastBackup`; before it is enabled each replica keeps its own schedule).

A replica that meets a command of a version it does not know stops applying (fail closed) and turns unready; a
downgrade below the active version is not possible.
