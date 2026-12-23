#!/usr/bin/env bash
# The driver check in test/drivers, against a running container over the
# network, from a machine that has the clients (see README, "Clients").
#
#     KURWA_PASSWORD=... deploy/smoke.sh 10.200.0.2
#
# Ports default to the ones in .env.example; override with the same names.
# PYTHON points at an environment with redis-py installed.
set -euo pipefail
cd "$(dirname "$0")/.."

host=${1:?usage: smoke.sh HOST}
pw=${KURWA_PASSWORD:?set KURWA_PASSWORD}
py=${PYTHON:-python3}
export KURWA_HOST=$host KURWA_PASSWORD=$pw

resp=${KURWA_HOST_RESP:-26379}
http=${KURWA_HOST_HTTP:-24040}

run() { echo "== $1"; shift; "$@"; }

run "http /info" curl -fsS -H "authorization: Bearer $pw" "http://$host:$http/info"; echo
run "redis-py" "$py" test/drivers/redis_py_check.py "$resp"
echo "all driver checks passed against $host"
