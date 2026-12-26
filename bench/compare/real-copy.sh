#!/bin/bash
# The comparison on a COPY of a real devops-operator state file, on the host the copy was taken on.
#
#   bench/compare/real-copy.sh <copy of state.db> <results dir> <runs> <model dir> <engine:config> [...]
#
# The copy and the dataset made from it (texts, vectors) live in one 0700 temp dir that is removed at the end, also
# on failure. Only numbers leave it (results/*.jsonl hold counts and timings, no text; node names are relabelled).
# env: ADDON_DIR, CPUS, MEM, IDLE, EXTRA, INNER as for run-all.sh.
set -euo pipefail
COPY=$1; OUT=$2; RUNS=$3; MODEL=$4; shift 4
HERE=$(cd "$(dirname "$0")" && pwd); SRC=$(cd "$HERE/../.." && pwd)
T=$(mktemp -d /tmp/kc-real.XXXXXX); chmod 700 "$T"
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/ds"
docker run --rm $EXTRA -v "$SRC/bench":/w/bench:ro -v "$SRC/bindings/node":/w/bindings/node:ro -v "$COPY":/copy/state.db:ro \
  -v "$ADDON_DIR":/addon:ro -e KURWA_ADDON=/addon/kurwa.node -v "$MODEL":/model:ro -v "$T/ds":/ds \
  kc-node node /w/bench/compare/data.js real /ds/real /copy/state.db /model /w/bench/dop/search-queries.json 2>/dev/null | tail -1
bash "$HERE/run-all.sh" "$T/ds/real" "$OUT" "$RUNS" "$@"
