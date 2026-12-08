#!/usr/bin/env bash
# Golden change-feed payloads: run every case of cases.sql on a fresh database and
# compare the messages each published on tviews_changes with payloads.jsonl, byte
# for byte. Consumers test their decoders against payloads.jsonl at the pg_tviews
# commit they pin (docs/user-guides/change-feed.md#golden-payloads).
#
# Usage:
#   PGHOST=localhost PGPORT=28818 PGUSER=postgres ./test/feed/golden/run.sh [--update]
#
# Without --update, fails on any difference and prints it. With --update, rewrites
# payloads.jsonl: check every changed payload against change-feed.md first, and
# explain the change in the commit message. A change of shape bumps `v`.

set -euo pipefail
PGHOST="${PGHOST:-localhost}"
PGPORT="${PGPORT:-28818}"
PGUSER="${PGUSER:-postgres}"
export PGHOST PGPORT PGUSER
unset PGOPTIONS

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
update=0
[[ "${1:-}" == --update ]] && update=1
db="pg_tviews_feed_golden_$$"
work="$(mktemp -d)"
trap 'rm -rf "$work"; psql -X -d postgres -qc "DROP DATABASE IF EXISTS $db" >/dev/null 2>&1 || true' EXIT

psql -X -d postgres -q -v ON_ERROR_STOP=1 -c "SET client_min_messages = warning" \
  -c "DROP DATABASE IF EXISTS $db" -c "CREATE DATABASE $db" >/dev/null

# The setup (before the first case), then one file per case, in order.
awk -v dir="$work" '
  /^-- case: / { name = $3; n++; file = sprintf("%s/%03d %s.sql", dir, n, name); next }
  { print > (file ? file : dir "/setup.sql") }
' "$here/cases.sql"

psql -X -q -d "$db" -v ON_ERROR_STOP=1 >"$work/setup.log" 2>&1 <<SQL || { cat "$work/setup.log"; exit 2; }
SET client_min_messages = warning;
CREATE EXTENSION pg_tviews CASCADE;
\i '$work/setup.sql'
SQL

# psql prints each notification after the command whose completion delivered it:
#   Asynchronous notification "tviews_changes" with payload "…" received from server process with PID n.
: >"$work/payloads.jsonl"
for file in "$work"/[0-9][0-9][0-9]\ *.sql; do
  name="${file##*/[0-9][0-9][0-9] }"
  name="${name%.sql}"
  if ! psql -X -q -d "$db" -v ON_ERROR_STOP=1 >"$work/case.log" 2>&1 <<SQL; then
SET client_min_messages = warning;
SET pg_tviews.publish_changes = rows;
LISTEN tviews_changes;
\i '$file'
SELECT 1;
SQL
    echo "case $name failed:"
    cat "$work/case.log"
    exit 2
  fi
  sed -nE 's/^Asynchronous notification "tviews_changes" with payload "(.*)" received from server process with PID [0-9]+\.$/\1/p' \
    "$work/case.log" |
    python3 -c '
import json, sys

name = sys.argv[1]
messages = []
for raw in sys.stdin.read().splitlines():
    message = json.loads(raw)
    # The fixture is exact: written back, each message must be the bytes it arrived as.
    if json.dumps(message, separators=(",", ":"), ensure_ascii=False) != raw:
        sys.exit(f"case {name}: payload not in canonical form: {raw}")
    messages.append(message)
print(json.dumps({"case": name, "messages": messages}, separators=(",", ":"), ensure_ascii=False))
' "$name" >>"$work/payloads.jsonl"
done

if ((update)); then
  cp "$work/payloads.jsonl" "$here/payloads.jsonl"
  echo "feed golden: payloads.jsonl rewritten ($(wc -l <"$here/payloads.jsonl") cases)"
  exit 0
fi
if ! diff -u "$here/payloads.jsonl" "$work/payloads.jsonl"; then
  echo "feed golden: FAIL (payloads differ from test/feed/golden/payloads.jsonl)"
  exit 1
fi
echo "feed golden: PASS ($(wc -l <"$here/payloads.jsonl") cases)"
