#!/usr/bin/env bash
# scripts/check-pg-cfg.sh passes on the crate, fails on a copy with a test of the
# PostgreSQL major outside src/pg_compat.rs (as an attribute, as cfg!, across
# lines), and passes that copy once the test moves into pg_compat.rs.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0

scripts/check-pg-cfg.sh >/dev/null 2>&1 || { echo "fails on the crate"; rc=1; }

sites=(
  '#[cfg(feature = "pg19")]'
  '#[cfg(not(feature="pg18"))]'
  'if cfg!(feature = "pg19") {}'
  '#[cfg(any(@@feature = "pg19", test))]'
)
for site in "${sites[@]}"; do
  rm -rf "$scratch/src"; cp -r src "$scratch/src"
  printf '%s\n' "${site//@@/$'\n'}" >>"$scratch/src/trigger.rs"
  if SRC="$scratch/src" scripts/check-pg-cfg.sh >/dev/null 2>&1; then
    echo "misses in trigger.rs: $site"; rc=1
  fi
  rm -rf "$scratch/src"; cp -r src "$scratch/src"
  printf '%s\n' "${site//@@/$'\n'}" >>"$scratch/src/pg_compat.rs"
  if ! SRC="$scratch/src" scripts/check-pg-cfg.sh >/dev/null 2>&1; then
    echo "flags pg_compat.rs: $site"; rc=1
  fi
done
[[ $rc -eq 0 ]] && echo "check-pg-cfg.sh flags every test of the major outside pg_compat.rs"
exit "$rc"
