#!/usr/bin/env bash
# The two independent checks of the read sets, each shown to catch a wrong one.
# On the generator's kinds reading tables whole, by system columns, and through
# subqueries and CTEs some outputs of which nothing reads, weighted
# (GEN_FEATURES=wholerow,syscol,unused):
#
#   - as built, every case passes;
#   - with mutant W01 (the derivation reads a table read whole column by
#     column), the planner check at creation (src/lineage/plan_reads.rs, a
#     test-hooks build) refuses it;
#   - with mutant W02 (the same, the planner check skipped), the generator's
#     perturbation (gen_perturb in gen/lib.sql) catches it.
#   - with mutant W03 (a read set holding every column of its table, read or
#     not), the planner check's other direction refuses it: the plan does not
#     read them all.
#   - with mutant W04 (an output of a subquery or CTE that keeps rows by a
#     DISTINCT or GROUP BY counts as unread, #344), the planner check refuses
#     it: the plan reads the column the read set left out.
#
# Needs a build with the test-hooks and test-mutants features.
#
# Usage:
#   PGHOST=localhost PGPORT=28818 PGUSER=postgres ./test/sql/differential/readset-checks.sh [SHAPES] [SEEDS]

set -u
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
shapes="${1:-20}"
seeds="${2:-1 2 3}"
export GEN_FEATURES=wholerow,syscol,unused
fail=0
run() {
  local log
  log="$(mktemp)"
  GEN_PGOPTIONS="${1:+-c pg_tviews.test_mutant=$1}" "$here/gen/run.sh" "${2:-$shapes}" "$seeds" >"$log" 2>&1
  local status=$?
  cat "$log"
  rm -f "$log"
  return $status
}

if out="$(run "")"; then
  echo "PASS  as built: every case passes"
else
  echo "FAIL  as built:"; grep -E '^(FAIL|ERROR)|PERTURBED|read sets' <<<"$out" | head -5; fail=1
fi
out="$(run W01)"
if grep -q "Check the read sets of tv_" <<<"$out"; then
  echo "PASS  W01: the planner check refused a column-by-column read set of a table read whole"
else
  echo "FAIL  W01: the planner check did not refuse"; fail=1
fi
out="$(run W02)"
if grep -q "PERTURBED" <<<"$out"; then
  echo "PASS  W02: the perturbation caught it"
else
  echo "FAIL  W02: the perturbation did not catch it"; fail=1
fi
out="$(run W03)"
if grep -q "that the plan does not read" <<<"$out"; then
  echo "PASS  W03: the planner check refused a read set with columns the plan does not read"
else
  echo "FAIL  W03: the planner check did not refuse"; fail=1
fi
# W04 needs a subquery keeping rows by DISTINCT or GROUP BY: the kind `unused`
# alone, half the draws, and at least 20 shapes draw some.
out="$(GEN_FEATURES=unused run W04 $(( shapes < 20 ? 20 : shapes )))"
if grep -q "Check the read sets of tv_" <<<"$out"; then
  echo "PASS  W04: the planner check refused a read set without an output that keeps rows"
else
  echo "FAIL  W04: the planner check did not refuse"; fail=1
fi
exit $fail
