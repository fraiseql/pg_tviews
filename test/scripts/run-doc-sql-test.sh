#!/usr/bin/env bash
# test/docs/run_doc_sql.sh --extract prints the SQL a page runs: every ```sql
# block, top level or indented in a list (its fence's indentation stripped), and
# no ```sql fragment block or other fence. A page marked
# <!-- doc-sql: fixture --> starts with test/docs/fixture.sql.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0

cat >"$scratch/page.md" <<'MD'
# A page

```sql
SELECT 'top';
```

1. A step:

   ```sql
   SELECT 'three';
     SELECT 'nested';
   ```

- Another:

    ```sql
    SELECT 'four';
    ```

```sql fragment
SELECT <placeholder>;
```

   ```text
   SELECT 'not sql';
   ```

```sql
SELECT 'last';
```
MD

expected=$(printf '%s\n' "SELECT 'top';" "" "SELECT 'three';" "  SELECT 'nested';" "" \
  "SELECT 'four';" "" "SELECT 'last';" "")
got=$(test/docs/run_doc_sql.sh --extract "$scratch/page.md")
if [[ "$got" != "$expected" ]]; then
  echo "extract of indented blocks:"; diff <(echo "$expected") <(echo "$got"); rc=1
fi

cat >"$scratch/fixture.md" <<'MD'
<!-- doc-sql: fixture -->

```sql
SELECT 1;
```
MD
got=$(test/docs/run_doc_sql.sh --extract "$scratch/fixture.md")
if [[ "$got" != "$(cat test/docs/fixture.sql; printf '\n%s\n\n' 'SELECT 1;')" ]]; then
  echo "a page marked fixture does not start with test/docs/fixture.sql"; rc=1
fi

[[ $rc -eq 0 ]] && echo "run_doc_sql.sh extracts every sql block, indented or not"
exit "$rc"
