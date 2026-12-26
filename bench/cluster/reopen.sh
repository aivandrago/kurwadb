#!/usr/bin/env bash
# Memory of a replica that reopens its store (ADR 0016 §9, docs/BENCHMARKS-cluster.md "Reopen"): one kurwa-server in a
# container, filled to a given size, its resident memory while it runs, then a restart under a memory limit and the
# peak resident memory until it is ready again. Runs on a Docker host with the release binaries in BIN:
#   bench/cluster/reopen.sh <bin dir> <records> [limit, e.g. 600m | none] [fill flags...]
# Prints one JSON line. Synthetic data only; the container and its volume are removed at the end.
set -uo pipefail
BIN=$(cd "$1" && pwd); N=$2; LIMIT=${3:-none}; shift 3 || shift $#
FILL=("$@")
[ ${#FILL[@]} -gt 0 ] || FILL=(--bytes 600 --text 300)
IMG=${IMG:-debian:bookworm-slim}
C=kc-reopen-$$; V=kc-reopen-$$
mem=(); [ "$LIMIT" != none ] && mem=(--memory "$LIMIT" --memory-swap "$LIMIT")
cleanup() { docker rm -f $C >/dev/null 2>&1; docker volume rm -f $V >/dev/null 2>&1; }
trap cleanup EXIT
srv() { docker exec $C /b/kurwa-server "$@" --to 127.0.0.1:7702; }
metric() { srv admin /metrics 2>/dev/null | awk -v k="kurwa_$1" '$1 == k { print $2 }'; }
waitready() { # seconds → 0 ready, 1 not
  local end=$(( $(date +%s) + $1 ))
  while [ "$(date +%s)" -lt $end ]; do
    srv ready >/dev/null 2>&1 && return 0
    sleep 1
  done
  return 1
}
docker volume create $V >/dev/null
# the fill runs without the limit; the limit applies to the restarts
docker run -d --name $C -v "$BIN":/b:ro -v $V:/data --user 0 $IMG /b/kurwa-server serve --id 0 --dir /data/r \
  --peers 127.0.0.1:7701 --voters 1 --client 127.0.0.1:7700 --peer 127.0.0.1:7701 --http 127.0.0.1:7702 >/dev/null
waitready 60 || { echo '{"error":"first start"}'; docker logs $C | tail -5 >&2; exit 1; }
t0=$(date +%s)
docker exec $C /b/kurwa-bench fill --to 127.0.0.1:7700 --n "$N" "${FILL[@]}" >/dev/null || { echo '{"error":"fill"}'; exit 1; }
fill_s=$(( $(date +%s) - t0 ))
srv snapshot >/dev/null
sleep 2
run_rss=$(metric process_resident_bytes); run_peak=$(metric process_peak_resident_bytes)
docs=$(metric store_docs)
bundle=$(docker exec $C sh -c 'ls -1 /data/r/raft/snap-*.bundle | tail -1 | xargs stat -c %s')
logb=$(docker exec $C sh -c 'cat /data/r/raft/log-*.raft 2>/dev/null | wc -c')
# writes after the snapshot: a restart replays them from the Raft log
docker exec $C /b/kurwa-bench fill --to 127.0.0.1:7700 --n $(( N / 10 )) --from "$N" "${FILL[@]}" >/dev/null
docker stop -t 20 $C >/dev/null
docker update ${mem[@]+"${mem[@]}"} $C >/dev/null 2>&1
docker update --restart on-failure:5 $C >/dev/null
docker start $C >/dev/null
ok=true; waitready 300 || ok=false
sleep 1
oom=$(docker inspect -f '{{.State.OOMKilled}}' $C); restarts=$(docker inspect -f '{{.RestartCount}}' $C)
peak=$(metric ready_peak_resident_bytes); after=$(metric ready_after_seconds); rss=$(metric process_resident_bytes)
printf '{"records":%s,"docs":%s,"fill_s":%s,"bundle_bytes":%s,"raft_log_bytes":%s,"run_rss":%s,"run_peak":%s,"limit":"%s","reopened":%s,"oom_killed":%s,"restarts":%s,"reopen_peak":%s,"reopen_s":%s,"rss_after":%s,"fill":"%s"}\n' \
  "$N" "${docs:-null}" "$fill_s" "${bundle:-null}" "${logb:-null}" "${run_rss:-null}" "${run_peak:-null}" "$LIMIT" "$ok" "$oom" "$restarts" "${peak:-null}" "${after:-null}" "${rss:-null}" "${FILL[*]}"
