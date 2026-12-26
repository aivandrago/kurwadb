#!/usr/bin/env bash
# Sum up a chaos-long.sh run: hours of checked cycles, violations, faults injected, the last cycle.
#   bench/cluster/chaos-status.sh <out dir>
set -uo pipefail
P=${1:-/out}/progress.jsonl
[ -s "$P" ] || { echo "no cycles yet"; exit 0; }
jq -s '{
  cycles: length,
  checked_cycles: (map(select(.checked)) | length),
  hours_checked: ((map(select(.checked) | .secs) | add // 0) / 3600 * 100 | round / 100),
  cycles_with_violations: (map(select(.checked and (.problems | length) > 0)) | map(.cycle)),
  unchecked_cycles: (map(select(.checked | not)) | map(.cycle)),
  acked_writes: (map(.acked) | add), unknown: (map(.unknown) | add), failed: (map(.failed) | add),
  faults: (map(.faults | to_entries) | flatten | group_by(.key) | map({(.[0].key): (map(.value) | add)}) | add),
  images: (map(.image) | unique),
  last: (last | {cycle, end: (.end / 1000 | todate), problems, acked})
}' "$P"
