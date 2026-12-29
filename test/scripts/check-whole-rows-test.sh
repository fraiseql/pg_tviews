#!/usr/bin/env bash
# scripts/check-whole-rows.sh flags every string literal of whole-rows/flagged.rs,
# and nothing in whole-rows/allowed.rs.
set -u
cd "$(dirname "$0")/../.."
fixtures=test/scripts/whole-rows
out=$(WHOLE_ROWS_ROOT="$fixtures" scripts/check-whole-rows.sh 2>&1)
rc=0
# The lines on which a string literal starts.
while IFS= read -r line; do
  grep -q "^$fixtures/flagged.rs:$line:" <<<"$out" || { echo "not flagged: flagged.rs:$line: $(sed -n "${line}p" $fixtures/flagged.rs)"; rc=1; }
done < <(grep -nE '^[[:space:]]+let _ = ' "$fixtures/flagged.rs" | cut -d: -f1)
if grep -q "^$fixtures/allowed.rs:" <<<"$out"; then
  echo "flagged in allowed.rs:"; grep "^$fixtures/allowed.rs:" <<<"$out"; rc=1
fi
[[ $rc == 0 ]] && echo "check-whole-rows flags every form and nothing else"
exit $rc
