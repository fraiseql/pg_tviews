#!/usr/bin/env bash
# #294: single-row saves whose refresh looks tv_child up by fk_tag, with and
# without a concurrent bulk write escalating its locks on tv_child's fk_parent
# values (held 2 s per transaction). Prints the saves' latency (p50, p99) for
# each run. Before per-column relation tags the saves wait out
# the bulk write's transactions; after, their p99 stays close to the run alone.
#
# Usage: ./run.sh            (honors PGHOST/PGPORT/PGUSER)
# Environment: DB (bench_escalation), DURATION (60), CLIENTS (8).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
db="${DB:-bench_escalation}"
duration="${DURATION:-60}"
clients="${CLIENTS:-8}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

psql -X -q -d postgres -c "SET client_min_messages = warning" -c "DROP DATABASE IF EXISTS $db" -c "CREATE DATABASE $db" >/dev/null
psql -X -q -v ON_ERROR_STOP=1 -d "$db" -f "$here/schema.sql" >/dev/null

# Latency percentiles from pgbench's per-transaction log (column 3, microseconds).
percentiles() {
  sort -n -k3,3 "$@" | awk '{v[NR]=$3} END {
    if (NR == 0) { print "no transactions"; exit }
    printf "n=%d p50=%.1fms p99=%.1fms max=%.1fms\n", NR, v[int(NR*0.5)+1]/1000,
           v[int(NR*0.99)+1]/1000, v[NR]/1000 }'
}

run() {
  local name="$1" bulk="$2"
  local bulk_pid=""
  if [[ "$bulk" == 1 ]]; then
    (cd "$work" && pgbench -n -c 1 -j 1 -T "$duration" -f "$here/bulk.sql" "$db" \
      >"$work/bulk-$name.out" 2>&1) &
    bulk_pid=$!
    sleep 1
  fi
  (cd "$work" && pgbench -n -c "$clients" -j "$clients" -T "$duration" -l \
    --log-prefix="$name" -f "$here/save_tag.sql" "$db" >"$work/$name.out" 2>&1)
  [[ -z "$bulk_pid" ]] || wait "$bulk_pid"
  echo "$name: $(percentiles "$work/$name".*)"
}

run alone 0
run with_bulk 1
psql -X -q -d postgres -c "DROP DATABASE $db" >/dev/null
