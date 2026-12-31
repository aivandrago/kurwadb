# KurwaDB

[![CI](https://github.com/aivandrago/kurwadb/actions/workflows/ci.yml/badge.svg)](https://github.com/aivandrago/kurwadb/actions/workflows/ci.yml)
[![CodeQL](https://github.com/aivandrago/kurwadb/actions/workflows/codeql.yml/badge.svg)](https://github.com/aivandrago/kurwadb/actions/workflows/codeql.yml)
[![gitleaks](https://github.com/aivandrago/kurwadb/actions/workflows/gitleaks.yml/badge.svg)](https://github.com/aivandrago/kurwadb/actions/workflows/gitleaks.yml)
[![OpenSSF Scorecard](https://api.securityscorecards.dev/projects/github.com/aivandrago/kurwadb/badge)](https://scorecard.dev/viewer/?uri=github.com/aivandrago/kurwadb)

**An embedded memory engine for AI agents.** The context, answer cache, task history, budgets and audit log an agent
needs, in one library inside the agent's own process — and, when the agent runs in Kubernetes, the same engine as a
small replicated cluster ([ADR 0016](docs/adr/0016-distributed-mode.md), chart in [`deploy/kurwa-cluster`](deploy/kurwa-cluster)). Its first user is
devops-operator ("dop"), an AI DevOps agent.

| | |
|---|---|
| Code | [`core/`](core) (Rust, `kurwa-core`), [`bindings/node`](bindings/node) (`@kurwa/core`, N-API), [`cli/`](cli/README.md) (`kurwa`) |
| Data | typed records with secondary and composite indexes, BM25 full-text, int8 vectors with hybrid search and an in-process static embedding model, TTL cache, fail-closed counters, hash-chained streams, key sets, a context pack (musts, fused rankings, diversity, dedupe, token budget; [ADR 0006](docs/adr/0006-context-pack.md)) |
| Writes | transactions, unique constraints, record TTL, sequences, migrations, sealed values |
| Durability | write-ahead log + snapshots, fsync before acknowledging counters and chains, one writer process per directory |
| Interfaces | in-process API (Rust, Node), read-only CLI, a local memory for your AI with a page and MCP ([`ui/`](ui/README.md)); cluster mode: `kurwa-server` (Raft, mutual TLS, change feed, encrypted backups to S3) behind the same Node API |

* **Built** ([ADR index](docs/adr/README.md)): the store for dop (0004), read-only inspection (0005), the vector index
  with a binary pre-filter and int8 rescoring (0020), and the store features of phase 3, step 0 (0017).
* **Next** (proposed): context pack (0006), semantic answer cache with dependency invalidation (0007), episodic task
  memory (0008), vector tiers with memory-mapped segments (0009), temporal facts (0010), graph traversal (0011),
  embedding model versioning (0012), change feeds (0013), usage-feedback ranking (0014), a write-time secret guard
  (0015), a Raft-replicated distributed mode for Kubernetes (0016), access policies and atomic operations (0019).
* **What it is, what it is not, and the order of work:** [docs/POSITIONING.md](docs/POSITIONING.md).
* **Measured numbers:** against SQLite in [PERFORMANCE.md](PERFORMANCE.md#devops-operator-embedded-store), against
  LanceDB, Chroma, sqlite-vec and Qdrant in [docs/BENCHMARKS-compare.md](docs/BENCHMARKS-compare.md). Every number in
  this repository comes from a script in [`bench/`](bench).

## Architecture

<picture>
  <img alt="KurwaDB architecture: the agent process with the Node binding and kurwa-core (records, text and vector indexes, cache, counters, chains, write-ahead log and snapshots), the store directory, and the read-only kurwa CLI" src="docs/img/architecture.svg">
</picture>

More, with diagrams of the write path, recovery and search: [docs/architecture.md](docs/architecture.md).

## Run with Docker

`kurwa-server` serves the store over the network: one node, or three and more replicas that replicate it with Raft
([ADR 0016](docs/adr/0016-distributed-mode.md), [cluster/README.md](cluster/README.md)). The image
`registry.hypersurgery.dev/public/kurwa-server` is distroless (about 13 MB), runs as user 65532, and is built for
linux/amd64 and linux/arm64; tags are the version (`0.1.0`) and `latest`.

One node, data in a named volume, the client port on this machine only:

```sh
docker run -d --name kurwa -p 127.0.0.1:7700:7700 -v kurwa-data:/data registry.hypersurgery.dev/public/kurwa-server:0.1.0
docker exec kurwa kurwa-server status          # term, leader, indexes; `kurwa-server ready` is the health check
```

| Port | What |
|------|------|
| 7700 | clients: framed JSON requests ([the wire](cluster/README.md#the-wire); the Node binding's `open({ cluster: ['host:7700'] })`) |
| 7701 | Raft between replicas |
| 7702 | HTTP: `/live`, `/ready`, `/metrics`, `/status` and admin calls; keep it private or set `KURWA_ADMIN_TOKEN` |

* Defaults: `serve --id 0 --advertise 127.0.0.1:7701 --dir /data` (a cluster of one). Every flag also reads from
  `KURWA_<FLAG>` (`--client-tokens` is `KURWA_CLIENT_TOKENS`); arguments after the image name replace the defaults.
* The node stops cleanly on SIGTERM (`docker stop`); acknowledged writes are on disk and survive a restart.
* A bind mount instead of a volume must be writable by user 65532 (`chown 65532:65532 <dir>`).
* Anything beyond this machine needs client tokens and TLS, as in the cluster below.

Three replicas with mutual TLS and client tokens on one Docker host,
[deploy/docker-compose.yml](deploy/docker-compose.yml):

```sh
cd deploy
mkdir -m 700 secrets
(umask 022; printf 'app %s\n' "$(openssl rand -hex 24)" > secrets/tokens)   # "name token" lines, one per client
docker compose up -d                       # certs (CA, replica and client certificates), then kurwa-0..2
docker compose exec kurwa-0 kurwa-server status
docker compose cp certs:/data/kurwa-client-app ./client-tls                  # ca.crt, tls.crt, tls.key for the client
```

A client uses the client certificate and its token. From this machine, kurwa-0's published port with the server
name of its certificate: `open({ cluster: ['127.0.0.1:7700'], tls: { dir: './client-tls', servername: 'kurwa-0' },
token })` (Node); inside the compose network `cluster: ['kurwa-0:7700', 'kurwa-1:7700', 'kurwa-2:7700']`. Writes go through the leader
from any replica; the cluster keeps writing with one replica down. For Kubernetes use the chart in
[`deploy/kurwa-cluster`](deploy/kurwa-cluster) (sizing, certificates, backups to S3, upgrades).

## Build and test

Requirements: Rust (stable), Node.js 22+.

```sh
cargo build --workspace --release
cargo test  --workspace --release                       # unit, property and crash-recovery tests
cp target/release/libkurwa_node.so target/kurwa.node    # the Node addon (macOS: libkurwa_node.dylib)
KURWA_ADDON=$PWD/target/kurwa.node node --test bindings/node/test/*.test.js

# Optional: embedding tests need a model2vec model directory (e.g. potion-base-8M)
KURWA_MODEL=/path/to/potion-base-8M cargo test --workspace --release
```

Use from Node:

```js
const { Store } = require('./bindings/node');            // @kurwa/core
const s = Store.open('./memory');                       // one process per directory
s.put('facts', { id: 1, body: '{"source":"runbook"}', fields: { service: 'web' },
                 text: 'Restart the web service with systemctl' });
s.search('facts', { text: 'restart web', filters: { service: 'web' }, k: 3 });  // [{ id: 1, score, bm25 }]
s.alike('facts', { text: 'The web service is restarted with systemctl' });      // known already? [{ id: 1, score }], score 0..1 (ADR 0022)
s.counterAdd([{ name: 'spend:day', delta: 120, limit: 5000 }]);  // refused over the limit, never half-applied
s.chainAppend('audit', { at: Date.now(), actor: 'agent', kind: 'run', data: 'kubectl get pods' });
```

To look into a store, also while the agent has it open, use the read-only `kurwa` command line
([`cli/`](cli/README.md), [ADR 0005](docs/adr/0005-read-only-inspection.md)): stats, keys, values, search hits with
their scores, and checksum and hash-chain verification.

## Back up a store that is in use

`Store.backup(dir, into)` (Rust: `Store::backup`) copies the store in `dir` into a new or empty directory while its
writer, this process or another one, goes on. The copy is one moment of the store: records and hash chains agree. It is
opened and every chain verified before the call returns, so a damaged store gives an error instead of a backup.
`Store.isLocked(dir)` says whether a process has a store open for writing.

The Node package with its native addon is built for Linux and macOS (x64, arm64) on one Linux machine:
`bindings/node/scripts/package.sh <out dir>` (cargo-zigbuild), with `SHA256SUMS`.

## Measured

Speed is part of the contract: **a release that is slower than the one before it is a broken release.** At dop's size
(a real profile of about 1 000 items), p50 on one machine, same data and queries for every engine:

| | KurwaDB | the others |
|---|---|---|
| vector top-10 | 91 µs | Qdrant 957 µs, sqlite-vec 1.06 ms, Chroma 1.06 ms, LanceDB 2.6 ms |
| filtered by node | 57 µs | 0.49–2.6 ms |
| full text | 29 µs | SQLite FTS5 753 µs, Qdrant 987 µs, LanceDB 1.5 ms |
| hybrid (text + vector) | 296 µs | Qdrant 1.28 ms, sqlite-vec + FTS5 2.1 ms, LanceDB 4.6 ms |
| fsync'd budget write | 155 µs | SQLite WAL 202 µs, Qdrant 1.0 ms, Chroma 9.6 ms |

Where it loses (cold open against SQLite, memory far beyond dop's size) and the ×10 and ×100 runs:
[docs/BENCHMARKS-compare.md](docs/BENCHMARKS-compare.md).

## Security

Please report vulnerabilities privately, see [SECURITY.md](SECURITY.md).

## License

Apache License 2.0, see [LICENSE](LICENSE) and [NOTICE](NOTICE).
