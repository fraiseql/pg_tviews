# What each commit is tested with

pg_tviews runs its consumers' suites against every release candidate, so a change that
breaks one fails here, before the tag, instead of in the consumer's image after it. This
page lists the commits and releases each commit of pg_tviews is tested with.
`scripts/check-consumer-pins.sh` (run by `clippy.yml`) fails when it disagrees with the
workflows.

Each consumer still pins pg_tviews on its own side, and moves that pin itself. The
compatibility matrix across fraiseql, confiture, pg_tviews and fraisier is fraiseql's
(fraiseql#2980).

## Pins

| What | Pin | Value | Where it is set |
|---|---|---|---|
| fraiseql | `FRAISEQL_REF` | `6d9a991b1f4ee11b8a6f1f825b551f6ef09d1639` | `.github/workflows/fraiseql.yml` |
| confiture | `CONFITURE_REF` | `8af1bbc6fbdb0cc0173940e08dc2be842094ad77` | `.github/workflows/confiture.yml` |
| jsonb_delta | `JSONB_DELTA_REF` | `39442afbcc879ef84b7ebfd98332d5cda3150290` | every workflow that builds it (v0.4.0) |
| pgrx | `PGRX_VERSION` | `0.20.1` | every workflow that builds pg_tviews |
| Rust | `RUST_TOOLCHAIN` | `1.100` | `rust-toolchain.toml` |

## The consumers' suites

| Consumer | Suites | When | Gates the release |
|---|---|---|---|
| fraiseql | its pg_tviews suites (`scripts/run-fraiseql-suites.sh`): the cascade report, cache eviction by row, by collection and from the change feed, native joins, `compile --database`, `doctor`, index and temporal-key advice, webhook isolation | nightly; `workflow_dispatch` | yes, at `FRAISEQL_REF` |
| fraiseql `dev` | the same, at `dev`'s head when the run starts | nightly; `workflow_dispatch` | no: drift shows a day early |
| confiture | its TVIEW suites (`scripts/run-confiture-suites.sh`) | every push to `main` and pull request | yes, at `CONFITURE_REF` |

Both runners fail on a skipped test, not only on a failed one: the suites skip when the
server lacks something, and a run that skipped everything would otherwise be green.

fraiseql's suites run on PostgreSQL 18 only, as fraiseql's image does. They need what
that image provides (`fraiseql.yml` sets it up): pgvector, pg_tviews and
`pg_stat_statements` preloaded, `max_notify_queue_pages = 128`, a database without
pg_tviews, and a second server where pg_tviews is installed but no longer preloaded
(fraiseql's `docker/pg-tviews/unpreloaded-entrypoint.sh`).

### Moving a pin

- fraiseql: dispatch `fraiseql.yml`; when its `dev-head` leg passes, set `FRAISEQL_REF`
  to the commit that leg reports in its summary, and this page with it.
- confiture: run its suites locally at the new commit
  (`scripts/run-confiture-suites.sh <confiture checkout>`), then move `CONFITURE_REF`.
- A suite that starts failing is a conversation with the consumer first: the break may
  be pg_tviews', or a contract the consumer read wrongly.

## Building pg_tviews in a consumer's image

pg_tviews ships source and per-major tarballs, no packages, so consumers build it, and
jsonb_delta, which it requires. Build both with the pgrx and the toolchain above. A pin
breaks on the toolchain as easily as on behaviour: jsonb_delta 0.3.x pins pgrx
`=0.17.0`, so an image that builds it with pg_tviews' cargo-pgrx 0.20.1 fails. Use
jsonb_delta 0.4.0 or later (the minimum on PostgreSQL 19; 0.3.0 still works on 18 when
built with its own pgrx). pg_tviews only checks that jsonb_delta is installed.

## Contracts a consumer can test against

- The read contract, `tviews.registry` and `tviews.contract_version()`:
  [reference/read-contract.md](../reference/read-contract.md). Read it there, not from
  the internal tables (`pg_tview_meta` and others), which change without notice.
- The change feed's exact payloads: `test/feed/golden/payloads.jsonl` at the commit you
  pin ([Golden payloads](../user-guides/change-feed.md#golden-payloads)).
