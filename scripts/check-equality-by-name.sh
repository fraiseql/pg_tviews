#!/usr/bin/env bash
# Equality in the lineage walker is decided by operator family, not by name: a
# user operator named `=` may mean anything (#330). Every test goes through
# `is_equality` (src/lineage/walk/nodes.rs); this flags any comparison of an
# operator's name with "=" under src/lineage/, outside comments.
#
# Usage: scripts/check-equality-by-name.sh   (EQUALITY_ROOT overrides the directory)
set -euo pipefail

dir=${EQUALITY_ROOT:-src/lineage}
hits=$(grep -rnE --include='*.rs' '(==|!=) *"="|"=" *(==|!=)|get_opname\([^)]*\)\)? *(==|!=)' "$dir" \
  | grep -vE '^[^:]+:[0-9]+: *//' || true)
if [[ -n $hits ]]; then
  echo "$hits"
  echo "check-equality-by-name: decide equality with is_equality(opno), not by the operator's name"
  exit 1
fi
echo "equality is decided by operator family, never by an operator's name"
