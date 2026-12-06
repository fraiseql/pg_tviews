#!/usr/bin/env bash
# The lineage walker resolves levels in one place. A CTE body is walked on top
# of the level that references it, but its outer references count from the
# level that defines it, so `varlevelsup` / `ctelevelsup` arithmetic on the
# plain level stack resolves the wrong level. Every step up goes through
# `Walker::level_of` / `Walker::level_up` (src/lineage/walk/level.rs).
#
# Flags, in `impl Walker` blocks outside those functions, any arithmetic on
# `self.levels.len()` other than the innermost level's index (`checked_sub(1)`,
# `- 1`), and any `levelsup` used next to `self.levels`. Each finding names the
# function. The other walkers (`dialect.rs`, `wholerow.rs`, `order.rs`) keep
# their own lexical stacks, entered through `query_tree_walker` or truncated at
# the defining level, and are not checked here.
#
# Usage: scripts/check-level-arith.sh   (LEVEL_ARITH_ROOT overrides the directory)
set -euo pipefail

dir=${LEVEL_ARITH_ROOT:-src/lineage/walk}
status=0

for f in "$dir"/*.rs; do
  # Join method-chain continuation lines (`self\n.levels\n.len()`) to the line
  # they continue, keeping the first line's number.
  report=$(awk -v file="$f" '
    function flush() {
      if (buf == "") return
      s = buf
      gsub(/[ \t]+/, " ", s)
      allowed = (!walker || fn == "level_of" || fn == "level_up")
      bad = 0
      if (!allowed && s ~ /self ?\.levels ?\.len\(\)/) {
        t = s
        gsub(/self ?\.levels ?\.len\(\) ?\.checked_sub\(1\)/, "", t)
        gsub(/self ?\.levels ?\.len\(\) ?- ?1([^0-9 ]|$| [^-+0-9])/, "", t)
        gsub(/self ?\.levels ?\.len\(\) ?>=? ?[A-Z_]+/, "", t)
        if (t ~ /self ?\.levels ?\.len\(\)/) bad = 1
      }
      if (!allowed && s ~ /levelsup/ && s ~ /self ?\.levels([^_a-z]|$)/) bad = 1
      if (bad) printf "%s:%d: in fn %s: level arithmetic outside Walker::level_of: %s\n", file, start, fn, s
      buf = ""
    }
    /^[ \t]*\/\// { next }
    /^impl/ { flush(); walker = ($0 ~ /Walker/) }
    /^(pub(\([a-z]+\))? )?(unsafe )?fn / { flush(); walker = 0 }
    {
      if (match($0, /fn [a-z_0-9]+/)) { flush(); fn = substr($0, RSTART + 3, RLENGTH - 3) }
      if ($0 ~ /^[ \t]*\./ && buf != "") { buf = buf $0; next }
      flush(); buf = $0; start = NR
    }
    END { flush() }
  ' "$f")
  if [[ -n $report ]]; then
    echo "$report"
    status=1
  fi
done
exit $status
