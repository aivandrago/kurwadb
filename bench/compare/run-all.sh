#!/bin/bash
# Run engines on one dataset, each run in a new container, and append one JSON line a run to results/.
#
#   bench/compare/run-all.sh <dataset dir> <results dir> <runs> <engine:config> [<engine:config> ...]
#
#   env: ADDON_DIR  dir holding kurwa.node (the addon built for this machine)        (required for kurwadb)
#        CPUS=4 MEM=8g  container limits, the same for every engine
#        IDLE=60        seconds of idle CPU measured in run 1 of the engines in IDLE_ENGINES ("" = none)
#        IDLE_ENGINES   default: the default config of every engine
#        EXTRA          more docker run flags, e.g. "--cpu-shares 64" on a shared host
#        INNER          a prefix for the command in the container, e.g. "nice -n 15 ionice -c3"
#
# Images: kc-node (docker/node.Dockerfile) and kc-py (docker/py.Dockerfile). Work files live in the named volume
# kc-work (a real file system, so fsync means what it means on this disk); it is emptied after every run.
set -euo pipefail
DS=$(cd "$1" && pwd); OUT=$2; RUNS=$3; shift 3
SRC=$(cd "$(dirname "$0")/../.." && pwd)
CPUS=${CPUS:-4}; MEM=${MEM:-8g}; IDLE=${IDLE:-60}; EXTRA=${EXTRA:-}; INNER=${INNER:-}
IDLE_ENGINES=${IDLE_ENGINES:-"node-bare:- py-bare:- kurwadb:default lancedb:default sqlite-vec:default chroma:persistent-default chroma:server-default qdrant:grpc-default qdrant:local-default sqlite-vec-py:default"}
mkdir -p "$OUT"
docker volume create kc-work >/dev/null
docker volume create kc-models >/dev/null
# FastEmbed's BM25 files are fetched once into kc-models, before any timed run (the first fetch is not an engine cost)
case " $* " in *" qdrant:"*) docker run --rm -v kc-models:/models -e FASTEMBED_CACHE_PATH=/models/fastembed -e HF_HOME=/models/hf kc-py \
  python3 -c "from fastembed import SparseTextEmbedding; SparseTextEmbedding('Qdrant/bm25')" >/dev/null 2>&1;; esac
for ec in "$@"; do
  e=${ec%%:*}; c=${ec#*:}
  case $e in
    kurwadb|lancedb|sqlite-vec) img=kc-node; cmd="node /w/bench/compare/run.js";;
    node-bare) img=kc-node; cmd="node /w/bench/compare/baseline.js";;
    py-bare) img=kc-py; cmd="python3 -u /w/bench/compare/baseline.py";;
    *) img=kc-py; cmd="python3 -u /w/bench/compare/run.py";;
  esac
  for r in $(seq 1 "$RUNS"); do
    idle=0; if [ "$r" = 1 ] && [ -n "$IDLE" ] && [[ " $IDLE_ENGINES " == *" $ec "* ]]; then idle=$IDLE; fi
    echo "== $ec run $r (idle $idle s)" >&2
    line=$(docker run --rm --init $EXTRA --cap-add SYS_PTRACE --cpus "$CPUS" --memory "$MEM" --memory-swap "$MEM" \
      -v "$SRC/bench":/w/bench:ro -v "$SRC/bindings/node":/w/bindings/node:ro -v "$DS":/ds:ro -v kc-work:/work -v kc-models:/models \
      ${ADDON_DIR:+-v "$ADDON_DIR":/addon:ro -e KURWA_ADDON=/addon/kurwa.node} -e KURWADB_SHA="${KURWADB_SHA:-}" \
      -e PYTHONDONTWRITEBYTECODE=1 -e RUST_LOG=error -e LANCEDB_LOG=error -e LANCE_LOG=error -e CAP_S=${CAP_S:-30} -e FASTEMBED_CACHE_PATH=/models/fastembed -e HF_HOME=/models/hf -e ANONYMIZED_TELEMETRY=False \
      "$img" bash -c "$INNER $cmd $e $c /ds /work/run-$e-$c --idle $idle --passes ${PASSES:-5} --writes ${WRITES:-500}; rc=\$?; rm -rf /work/run-$e-$c; exit \$rc" | tail -1) || { echo "FAILED $ec run $r" >&2; continue; }
    printf '%s\n' "$line" | sed "s/^{/{\"run\":$r,\"machine\":\"${MACHINE:-}\",/" >> "$OUT/$e-$c.jsonl"
  done
done
