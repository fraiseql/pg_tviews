#!/usr/bin/env bash
# scripts/check-tier-update.sh and scripts/check-tier-writes-name-parent.sh flag
# every statement of tier-writes/flagged.rs, nothing in tier-writes/allowed.rs,
# and pass on src.
set -u
cd "$(dirname "$0")/../.." || exit
fixtures=test/scripts/tier-writes
rc=0
updates=$(scripts/check-tier-update.sh "$fixtures/flagged.rs" "$fixtures/allowed.rs" 2>&1)
writes=$(scripts/check-tier-writes-name-parent.sh "$fixtures/flagged.rs" "$fixtures/allowed.rs" 2>&1)
[[ $(grep -c 'flagged.rs:.*sets the tier column' <<<"$updates") == 2 ]] \
  || { echo "check-tier-update missed an UPDATE:"; echo "$updates"; rc=1; }
[[ $(grep -c 'flagged.rs:.*names a tier partition' <<<"$writes") == 3 ]] \
  || { echo "check-tier-writes-name-parent missed a write:"; echo "$writes"; rc=1; }
grep -q 'allowed.rs' <<<"$updates$writes" && { echo "flagged in allowed.rs:"; grep 'allowed.rs' <<<"$updates$writes"; rc=1; }
scripts/check-tier-update.sh >/dev/null 2>&1 || { echo "check-tier-update fails on src"; rc=1; }
scripts/check-tier-writes-name-parent.sh >/dev/null 2>&1 || { echo "check-tier-writes-name-parent fails on src"; rc=1; }
[[ $rc == 0 ]] && echo "the tier write checks flag every form and nothing else"
exit $rc
