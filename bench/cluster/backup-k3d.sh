#!/usr/bin/env bash
# Backups of the chart to S3-compatible storage on a throwaway k3d cluster, against MinIO in the same cluster:
# scheduled age-encrypted backups from a follower, retention, the record in every replica's metrics, a failure
# while the storage is down (and the recovery), the restore drill CronJob, and a real restore: a second release
# started with `initFrom: s3://…` holds the same records. Run in the tools image like k3d.sh, with an image built:
#   docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock -v $PWD:/w -w /w \
#     -e IMG=kurwa-server:bk -e MINIO_IMG=<a MinIO image> kc-k3d bash bench/cluster/backup-k3d.sh [out dir]
set -uo pipefail
OUT=${1:-/w/bench/cluster/results-backup}
NAME=${NAME:-kc-bk}
IMG=${IMG:-kurwa-server:bk}
MINIO_IMG=${MINIO_IMG:-minio/minio:latest}
N=${N:-20000}
EVERY=${EVERY:-60}
KEEP=${KEEP:-3}
mkdir -p "$OUT"
log() { echo "[$(date -u +%H:%M:%S)] $*" | tee -a "$OUT/run.log"; }
cleanup() { log "cleanup"; k3d cluster delete $NAME >/dev/null 2>&1; }
trap cleanup EXIT
fail() { log "FAILED: $*"; kubectl get pods -o wide >>"$OUT/run.log" 2>&1; for p in kurwa-0 kurwa-1 kurwa-2 restored-0; do kubectl logs $p -c kurwa --tail=30 >>"$OUT/run.log" 2>&1; done; echo "{\"ok\":false,\"failed\":\"$*\"}" > "$OUT/backup.json"; exit 1; }

log "k3d cluster $NAME: 1 server + 2 agents"
k3d cluster create $NAME --agents 2 --image rancher/k3s:v1.31.4-k3s1 --k3s-arg "--disable=traefik@server:0" --wait --timeout 300s >>"$OUT/run.log" 2>&1 || fail "k3d"
for c in $(docker ps --format '{{.Names}}' | grep "^k3d-$NAME-"); do docker update --cpus 1.5 --cpu-shares 256 "$c" >/dev/null 2>&1; done
kubectl wait --for=condition=Ready nodes --all --timeout=180s >/dev/null || fail "nodes"
k3d image import $IMG -c $NAME >>"$OUT/run.log" 2>&1 || fail "image import"
k3d image import $MINIO_IMG -c $NAME >>"$OUT/run.log" 2>&1 || fail "image import (MinIO)"

log "MinIO with bucket kurwa-backups"
MPASS=$(head -c 18 /dev/urandom | od -An -tx1 | tr -d ' \n')
kubectl create secret generic s3-creds --from-literal=AWS_ACCESS_KEY_ID=kurwa --from-literal=AWS_SECRET_ACCESS_KEY="$MPASS" >/dev/null
cat <<EOF | kubectl apply -f - >/dev/null
apiVersion: apps/v1
kind: Deployment
metadata: { name: minio }
spec:
  selector: { matchLabels: { app: minio } }
  template:
    metadata: { labels: { app: minio } }
    spec:
      containers:
        - name: minio
          image: $MINIO_IMG
          imagePullPolicy: IfNotPresent
          env:
            - { name: MINIO_ROOT_USER, value: kurwa }
            - { name: MINIO_ROOT_PASSWORD, value: "$MPASS" }
            - { name: MINIO_DEFAULT_BUCKETS, value: kurwa-backups }
          ports: [{ containerPort: 9000 }]
          readinessProbe: { httpGet: { path: /minio/health/ready, port: 9000 }, periodSeconds: 2 }
          volumeMounts: [{ name: data, mountPath: /bitnami/minio/data }]
      volumes: [{ name: data, emptyDir: {} }]
