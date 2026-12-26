#!/usr/bin/env bash
# Mutual TLS and client tokens of the chart on a throwaway k3d cluster: certificates from the chart's `certs` Job,
# a checked workload over TLS with a token, a certificate rotation in the middle of it (replicas reload, no
# restart), and the refusals (no TLS, a wrong token). Run in the tools image like k3d.sh, with an image built:
#   docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
#     -e IMG=kurwa-server:tls kc-k3d bash bench/cluster/tls-k3d.sh [out dir]
set -uo pipefail
OUT=${1:-/w/bench/cluster/results-tls}
NAME=${NAME:-kc-tls}
IMG=${IMG:-kurwa-server:tls}
SECS=${SECS:-240}
mkdir -p "$OUT"
log() { echo "[$(date -u +%H:%M:%S)] $*" | tee -a "$OUT/run.log"; }
cleanup() { log "cleanup"; k3d cluster delete $NAME >/dev/null 2>&1; }
trap cleanup EXIT
fail() { log "FAILED: $*"; kubectl get pods -o wide >>"$OUT/run.log" 2>&1; for i in 0 1 2; do kubectl logs kurwa-$i -c kurwa --tail=30 >>"$OUT/run.log" 2>&1; done; echo "{\"ok\":false,\"failed\":\"$*\"}" > "$OUT/tls.json"; exit 1; }

log "k3d cluster $NAME: 1 server + 2 agents"
k3d cluster create $NAME --agents 2 --image rancher/k3s:v1.31.4-k3s1 --k3s-arg "--disable=traefik@server:0" --wait --timeout 300s >>"$OUT/run.log" 2>&1 || fail "k3d"
for c in $(docker ps --format '{{.Names}}' | grep "^k3d-$NAME-"); do docker update --cpus 1.5 --cpu-shares 256 "$c" >/dev/null 2>&1; done
kubectl wait --for=condition=Ready nodes --all --timeout=180s >/dev/null || fail "nodes"
k3d image import $IMG -c $NAME >>"$OUT/run.log" 2>&1 || fail "image import"

TOKEN=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')
kubectl create secret generic kurwa-tokens --from-literal=tokens="bench $TOKEN" >/dev/null
log "chart with tls.enabled (certs Job), client bench, client tokens"
helm install kurwa deploy/kurwa-cluster --set image.repository=${IMG%%:*} --set image.tag=${IMG##*:} --set image.pullPolicy=Never \
  --set tls.enabled=true --set 'tls.clients={bench}' --set tls.reloadSeconds=5 --set clientTokens.secret=kurwa-tokens \
  --set resources.limits.memory=512Mi --wait --timeout 400s >>"$OUT/run.log" 2>&1 || fail "helm install"
kubectl get secrets -l app.kubernetes.io/managed-by=kurwa-server-certs >>"$OUT/run.log"
for s in kurwa-ca kurwa-tls kurwa-client-bench; do kubectl get secret $s >/dev/null 2>&1 || fail "secret $s missing"; done
kubectl get pods -o wide | tee -a "$OUT/run.log"
st() { kubectl exec kurwa-0 -c kurwa -- kurwa-server status --to 127.0.0.1:7702 2>/dev/null; }
voters=$(st | jq '.status.voters | length')
[ "$voters" = 3 ] || fail "voters $voters"
metric() { kubectl exec kurwa-$1 -c kurwa -- kurwa-server admin /metrics 2>/dev/null | awk -v m="$2" '$1 == m {print $2}'; }
peer() { echo "kurwa-$1.kurwa-peers.default.svc.cluster.local:7700"; }
REPLICAS="$(peer 0),$(peer 1),$(peer 2)"
podrun() { # name, env json, mount client secret (true|false), args...
  local n=$1 env=$2 mount=$3; shift 3
  local args; args=$(printf '%s\n' "$@" | jq -R . | jq -sc .)
  local vol='[]' vm='[]'
  if [ "$mount" = true ]; then vol='[{"name":"c","secret":{"secretName":"kurwa-client-bench"}}]'; vm='[{"name":"c","mountPath":"/c","readOnly":true}]'; fi
  kubectl run "$n" --image=$IMG --image-pull-policy=Never --restart=Never --overrides "$(jq -nc --arg n "$n" --arg img "$IMG" --argjson a "$args" --argjson e "$env" --argjson v "$vol" --argjson vm "$vm" \
    '{spec:{volumes:$v,containers:[{name:$n,image:$img,imagePullPolicy:"Never",command:["kurwa-bench"],args:$a,env:$e,volumeMounts:$vm}]}}')" >/dev/null
}
waitpod() { local end=$(( $(date +%s) + ${2:-600} )); while [ "$(date +%s)" -lt $end ]; do case "$(kubectl get pod "$1" -o jsonpath='{.status.phase}' 2>/dev/null)" in Succeeded|Failed) kubectl get pod "$1" -o jsonpath='{.status.phase}'; return 0;; esac; sleep 3; done; echo Timeout; }
TOK="[{\"name\":\"KURWA_TOKEN\",\"value\":\"$TOKEN\"}]"

