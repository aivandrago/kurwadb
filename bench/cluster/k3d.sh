#!/usr/bin/env bash
# ADR 0016 §9 on a throwaway k3d cluster: three kurwa-server replicas, Chaos Mesh, kurwa-bench. Run in the tools
# image (tools.Dockerfile) with the Docker socket and the repository mounted:
#   docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w kc-k3d \
#     bash bench/cluster/k3d.sh [out dir]
# Everything it makes (the k3d cluster, the images it built) is deleted at the end.
set -uo pipefail
OUT=${1:-/w/bench/cluster/results}
NAME=kc-m4
IMG=kurwa-server:m4
KILLS=${KILLS:-50}
mkdir -p "$OUT"
log() { echo "[$(date -u +%H:%M:%S)] $*" | tee -a "$OUT/run.log"; }
now() { date +%s%3N; }
cleanup() { log "cleanup"; k3d cluster delete $NAME >/dev/null 2>&1; docker rmi -f $IMG >/dev/null 2>&1; }
trap cleanup EXIT

log "k3d cluster: 1 server + 2 agents"
k3d cluster create $NAME --agents 2 --image rancher/k3s:v1.31.4-k3s1 --k3s-arg "--disable=traefik@server:0" --wait --timeout 300s >>"$OUT/run.log" 2>&1 || { log "k3d failed"; exit 1; }
kubectl wait --for=condition=Ready nodes --all --timeout=180s >/dev/null

log "image $IMG (release build)"
t0=$(now)
docker build -q -f deploy/kurwa-cluster/Dockerfile -t $IMG . >>"$OUT/run.log" 2>&1 || { log "image build failed"; exit 1; }
log "image built in $(( ($(now) - t0) / 1000 )) s; $(docker image inspect $IMG --format '{{.Size}}') bytes"
k3d image import $IMG -c $NAME >>"$OUT/run.log" 2>&1

log "chart"
helm install kurwa deploy/kurwa-cluster --set image.repository=kurwa-server --set image.tag=m4 --set antiAffinity=hard --set resources.limits.memory=${MEM_LIMIT:-1Gi} --wait --timeout 300s >>"$OUT/run.log" 2>&1 || { log "helm install failed"; kubectl get pods -o wide | tee -a "$OUT/run.log"; kubectl logs kurwa-0 | tail -20 | tee -a "$OUT/run.log"; exit 1; }
kubectl get pods -o wide | tee -a "$OUT/run.log"

log "chaos mesh"
helm repo add chaos-mesh https://charts.chaos-mesh.org >/dev/null 2>&1
helm install chaos-mesh chaos-mesh/chaos-mesh -n chaos-mesh --create-namespace --version 2.7.2 \
  --set chaosDaemon.runtime=containerd --set chaosDaemon.socketPath=/run/k3s/containerd/containerd.sock \
  --set dashboard.create=false --wait --timeout 400s >>"$OUT/run.log" 2>&1 || log "chaos mesh install failed (network/time/io faults skipped)"

st() { kubectl exec kurwa-0 -c kurwa -- kurwa-server status --to 127.0.0.1:7702 2>/dev/null || kubectl exec kurwa-1 -c kurwa -- kurwa-server status --to 127.0.0.1:7702; }
leader() { st | jq -r '.status.leader'; }
peer() { echo "kurwa-$1.kurwa-peers.default.svc.cluster.local:7700"; }
REPLICAS="$(peer 0),$(peer 1),$(peer 2)"
bench() { # name, args...
  local n=$1; shift
  kubectl run "$n" --image=$IMG --image-pull-policy=Never --restart=Never --command -- kurwa-bench "$@" >/dev/null
}
waitpod() { local end=$(( $(date +%s) + ${2:-900} )); while [ "$(date +%s)" -lt $end ]; do case "$(kubectl get pod "$1" -o jsonpath='{.status.phase}' 2>/dev/null)" in Succeeded|Failed) return 0;; esac; sleep 3; done; log "pod $1 still running after ${2:-900} s"; }
ready3() { kubectl wait --for=condition=Ready pod -l app.kubernetes.io/name=kurwa-cluster --timeout=300s >/dev/null; }
ktop() { kubectl top pods -l app.kubernetes.io/name=kurwa-cluster --no-headers 2>/dev/null; for i in 0 1 2; do echo "kurwa-$i $(kubectl exec kurwa-$i -c kurwa -- kurwa-server admin /metrics 2>/dev/null | grep -E '^kurwa_(process_resident_bytes|store_docs|store_chain_rows|raft_applied_index) ' | tr '\n' ' ')"; done; }

log "idle: 90 s without clients"
sleep 90
ktop | tee "$OUT/idle-top.txt" | tee -a "$OUT/run.log"

