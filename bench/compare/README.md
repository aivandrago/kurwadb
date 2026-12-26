# bench/compare: KurwaDB against LanceDB, Chroma, sqlite-vec and Qdrant

The agent-memory workload of devops-operator (facts and document chunks of one workspace, searched before every model
call), run on five engines with the same data, the same vectors, the same queries and the same k. Results and the
verdict: [docs/BENCHMARKS-compare.md](../../docs/BENCHMARKS-compare.md).

## What is in here

| file | what |
|---|---|
| `data.js` | makes a dataset: `synth` (synthetic, the shape of the live profile ×N) or `real` (from a copy of a state file) |
| `run.js`, `lib.js`, `engines/*.js` | one run of a Node engine: KurwaDB (N-API addon), LanceDB (`@lancedb/lancedb`), sqlite-vec in `node:sqlite` |
| `run.py`, `lib.py`, `engines/*.py` | one run of a Python engine: Chroma (persistent and server), Qdrant (server over gRPC/HTTP, local mode), sqlite-vec in Python |
| `baseline.js`, `baseline.py` | the bare runtime (RSS, idle CPU), to subtract |
| `defaults.js`, `defaults.py` | side note: each engine with its own default embedding model |
| `run-all.sh` | each run in a new container, one JSON line a run into `results/<set>/<engine>-<config>.jsonl` |
| `real-copy.sh` | the same on a copy of a real state file; the copy and its dataset are deleted at the end |
| `report.py` | markdown tables (median over runs, spread) from a results dir |
| `docker/*.Dockerfile` | the two images, every engine version pinned |
| `results/` | the JSON of the runs in docs/BENCHMARKS-compare.md (numbers only, no text) |

## Rerun

```sh
# 1. images (versions pinned in the Dockerfiles)
docker build -t kc-node -f bench/compare/docker/node.Dockerfile bench/compare/docker
docker build -t kc-py   -f bench/compare/docker/py.Dockerfile   bench/compare/docker
# 2. the addon for this machine (Linux, the same glibc as node:22-bookworm-slim)
docker run --rm -v $PWD:/w -w /w rust:1-slim-bookworm cargo build --release -p kurwa-node
mkdir -p /tmp/addon && cp target/release/libkurwa_node.so /tmp/addon/kurwa.node
# 3. datasets: x1, x10, x100 of the live shape; vectors by potion-base-8M (a local copy of minishlab/potion-base-8M)
for x in 1 10 100; do docker run --rm -v $PWD/bench:/w/bench:ro -v $PWD/bindings/node:/w/bindings/node:ro \
  -v $PWD/docs:/w/docs:ro -v $PWD/PERFORMANCE.md:/w/PERFORMANCE.md:ro -v /tmp/addon:/addon:ro -e KURWA_ADDON=/addon/kurwa.node \
  -v $MODEL:/model:ro -v /tmp/ds:/ds kc-node node --max-old-space-size=6000 /w/bench/compare/data.js synth /ds/x$x $x /model; done
# 4. runs (5 a config; idle CPU over 60 s in run 1 of each default config)
ADDON_DIR=/tmp/addon bash bench/compare/run-all.sh /tmp/ds/x1 bench/compare/results/x1 5 \
  node-bare:- py-bare:- kurwadb:default lancedb:default lancedb:tuned sqlite-vec:default sqlite-vec:tuned sqlite-vec-py:default \
  chroma:persistent-default chroma:persistent-tuned chroma:server-default \
  qdrant:grpc-default qdrant:grpc-tuned qdrant:http-default qdrant:local-default
python3 bench/compare/report.py bench/compare/results/x1
```

On a copy of a real devops-operator state file (never the live file; on the host the copy was taken on):
`ADDON_DIR=... bash bench/compare/real-copy.sh <copy of state.db> <results dir> 5 $MODEL <engine:config> ...`.

**Synthetic sets are made from the design documents** (`docs/adr/*.md` + `PERFORMANCE.md`), so they change when
those do. The sets of docs/BENCHMARKS-compare.md come from the documents of commit e21accf; to make the same bytes,
mount that commit's `docs` and `PERFORMANCE.md` in step 3 (e.g. `git worktree add /tmp/ds-src e21accf`).

## Method, in short

* **Data**: items = the workspace's facts (text) and document chunks (heading + text), with their node; the
  synthetic sets draw text from a word-bigram chain over this repository's design documents, lengths and per-node
  counts from the live profile's measured shape (`SHAPE` in `data.js`). ×10 and ×100 are new items, not copies.
* **Vectors**: made once by potion-base-8M (devops-operator's static model, 256 dims), unit length, and given to every
  engine; queries likewise. No engine embeds anything in the main runs.
* **Queries**: 245. Synthetic: the 66 fixed searches of `bench/dop/search-queries.json` + 179 task-like sentences.
  Real: the query set of `bench/dop/search-eval.js` (the fixed file + task titles, steps, work items, chat questions).
  Filtered searches filter on one node, the nodes taken in turn (large and small ones).
* **Scores**: recall@10 against exact cosine top-10 (f32, double sums); for full text, how much of SQLite FTS5's top 10
  (what dop ranks with today) an engine's own full-text search returns — agreement, not quality.
* **Timing**: 30 untimed calls, then every query 5 times (at most 30 s an operation, at least one pass); p50/p99 in µs
  of the call as the application makes it, result ids in hand. Each run is a new container; runs are repeated 5 times
  and the tables give the median of the runs and their spread.
* **Cold**: a new process opens what the run wrote: import time, open + first query, RSS added by import / by open +
  one pass of queries; then 60 s idle (CPU time of the process and, for servers, of the server).
* **Durable write**: a budget-counter-sized write acknowledged by the engine (KurwaDB `counterAdd`, SQLite
  `UPDATE … v = v + ?` with `synchronous = FULL`, LanceDB `update`, Chroma `upsert`, Qdrant `set_payload` with
  `wait=true`); fsync-family calls a write counted by strace attached to the process (the server for server modes).
