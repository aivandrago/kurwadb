#!/usr/bin/env bash
# The long fault run of ADR 0016 §9.1: a throwaway k3d cluster with three kurwa-server replicas and Chaos Mesh, a
# mixed workload in cycles of CYCLE_S seconds, faults drawn at random all through each cycle, and the checker on the
# history of every cycle (counter linearizability, lease exclusivity, every acknowledged write present, the same
# digest on every replica, chains verified on every replica). Runs in the tools image (tools.Dockerfile) with the
# Docker socket and the repository mounted:
#   docker run -d --name kc-long --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
#     -v <results>:/out kc-k3d bash bench/cluster/chaos-long.sh /out
# Progress: one JSON line per cycle in <out>/progress.jsonl; `bench/cluster/chaos-status.sh <out>` sums it up.
# Stops at TARGET_H hours of checked cycles or when <out>/STOP exists; deletes its cluster when it stops.
# A fresh release (new volumes) every EPOCH cycles keeps the stores small over days.
set -uo pipefail
OUT=${1:-/out}
NAME=${NAME:-kc-long}
IMG=${IMG:-kurwa-server:long}
CYCLE_S=${CYCLE_S:-1800}
EPOCH=${EPOCH:-4}
TARGET_H=${TARGET_H:-100}
NODE_CPUS=${NODE_CPUS:-1.2}
NODE_MEM=${NODE_MEM:-3g}
mkdir -p "$OUT"
log() { echo "[$(date -u +%FT%TZ)] $*" | tee -a "$OUT/run.log"; }
now() { date +%s%3N; }
cleanup() { log "cleanup"; k3d cluster delete $NAME >/dev/null 2>&1; }
trap cleanup EXIT
trap 'log "signal"; exit 0' TERM INT

hours_done() { [ -s "$OUT/progress.jsonl" ] && jq -s '[.[] | select(.checked) | .secs] | add / 3600' "$OUT/progress.jsonl" || echo 0; }

cluster_up() {
  k3d cluster delete $NAME >/dev/null 2>&1
  log "k3d cluster $NAME: 1 server + 2 agents"
  k3d cluster create $NAME --agents 2 --image rancher/k3s:v1.31.4-k3s1 --k3s-arg "--disable=traefik@server:0" --wait --timeout 300s >>"$OUT/run.log" 2>&1 || return 1
  # a background run: capped, and it yields the CPU to other work on the host
  for c in $(docker ps --format '{{.Names}}' | grep "^k3d-$NAME-"); do docker update --cpus "$NODE_CPUS" --memory "$NODE_MEM" --memory-swap "$NODE_MEM" --cpu-shares 128 "$c" >/dev/null 2>&1; done
  kubectl wait --for=condition=Ready nodes --all --timeout=180s >/dev/null || return 1
  if ! docker image inspect $IMG >/dev/null 2>&1; then
    log "image $IMG"
    docker build -q -f deploy/kurwa-cluster/Dockerfile -t $IMG . >>"$OUT/run.log" 2>&1 || return 1
  fi
  k3d image import $IMG -c $NAME >>"$OUT/run.log" 2>&1 || return 1
  helm repo add chaos-mesh https://charts.chaos-mesh.org >/dev/null 2>&1
  helm install chaos-mesh chaos-mesh/chaos-mesh -n chaos-mesh --create-namespace --version 2.7.2 \
    --set chaosDaemon.runtime=containerd --set chaosDaemon.socketPath=/run/k3s/containerd/containerd.sock \
    --set dashboard.create=false --wait --timeout 400s >>"$OUT/run.log" 2>&1 || return 1
}

