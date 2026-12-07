#!/usr/bin/env bash
# The differences between the PostgreSQL majors pg_tviews builds for live in
# src/pg_compat.rs: no other file of the crate tests the major (a `pg18`/`pg19`
# feature, in an attribute or `cfg!`). Comments do not count.
#
# Prints the offending lines; exits 1 on any. SRC overrides the source directory
# (the self-test, test/scripts/check-pg-cfg-test.sh).
set -u
cd "$(dirname "$0")/.." || exit
SRC=${SRC:-src}
bad=$(grep -rnE --include='*.rs' 'feature[[:space:]]*=[[:space:]]*"pg[0-9]+"' "$SRC" \
  | grep -v "^$SRC/pg_compat.rs:" \
  | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//')
if [[ -n "$bad" ]]; then
  echo "a test of the PostgreSQL major outside $SRC/pg_compat.rs (put the difference there):"
  echo "$bad"
  exit 1
fi
echo "the PostgreSQL major is tested only in $SRC/pg_compat.rs"
