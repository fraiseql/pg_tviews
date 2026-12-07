#!/usr/bin/env bash
# Run the ```sql blocks of documentation pages as written, in order, in a fresh
# database with nothing preset (no extension, default search_path): a page whose
# SQL fails when followed fails here.
#
# Usage:
#   PGHOST=localhost PGPORT=28818 PGUSER=postgres test/docs/run_doc_sql.sh docs/getting-started/quickstart.md
#   test/docs/run_doc_sql.sh --extract page.md     # print the SQL a page runs
#
# A block counts wherever its fence is, at the start of a line or indented in a
# list: the fence's indentation is stripped from the block's lines. A block
# tagged ```sql fragment is an illustration (a placeholder, `…`): shown as SQL,
# not run.
#
# A page that works on an installed setup (a runbook, a recovery procedure)
# says so with a line <!-- doc-sql: fixture -->: test/docs/fixture.sql (the
# extensions, a small tb_/tv_ pair) runs before its blocks.
#
# Honors PGHOST/PGPORT/PGUSER (defaults: localhost / 28818 / postgres). Needs a
# server that preloads pg_tviews, as the pages tell the reader to set up.

set -u
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# The SQL page $1 runs, on stdout.
blocks() {
  if grep -q '^<!-- doc-sql: fixture -->$' "$1"; then
    cat "$here/fixture.sql"
    echo
  fi
  # A fence opens a block when its info string is exactly `sql`; any fence
  # closes it. `ind` is the opening fence's indentation, stripped from each line
  # of the block that has it.
  awk '
    !on && /^[ \t]*```sql[ \t]*$/ { on = 1; ind = index($0, "```") - 1; next }
    on && /^[ \t]*```/ { print ""; on = 0; next }
    on {
      if (ind > 0 && substr($0, 1, ind) ~ /^[ \t]*$/) print substr($0, ind + 1)
      else print
    }
  ' "$1"
}

if [[ "${1:-}" == --extract ]]; then
  shift
  for page in "$@"; do blocks "$page"; done
  exit 0
fi

PGHOST="${PGHOST:-localhost}"
PGPORT="${PGPORT:-28818}"
PGUSER="${PGUSER:-postgres}"
export PGHOST PGPORT PGUSER

[[ $# -gt 0 ]] || { echo "usage: $0 [--extract] page.md ..."; exit 2; }
db="pg_tviews_docs_$$"
sql="$(mktemp)"
out="$(mktemp)"
# The pages' files (\copy … TO, \o) land here, not in the caller's directory.
work="$(mktemp -d)"
trap 'rm -f "$sql" "$out"; rm -rf "$work"; psql -d postgres -qc "DROP DATABASE IF EXISTS $db" >/dev/null 2>&1' EXIT

# The server's roles, sorted.
roles() { psql -d postgres -Atc "SELECT rolname FROM pg_catalog.pg_roles ORDER BY 1" | LC_ALL=C sort; }

fail=0
for page in "$@"; do
  blocks "$page" >"$sql"
  psql -d postgres -qc "DROP DATABASE IF EXISTS $db" >/dev/null 2>&1
  psql -d postgres -qc "CREATE DATABASE $db" >/dev/null || { echo "ERROR: cannot create $db"; exit 2; }
  roles_before="$(roles)"
  if (cd "$work" && psql -X -d "$db" -q -v ON_ERROR_STOP=1 -f "$sql") >"$out" 2>&1; then
    echo "PASS  $page"
  else
    echo "FAIL  $page -> $(grep -E '(ERROR|FATAL):|error:' "$out" | head -1)"
    fail=1
  fi
  # Roles are the server's: drop those the page made, passed or failed, so the
  # next run of it starts as clean as this one. Only roles its SQL names: another
  # client of the server may create roles meanwhile.
  for role in $(comm -13 <(echo "$roles_before") <(roles)); do
    grep -qw -- "$role" "$sql" || continue
    psql -d "$db" -qc "DROP OWNED BY \"$role\" CASCADE" >/dev/null 2>&1
    psql -d postgres -qc "DROP ROLE \"$role\"" >/dev/null 2>&1 \
      || echo "WARNING: $page left role $role (it owns objects in another database)"
  done
done
exit "$fail"