L=$(leader); F=$(( (L + 1) % 3 ))
log "latency: leader $L, follower $F"
bench lat latency --to kurwa:7700 --follower "$(peer $F)" --n 2000
waitpod lat; kubectl logs lat > "$OUT/latency.json"; kubectl delete pod lat --now >/dev/null
jq -c '.results' "$OUT/latency.json" | tee -a "$OUT/run.log"
ktop | tee "$OUT/after-latency-top.txt" | tee -a "$OUT/run.log"

log "failover: $KILLS leader kills (SIGKILL, no preStop) under a beat writer and a mixed workload"
bench beat beat --to kurwa:7700 --secs $(( KILLS * 12 + 60 )) --every-ms 20
bench work1 run --to kurwa:7700 --secs $(( KILLS * 12 + 30 )) --clients 4 --check "$REPLICAS"
sleep 15
: > "$OUT/kills.txt"
for i in $(seq 1 "$KILLS"); do
  L=$(leader)
  [ "$L" = "null" ] && { sleep 2; L=$(leader); }
  t=$(now); echo "$t $L" >> "$OUT/kills.txt"
  kubectl delete pod "kurwa-$L" --force --grace-period=0 >/dev/null 2>&1
  sleep 3; ready3; sleep 6
done
waitpod work1 1500; kubectl logs work1 2>/dev/null | tee "$OUT/work1.log" | sed -n "/^{$/,/^}$/p" > "$OUT/check-failover.json"
waitpod beat 600; kubectl logs beat > "$OUT/beat-failover.txt"
kubectl delete pod work1 beat --now >/dev/null
python3 - "$OUT" <<'PY' | tee "$OUT/failover.json" | tee -a "$OUT/run.log"
import json, sys
out = sys.argv[1]
kills = [int(l.split()[0]) for l in open(f"{out}/kills.txt")]
beats = [(int(a), b == "ok") for a, b in (l.split() for l in open(f"{out}/beat-failover.txt") if l.strip())]
oks = [t for t, ok in beats if ok]
gaps, firsts = [], []
per = []
for k in kills:
    win = [t for t in oks if k - 2000 <= t <= k + 20000]
    if len(win) < 2: continue
    g = max(b - a for a, b in zip(win, win[1:]))
    first_after = next((t for t in oks if t > k), None)
    gaps.append(g); firsts.append(first_after - k if first_after else None); per.append((k, g))
firsts = [x for x in firsts if x is not None]
open(f"{out}/failover-per-kill.txt", "w").write("".join(f"{k} {g}\n" for k, g in per))
def pct(v, q): v = sorted(v); return v[min(len(v) - 1, int(len(v) * q))]
print(json.dumps({"kills": len(kills), "measured": len(gaps),
  "kill_to_first_ack_ms": {"p50": pct(firsts, .5), "p99": pct(firsts, .99), "max": max(firsts)},
  "max_ack_gap_in_kill_window_ms": {"p50": pct(gaps, .5), "p90": pct(gaps, .9), "p99": pct(gaps, .99), "max": max(gaps)},
  "beat_errors": sum(1 for _, ok in beats if not ok), "beats": len(beats)}))
PY
jq -c '{problems, acked_writes, unknown, failed, chain_len, digest}' "$OUT/check-failover.json" | tee -a "$OUT/run.log"

ktop | tee "$OUT/after-failover-top.txt" | tee -a "$OUT/run.log"

chaos() { # file with a Chaos Mesh object; seconds
  kubectl apply -f "$1" >>"$OUT/run.log" 2>&1 && log "fault $(basename "$1" .yaml) on" || log "fault $(basename "$1" .yaml) NOT applied"
  sleep "$2"; kubectl delete -f "$1" --wait=false >/dev/null 2>&1; log "fault off"; sleep 15
}
mk() { cat > "/tmp/$1.yaml"; echo "/tmp/$1.yaml"; }
sel='selector: { namespaces: [default], labelSelectors: { app.kubernetes.io/name: kurwa-cluster } }'
if kubectl get crd networkchaos.chaos-mesh.org >/dev/null 2>&1; then
  log "chaos: partition, loss, delay, clock skew, slow disk, pod kill under a mixed workload"
  bench work2 run --to kurwa:7700 --secs 480 --clients 4 --check "$REPLICAS"
  sleep 10
  L=$(leader)
  chaos "$(mk part <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: part-leader }
spec:
  action: partition
  mode: all
  selector: { namespaces: [default], pods: { default: [kurwa-$L] } }
  direction: both
  target: { mode: all, selector: { namespaces: [default], labelSelectors: { app.kubernetes.io/name: kurwa-cluster } } }
Y
)" 30
  chaos "$(mk loss <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: loss30 }
spec: { action: loss, mode: all, $sel, loss: { loss: "30", correlation: "0" } }
Y
)" 40
  chaos "$(mk delay <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: delay200 }
spec: { action: delay, mode: all, $sel, delay: { latency: "200ms", jitter: "50ms", correlation: "0" } }
Y
)" 40
  L=$(leader)
  chaos "$(mk skew <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: TimeChaos