---
apiVersion: v1
kind: Service
metadata: { name: minio }
spec: { selector: { app: minio }, ports: [{ port: 9000 }] }
EOF
kubectl rollout status deploy/minio --timeout=240s >/dev/null || { kubectl describe pod -l app=minio | tail -25 >>"$OUT/run.log"; kubectl logs -l app=minio --tail=30 >>"$OUT/run.log" 2>&1; fail "minio"; }
objects() { kubectl exec deploy/minio -- sh -c "ls -d /bitnami/minio/data/kurwa-backups/prod/*/*.kbk.age" 2>/dev/null | sed 's|.*/prod/||'; }

log "age key pair; recipients and identity as Secrets"
KEYS=$(docker run --rm $IMG backup keygen) || fail "keygen"
RCP=$(echo "$KEYS" | sed -n 's/^# recipient (for --backup-recipients): //p')
kubectl create secret generic backup-recipients --from-literal=recipients="$RCP" >/dev/null
kubectl create secret generic backup-identity --from-literal=identity="$(echo "$KEYS" | grep '^AGE-SECRET-KEY-')" >/dev/null

S3="--set backup.endpoint=http://minio.default.svc.cluster.local:9000 --set backup.pathStyle=true --set backup.credentialsSecret=s3-creds --set backup.partMi=8"
log "chart with backups every $EVERY s, keep $KEEP, and the restore drill"
helm install kurwa deploy/kurwa-cluster --set image.repository=${IMG%%:*} --set image.tag=${IMG##*:} --set image.pullPolicy=Never \
  --set backup.to=s3://kurwa-backups/prod $S3 --set backup.everySeconds=$EVERY --set backup.keep=$KEEP --set backup.recipientsSecret=backup-recipients \
  --set backup.verify.schedule='@daily' --set restore.identitySecret=backup-identity \
  --set resources.limits.memory=512Mi --wait --timeout 400s >>"$OUT/run.log" 2>&1 || fail "helm install"
st() { kubectl exec kurwa-$1 -c kurwa -- kurwa-server status --to 127.0.0.1:7702 2>/dev/null; }
metric() { kubectl exec kurwa-$1 -c kurwa -- kurwa-server admin /metrics 2>/dev/null | awk -v m="$2" '$1 == m {print $2}'; }
[ "$(st 0 | jq '.status.voters | length')" = 3 ] || fail "voters"
leader=$(st 0 | jq '.status.leader')

log "fill $N records"
kubectl run fill --image=$IMG --image-pull-policy=Never --restart=Never --command -- kurwa-bench fill --to kurwa:7700 --n $N --bytes 600 --text 200 >/dev/null
kubectl wait --for=jsonpath='{.status.phase}'=Succeeded pod/fill --timeout=600s >/dev/null || fail "fill"
t0=$(date +%s)

log "scheduled backups: wait for $((KEEP + 1)) after the fill (version 3 enabled by the leader first)"
n=0; while [ $(( $(date +%s) - t0 )) -lt $(( (KEEP + 3) * EVERY + 120 )) ]; do
  n=0; for i in 0 1 2; do n=$((n + $(metric $i kurwa_backups_total | cut -d. -f1))); done
  [ "$n" -ge $((KEEP + 1)) ] && break
  sleep 10
done
[ "$n" -ge $((KEEP + 1)) ] || fail "only $n backups"
by=""; for i in 0 1 2; do [ "$(metric $i kurwa_backups_total | cut -d. -f1)" -gt 0 ] && by="$by $i"; done
log "backups taken: $n, by replica(s):$by (leader $leader)"
sleep 5
objs=$(objects); nobj=$(echo "$objs" | grep -c kbk.age)
log "objects kept: $nobj"; echo "$objs" | tee -a "$OUT/run.log"
[ "$nobj" = "$KEEP" ] || fail "retention: $nobj objects, want $KEEP"
rec_ok=$(for i in 0 1 2; do metric $i kurwa_cluster_backup_last_ok; done | tr '\n' ' ')
log "kurwa_cluster_backup_last_ok on the three replicas: $rec_ok"
bytes=$(for i in 0 1 2; do metric $i kurwa_backup_last_bytes; done | sort -n | tail -1)

log "storage down: a backup now fails and is recorded; then back up"
# a NetworkPolicy that lets nothing in to MinIO (its data stays)
kubectl apply -f - >/dev/null <<'NP'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: { name: minio-down }
spec: { podSelector: { matchLabels: { app: minio } }, policyTypes: [Ingress], ingress: [] }
NP
sleep 5
f=$(( (leader + 1) % 3 ))
down=$(kubectl exec kurwa-$f -c kurwa -- kurwa-server backup now --to 127.0.0.1:7702 2>&1 | grep -o '"error":"[^"]*"' | head -1)
sleep 3
down_ok=$(metric 0 kurwa_cluster_backup_last_ok)
kubectl delete networkpolicy minio-down >/dev/null; sleep 5
up=$(kubectl exec kurwa-$f -c kurwa -- kurwa-server backup now --to 127.0.0.1:7702 2>&1 | tail -1)
sleep 3
up_ok=$(metric 0 kurwa_cluster_backup_last_ok)
log "while down: $down (record ok=$down_ok); after: $(echo "$up" | jq -c '{ok, bytes, index}' 2>/dev/null || echo "$up") (record ok=$up_ok)"
[ "$down_ok" = 0 ] && [ "$up_ok" = 1 ] || fail "failure record"

log "restore drill (the CronJob, run now)"
kubectl create job drill --from=cronjob/kurwa-backup-verify >/dev/null
kubectl wait --for=condition=complete job/drill --timeout=300s >/dev/null || { kubectl logs job/drill >>"$OUT/run.log" 2>&1; fail "restore drill"; }
drill=$(kubectl logs job/drill | head -1)
log "drill: $drill"

log "restore: a second release from the newest backup (initFrom s3://…)"
helm install restored deploy/kurwa-cluster --set image.repository=${IMG%%:*} --set image.tag=${IMG##*:} --set image.pullPolicy=Never \
  --set initFrom=s3://kurwa-backups/prod $S3 --set restore.identitySecret=backup-identity \
  --set resources.limits.memory=512Mi --wait --timeout 400s >>"$OUT/run.log" 2>&1 || fail "helm install restored"
restored=$(kubectl logs restored-0 -c kurwa | grep -E 'restoring|new cluster' | tr '\n' ' ')
log "restored-0: $restored"
recs=$(echo "$restored" | sed -n 's/.*(\([0-9]*\) records.*/\1/p')
[ "$recs" = "$N" ] || fail "restored $recs records, want $N"
rvoters=$(kubectl exec restored-0 -c kurwa -- kurwa-server status --to 127.0.0.1:7702 | jq '.status.voters | length')
[ "$rvoters" = 3 ] || fail "restored voters $rvoters"
cid0=$(st 0 | jq -r '.status.cluster_id'); cid1=$(kubectl exec restored-0 -c kurwa -- kurwa-server status --to 127.0.0.1:7702 | jq -r '.status.cluster_id')
restarts=$(kubectl get pods -l app.kubernetes.io/name=kurwa-cluster -o jsonpath='{range .items[*]}{.status.containerStatuses[0].restartCount}{" "}{end}')
jq -nc --argjson n "$n" --arg by "$by" --argjson leader "$leader" --argjson kept "$nobj" --argjson keep "$KEEP" --arg bytes "$bytes" --arg drill "$drill" \
  --argjson recs "$recs" --argjson want "$N" --arg cid0 "$cid0" --arg cid1 "$cid1" --arg down "$down" --arg restarts "$restarts" \
  '{ok: ($kept == $keep and $recs == $want and $cid0 != $cid1), backups: $n, taken_by: $by, leader: $leader, objects_kept: $kept,
    last_bytes: ($bytes | tonumber), failure_while_down: $down, drill: $drill, restored_records: $recs, new_cluster_id: ($cid0 != $cid1), restarts: $restarts}' \
  | tee "$OUT/backup.json" | tee -a "$OUT/run.log"
