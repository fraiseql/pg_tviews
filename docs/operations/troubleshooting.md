# Troubleshooting Guide

Common issues and solutions for pg_tviews deployment and operation. The extension's
objects live in schema `tviews`; examples use the `tb_user` / `tb_post` tables with
TVIEWs `tv_user` and `tv_post`. The examples run after this setup, which leaves
`tv_post` to the first example that creates it:

```sql
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_user (
    pk_user bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    name    text NOT NULL
);
CREATE TABLE tb_post (
    pk_post bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_user bigint NOT NULL REFERENCES tb_user,
    title   text NOT NULL
);
CREATE TABLE tb_comment (
    pk_comment bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id         uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_post    bigint NOT NULL REFERENCES tb_post,
    body       text NOT NULL
);
INSERT INTO tb_user (name) VALUES ('Alice'), ('Bob');
INSERT INTO tb_post (fk_user, title) VALUES (1, 'Hello'), (2, 'Hi');

SELECT tviews.pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('id', id, 'name', name) AS data
    FROM tb_user
$$);

CREATE ROLE ts_doc_app;   -- the application role of the examples
```

## Quick Diagnosis

### Health Check

Run this first for any issue:

```sql
-- Everything pg_tviews checks: extension, jsonb_delta, catalog, metadata,
-- triggers, re-registration
SELECT * FROM tviews.pg_tviews_check_health();

-- Only problems
SELECT component, severity, message
FROM tviews.pg_tviews_check_health()
WHERE severity <> 'info';
```

[health-check.sql](runbooks/scripts/health-check.sql) and
[refresh-status.sql](runbooks/scripts/refresh-status.sql) give a fuller report.

### Refresh Queue

The refresh queue is in memory, per transaction, and is flushed at the end of each
statement and on `COMMIT`. Outside a write it is empty. Inside a transaction:

```sql
SELECT tviews.pg_tviews_show_queue()->'queued';   -- keys queued in this transaction
SELECT tviews.pg_tviews_show_queue();   -- counters of this session
```

`tviews.stats` holds each TVIEW's refresh counters, cumulated over every session.

## Installation Issues

### Extension Not Found

**Error**: `ERROR: extension "pg_tviews" is not available` (or `could not open
extension control file`)

1. **Check the installed files and version**:
   ```sql
   SELECT name, default_version, installed_version
   FROM pg_available_extensions WHERE name IN ('pg_tviews', 'jsonb_delta');
   ```
2. **Install the build for this server's `pg_config`** (PostgreSQL 18; on 19 add
   `--no-default-features --features pg19`):
   ```bash
   cargo pgrx install --release --pg-config "$(which pg_config)"
   ```
3. **Preload the library** (needed for the GUCs and the `COMMIT` hook), restart, then
   create the extensions:
   ```sql
   SHOW shared_preload_libraries;           -- must include pg_tviews
   CREATE EXTENSION IF NOT EXISTS pg_tviews CASCADE;   -- creates jsonb_delta too
   ```

### Permission Denied

**Error**: `ERROR: permission denied for schema tviews` or `for function ...`

```sql
SELECT current_user, rolsuper FROM pg_roles WHERE rolname = current_user;

-- As the extension owner or a superuser
GRANT USAGE ON SCHEMA tviews TO ts_doc_app;
GRANT SELECT ON tviews.registry TO ts_doc_app;
```

Create TVIEWs as the role that should own them: refreshes run as the TVIEW owner.

## TVIEW Creation Issues

TVIEWs are created with `tviews.pg_tviews_create(name, query)`,
`tviews.pg_tviews_create_or_replace(name, query, options)`, or
`CREATE TABLE tv_<entity> AS SELECT ...`. See the
[DDL reference](../reference/ddl.md).

### Name Does Not Match the Key

**Error**: `TVIEW tv_posts does not match its definition, which is keyed on pk_post`

The TVIEW is named after its entity: `tv_<entity>` with key column `pk_<entity>`
(`tv_post` / `pk_post`). Rename the TVIEW or the key column.

### Key Column Missing or of the Wrong Type

