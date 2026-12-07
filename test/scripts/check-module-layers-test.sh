#!/usr/bin/env bash
# scripts/check-module-layers.sh passes on the crate and fails on a copy of it
# with a lower module naming one above it, with a module src/lib.rs declares
# but the list does not, and with an allowed upward edge removed from the code.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0
check() { SRC="$scratch/src" scripts/check-module-layers.sh >/dev/null 2>&1; }
copy() { rm -rf "$scratch/src"; cp -r src "$scratch/src"; }

scripts/check-module-layers.sh >/dev/null 2>&1 || { echo "fails on the crate"; rc=1; }

copy; sed -i '1i use crate::hooks;' "$scratch/src/utils/mod.rs"
check && { echo "passes with utils naming hooks"; rc=1; }

copy; sed -i 's/^mod visibility;$/mod visibility;\nmod unlisted;/' "$scratch/src/lib.rs"
check && { echo "passes with a module missing from the list"; rc=1; }

copy; grep -rl 'crate::invalid' "$scratch/src/refresh" | xargs sed -i 's/crate::invalid/crate::utils/g'
check && { echo "passes with an allowance whose edge is gone"; rc=1; }

[[ $rc == 0 ]] && echo "check-module-layers flags every defect and passes the crate"
exit $rc
