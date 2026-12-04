#!/usr/bin/env bash
# Every write pg_tviews makes to a tiered TVIEW's content names the TVIEW's
# table, the partitioned parent (ADR 0318): a TVIEW reading it has its triggers
# there, and a statement naming a partition fires none of them. Only the move of
# settled rows (`move_settled`, src/refresh/tiers.rs), which changes no content,
# names the partitions. A Rust string literal writing (INSERT INTO, DELETE FROM,
# UPDATE, MERGE INTO, TRUNCATE) a relation spelled `{hot}`, `{cold}`, `__hot` or
# `__cold` fails the check outside that function. Test builds also run a
# statement trigger on each partition refusing any other write at runtime.
#
# Usage: scripts/check-tier-writes-name-parent.sh [file ...]   (default: src/**/*.rs)
set -u
cd "$(dirname "$0")/.."
if [[ $# -gt 0 ]]; then files=("$@"); else mapfile -t files < <(find src -name '*.rs'); fi
found=$(python3 -I - "${files[@]}" <<'PY'
import re, sys
literal = re.compile(r'r#*"(?:.|\n)*?"#*|"(?:\\.|[^"\\])*"')
write = re.compile(r'\b(?:INSERT\s+INTO|DELETE\s+FROM|UPDATE|MERGE\s+INTO|TRUNCATE(?:\s+TABLE)?)\s+(?:ONLY\s+)?(\S+)')
partition = re.compile(r'\{(?:hot|cold)\}|__hot|__cold')
for path in sys.argv[1:]:
    text = open(path, encoding="utf-8").read()
    allowed = []
    if path.endswith("src/refresh/tiers.rs"):
        start = text.find("pub fn move_settled(")
        if start >= 0:
            end = text.find("\n}\n", start)
            allowed.append((start, end if end >= 0 else len(text)))
    for m in literal.finditer(text):
        if any(a <= m.start() < b for a, b in allowed):
            continue
        for w in write.finditer(m.group(0)):
            if partition.search(w.group(1)):
                line = text.count("\n", 0, m.start() + w.start()) + 1
                print(f"{path}:{line}: a write names a tier partition: {w.group(0).strip()}")
PY
)
if [[ -n "$found" ]]; then
  echo "writes naming a tier partition (name the TVIEW's table; only the move names partitions):"
  printf '%s\n' "$found"
  exit 1
fi
echo "every write to a tiered TVIEW names its table"
