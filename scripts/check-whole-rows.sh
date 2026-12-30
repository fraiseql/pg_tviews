#!/usr/bin/env bash
# No SQL in src/, nor the suites' freshness oracle, reads a whole row by a bare
# alias. In `to_jsonb(t)`, `t IS NULL` or `a *= b`, PostgreSQL takes `t` for a
# column first, and the tables read here have columns of any name: one called `t`
# would be read instead of the row. `t.*` is always the row.
#
# In each string literal, the aliases a FROM, JOIN, UPDATE, INSERT or MERGE gives
# a relation or a subquery without naming its columns must be followed by a `.`
# wherever a value may stand. A function's alias is its column (`unnest(…) k`) and
# is left alone. A name is only looked for in the literal that declares it: SQL
# composed of several is covered where the pieces name their own relations.
#
# test/scripts/check-whole-rows-test.sh runs it on a fixture of every form it must
# flag.
#
# Usage: scripts/check-whole-rows.sh   (WHOLE_ROWS_ROOT overrides the paths)
set -euo pipefail
cd "$(dirname "$0")/.."

ROOTS="${WHOLE_ROWS_ROOT:-src test/sql/lib/assert_fresh.sql test/sql/differential/gen/lib.sql}" python3 - <<'EOF'
import os
import re
import sys
from pathlib import Path

sys.path.insert(0, "scripts/lib")
from rust_literals import literals

# What follows an item of FROM without an alias.
KEYWORDS = """as on where join left right full inner cross natural using group order limit
offset fetch union except intersect having window for set values select returning default
when then else end and or not is in with lateral tablesample from by do overriding""".split()
NO_KEYWORD = r"(?!(?:" + "|".join(KEYWORDS) + r")\b)"
ALIAS = rf"(?:AS\s+)?{NO_KEYWORD}([a-z_][a-z0-9_]*)\b(?!\s*[(.])"
NAME = r'(?:"[^"]+"|%\d*\$?[Is]|[\w{}$:]+)'
RELATION = rf"(?:ONLY\s+)?{NO_KEYWORD}{NAME}(?:\s*\.\s*{NAME})*"
# `FROM t a`, `JOIN s.t a`, `UPDATE {tv} a`, and `, t a` within a FROM list.
NAMED = re.compile(rf"\b(?:FROM|JOIN|UPDATE|INTO|USING)\s+{RELATION}\s+{ALIAS}", re.I)
# `(SELECT …) a`, and a function's `f(…) a`, which names its column too.
CLOSED = re.compile(rf"\)\s*{ALIAS}", re.I)
SQL = re.compile(r"\b(?:SELECT|FROM|JOIN|UPDATE|INSERT|DELETE|MERGE)\b")


def subquery_ends_at(sql: str, close: int) -> bool:
    """Whether the parenthesis closing at `close` holds a query in FROM."""
    depth = 0
    for i in range(close, -1, -1):
        depth += (sql[i] == ")") - (sql[i] == "(")
        if depth == 0:
            inside = re.match(r"\(\s*(?:SELECT|VALUES|WITH|\{)", sql[i:], re.I)
            before = re.search(r"(?:\b(?:FROM|JOIN|LATERAL|USING)|,)\s*$", sql[:i], re.I)
            return bool(inside and before)
    return False


def whole_rows(sql: str) -> list[str]:
    """The aliases `sql` reads as a value."""
    # Text values are no SQL; a quoted name is no alias read.
    sql = re.sub(r"'(?:[^']|'')*'", lambda m: " " * len(m.group(0)), sql)
    declared = {m.span(1): m.group(1) for m in NAMED.finditer(sql)}
    functions = set()
    for m in CLOSED.finditer(sql):
        if subquery_ends_at(sql, m.start()):
            declared[m.span(1)] = m.group(1)
        else:
            functions.add(m.span(1))
    found = []
    for alias in sorted(set(declared.values())):
        bare = re.compile(rf'(?<![\w."$:{{%]){alias}(?![\w"}}]|\s*[.(])')
        for m in bare.finditer(sql):
            named = re.search(r"\b(?:AS|OF|SET|TABLE)\s+$", sql[: m.start()], re.I)
            if m.span() not in declared.keys() | functions and not named:
                found.append(alias)
                break
    return found


def pieces(path: Path) -> list[tuple[int, str]]:
    text = path.read_text()
    if path.suffix == ".rs":
        return [(line, sql) for line, sql, _, _ in literals(text)]
    # SQL files: statement by statement, the oracle's format strings unquoted.
    text = re.sub(r"--[^\n]*", "", text)
    text = re.sub(r"'\s*\n\s*'", lambda m: " " + "\n" * m.group(0).count("\n"), text)
    out, line = [], 1
    for statement in text.split(";"):
        body = [m.group(1) for m in re.finditer(r"'((?:[^']|'')*)'", statement)]
        out += [(line, s) for s in [statement, *body]]
        line += statement.count("\n")
    return out


bad = []
for root in os.environ["ROOTS"].split():
    base = Path(root)
    for path in sorted(base.rglob("*.rs")) if base.is_dir() else [base]:
        if "tests" in path.parts:
            continue
        for line, sql in pieces(path):
            if SQL.search(sql):
                bad += [f"{path}:{line}: {alias} read whole: write {alias}.*"
                        for alias in whole_rows(sql)]
if bad:
    print("\n".join(bad))
    print("check-whole-rows: a column of that name would be read instead of the row")
    sys.exit(1)
EOF
