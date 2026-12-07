# HOT Updates and TVIEW Storage

Nearly every refresh rewrites a TVIEW row's `data`. Whether that
rewrite is a **HOT** (heap-only tuple) update decides most of what a refresh
costs physically. This page explains how TVIEW tables are set up to keep
refreshes HOT, and which choices break that.

## Why HOT matters

PostgreSQL can apply an `UPDATE` as a HOT update when:

1. **no indexed column changes**, and
2. the new row version **fits on the same heap page**.

A HOT update writes the new version next to the old one and touches no index.
The old version is reclaimed by in-page pruning, without VACUUM. A non-HOT update
inserts a new entry into **every** index on the table, leaves a dead tuple that
needs a full index-cleanup VACUUM, and clears the page's visibility-map bit, which
disables index-only scans on that page until the next VACUUM.

On the beta.17 defaults, TVIEW refreshes were **0 % HOT** in every scenario of the
[physical baseline](../benchmarks/physical-baseline-beta17.md): a GIN index on
`data` failed condition 1 on every refresh, and fillfactor 100 often failed
condition 2.

## Defaults

| Option | Default | Effect |
|---|---|---|
| `data_gin_index` | `false` | no GIN index on `data` (it would block HOT on every refresh) |
| `fillfactor` | `85` | `CREATE TABLE … WITH (fillfactor = 85)`: 15 % of each page stays free for new row versions |

The indexes a TVIEW does get (`pk_<entity>`, `id`, UUID FKs, and the
`(fk_<x>, pk_<entity>)` propagation indexes) are all on columns that a `data`
refresh doesn't change. With these defaults,
single-row refreshes measure **100 % HOT** (`regress_hot_defaults.sql`).

The defaults are fixed: no setting changes them. `pg_tviews_create()` and
`CREATE TABLE tv_* AS SELECT …` both use them. TVIEWs created before 0.1.0-beta.28
keep their tables; `tviews.registry.options` reports what they have.

## Per-TVIEW overrides

The examples on this page run in order in a fresh database, on these tables and
TVIEWs (`tv_post` made the old way, with a GIN index on `data`):

```sql
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_user (
    pk_user bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    email   text NOT NULL
);
CREATE TABLE tb_post (
    pk_post bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    title   text NOT NULL
);
CREATE TABLE tb_event_log (
    pk_event_log bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id           uuid NOT NULL DEFAULT gen_random_uuid(),
    kind         text NOT NULL
);
SELECT tviews.pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('id', id, 'email', email) AS data
    FROM tb_user
$$);
SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT pk_post, id, jsonb_build_object('id', id, 'title', title) AS data
    FROM tb_post
$$, '{"fillfactor": 100, "data_gin_index": true}');
```

Declare a different value as an option of the TVIEW:

```sql
SELECT tviews.pg_tviews_create('tv_event_log', $$
    SELECT pk_event_log, id, jsonb_build_object('id', id, 'kind', kind) AS data
    FROM tb_event_log
$$, '{"fillfactor": 100, "data_gin_index": true}');
-- fillfactor 100: append-mostly, rows are rarely refreshed
-- data_gin_index: top-level containment queries needed
```

`CREATE TABLE tv_event_log WITH (fillfactor = 100) AS SELECT …` sets the fillfactor
too. To change an existing TVIEW, pass the options it should have to
`pg_tviews_create_or_replace()`: an option left out goes back to its default.

### When fillfactor 100 is right

A TVIEW whose rows are written once and rarely refreshed (event logs, archives)
gains nothing from free space. Fillfactor 85 costs about 15 % more heap in
exchange for HOT updates, fewer index insertions, less VACUUM work and a stable
visibility map, which only pays off when rows get refreshed.

### Base tables

These defaults cover the TVIEW tables only. The `tb_*` tables a TVIEW reads are yours and
keep PostgreSQL's fillfactor of 100, so a bulk `UPDATE` of one is rarely HOT:
[Bulk updates of base tables](ssd-hdd-servers.md#bulk-updates-of-base-tables) says when to
lower it, with measurements.

## Indexes on `data`

**Any** index whose key includes a column that refreshes rewrite (`data`, or an
expression over it) turns every refresh of that table into a non-HOT update. This
includes expression indexes such as `((data->>'email'))`: the expression's input
column changes, so HOT is impossible even when the extracted value is unchanged.

Before adding one, check that queries actually use it. A top-level GIN index on
`data` only serves top-level containment (`data @> '{"k": …}'`, `?`, `?|`, `?&`).
FraiseQL emits none of these; its filter shapes are:

| FraiseQL filter | Predicate | Served by a GIN on `data`? |
|---|---|---|
| equality | `data->>'email' = $1` | no |
| array contains | `(data->'tags')::jsonb @> $1` | no |

When a filter really needs an index, prefer an expression btree on exactly the
extracted path, and accept that it costs HOT for that TVIEW:

```sql
CREATE INDEX idx_tv_user_email ON tv_user ((data->>'email'));
```

To find existing indexes that cost HOT without serving any query:

```sql
SELECT indexrelid::regclass AS index, idx_scan
FROM pg_stat_user_indexes
WHERE relname LIKE 'tv\_%' AND indexrelname LIKE '%\_data\_gin' AND idx_scan = 0;
```

## Existing TVIEWs

TVIEWs created before these defaults keep their GIN index and fillfactor 100. To
move one to the new defaults:

```sql
-- only if the index is unused (idx_scan = 0 above)
DROP INDEX idx_tv_post_data_gin;

-- applies to newly written pages only
ALTER TABLE tv_post SET (fillfactor = 85);
```

`ALTER TABLE … SET (fillfactor)` only affects pages written afterwards. Existing
full pages gain free space as refreshes move rows, or all at once with a rewrite
(`VACUUM FULL tv_post` or `CLUSTER`, both taking an `ACCESS EXCLUSIVE` lock).

## Checking HOT on a live TVIEW

```sql
SELECT relname, n_tup_upd, n_tup_hot_upd,
       round(100.0 * n_tup_hot_upd / nullif(n_tup_upd, 0), 1) AS hot_pct,
       n_tup_newpage_upd, n_dead_tup
FROM pg_stat_user_tables
WHERE relname LIKE 'tv\_%'
ORDER BY n_tup_upd DESC;
```

A low `hot_pct` with a high `n_tup_newpage_upd` points to fillfactor. A `hot_pct`
near 0 with few new-page updates points to an index on a rewritten column.