release_up() {
  helm uninstall kurwa --wait >/dev/null 2>&1
  kubectl delete pvc -l app.kubernetes.io/name=kurwa-cluster --wait=true >/dev/null 2>&1
  kubectl delete pod --all --force --grace-period=0 >/dev/null 2>&1
  # small snapshots and a short keep window: kills and lost volumes end in snapshot installs often
  helm install kurwa deploy/kurwa-cluster --set image.repository=${IMG%%:*} --set image.tag=${IMG##*:} --set antiAffinity=hard \
    --set resources.limits.memory=1Gi --set resources.limits.cpu=1 --set raft.snapshotEvery=3000 --set raft.keepAfterSnapshot=1000 \
    --set raft.snapshotBytes=8388608 --wait --timeout 300s >>"$OUT/run.log" 2>&1
}

st() { for i in 0 1 2; do kubectl exec kurwa-$i -c kurwa -- kurwa-server status --to 127.0.0.1:7702 2>/dev/null && return 0; done; return 1; }
leader() { st | jq -r '.status.leader // "null"' 2>/dev/null || echo null; }
peer() { echo "kurwa-$1.kurwa-peers.default.svc.cluster.local:7700"; }
REPLICAS="$(peer 0),$(peer 1),$(peer 2)"
ready3() { kubectl wait --for=condition=Ready pod -l app.kubernetes.io/name=kurwa-cluster --timeout=${1:-300}s >/dev/null 2>&1; }
other() { # a replica that is not $1
  echo $(( ($1 + 1 + RANDOM % 2) % 3 ))
}
sel='selector: { namespaces: [default], labelSelectors: { app.kubernetes.io/name: kurwa-cluster } }'
pod_sel() { echo "selector: { namespaces: [default], pods: { default: [kurwa-$1] } }"; }
chaos() { # name, seconds, yaml on stdin (a fresh object name each time: a chaos object's spec cannot be updated)
  local f=/tmp/chaos-$1.yaml
  sed "s/name: $1 }/name: $1-$(date +%s%N | tail -c 7) }/" > "$f"
  if kubectl apply -f "$f" >>"$OUT/run.log" 2>&1; then echo "$1" >> "$CYC/faults.txt"; else echo "$1 NOT-APPLIED" >> "$CYC/faults.txt"; fi
  sleep "$2"
  kubectl delete -f "$f" --wait=false >/dev/null 2>&1
}

# Remove every fault, also a chaos object Chaos Mesh cannot recover (it stays "deleting" with its finalizer), and
# restart a replica container that a failed IOChaos injection left frozen (no process answers, the probes fail, but
# the kubelet does not restart it). Both are harness faults, not replica faults: logged as "healed-*".
heal() {
  kubectl delete iochaos,networkchaos,timechaos,podchaos --all --wait=false >/dev/null 2>&1
  sleep 20
  for o in $(kubectl get iochaos,networkchaos,timechaos,podchaos -o name 2>/dev/null); do
    echo "healed-stuck-chaos $o" >> "$CYC/faults.txt"
    kubectl patch "$o" --type=merge -p '{"metadata":{"finalizers":[]}}' >/dev/null 2>&1
  done
  ready3 120 && return 0
  for i in 0 1 2; do
    if [ "$(kubectl get pod kurwa-$i -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null)" != True ]; then
      echo "healed-frozen-pod $i" >> "$CYC/faults.txt"
      kubectl delete pod kurwa-$i --force --grace-period=0 >/dev/null 2>&1
    fi
  done
  ready3 300
}

fault() {
  local L; L=$(leader); [ "$L" = null ] && { sleep 3; L=$(leader); }
  [ "$L" = null ] && L=0
  local F; F=$(other "$L")
  case $(( RANDOM % 13 )) in
    0|1) echo "kill-leader $L" >> "$CYC/faults.txt"; kubectl delete pod kurwa-$L --force --grace-period=0 >/dev/null 2>&1 ;;
    2) echo "kill-follower $F" >> "$CYC/faults.txt"; kubectl delete pod kurwa-$F --force --grace-period=0 >/dev/null 2>&1 ;;
    3) chaos kill-two 20 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: PodChaos
metadata: { name: kill-two }
spec: { action: pod-kill, mode: fixed, value: "2", $sel, gracePeriod: 0 }
Y
    ;;
    4) chaos partition-leader 30 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: partition-leader }
spec:
  action: partition
  mode: all
  $(pod_sel $L)
  direction: both
  target: { mode: all, $sel }
