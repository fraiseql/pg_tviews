#!/usr/bin/env bash
# What writes cost on a tiered TVIEW (ADR 0318) against the same writes on a plain
# one, each read by a customer TVIEW (setup.sql: 100,000 orders, 90 % closed, 1,000
# customers; one database per copy). Per round, on each copy in turn (the order
# alternating):
#   bulk:    one UPDATE of 10,000 orders' totals, hot and cold rows, no tier change;
#   reopen:  a burst of 1,000 one-row UPDATEs reopening closed orders (promotions on
#            the tiered copy), one transaction, then closed again (not timed) and, on
#            the tiered copy, moved back to the cold tier (not timed).
# Prints the median of each and the tiered/plain ratio.
#
# Usage: bench.sh   (ROUNDS, default 5; PG_BIN, PGHOST/PGPORT/PGUSER)
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PGHOST="${PGHOST:-localhost}" PGPORT="${PGPORT:-28818}" PGUSER="${PGUSER:-postgres}"
PG_BIN="${PG_BIN:-$HOME/.pgrx/18.1/pgrx-install/bin}"
ROUNDS="${ROUNDS:-5}"
psql() { "$PG_BIN/psql" -X -q -v ON_ERROR_STOP=1 "$@"; }
for s in ti pl; do
  "$PG_BIN/dropdb" --if-exists "tiers_write_$s"
  "$PG_BIN/createdb" "tiers_write_$s"
  psql -d "tiers_write_$s" -v tiered="$([[ $s == ti ]] && echo true || echo false)" \
    -f "$here/setup.sql" >/dev/null
done

times() {
  local s=$1 r=$2
  psql -d "tiers_write_$s" -At <<SQL
\\timing off
SELECT clock_timestamp() AS t0 \\gset
UPDATE tb_order SET total = total + 1 WHERE pk_order % 10 = $(( r % 10 ));
SELECT extract(epoch FROM clock_timestamp() - :'t0') * 1000 AS bulk \\gset
SELECT clock_timestamp() AS t0 \\gset
DO \$\$ BEGIN
  FOR k IN 1..1000 LOOP
    UPDATE tb_order SET status = 'open' WHERE pk_order = k * 97 % 100000 + 1 AND status = 'closed';
  END LOOP;
END \$\$;
SELECT extract(epoch FROM clock_timestamp() - :'t0') * 1000 AS reopen \\gset
UPDATE tb_order SET status = 'closed' WHERE pk_order IN (SELECT k * 97 % 100000 + 1 FROM generate_series(1, 1000) k)
    AND pk_order % 10 <> 0;
SELECT CASE WHEN '$s' = 'ti' THEN tviews.pg_tviews_move_settled('tv_order', 100000) END \\gset
SELECT '$s', round(:bulk::numeric, 1), round(:reopen::numeric, 1);
SQL
}

psql -d tiers_write_ti -c "SELECT tviews.pg_tviews_move_settled('tv_order', 100000)" >/dev/null
out="$(mktemp)"
for r in $(seq 1 "$ROUNDS"); do
  if (( r % 2 )); then times ti "$r" >>"$out"; times pl "$r" >>"$out"
  else times pl "$r" >>"$out"; times ti "$r" >>"$out"; fi
done
python3 -I - "$out" <<'PY'
import statistics, sys
rows = {}
for line in open(sys.argv[1]):
    kind, bulk, reopen = line.strip().split('|')
    rows.setdefault(kind, []).append((float(bulk), float(reopen)))
med = {k: (statistics.median(a for a, _ in v), statistics.median(b for _, b in v)) for k, v in rows.items()}
for k, name in (('pl', 'plain'), ('ti', 'tiered')):
    print(f"{name:6} bulk 10000 rows: {med[k][0]:8.1f} ms   reopen burst 1000: {med[k][1]:8.1f} ms")
print(f"ratio  bulk x{med['ti'][0] / med['pl'][0]:.2f}   reopen x{med['ti'][1] / med['pl'][1]:.2f}")
PY
rm -f "$out"
for s in ti pl; do "$PG_BIN/dropdb" --if-exists "tiers_write_$s"; done
