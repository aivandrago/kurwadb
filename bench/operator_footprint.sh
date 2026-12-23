#!/usr/bin/env bash
# devops-operator footprint: kurwadb (ETS, LSM) vs Redis 8 vs PostgreSQL 17, one node each, defaults.
# Usage: docker build --target runtime -t kurwadb:bench . && mkdir -p /tmp/kbench && bench/operator_footprint.sh
# Results of 2026-12-04 are in docs/adr/0002-valued-sets.md section 9.1.
set -u
cd /tmp/kbench
NET=kbench
R="docker run --rm --network $NET redis:8-alpine"
log(){ echo "== $*"; }

cleanup(){ docker rm -f kw-ets kw-lsm kb-redis kb-pg >/dev/null 2>&1; docker network rm $NET >/dev/null 2>&1; docker volume rm kb-ets kb-lsm kb-redis kb-pg >/dev/null 2>&1; }
cleanup
docker network create $NET >/dev/null

KW="-e KURWA_N=1 -e KURWA_R=1 -e KURWA_W=1 -e KURWA_RESP=1 -e KURWA_DATA_DIR=/data -e RELEASE_COOKIE=bench -e KURWA_LOG_LEVEL=warning"
docker run -d --name kw-ets --hostname kw-ets --network $NET -v kb-ets:/data $KW kurwadb:bench >/dev/null
docker run -d --name kw-lsm --hostname kw-lsm --network $NET -v kb-lsm:/data $KW -e KURWA_ENGINE=lsm kurwadb:bench >/dev/null
docker run -d --name kb-redis --network $NET -v kb-redis:/data redis:8-alpine redis-server --save 60 1000 >/dev/null
docker run -d --name kb-pg --network $NET -v kb-pg:/var/lib/postgresql/data -e POSTGRES_PASSWORD=bench postgres:17-alpine >/dev/null

for i in $(seq 1 60); do
  ok=0
  $R redis-cli -h kw-ets PING >/dev/null 2>&1 && ok=$((ok+1))
  $R redis-cli -h kw-lsm PING >/dev/null 2>&1 && ok=$((ok+1))
  $R redis-cli -h kb-redis PING >/dev/null 2>&1 && ok=$((ok+1))
  docker exec kb-pg pg_isready -U postgres >/dev/null 2>&1 && ok=$((ok+1))
  [ $ok = 4 ] && break; sleep 2
done
log "ready ($ok/4)"
docker exec kb-pg psql -U postgres -qc "create table seen(key text primary key, expires_at timestamptz not null)" >/dev/null

stats(){ docker stats --no-stream --format '{{.Name}} {{.MemUsage}} {{.CPUPerc}}' kw-ets kw-lsm kb-redis kb-pg | sed 's/ \/ [^ ]*//'; }
disk(){ for c in kw-ets:/data kw-lsm:/data kb-redis:/data kb-pg:/var/lib/postgresql/data; do n=${c%%:*}; p=${c#*:}; echo "$n $(docker exec $n du -sk $p | cut -f1) KB"; done; }

sleep 20; log "idle, empty"; stats

load(){ # $1 from, $2 to (exclusive)
  awk -v a=$1 -v b=$2 'BEGIN{for(i=a;i<b;i++){k="seen.slack:C02PLAT:1733318281." i; printf "*5\r\n$3\r\nSET\r\n$%d\r\n%s\r\n$1\r\n1\r\n$2\r\nEX\r\n$7\r\n2592000\r\n", length(k), k}}' > /tmp/kbench/load.resp
  for h in kw-ets kw-lsm kb-redis; do docker run --rm -i --network $NET redis:8-alpine redis-cli -h $h --pipe < /tmp/kbench/load.resp | tail -1 | sed "s/^/$h: /"; done
  docker exec kb-pg psql -U postgres -qc "insert into seen select 'seen.slack:C02PLAT:1733318281.' || g, now() + interval '30 days' from generate_series($1,$2-1) g" >/dev/null
}

load 0 25000; sleep 20; log "25k keys"; stats; disk
load 25000 300000; sleep 30; log "300k keys"; stats; disk

log "throughput, 8 clients, EXISTS on a present key (redis-benchmark)"
for h in kw-ets kw-lsm kb-redis; do
  echo "$h: $($R redis-benchmark -h $h -n 100000 -c 8 EXISTS seen.slack:C02PLAT:1733318281.12345 | grep -E 'throughput summary|^ +[0-9.]+ +[0-9.]+ +[0-9.]+ +[0-9.]+' | tr -s ' ' | tr '\n' ' ')"
done
log "throughput, 8 clients, SET NX EX (claim once, random keys)"
for h in kw-ets kw-lsm kb-redis; do
  echo "$h: $($R redis-benchmark -h $h -n 100000 -c 8 -r 10000000 SET once.step:__rand_int__ 1 NX EX 7776000 | grep -E 'throughput summary|^ +[0-9.]+ +[0-9.]+ +[0-9.]+ +[0-9.]+' | tr -s ' ' | tr '\n' ' ')"
done
log "postgres, 8 clients, 10 s: SELECT EXISTS / INSERT ON CONFLICT DO NOTHING"
docker exec kb-pg sh -c "echo \"select exists(select 1 from seen where key = 'seen.slack:C02PLAT:1733318281.12345');\" > /tmp/r.sql; echo \"\\set k random(1, 10000000)\" > /tmp/w.sql; echo \"insert into seen values ('once.step:' || :k, now() + interval '90 days') on conflict do nothing;\" >> /tmp/w.sql"
docker exec kb-pg pgbench -U postgres -n -c 8 -j 4 -T 10 -f /tmp/r.sql postgres 2>/dev/null | grep -E "latency average|tps =" | tr '\n' ' '; echo
docker exec kb-pg pgbench -U postgres -n -c 8 -j 4 -T 10 -f /tmp/w.sql postgres 2>/dev/null | grep -E "latency average|tps =" | tr '\n' ' '; echo
sleep 10; log "after bench"; stats
log "image sizes"; docker image ls --format '{{.Repository}}:{{.Tag}} {{.Size}}' | grep -E 'kurwadb:bench|redis:8-alpine|postgres:17-alpine'
cleanup
log done
