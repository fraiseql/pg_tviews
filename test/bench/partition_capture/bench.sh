#!/usr/bin/env bash
# The cost of capturing writes to a partitioned base table (#331.4): a write to
# a partition is mapped to TVIEW keys one row at a time, a write to a plain
# table once per statement. A 20,000-row INSERT and UPDATE on each table, the
# two run alternately ROUNDS times in one session; prints the median of each
# and the partitioned/plain ratio.
#
# Usage: bench.sh   (ROUNDS, default 5; ROWS, default 20000; PG_BIN, PGHOST/PGPORT/PGUSER;
#                    CPUS, a taskset core list for the client, default unpinned)
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PGHOST="${PGHOST:-localhost}" PGPORT="${PGPORT:-28818}" PGUSER="${PGUSER:-postgres}"
PG_BIN="${PG_BIN:-$HOME/.pgrx/18.1/pgrx-install/bin}"
ROUNDS="${ROUNDS:-5}"
ROWS="${ROWS:-20000}"
db=partition_capture
pin=()
[[ -n "${CPUS:-}" ]] && pin=(taskset -c "$CPUS")
psql() { "${pin[@]}" "$PG_BIN/psql" -X -q -v ON_ERROR_STOP=1 "$@"; }
"$PG_BIN/dropdb" --if-exists "$db"
"$PG_BIN/createdb" "$db"
psql -d "$db" -f "$here/setup.sql" >/dev/null

times() {
  local kind=$1 table=$2 key=$3
  psql -d "$db" -At <<SQL
\\timing off
SELECT clock_timestamp() AS t0 \\gset
INSERT INTO $table ($key, fk_item, v) SELECT g, 1 + g % 1000, g FROM generate_series(1, $ROWS) g;
SELECT extract(epoch FROM clock_timestamp() - :'t0') * 1000 AS ins \\gset
SELECT clock_timestamp() AS t0 \\gset
UPDATE $table SET v = v + 1;
SELECT extract(epoch FROM clock_timestamp() - :'t0') * 1000 AS upd \\gset
DELETE FROM $table;
SELECT '$kind', round(:ins::numeric, 1), round(:upd::numeric, 1);
SQL
}

out="$(mktemp)"
for r in $(seq 1 "$ROUNDS"); do
  if (( r % 2 )); then
    times part tb_ev_part pk_ev_part >>"$out"; times plain tb_ev_plain pk_ev_plain >>"$out"
  else
    times plain tb_ev_plain pk_ev_plain >>"$out"; times part tb_ev_part pk_ev_part >>"$out"
  fi
done
python3 -I - "$out" "$ROWS" <<'PY'
import statistics, sys
rows = {}
for line in open(sys.argv[1]):
    kind, ins, upd = line.strip().split('|')
    rows.setdefault(kind, []).append((float(ins), float(upd)))
med = {k: (statistics.median(a for a, _ in v), statistics.median(b for _, b in v)) for k, v in rows.items()}
n = int(sys.argv[2])
for k in ('plain', 'part'):
    print(f"{k:6} INSERT {n} rows: {med[k][0]:8.1f} ms   UPDATE: {med[k][1]:8.1f} ms")
print(f"ratio  INSERT x{med['part'][0] / med['plain'][0]:.2f}   UPDATE x{med['part'][1] / med['plain'][1]:.2f}")
PY
rm -f "$out"
"$PG_BIN/dropdb" --if-exists "$db"
