#!/usr/bin/env bash
# Concurrent single-row saves must never fail: run the 40/20/20/20 save mix of
# this directory with 8 writers for DURATION seconds (300) on a database loaded
# afresh, and exit 1 if pgbench reports any failed transaction (a deadlock,
# 40P01, or a serialization failure). Two saves reaching overlapping TVIEW rows
# through different tables once deadlocked on value locks (#322).
#
# Usage: ./deadlock_check.sh            (honors PGHOST/PGPORT/PGUSER)
# Environment: DB (bench_deadlock), DURATION (300), CLIENTS (8).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
db="${DB:-bench_deadlock}"
duration="${DURATION:-300}"
clients="${CLIENTS:-8}"

psql -X -q -d postgres -c "DROP DATABASE IF EXISTS $db" -c "CREATE DATABASE $db" >/dev/null
psql -X -q -v ON_ERROR_STOP=1 -d "$db" -f "$here/schema.sql" >/dev/null
out="$(cd "$here" && pgbench -n -c "$clients" -j "$clients" -T "$duration" -D scale=1 \
    --failures-detailed -f save_placement.sql@40 -f save_asset.sql@20 \
    -f save_site.sql@20 -f save_addon.sql@20 "$db" 2>&1)" || {
    echo "$out"
    echo "FAIL: pgbench did not complete"
    exit 1
}
psql -X -q -d postgres -c "DROP DATABASE $db" >/dev/null

processed="$(sed -n 's/^number of transactions actually processed: \([0-9]*\).*/\1/p' <<<"$out")"
failed="$(sed -n 's/^number of failed transactions: \([0-9]*\).*/\1/p' <<<"$out")"
grep -E '^number of (failed transactions|deadlock failures|serialization failures)' <<<"$out" || true
if [[ -z "$processed" || "$processed" -eq 0 ]]; then
    echo "$out"
    echo "FAIL: no save completed"
    exit 1
fi
if [[ "${failed:-0}" -ne 0 ]]; then
    echo "FAIL: $failed of $processed saves failed"
    exit 1
fi
echo "PASS: $processed saves, none failed"
