#!/usr/bin/env bash
# scripts/check-level-arith.sh flags every function of level-arith/flagged.rs,
# and nothing in level-arith/allowed.rs; it passes on src/lineage/walk.
set -u
cd "$(dirname "$0")/../.." || exit
fixtures=test/scripts/level-arith
out=$(LEVEL_ARITH_ROOT="$fixtures" scripts/check-level-arith.sh 2>&1)
rc=0
for fn in a b c d; do
  grep -q "flagged.rs.*fn $fn\b" <<<"$out" || { echo "not flagged: fn $fn"; rc=1; }
done
grep -q "allowed.rs" <<<"$out" && { echo "flagged in allowed.rs:"; grep "allowed.rs" <<<"$out"; rc=1; }
scripts/check-level-arith.sh >/dev/null 2>&1 || { echo "fails on src/lineage/walk:"; scripts/check-level-arith.sh; rc=1; }
[[ $rc == 0 ]] && echo "check-level-arith flags every form and nothing else"
exit $rc