Y
    ;;
    5) chaos oneway-leader 30 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: oneway-leader }
spec:
  action: partition
  mode: all
  $(pod_sel $L)
  direction: to
  target: { mode: all, $sel }
Y
    ;;
    6) chaos loss30 40 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: loss30 }
spec: { action: loss, mode: all, $sel, loss: { loss: "30", correlation: "0" } }
Y
    ;;
    7) chaos delay200 40 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: NetworkChaos
metadata: { name: delay200 }
spec: { action: delay, mode: all, $sel, delay: { latency: "200ms", jitter: "50ms", correlation: "0" } }
Y
    ;;
    8) local off; off=$([ $(( RANDOM % 2 )) = 0 ] && echo "-10s" || echo "10s")
       chaos skew 40 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: TimeChaos
metadata: { name: skew }
spec: { mode: all, $(pod_sel $(( RANDOM % 3 ))), timeOffset: "$off", clockIds: [CLOCK_REALTIME] }
Y
    ;;
    9) chaos slow-disk 40 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: IOChaos
metadata: { name: slow-disk }
spec: { action: latency, mode: all, $(pod_sel $F), volumePath: /data, path: "/data/**/*", delay: "50ms", percent: 100 }
Y
    ;;
    10|11) local t=$([ $(( RANDOM % 2 )) = 0 ] && echo "$L" || echo "$F")
       chaos fsync-eio 30 <<Y
apiVersion: chaos-mesh.org/v1alpha1
kind: IOChaos
metadata: { name: fsync-eio }
spec: { action: fault, mode: all, $(pod_sel $t), volumePath: /data, path: "/data/**/*", methods: [fsync, fdatasync], errno: 5, percent: 50 }
Y
    ;;
    12) # a follower loses its volume and is killed while the snapshot is being installed, twice, then let finish
       echo "kill-during-install $F" >> "$CYC/faults.txt"
       kubectl delete pvc data-kurwa-$F --wait=false >/dev/null 2>&1
       kubectl delete pod kurwa-$F --force --grace-period=0 >/dev/null 2>&1
       sleep 2
       for x in 1 2 3; do kubectl exec kurwa-$L -c kurwa -- kurwa-server member remove $F --to 127.0.0.1:7702 >/dev/null 2>&1 && break; sleep 2; L=$(leader); done
       for k in 1 2; do
         kubectl wait --for=jsonpath='{.status.phase}'=Running pod/kurwa-$F --timeout=120s >/dev/null 2>&1
         sleep "0.$(( RANDOM % 9 + 1 ))"
         kubectl delete pod kurwa-$F --force --grace-period=0 >/dev/null 2>&1
       done
    ;;
  esac
}

