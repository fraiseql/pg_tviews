#!/usr/bin/env bash
# No statement pg_tviews issues changes a tiered TVIEW row's tier in an UPDATE
# (ADR 0318, T1): a row changes tier by DELETE + INSERT, under its row and key
# locks, so a concurrent writer meets the missing-key re-read, never a row that
# moved under its lock. Every Rust string literal holding an UPDATE is read up to
# its end; one naming the tier column (`tviews_tier`, `{tier}`, `TIER_COLUMN`)
# after its SET fails the check. Test builds also run a trigger refusing the
# change at runtime, for column lists this check cannot see.
#
# Usage: scripts/check-tier-update.sh [file ...]   (default: every src/**/*.rs)
set -u
cd "$(dirname "$0")/.."
if [[ $# -gt 0 ]]; then files=("$@"); else mapfile -t files < <(find src -name '*.rs'); fi
found=$(python3 -I - "${files[@]}" <<'PY'
import re, sys
literal = re.compile(r'r#*"(?:.|\n)*?"#*|"(?:\\.|[^"\\])*"')
tier = re.compile(r'tviews_tier|\{tier\}|TIER_COLUMN|tier_column')
for path in sys.argv[1:]:
    text = open(path, encoding="utf-8").read()
    for m in literal.finditer(text):
        sql = m.group(0)
        for u in re.finditer(r'\bUPDATE\b', sql):
            rest = sql[u.end():]
            s = re.search(r'\bSET\b', rest)
            if not s:
                continue
            assigned = re.split(r'\b(?:WHERE|FROM|RETURNING)\b', rest[s.end():], maxsplit=1)[0]
            if tier.search(assigned):
                line = text.count("\n", 0, m.start() + u.start()) + 1
                print(f"{path}:{line}: an UPDATE sets the tier column")
PY
)
if [[ -n "$found" ]]; then
  echo "statements changing tviews_tier in an UPDATE (move rows by DELETE + INSERT):"
  printf '%s\n' "$found"
  exit 1
fi
echo "no UPDATE changes a row's tier"
