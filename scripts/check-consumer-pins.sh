#!/usr/bin/env bash
# shellcheck disable=SC2016  # the backticks are the page's Markdown, literal
# docs/development/consumers.md says which consumer commits and dependency releases
# each pg_tviews commit is tested with. Keep it true: every pin it names
# (a table row `| … | `KEY` | `value` | …`) must be the value the workflows set for KEY,
# every pin the workflows set must be on the page, and the workflows must agree on
# each one. The Rust toolchain is read from rust-toolchain.toml as RUST_TOOLCHAIN.
set -euo pipefail
cd "$(dirname "$0")/.."
workflows="${WORKFLOWS_DIR:-.github/workflows}"
page="${CONSUMERS_PAGE:-docs/development/consumers.md}"
keys='CONFITURE_REF|FRAISEQL_REF|JSONB_DELTA_REF|PGRX_VERSION'

[[ -f "$page" ]] || { echo "no $page"; exit 1; }

# KEY=value, once per workflow that sets it (literal values only).
set_pins="$(grep -hoE "^ +($keys): \"[^\"]*\"" "$workflows"/*.yml |
  sed -E 's/^ +([A-Z_]+): "([^"]*)"/\1=\2/' | sort -u)"
toolchain="$(sed -nE 's/^channel = "([^"]+)"/\1/p' rust-toolchain.toml)"
set_pins="$(printf '%s\nRUST_TOOLCHAIN=%s\n' "$set_pins" "$toolchain" | sort -u)"

page_pins="$(grep -oE '^\|[^|]*\| `[A-Z_]+` \| `[^`]+`' "$page" |
  sed -E 's/^\|[^|]*\| `([A-Z_]+)` \| `([^`]+)`/\1=\2/' | sort -u)"

fail=0
while IFS= read -r key; do
  values="$(grep -c "^$key=" <<<"$set_pins")"
  if ((values > 1)); then
    echo "workflows disagree on $key:"; grep "^$key=" <<<"$set_pins" | sed 's/^/  /'
    fail=1
  fi
done < <(cut -d= -f1 <<<"$set_pins" | sort -u)

missing="$(comm -23 <(echo "$set_pins") <(echo "$page_pins"))"
extra="$(comm -13 <(echo "$set_pins") <(echo "$page_pins"))"
if [[ -n "$missing" ]]; then
  echo "$page does not name these pins as the workflows set them:"; awk '{print "  " $0}' <<<"$missing"
  fail=1
fi
if [[ -n "$extra" ]]; then
  echo "$page names pins no workflow sets:"; awk '{print "  " $0}' <<<"$extra"
  fail=1
fi
((fail == 0)) && echo "consumer pins: $page matches the workflows"
exit "$fail"