log "chaos-long: target ${TARGET_H} h, cycles of ${CYCLE_S} s, a new release every $EPOCH cycles; done so far $(hours_done) h"
cycle=$( [ -s "$OUT/progress.jsonl" ] && jq -s 'map(.cycle) | max' "$OUT/progress.jsonl" || echo 0 )
up=false; in_epoch=0
while :; do
  [ -f "$OUT/STOP" ] && { log "STOP file"; break; }
  awk -v h="$(hours_done)" -v t="$TARGET_H" 'BEGIN { exit !(h >= t) }' && { log "target reached: $(hours_done) h"; break; }
  if ! $up || ! kubectl get nodes >/dev/null 2>&1; then
    cluster_up || { log "cluster failed; retry in 60 s"; sleep 60; continue; }
    up=true; in_epoch=$EPOCH
  fi
  if [ "$in_epoch" -ge "$EPOCH" ]; then
    log "new release"
    release_up || { log "release failed"; up=false; continue; }
    in_epoch=0
  fi
  cycle=$((cycle + 1)); in_epoch=$((in_epoch + 1))
  CYC="$OUT/cycle-$(printf %04d $cycle)"; mkdir -p "$CYC"; : > "$CYC/faults.txt"
  ready3 600 || { log "cycle $cycle: not all replicas ready at the start; heal"; heal || log "cycle $cycle: still not ready"; }
  t0=$(now)
  kubectl delete pod work beat --now --ignore-not-found >/dev/null 2>&1
  kubectl run work --image=$IMG --image-pull-policy=Never --restart=Never --command -- kurwa-bench run --to kurwa:7700 --secs "$CYCLE_S" --clients 4 --pause-ms ${PAUSE_MS:-8} --check "$REPLICAS" >/dev/null
  kubectl run beat --image=$IMG --image-pull-policy=Never --restart=Never --command -- kurwa-bench beat --to kurwa:7700 --secs $((CYCLE_S + 30)) --every-ms 50 >/dev/null
  sleep 20
  end=$(( $(date +%s) + CYCLE_S - 90 ))
  while [ "$(date +%s)" -lt $end ]; do
    fault
    sleep $(( 25 + RANDOM % 35 ))
    ready3 240 || { echo "not-ready-after-fault" >> "$CYC/faults.txt"; heal; }
  done
  # the history is checked against all three replicas: no fault may be left behind
  heal
  # the workload ends, then checks its history (up to 15 min)
  wend=$(( $(date +%s) + CYCLE_S + 1200 ))
  while [ "$(date +%s)" -lt $wend ]; do case "$(kubectl get pod work -o jsonpath='{.status.phase}' 2>/dev/null)" in Succeeded|Failed|"") break;; esac; sleep 10; done
  phase=$(kubectl get pod work -o jsonpath='{.status.phase}' 2>/dev/null)
  kubectl logs work > "$CYC/work.log" 2>/dev/null
  sed -n '/^{$/,/^}$/p' "$CYC/work.log" > "$CYC/check.json"
  kubectl logs beat > "$CYC/beat.txt" 2>/dev/null
  kubectl delete pod work beat --now >/dev/null 2>&1
  t1=$(now)
  for i in 0 1 2; do kubectl logs kurwa-$i -c kurwa --tail=200 > "$CYC/kurwa-$i.log" 2>/dev/null; kubectl logs kurwa-$i -c kurwa --previous --tail=200 > "$CYC/kurwa-$i.prev.log" 2>/dev/null; done
  kubectl get pods -o wide > "$CYC/pods.txt" 2>&1
  checked=false; problems=null; acked=0; unknown=0; failed=0
  if jq -e '.problems' "$CYC/check.json" >/dev/null 2>&1; then
    checked=true
    problems=$(jq -c '.problems' "$CYC/check.json"); acked=$(jq '.acked_writes // .workload.acked // 0' "$CYC/check.json")
    unknown=$(jq '.workload.unknown // .unknown // 0' "$CYC/check.json"); failed=$(jq '.workload.failed // .failed // 0' "$CYC/check.json")
  fi
  faults=$(sort "$CYC/faults.txt" | awk '{print $1}' | uniq -c | awk '{printf "%s\"%s\":%s", (n++ ? "," : ""), $2, $1}')
  restarts=$(kubectl get pods -l app.kubernetes.io/name=kurwa-cluster -o jsonpath='{range .items[*]}{.status.containerStatuses[0].restartCount}{" "}{end}' 2>/dev/null)
  line=$(printf '{"cycle":%s,"start":%s,"end":%s,"secs":%s,"checked":%s,"phase":"%s","problems":%s,"acked":%s,"unknown":%s,"failed":%s,"faults":{%s},"restarts":"%s","image":"%s"}' \
    "$cycle" "$t0" "$t1" "$(( (t1 - t0) / 1000 ))" "$checked" "$phase" "$problems" "$acked" "$unknown" "$failed" "$faults" "$restarts" "$IMG")
  echo "$line" >> "$OUT/progress.jsonl"
  log "cycle $cycle: $line"
  if [ "$checked" = false ]; then log "cycle $cycle: the workload gave no report (not counted; kept $CYC)"
  elif [ "$problems" != "[]" ]; then log "cycle $cycle: CHECK DID NOT PASS (kept $CYC)"; fi
  # keep the detail of passing cycles small
  [ "$problems" = "[]" ] && rm -f "$CYC/kurwa-"*.log "$CYC/beat.txt"
done