metadata: { name: skew-leader }
spec: { mode: all, selector: { namespaces: [default], pods: { default: [kurwa-$L] } }, timeOffset: "-10s", clockIds: [CLOCK_REALTIME] }
Y
)" 40
  F=$(( ($(leader) + 1) % 3 ))
  chaos "$(mk io <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: IOChaos
metadata: { name: slow-disk }
spec: { action: latency, mode: all, selector: { namespaces: [default], pods: { default: [kurwa-$F] } }, volumePath: /data, path: "/data/**/*", delay: "50ms", percent: 100 }
Y
)" 40
  chaos "$(mk kill <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: PodChaos
metadata: { name: kill-two }
spec: { action: pod-kill, mode: fixed, value: "2", $sel, gracePeriod: 0 }
Y
)" 20
  waitpod work2 1200; kubectl logs work2 2>/dev/null | tee "$OUT/work2.log" | sed -n "/^{$/,/^}$/p" > "$OUT/check-chaos.json"; kubectl delete pod work2 --now >/dev/null
  jq -c '{problems, acked_writes, unknown, failed, chain_len, digest}' "$OUT/check-chaos.json" | tee -a "$OUT/run.log"
fi

ktop | tee "$OUT/after-chaos-top.txt" | tee -a "$OUT/run.log"

log "rolling upgrade under load (rollout restart: one pod at a time, preStop hands the leadership on)"
bench beat2 beat --to kurwa:7700 --secs 300 --every-ms 20
bench work3 run --to kurwa:7700 --secs 240 --clients 4 --check "$REPLICAS"
sleep 20
t=$(now)
kubectl rollout restart statefulset/kurwa >/dev/null
kubectl rollout status statefulset/kurwa --timeout=600s >/dev/null
log "rollout done in $(( ($(now) - t) / 1000 )) s"
echo "$t" > "$OUT/upgrade-start.txt"
waitpod work3 1200; kubectl logs work3 2>/dev/null | tee "$OUT/work3.log" | sed -n "/^{$/,/^}$/p" > "$OUT/check-upgrade.json"
waitpod beat2 900; kubectl logs beat2 > "$OUT/beat-upgrade.txt"
kubectl delete pod work3 beat2 --now >/dev/null
python3 - "$OUT" <<'PY' | tee "$OUT/upgrade.json" | tee -a "$OUT/run.log"
import json, sys
out = sys.argv[1]
h = json.load(open(f"{out}/check-upgrade.json"))["workload"]
beats = [(int(a), b == "ok") for a, b in (l.split() for l in open(f"{out}/beat-upgrade.txt") if l.strip())]
oks = [t for t, ok in beats if ok]
gaps = [b - a for a, b in zip(oks, oks[1:])]
print(json.dumps({"workload_acked": h["acked"], "workload_failed": h["failed"], "workload_unknown": h["unknown"],
  "beat_errors": sum(1 for _, ok in beats if not ok), "beats": len(beats), "max_ack_gap_ms": max(gaps) if gaps else None}))
PY
jq -c '{problems, acked_writes, unknown, failed, chain_len, digest}' "$OUT/check-upgrade.json" | tee -a "$OUT/run.log"

log "snapshot install: 20 000 records of 1 kB, then a follower loses its volume and joins again"
bench fill fill --to kurwa:7700 --n 20000 --bytes 1000
waitpod fill 900; kubectl logs fill | tee -a "$OUT/run.log"; kubectl delete pod fill --now >/dev/null
F=$(( ($(leader) + 1) % 3 ))
kubectl exec kurwa-$(leader) -c kurwa -- kurwa-server snapshot >/dev/null
sleep 5
kubectl exec kurwa-$(leader) -c kurwa -- kurwa-server status | jq -c '.status | {snapshot, purged, applied}' | tee -a "$OUT/run.log"
kubectl delete pvc data-kurwa-$F --wait=false >/dev/null
kubectl delete pod kurwa-$F --force --grace-period=0 >/dev/null 2>&1
sleep 3
kubectl exec kurwa-$(leader) -c kurwa -- kurwa-server member remove $F >>"$OUT/run.log" 2>&1
t=$(now)
kubectl wait --for=condition=Ready pod/kurwa-$F --timeout=600s >/dev/null
log "replica $F empty → ready (snapshot installed) in $(( $(now) - t )) ms"
echo "$(( $(now) - t ))" > "$OUT/install-ms.txt"
ktop | tee "$OUT/loaded-top.txt" | tee -a "$OUT/run.log"
kubectl exec kurwa-$F -c kurwa -- kurwa-server status --to 127.0.0.1:7702 | jq -c '.status | {voters, learners, applied, snapshot}' | tee -a "$OUT/run.log"
for i in 0 1 2; do kubectl exec kurwa-$i -c kurwa -- kurwa-server admin /metrics 2>/dev/null | grep -E '^kurwa_(snapshots_installed_total|store_docs|raft_applied_index) ' | tr '\n' ' '; echo; done | tee -a "$OUT/run.log"
log "done"
