#!/usr/bin/env bash
# shellcheck disable=SC2016  # the backticks are the page's Markdown, literal
# scripts/check-consumer-pins.sh passes on the real page and workflows, and fails on
# a copy whose page names a wrong ref, leaves a pin out or names one no workflow
# sets, and on workflows that disagree on one pin.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0
page=docs/development/consumers.md

scripts/check-consumer-pins.sh >/dev/null 2>&1 || { echo "fails on the real page"; rc=1; }

copy() {
  rm -rf "$scratch/wf" "$scratch/page.md"
  cp -r .github/workflows "$scratch/wf"
  cp "$page" "$scratch/page.md"
}
check() { WORKFLOWS_DIR="$scratch/wf" CONSUMERS_PAGE="$scratch/page.md" scripts/check-consumer-pins.sh >/dev/null 2>&1; }

copy; sed -i -E '/`FRAISEQL_REF`/s/`[0-9a-f]{40}`/`0000000000000000000000000000000000000000`/' "$scratch/page.md"
check && { echo "passes with a wrong FRAISEQL_REF on the page"; rc=1; }

copy; sed -i '/`CONFITURE_REF`/d' "$scratch/page.md"
check && { echo "passes with CONFITURE_REF left off the page"; rc=1; }

copy; echo '| nothing | `NO_SUCH_REF` | `abc` |' >>"$scratch/page.md"
check && { echo "passes with a pin no workflow sets"; rc=1; }

copy; sed -i -E 's/(JSONB_DELTA_REF: ")[0-9a-f]{40}/\11111111111111111111111111111111111111111/' "$scratch/wf/nightly.yml"
check && { echo "passes with workflows that disagree on JSONB_DELTA_REF"; rc=1; }

[[ $rc == 0 ]] && echo "check-consumer-pins flags every defect and passes the page"
exit $rc
