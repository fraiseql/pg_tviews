#!/usr/bin/env bash
# Every isolation spec runs: each test/isolation/specs/*.spec has a `test:`
# line in isolation_schedule and an expected/*.out, and every scheduled name
# and every expected output has its spec. An unscheduled spec never runs, in
# CI or locally.
#
# Usage: scripts/check-isolation-schedule.sh   (ISOLATION_DIR overrides the suite)
set -euo pipefail

dir=${ISOLATION_DIR:-test/isolation}
status=0

specs=$(find "$dir/specs" -maxdepth 1 -name '*.spec' -printf '%f\n' | sed 's/\.spec$//' | sort)
scheduled=$(sed -n 's/^test:[[:space:]]*//p' "$dir/isolation_schedule" | tr ' ' '\n' | sed '/^$/d' | sort)
expected=$(find "$dir/expected" -maxdepth 1 -name '*.out' -printf '%f\n' | sed 's/\.out$//' | sort)

dups=$(uniq -d <<<"$scheduled")
[[ -n $dups ]] && { echo "scheduled twice: $dups"; status=1; }

report() { # $1 = message, stdin = names
  local name
  while IFS= read -r name; do
    [[ -z $name ]] && continue
    echo "$name: $1"
    status=1
  done
}

report "spec not in isolation_schedule" < <(comm -23 <(echo "$specs") <(sort -u <<<"$scheduled"))
report "scheduled, but no specs/<name>.spec" < <(comm -13 <(echo "$specs") <(sort -u <<<"$scheduled"))
report "spec has no expected/<name>.out" < <(comm -23 <(echo "$specs") <(echo "$expected"))
report "expected output with no spec" < <(comm -13 <(echo "$specs") <(echo "$expected"))

[[ $status == 0 ]] && echo "isolation schedule: $(wc -l <<<"$specs") specs, all scheduled, all with expected output"
exit $status
