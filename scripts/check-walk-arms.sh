#!/usr/bin/env bash
# A tag lint for the lineage walker: every place under src/lineage/walk/ that
# may stand in for something the walk did not recognise says, in a tag, what it
# does with it. It checks that the tags are there and well formed, by pattern,
# line by line; it cannot tell whether a tag is true, nor see a fallback spelled
# another way. What shows the walker right is the tests that fail when it is
# wrong (the REDs of each refusal and the generator), and, in test builds, the
# check of every read set against PostgreSQL's plan of the view, in both
# directions (src/lineage/plan_reads.rs).
#
# A site is a `_ =>`, `Some(_) =>` or `None =>` arm; a `let … else`; an
# `unwrap_or(…)`, `unwrap_or_default()`, `unwrap_or_else(…)`, `or_else(…)`,
# `map_or(…)`, `map_or_else(…)` or `filter_map(…)`; an `.ok()?`; and a `?` in a
# function returning `Option` (an absence passed up as None). Each carries one
# tag, on its own line or in the comment block right above it (for a
# `let … else`, on the first line inside the `else`):
#
#   // walk: R              it refuses the definition
#   // walk: U              it makes what it reads unknown (opaque, a hole, a
#                           recompute): no column skip and no patch rests on it
#   // walk: leaf(<id>)     a node with nothing of its own to record, whose
#                           Vars the generic walk still visits; <id> is listed
#                           under [leaf.<id>] in docs/reference/dialect.toml
#   // walk: n/a(<reason>)  not query content (a catalog lookup, a malformed
#                           tree PostgreSQL never builds, the walker's own
#                           recursion)
#
# Usage: scripts/check-walk-arms.sh [dir]   (default src/lineage/walk)
set -euo pipefail

dir=${1:-src/lineage/walk}
toml=docs/reference/dialect.toml
status=0

listed=""
[[ -f "$toml" ]] && listed=$(sed -n 's/^\[leaf\.\([a-z0-9-]*\)\]$/\1/p' "$toml" | sort -u)

for f in "$dir"/*.rs; do
  report=$(awk -v file="$f" -v listed="$listed" '
    BEGIN { n = split(listed, ids, "\n"); for (i = 1; i <= n; i++) known[ids[i]] = 1 }
    {
      line[NR] = $0
      # Track the function each line is in: whether it returns Option.
      if ($0 ~ /^[ \t]*(pub(\([a-z]+\))?[ \t]+)?(const[ \t]+)?(unsafe[ \t]+)?(extern[ \t]+"C"[ \t]+)?fn[ \t]/) { sig = 1; inopt = 0 }
      if (sig && $0 ~ /->[ \t]*Option</) inopt = 1
      if (sig && $0 ~ /(\{|;)[ \t]*$/) { sig = 0; opt[NR] = 0; next }
      opt[NR] = sig ? 0 : inopt
    }
    END {
      for (i = 1; i <= NR; i++) {
        l = line[i]
        site = ""
        code = l; sub(/[ \t]*\/\/.*$/, "", code)
        if (l ~ /^[ \t]*(_|Some\(_\)|None)([ \t]+if[ \t].*)?[ \t]*=>/) site = "arm"
        else if (l !~ /^[ \t]*\/\// && l !~ /^[ \t]*\}[ \t]*else/ && (l ~ /else[ \t]*\{[ \t]*$/ || (l ~ /^[ \t]*let[ \t].*[ \t]else[ \t]*\{/ && l !~ /=[ \t]*if[ \t]/))) site = "let-else"
        else if (l ~ /^[ \t]*\/\//) site = ""
        else if (code ~ /\.unwrap_or(_default|_else)?\(/) site = "unwrap"
        else if (code ~ /(\.or_else|\.map_or|\.map_or_else|filter_map)\(/) site = "combinator"
        else if (code ~ /\.ok\(\)\?/) site = "ok?"
        else if (opt[i] && code ~ /\?([;.), ]|$)/) site = "? in an Option fn"
        if (site == "") continue
        tag = ""
        if (match(l, /\/\/ walk: .*/)) tag = substr(l, RSTART)
        if (tag == "" && site == "let-else" && line[i + 1] ~ /^[ \t]*\/\/ walk: /) tag = line[i + 1]
        if (tag == "") {
          for (j = i - 1; j > 0 && line[j] ~ /^[ \t]*\/\//; j--)
            if (line[j] ~ /^[ \t]*\/\/ walk: /) { tag = line[j]; break }
        }
        sub(/^[ \t]*/, "", tag)
        if (tag == "") { printf "%s:%d: untagged %s\n", file, i, site; continue }
        if (tag ~ /^\/\/ walk: (R|U)([ \t]|$)/ || tag ~ /^\/\/ walk: n\/a\(./) continue
        if (match(tag, /^\/\/ walk: leaf\([a-z0-9-]+\)/)) {
          id = substr(tag, 15, RLENGTH - 15)
          if (!(id in known)) printf "%s:%d: leaf(%s) is not listed in dialect.toml\n", file, i, id
          continue
        }
        printf "%s:%d: malformed tag: %s\n", file, i, tag
      }
    }' "$f")
  if [[ -n "$report" ]]; then
    echo "$report"
    status=1
  fi
done

# Every listed leaf is used somewhere.
for id in $listed; do
  if ! grep -rqF "// walk: leaf($id)" "$dir"; then
    echo "$toml: [leaf.$id] is tagged nowhere under $dir"
    status=1
  fi
done

if [[ $status -ne 0 ]]; then
  echo "check-walk-arms: tag each fallback (see the header of $0)" >&2
fi
exit $status