**Error**: `column "pk_note" is of type bigint but expression is of type uuid`

The definition must select `pk_<entity>` (a bigint key from `tb_<entity>`), usually
with `id` (uuid) and `data` (jsonb):

```sql
SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user,
           jsonb_build_object('title', p.title) AS data
    FROM tb_post p
$$);
```

### TVIEW Already Exists

**Error** (SQLSTATE 42P07): `TVIEW tv_post already exists`, with the hint
`pg_tviews_create_or_replace() changes an existing TVIEW.`

```sql fragment
SELECT tviews.pg_tviews_create_or_replace('tv_post', $$ ... $$);
```

### Unsupported SQL Features

Definitions that cannot be refreshed are rejected at create time. Set operations
(UNION, INTERSECT, EXCEPT), CTEs, subqueries, `LATERAL` and DISTINCT ON are supported.
A window function not partitioned by a column linked to the key, `LIMIT`/`OFFSET`, a
set-returning function in the backing view's own select list, `GROUPING SETS`, a
recursive CTE or a materialized view is accepted, and the tables read under it go
through the TVIEW's `uncascaded_policy` option (next section). Full list:
[Supported SQL Features](../reference/ddl.md#supported-sql-features).

### Tables No Cascade Reaches

**Error**: `writes to public.tb_flag would not refresh public.tv_report (...): declare what such a write does with the TVIEW's uncascaded_policy`

The definition reads a table with no condition linking its rows to the TVIEW key, and
the TVIEW declares no `uncascaded_policy` (the default is `error`). The HINT gives what
to write. Under `warn` (a `WARNING` at create) writes to it leave the TVIEW stale, except
for the rows its other reads reach when the reason ends with `the rows its other reads
reach are still refreshed`:

```sql
SELECT name, uncascaded_tables, options->>'uncascaded_policy' AS uncascaded_policy
FROM tviews.registry WHERE cardinality(uncascaded_tables) > 0;
```

Rewrite the join, or declare the policy, for the tables named
(`options => '{"uncascaded_tables": {"public.tb_flag": "full_refresh"}}'`) or the whole
TVIEW (`options => '{"uncascaded_policy": "full_refresh"}'`) with
`pg_tviews_create_or_replace('tv_report', $$ … $$, options => …)` (see
[Tables no cascade reaches](../reference/ddl.md#tables-no-cascade-reaches)).

**Error**: `public.tv_contract calls public.label_suffix(), not immutable: …: declare them in function_reads`

A function the definition calls may read tables pg_tviews cannot see. Declare the
tables it reads in `function_reads` and give them a policy (`[]` when it reads none),
or make it `IMMUTABLE` if it reads nothing that changes: [Functions that read
tables](../reference/ddl.md#functions-that-read-tables).

**Error**: `public.tv_contract reads the time (CURRENT_DATE): its rows change with no write, which nothing refreshes: declare time_refresh`

Declare `"time_refresh": "external"` in the TVIEW's options and schedule
`SELECT tviews.pg_tviews_refresh_time_dependent()` at the boundary:
[Time-dependent TVIEWs](../reference/ddl.md#time-dependent-tviews).

### Dependency Cycle

Circular dependencies between TVIEWs are rejected at create time. Replace one
direction with a computed field read from the base table:

```sql
SELECT tviews.pg_tviews_create_or_replace('tv_post', $$
    SELECT p.pk_post, p.id,
           jsonb_build_object(
               'title', p.title,
               'comment_count', (SELECT count(*) FROM tb_comment c WHERE c.fk_post = p.pk_post)
           ) AS data
    FROM tb_post p
$$);
```

## Runtime Issues

### Writes Fail With a Refresh Error

A refresh error fails the writing statement (or the `COMMIT`), which rolls back.
The `CONTEXT` line names the statement on `tviews.<schema>__tv_<entity>` / `tv_<entity>`. Typical
causes: the view's expressions fail on the new data, or one statement queues more
keys than `pg_tviews.max_queue_size`. See
[Refresh Troubleshooting](runbooks/02-refresh-operations/refresh-troubleshooting.md).

### TVIEW Not Updating

**Symptoms**: changes to base tables do not appear in a TVIEW.

1. **Compare the TVIEW with its view**:
   ```sql
   SELECT count(*) AS rows_differing FROM (
       (SELECT pk_post, data FROM public.tv_post EXCEPT SELECT pk_post, data FROM tviews.public__tv_post)
       UNION ALL
       (SELECT pk_post, data FROM tviews.public__tv_post EXCEPT SELECT pk_post, data FROM public.tv_post)
   ) d;
   ```
2. **Check the triggers** (named `trg_tview_*` on each base table):
   ```sql
   SELECT tgrelid::regclass AS base_table, tgname, tgenabled
   FROM pg_trigger WHERE tgname LIKE 'trg_tview_%' ORDER BY 1, 2;
   ```
   Re-enable disabled ones (`ALTER TABLE tb_post ENABLE TRIGGER ALL`), and re-install
   missing ones: `SELECT * FROM tviews.pg_tviews_reregister_all();`
3. **Check how writes map to keys**:
   ```sql
   SELECT name, cascade_kinds, uncascaded_tables, needs_reregister
   FROM tviews.registry WHERE entity = 'post';
   SELECT tviews.pg_tviews_show_mapping_query('tv_post', 'tb_post'::regclass);
   ```
4. **Check that refresh is not suspended** in the writing transaction:
   ```sql
   SELECT tviews.pg_tviews_show_suspended() IS NOT NULL;
   ```
5. **Repair**: `SELECT tviews.pg_tviews_refresh('post');` (or
   `SELECT tviews.pg_tviews_refresh_all();`).

### Empty TVIEWs After a Crash or on a Standby

TVIEWs are LOGGED by default. One declared `logged: false` (or created with
`CREATE UNLOGGED TABLE tv_x AS`) is empty after a crash restart or a promotion until
the launcher worker (`pg_tviews.auto_rebuild_databases`, `*` by default) or its first
write refills it, and a standby cannot read it.

```sql
SELECT * FROM tviews.pg_tviews_show_replication();
SELECT * FROM tviews.pg_tviews_rebuild_all(only_empty => true);
ALTER TABLE tv_post SET LOGGED;   -- readable on standbys; fills a reset TVIEW first
```

See [Replication](replication.md).

### Slow Writes

**Symptoms**: writes to base tables slowed down by TVIEW refresh.

```sql
-- Sizes, HOT ratio, dead tuples, unused/missing indexes, fan-out, warnings
SELECT * FROM tviews.pg_tviews_profile('post');

-- Missing indexes for propagation from embedded TVIEWs
SELECT * FROM tviews.pg_tviews_ensure_propagation_indexes('post', dry_run => true);

-- Plan of one key's refresh
EXPLAIN ANALYZE SELECT * FROM tviews.public__tv_post WHERE pk_post = 1;

-- Refresh work per TVIEW, from any session
SELECT * FROM tviews.stats WHERE entity = 'post';

-- Session counters (compare before and after a write, in one session)
SELECT tviews.pg_tviews_show_queue();
```

Index the columns the view joins on, create the missing propagation indexes
(`dry_run => false`), and keep the fan-out (TVIEW rows per base row) low. See
[Performance Tuning](performance-tuning.md).

**After a bulk load or a restore, run `ANALYZE` before judging refresh latency.** A
refresh computes a few rows of the view; without statistics the planner may pick a
plan made for an empty table. On one real tree, a row that takes 0.1 s took 39 s on a
freshly built database, and every write touching it waited for it, until `VACUUM
ANALYZE`. Autovacuum gets there eventually; a migration or restore script should not
wait for it.

### Memory Issues

**Symptoms**: out of memory during large writes or refreshes.

```sql
SHOW work_mem;
SHOW maintenance_work_mem;

-- Largest documents
SELECT pk_post, pg_column_size(data) AS size_bytes
FROM public.tv_post ORDER BY size_bytes DESC LIMIT 10;
```

Split very large write statements into smaller transactions, make bulk changes after
`pg_tviews_suspend_triggers()`, and keep documents small (paginate large arrays).

### Lock Conflicts

**Symptoms**: deadlocks or lock waits on `tv_*` tables.

```sql
SELECT locktype, mode, granted, relation::regclass
FROM pg_locks WHERE relation::regclass::text LIKE '%tv_%';

SELECT pid, wait_event_type, wait_event, left(query, 80)
FROM pg_stat_activity WHERE wait_event_type = 'Lock';
```

Concurrent transactions that change rows embedded in the same TVIEW rows wait on
each other. Keep transactions short, and retry deadlocked transactions in the
application.

## Data Consistency Issues

### Count or Content Mismatches

A TVIEW should equal its view. Compare them (above, or step 4 of
[post-upgrade-validation.sql](upgrade/scripts/post-upgrade-validation.sql) for all
TVIEWs), then refresh:

```sql
SELECT tviews.pg_tviews_refresh('post');
```

Do not write to `tv_*` tables directly: the next refresh overwrites the rows.

Compare under the settings refreshes render with (`TimeZone` `UTC`, `DateStyle` `ISO,
YMD`, …, see [Rendering](../reference/ddl.md#rendering)): from another time zone a
`timestamptz` in a JSONB document reads differently while the rows are right.

## Connection Pooling Issues

Suspension (`pg_tviews_suspend_triggers()`) ends with the transaction, and the
refresh queue is per transaction, so transaction-mode pooling is safe. pg_tviews has
no per-session settings to reset.

## Advanced Troubleshooting

### Debug Logging

```sql
-- This session: pg_tviews' internal diagnostics (DEBUG1 messages)
SET client_min_messages = debug1;
```

```sql fragment
-- Server: log statements slower than 1 s (refreshes run inside them)
ALTER SYSTEM SET log_min_duration_statement = 1000;
SELECT pg_reload_conf();
```

### Report of a Transaction's Changes

```sql
BEGIN;
UPDATE tb_user SET name = 'Ann' WHERE pk_user = 1;
SELECT tviews.pg_tviews_flush_and_report();   -- TVIEW rows this transaction changed
ROLLBACK;
```

### Dependencies Between TVIEWs

```sql
SELECT * FROM tviews.pg_tviews_show_cascade_path('user') ORDER BY depth;
SELECT name, base_tables FROM tviews.registry;
```

### Recovery After a Crash

```sql
SELECT * FROM tviews.pg_tviews_check_health();
SELECT * FROM tviews.pg_tviews_rebuild_all(only_empty => true);
-- Prepared transactions carry their TVIEW refreshes: COMMIT PREPARED or
-- ROLLBACK PREPARED them
SELECT gid, prepared FROM pg_prepared_xacts;
```

## Getting Help

When reporting issues, include:

1. **Versions**:
   ```sql
   SELECT tviews.pg_tviews_version(), version(),
          (SELECT extversion FROM pg_extension WHERE extname = 'pg_tviews');
   ```
2. **The full error text**, with `CONTEXT`
3. **The TVIEW definitions and how writes reach them**:
   ```sql
   SELECT name, query, base_tables, cascade_kinds, uncascaded_tables FROM tviews.registry;
   ```
4. **Health check output**: `SELECT * FROM tviews.pg_tviews_check_health();`
5. **Trigger status**:
   ```sql
   SELECT tgrelid::regclass, tgname, tgenabled FROM pg_trigger WHERE tgname LIKE 'trg_tview_%';
   ```

- **GitHub Issues**: [github.com/fraiseql/pg_tviews/issues](https://github.com/fraiseql/pg_tviews/issues)

The examples' role outlives their database; remove it:

```sql
DROP OWNED BY ts_doc_app;
DROP ROLE ts_doc_app;
```

## See Also

- [Monitoring Guide](monitoring.md) - Health checks and metrics
- [Performance Tuning](performance-tuning.md) - Optimization strategies
- [Runbooks](runbooks/README.md) - Operational procedures
- [Developer Guide](../user-guides/developers.md) - Application integration
