#!/usr/bin/env python3
"""Compare two install scripts of pg_tviews as sets of statements.

Usage: scripts/compare-install-sql.py OLD.sql NEW.sql

For a pgrx upgrade: generate the install script with the old and the new pgrx
(`cargo pgrx schema pg18 --no-default-features --features "pg18 test-hooks
test-mutants" -o FILE`, or the pg_tviews--<version>.sql `cargo pgrx install`
writes) and compare them. pgrx orders the objects itself, and that order may
change between versions: what must not change is the set of statements. Source
locations, Rust type comments, `requires` lists and whitespace are ignored. An
order that breaks CREATE EXTENSION means a missing `requires`, which the
regression suite shows (every test creates the extension).

Exits 1 when a statement is in one script only, printing it.
"""

import re
import sys

BLOCK = r"/\* <begin connected objects> \*/|/\* </end connected objects> \*/"


def statements(path):
    out = []
    with open(path, encoding="utf-8") as f:
        text = f.read()
    for block in re.split(BLOCK, text):
        block = re.sub(r"--[ \t]*requires:[ \t]*\n(--[ \t]*[A-Za-z_:]+[ \t]*\n)*", "", block)
        block = "\n".join(
            line
            for line in block.split("\n")
            if not re.match(r"^-- (src/|pg_tviews::|.*\.rs:\d+)", line)
        )
        block = re.sub(r"/\*(?![ ]*<).*?\*/", "", block)
        block = re.sub(r"[ \t]+", " ", block)
        block = re.sub(r" *\n *", "\n", block).strip()
        if block:
            out.append(block)
    return out


def main():
    old, new = statements(sys.argv[1]), statements(sys.argv[2])
    if sorted(old) == sorted(new):
        print(f"same statements ({len(old)}), order aside")
        return 0
    for only, side in ((set(old) - set(new), "old"), (set(new) - set(old), "new")):
        for statement in sorted(only):
            print(f"only in {side}:\n{statement}\n")
    return 1


if __name__ == "__main__":
    sys.exit(main())
