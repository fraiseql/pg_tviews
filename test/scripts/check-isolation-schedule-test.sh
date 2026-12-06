#!/usr/bin/env bash
# scripts/check-isolation-schedule.sh passes on the real suite and fails on a
# copy with a spec left out of the schedule, a scheduled spec with no file,
# and a spec with no expected output.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0

scripts/check-isolation-schedule.sh >/dev/null 2>&1 || { echo "fails on the real suite"; rc=1; }

copy() { rm -rf "$scratch/iso"; cp -r test/isolation "$scratch/iso"; }
first=$(sed -n 's/^test: //p' test/isolation/isolation_schedule | head -1)

copy; sed -i "/^test: $first\$/d" "$scratch/iso/isolation_schedule"
ISOLATION_DIR="$scratch/iso" scripts/check-isolation-schedule.sh >/dev/null 2>&1 \
  && { echo "passes with $first left out of the schedule"; rc=1; }

copy; echo "test: no-such-spec" >>"$scratch/iso/isolation_schedule"
ISOLATION_DIR="$scratch/iso" scripts/check-isolation-schedule.sh >/dev/null 2>&1 \
  && { echo "passes with a scheduled spec that has no file"; rc=1; }

copy; rm "$scratch/iso/expected/$first.out"
ISOLATION_DIR="$scratch/iso" scripts/check-isolation-schedule.sh >/dev/null 2>&1 \
  && { echo "passes with $first missing its expected output"; rc=1; }

copy; cp "$scratch/iso/expected/$first.out" "$scratch/iso/expected/orphan.out"
ISOLATION_DIR="$scratch/iso" scripts/check-isolation-schedule.sh >/dev/null 2>&1 \
  && { echo "passes with an expected output that has no spec"; rc=1; }

[[ $rc == 0 ]] && echo "check-isolation-schedule flags every defect and passes the suite"
exit $rc
