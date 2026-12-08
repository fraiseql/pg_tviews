#!/usr/bin/env bash
# Run fraiseql's pg_tviews suites against the pg_tviews this server carries, as
# fraiseql's own integration leg does (.github/workflows/fraiseql.yml runs it).
#
# The suites skip, and pass, when their database is missing, so a run that printed a
# skip, ran no test, or left a test ignored fails here: every one of them names
# something the environment lacks.
#
# Usage:
#   TVIEWS_DATABASE_URL=...            pg_tviews preloaded (and pg_stat_statements)
#   DATABASE_URL=...                   a database without pg_tviews
#   TVIEWS_UNPRELOADED_DATABASE_URL=... pg_tviews installed, library no longer preloaded
#   scripts/run-fraiseql-suites.sh <fraiseql checkout>
set -euo pipefail

fraiseql="$(cd "${1:?usage: $0 <fraiseql checkout>}" && pwd)"
: "${TVIEWS_DATABASE_URL:?set TVIEWS_DATABASE_URL to a database with pg_tviews preloaded}"
: "${DATABASE_URL:?set DATABASE_URL to a database without pg_tviews}"
: "${TVIEWS_UNPRELOADED_DATABASE_URL:?set TVIEWS_UNPRELOADED_DATABASE_URL to a database whose server does not preload pg_tviews}"
# Missing URLs fail rather than skip, where fraiseql offers the switch.
export FRAISEQL_TEST_REQUIRE_TVIEWS_UNPRELOADED=1 FRAISEQL_TEST_REQUIRE_TVIEWS=1

log="$(mktemp)"
trap 'rm -f "$log"' EXIT

# Each suite runs alone (`--test-threads=1`): they own fixed schemas and reset
# pg_stat_statements. `--no-fail-fast` runs every binary past a failing one;
# `--nocapture` lets a skip reach the log. Arguments after `--`
# go to the test binaries.
suite() {
  local label="cargo test $*" status=0 cargo_args=() harness_args=()
  echo "::group::$label"
  while (($#)) && [[ "$1" != -- ]]; do cargo_args+=("$1"); shift; done
  (($#)) && shift
  harness_args=("$@")
  (cd "$fraiseql" && cargo test --locked --no-fail-fast "${cargo_args[@]}" \
    -- --test-threads=1 --nocapture "${harness_args[@]}") 2>&1 \
    | tee -a "$log" || status=$?
  echo "::endgroup::"
  if ((status != 0)); then
    echo "::error::fraiseql suite failed: $label"
    failed=1
  fi
}

failed=0
script="$fraiseql/tools/run-pg-tviews-suites.sh"
if [[ -x "$script" ]]; then
  # fraiseql owns the list (fraiseql#3190).
  echo "running $script"
  bash "$script" 2>&1 | tee "$log" || failed=1
else
  # A copy of the list in fraiseql's .dagger/main.go integration leg, until fraiseql
  # ships tools/run-pg-tviews-suites.sh at the pinned commit. One feature set per
  # crate, so each crate builds once.
  suite -p fraiseql-server --features metrics,rest \
    --test tviews_cascade_e2e_pg \
    --test cache_embedding_eviction_e2e_pg \
    --test cache_by_id_eviction_e2e_pg \
    --test cache_tviews_feed_e2e_pg \
    --test rest_embedding_native_join_e2e_pg \
    --test graphql_nested_native_join_e2e_pg
  suite -p fraiseql-cli --features test-postgres \
    --test cascade_source_compile_test \
    --test doctor_pg_tviews_pg \
    --test tview_index_advice_pg
  # Its cases are #[ignore]d so that fraiseql's database-less leg cannot pass them.
  suite -p fraiseql-cli --features test-postgres --test temporal_key_advice_pg -- --include-ignored
  suite -p fraiseql-webhooks --test webhook_tviews_isolation_pg
fi

# Every binary must have run something, skipped nothing and ignored nothing.
results="$(grep -E '^test result: ' "$log" || true)"
if [[ -z "$results" ]]; then
  echo "::error::no test binary reported a result"
  failed=1
fi
if grep -E '^test result: .* 0 passed;' <<<"$results"; then
  echo "::error::a fraiseql suite ran no test"
  failed=1
fi
if grep -E '^test result: .* [1-9][0-9]* ignored;' <<<"$results"; then
  echo "::error::a fraiseql suite left tests ignored"
  failed=1
fi
if grep -inE '\bskipping\b' "$log"; then
  echo "::error::a fraiseql suite skipped: the environment above lacks what it names"
  failed=1
fi

passed="$(awk '/^test result: /{n += $4} END {print n + 0}' "$log")"
echo "fraiseql suites: ${passed} tests passed in $(wc -l <<<"$results") binaries"
exit "$failed"
