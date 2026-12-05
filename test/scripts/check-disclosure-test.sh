#!/usr/bin/env bash
# scripts/check-disclosure.sh with each kind of patterns file: the directive
# `none` (no private finding open) passes and says so; an empty file, one with
# comments only, a truncated rule, and `none` beside a rule fail with exit 2; a
# rule matching the tree fails with exit 1.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0
run() { DISCLOSURE_PATTERNS="$scratch/p" scripts/check-disclosure.sh HEAD HEAD >"$scratch/out" 2>&1; }
expect() { # <label> <want rc> <file content>
  printf '%s' "$3" >"$scratch/p"
  run; local got=$?
  [[ $got == "$2" ]] || { echo "$1: exit $got, want $2"; cat "$scratch/out"; rc=1; }
}
expect "none" 0 $'# header\nnone\n'
grep -q 'no private finding' "$scratch/out" || { echo "none: does not say so"; rc=1; }
expect "empty" 2 ''
expect "comments only" 2 $'# header\n'
expect "truncated rule" 2 $'# header\nE1-XX'
expect "none beside a rule" 2 $'none\nE1-XX\tno-such-text-anywhere-zq\n'
expect "a matching rule" 1 $'E1-XX\tcheck-disclosure\n'
[[ $rc == 0 ]] && echo "check-disclosure accepts none, refuses empty, truncated and mixed files"
exit $rc