log "workload over TLS with the token for $SECS s, checked; certificates rotated at 60 s"
podrun work "$TOK" true run --to kurwa:7700 --secs "$SECS" --clients 4 --pause-ms 5 --check "$REPLICAS" --tls-dir /c
sleep 60
serial0=$(kubectl get secret kurwa-tls -o jsonpath='{.data.tls\.crt}' | md5sum | cut -c1-8)
kubectl delete secret kurwa-tls kurwa-client-bench >/dev/null
kubectl create job rotate --from=cronjob/kurwa-certs >/dev/null
kubectl wait --for=condition=complete job/rotate --timeout=180s >/dev/null || fail "rotation job"
kubectl logs job/rotate | tee -a "$OUT/run.log"
serial1=$(kubectl get secret kurwa-tls -o jsonpath='{.data.tls\.crt}' | md5sum | cut -c1-8)
[ "$serial0" != "$serial1" ] || fail "certificate not reissued"
t=0; reloaded=0
while [ $t -lt 180 ]; do
  reloaded=0; for i in 0 1 2; do [ "$(metric $i kurwa_tls_reloads_total)" -ge 1 ] 2>/dev/null && reloaded=$((reloaded + 1)); done
  [ $reloaded = 3 ] && break
  sleep 5; t=$((t + 5))
done
log "replicas that reloaded the new certificate: $reloaded of 3 after ${t} s (kubelet sync + reload check)"
[ $reloaded = 3 ] || fail "not every replica reloaded"
kubectl create job again --from=cronjob/kurwa-certs >/dev/null
kubectl wait --for=condition=complete job/again --timeout=180s >/dev/null || fail "second certs job"
again=$(kubectl logs job/again)
log "certs job once more: $again"

log "refusals: no TLS; TLS with a wrong token"
podrun plain '[]' false fill --to kurwa:7700 --n 1
podrun badtoken '[{"name":"KURWA_TOKEN","value":"wrong-token-0123456789"}]' true fill --to kurwa:7700 --n 1 --tls-dir /c
p_plain=$(waitpod plain 120); p_bad=$(waitpod badtoken 120)
log "plain client: $p_plain; wrong token: $p_bad"
refused=0; denied=0
for i in 0 1 2; do refused=$((refused + $(metric $i kurwa_tls_refused_total | cut -d. -f1))); denied=$((denied + $(metric $i kurwa_client_denied_total | cut -d. -f1))); done

phase=$(waitpod work $((SECS + 900)))
kubectl logs work > "$OUT/work.log" 2>/dev/null
sed -n '/^{$/,/^}$/p' "$OUT/work.log" > "$OUT/check.json"
restarts=$(kubectl get pods -l app.kubernetes.io/name=kurwa-cluster -o jsonpath='{range .items[*]}{.status.containerStatuses[0].restartCount}{" "}{end}')
jq -c --arg phase "$phase" --arg plain "$p_plain" --arg bad "$p_bad" --arg again "$again" --argjson refused "$refused" --argjson denied "$denied" --arg restarts "$restarts" --argjson reload_s "$t" \
  '{ok: ((.problems | length) == 0 and $plain == "Failed" and $bad == "Failed"), problems, acked_writes: (.acked_writes // .workload.acked), workload, phase: $phase,
    rotation: {reloaded_after_s: $reload_s, restarts: $restarts, certs_job_again: $again}, refusals: {plain: $plain, wrong_token: $bad, tls_refused_total: $refused, denied_total: $denied}}' \
  "$OUT/check.json" | tee "$OUT/tls.json" | tee -a "$OUT/run.log"
