# API reference

Every SQL function pg_tviews provides, with its exact signature, who may call it and
the SQLSTATEs worth catching.

All objects live in the schema `tviews`. Call the functions schema-qualified, as this
page does, or put `tviews` on the `search_path`. The server must preload the library
(`shared_preload_libraries = 'pg_tviews'`, see the [Operator guide](../user-guides/operators.md)):
without it every function fails with `55000` (`pg_tviews is not in shared_preload_libraries`).

The examples on this page run in order in a fresh database. They use two tables:

```sql
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews CASCADE;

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
INSERT INTO tb_user (name) VALUES ('Alice'), ('Bob');
INSERT INTO tb_post (fk_user, title) VALUES (1, 'Hello'), (1, 'Again'), (2, 'Hi');
```

## Function index

| Function | Returns | Who may call it |
|---|---|---|
| [`pg_tviews_create(tview text, query text, options jsonb DEFAULT '{}')`](#pg_tviews_create) | `text` | `CREATE` on the schema |
| [`pg_tviews_create_or_replace(tview text, query text, options jsonb DEFAULT '{}')`](#pg_tviews_create_or_replace) | `text` | owner (new: `CREATE` on the schema) |
| [`pg_tviews_drop(tview text, if_exists boolean DEFAULT false, cascade boolean DEFAULT false)`](#pg_tviews_drop) | `text` | owner |
| [`pg_tviews_reregister(tview text)`](#pg_tviews_reregister) | `text` | owner |
| [`pg_tviews_reregister_all(strict boolean DEFAULT false)`](#pg_tviews_reregister_all) | `TABLE(entity text, status text)` | operator, and owner of each TVIEW |
| [`pg_tviews_refresh(tview text)`](#pg_tviews_refresh) | `void` | owner |
| [`pg_tviews_refresh_time_dependent(tview text DEFAULT NULL)`](#pg_tviews_refresh_time_dependent) | `SETOF text` | owner |
| [`pg_tviews_time_boundary()`](#pg_tviews_time_boundary) (procedure) | — | owner of each TVIEW |
| [`pg_tviews_time_boundary_all()`](#pg_tviews_time_boundary) (procedure) | — | operator |
| [`pg_tviews_refresh_time_dependent_all(tview text DEFAULT NULL)`](#pg_tviews_refresh_time_dependent) | `SETOF text` | operator |
| [`pg_tviews_refresh_all()`](#pg_tviews_refresh_all) | `jsonb` | operator |
| [`pg_tviews_show_cascade_path(tview text)`](#pg_tviews_show_cascade_path) | `TABLE(depth integer, entity text, depends_on text)` | owner |
| [`pg_tviews_show_mapping_query(tview text, base_table oid)`](#pg_tviews_show_mapping_query) | `text` | owner |
| [`pg_tviews_show_read_sets(tview text, base_table oid)`](#pg_tviews_show_read_sets) | `TABLE(column_name text, query text)` | owner |
| [`pg_tviews_ensure_propagation_indexes(tview text, dry_run boolean DEFAULT false)`](#pg_tviews_ensure_propagation_indexes) | `SETOF text` | owner |
| [`pg_tviews_ensure_propagation_indexes_all(dry_run boolean DEFAULT false)`](#pg_tviews_ensure_propagation_indexes) | `SETOF text` | operator |
| [`pg_tviews_resolve(tview text)`](#pg_tviews_resolve) | `text` | anyone |
| [`pg_tviews_suspend_triggers()`](#suspending-refresh) | `void` | operator (own session) |
| [`pg_tviews_resume_triggers()`](#suspending-refresh) | `void` | operator (own session) |
| [`pg_tviews_show_suspended()`](#suspending-refresh) | `text[]` | anyone |
| [`pg_tviews_flush_and_report(max_entities integer DEFAULT 500, include_data boolean DEFAULT true, reset boolean DEFAULT true, types text[] DEFAULT NULL)`](#pg_tviews_flush_and_report) | `jsonb` | anyone (own transaction) |
| [`pg_tviews_show_replication()`](#storage-replication-and-recovery) | `TABLE(entity text, persistence text, replica_readable boolean, is_empty boolean, needs_rebuild boolean)` | anyone |
| [`pg_tviews_rebuild_all(only_empty boolean DEFAULT true)`](#storage-replication-and-recovery) | `TABLE(entity text, rows_inserted bigint)` | operator |
| [`pg_tviews_move_settled(tview text DEFAULT NULL, max_rows integer DEFAULT 10000)`](#pg_tviews_move_settled) | `bigint` | operator, and owner of each TVIEW |
| [`pg_tviews_check_health()`](#pg_tviews_check_health) | `TABLE(status text, component text, message text, severity text)` | anyone |
| [`pg_tviews_verify(tview text)`](#pg_tviews_verify) | `TABLE(key text, stored jsonb, defined jsonb)` | owner |
| [`pg_tviews_reset_stats(tview text)`](#tviewsstats-and-pg_tviews_reset_stats) | `void` | owner |
| [`pg_tviews_reset_stats_all()`](#tviewsstats-and-pg_tviews_reset_stats) | `void` | operator |
| [`pg_tviews_show_queue()`](#pg_tviews_show_queue) | `jsonb` | anyone |
| [`pg_tviews_count_feed_gaps()`](#pg_tviews_count_feed_gaps) | `bigint` | anyone |
| [`pg_tviews_value_lock_tag(relation regclass, column_name text, value text)`](#pg_tviews_value_lock_tag) | `bigint` | superuser |
| [`pg_tviews_profile(tview text DEFAULT NULL, fanout_warn bigint DEFAULT 1000)`](#pg_tviews_profile) | `TABLE(…)` | anyone |
| [`pg_tviews_version()`](#version-and-catalog) | `text` | anyone |
| [`pg_tviews_catalog_revision()`](#version-and-catalog) | `integer` | anyone |
| [`contract_version()`](#version-and-catalog) | `integer` | anyone |

"Owner" and "operator" are defined in [Privileges](#privileges). Functions not listed
here are [internal](#internal-functions).

## Naming a TVIEW

Every function acting on one TVIEW takes it as its first parameter, `tview`
([ADR 0211](../adr/0211-api-surface.md)). Functions are named `pg_tviews_<verb>`; a
function acting on every TVIEW ends in `_all` and is an operator's. The names this
rule replaced in 0.1.0-beta.35 are listed in
[Deprecations and removals](../DEPRECATION_WARNINGS.md#renamed-and-removed-in-010-beta35). A TVIEW's table is always `tv_<entity>`, and
an entity names one TVIEW in the whole database, so all these spellings name the same
TVIEW:

| Form | Example |
|---|---|
| the entity | `post` |
| the table | `tv_post` |
| the schema-qualified table | `public.tv_post` |
| quoted | `"public"."tv_post"`, `"tv_post"` |

A schema, when written, must be the TVIEW's; `search_path` plays no part. `tb_` and
`v_` names are never accepted. A name that names no TVIEW fails with `42704` and
`TVIEW <name> does not exist`. Messages name a TVIEW by its table
(`TVIEW public.tv_post created`).

## Creating and changing TVIEWs

The definition is exactly one `SELECT` with a `pk_<entity>` key column; see the
[DDL reference](ddl.md) for what it may contain. `pg_tviews_create` and
`pg_tviews_create_or_replace` take the TVIEW to create in the forms above; an
unqualified new TVIEW goes in `current_schema()`.
`CREATE TABLE tv_<entity> AS SELECT …` is the same as `pg_tviews_create` with no
options, and `CREATE UNLOGGED TABLE tv_<entity> AS SELECT …` the same with
`logged: false`.

A TVIEW is its definition and its options: no setting changes what it is
([ADR 0220](../adr/0220-settings.md)).

### Options

`options` is a JSON object; an unknown key or a value of the wrong type is an error
(`22023`). The options passed are the whole declaration: an option not passed is at
its default, also on an existing TVIEW. `tviews.registry.options` lists every option
of a TVIEW, defaults included.

| Option | Value | Default | Meaning |
|---|---|---|---|
| `logged` | boolean | `true` | LOGGED table (crash-safe, readable on standbys) or UNLOGGED |
| `fillfactor` | integer 10–100 | `85` | heap fillfactor of the table |
| `data_gin_index` | boolean | `false` | GIN index on `data` |
| `group_keys` | object or `null` | `null` | `{"<table>": "<group key column>"}`: an aggregate TVIEW; `null`: a plain one |
| `uncascaded_policy` | `"error"`, `"full_refresh"`, `"warn"` | `"error"` | what a write to a table no cascade reaches does: refuse the TVIEW, refresh it whole, or warn and leave rows stale ([details](ddl.md#tables-no-cascade-reaches)) |
| `uncascaded_tables` | object | `{}` | a policy per table, `{"public.tb_locale": "full_refresh"}`; a table the definition does not read, or whose writes are traced, is refused ([details](ddl.md#a-policy-per-table)) |
| `function_reads` | object | `{}` | the tables each non-immutable function reads, `{"public.label_suffix()": ["public.tb_setting"]}` (`[]` for none); functions are named with their argument types ([details](ddl.md#functions-that-read-tables)) |
| `time_refresh` | `"external"` or `null` | `null` | accept a definition reading the current time; `pg_tviews_refresh_time_dependent()` is called at the boundary ([details](ddl.md#time-dependent-tviews)) |
| `typename` | string or `null` | `null` (the PascalCase of the entity) | the GraphQL type name [`pg_tviews_flush_and_report()`](#pg_tviews_flush_and_report) reports; one TVIEW per name: a name another TVIEW's rows have is refused (`42710`) |
| `settings` | object | `{}` | custom settings pinned in the TVIEW's owner frames, `{"app.locale": "fr-FR"}`: its fill and every refresh read these values, never a session's; only names with a dot, not `pg_tviews.*`, with string values (`22023`) ([details](owner-frame.md#custom-settings)) |

### pg_tviews_create

```text
tviews.pg_tviews_create(tview text, query text, options jsonb DEFAULT '{}') RETURNS text
```

Creates the TVIEW: a backing view `tviews.<schema>__tv_<entity>`, the `tv_<entity>`
table filled from it, its indexes and the triggers on the tables it reads. Takes the
[options](#options) of `pg_tviews_create_or_replace`. Returns
`TVIEW <schema>.tv_<entity> created`. An existing TVIEW is an error (`42P07`); use
`pg_tviews_create_or_replace` to change one.

```sql
SELECT tviews.pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('id', id, 'name', name) AS data
    FROM tb_user $$);

SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user,
           jsonb_build_object('id', p.id, 'title', p.title, 'author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user $$);
```

An aggregate TVIEW has one row per `GROUP BY` key; `group_keys` maps each table the
definition reads to the column holding the group key. See
[Aggregate TVIEWs](../user-guides/aggregate-tviews.md).

```sql
SELECT tviews.pg_tviews_create('tv_user_summary', $$
    SELECT p.fk_user AS pk_user_summary, u.id,
           jsonb_build_object('posts', count(*)) AS data
    FROM tb_post p JOIN tb_user u ON u.pk_user = p.fk_user
    GROUP BY p.fk_user, u.id $$,
    '{"group_keys": {"tb_post": "fk_user", "tb_user": "pk_user"}}');
```

Indexes created on the table:

| Index | Columns | Purpose |
|---|---|---|
| primary key | `pk_<entity>` | row identity |
| `idx_<tv>_id` | `id` | lookup by public UUID |
| `idx_<tv>_<column>_<pk>` | each column the plan looks rows up by (`fk_user` above), then `pk_<entity>` | propagation lookups; without it every cascade step scans the TVIEW |
| `idx_<tv>_data_gin` | `data` (GIN) | only with `data_gin_index`; makes every refresh a non-HOT update |

The table's fillfactor and persistence come from the `fillfactor` and `logged`
options; see [HOT updates](../operations/hot-updates.md) and
[Replication](../operations/replication.md).

### pg_tviews_create_or_replace

```text
tviews.pg_tviews_create_or_replace(tview text, query text, options jsonb DEFAULT '{}')
    RETURNS text  -- 'created' | 'unchanged' | 'altered' | 'replaced' | 'rebuilt'
```

Creates the TVIEW, or brings an existing one to `query` and `options` with the
smallest change: `unchanged`, `altered` (options only), `replaced` (same columns, the
backing view replaced in place) or `rebuilt` (new columns: view and table rebuilt).
The [contract for tools](read-contract.md) states exactly what each outcome changes.
An existing TVIEW marked invalid ([the invalid state](#the-invalid-state)) is then
repaired as by `pg_tviews_reregister`: re-derived, its rows and its readers' rebuilt,
its marks cleared once their causes are gone.
`options` is the whole declaration ([Options](#options)): pass every option the TVIEW
should have. An unqualified name changes the existing TVIEW wherever it lives.

```sql
-- Options only: 'altered'
SELECT tviews.pg_tviews_create_or_replace('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('id', id, 'name', name) AS data
    FROM tb_user $$, '{"fillfactor": 90}');

-- A function reading a table, that table refreshing the TVIEW whole
CREATE TABLE tb_setting (value text NOT NULL);
INSERT INTO tb_setting VALUES (' (draft)');
CREATE FUNCTION public.label_suffix() RETURNS text STABLE LANGUAGE sql
    AS $$ SELECT value FROM public.tb_setting $$;
SELECT tviews.pg_tviews_create_or_replace('tv_label', $$
    SELECT pk_post AS pk_label, id, title || public.label_suffix() AS label
    FROM tb_post $$, '{
      "function_reads": {"public.label_suffix()": ["public.tb_setting"]},
      "uncascaded_tables": {"public.tb_setting": "full_refresh"}}');
```

Switching `logged` rewrites the table under an `ACCESS EXCLUSIVE` lock, like
`ALTER TABLE tv_<entity> SET [UN]LOGGED`, which does the same. Either fills a reset
UNLOGGED TVIEW before it becomes LOGGED.

### pg_tviews_drop

```text
tviews.pg_tviews_drop(tview text, if_exists boolean DEFAULT false,
                      cascade boolean DEFAULT false) RETURNS text
```

Drops the table, its backing view, its triggers and its registration, like
`DROP TABLE tv_<entity>`. With `if_exists`, a missing TVIEW raises a NOTICE and
returns `TVIEW <name> does not exist, nothing dropped`; otherwise it is `42704`.
Without `cascade` the drop is RESTRICT: objects depending on the table (another
TVIEW embedding it, a view) make it fail; with `cascade` they are dropped too.
Returns `TVIEW <schema>.tv_<entity> dropped`.

```sql
SELECT tviews.pg_tviews_drop('tv_label');
SELECT tviews.pg_tviews_drop('tv_nonexistent', if_exists => true);
```

### pg_tviews_reregister

```text
tviews.pg_tviews_reregister(tview text) RETURNS text
```

Re-derives the TVIEW's stored propagation plan
([ADR 0203](../adr/0203-propagation-plan.md)) and its triggers from its definition with
the installed release, without touching its rows, and clears `needs_reregister`.
A TVIEW marked invalid ([the invalid state](#the-invalid-state)) whose causes are gone
is rebuilt with the TVIEWs reading it, and its marks cleared. Returns `reregistered`. It is the repair a write or the health check names when a
TVIEW's plan does not decode. The definition is analyzed in the TVIEW's owner's frame,
whoever calls ([owner frame](../security/architecture.md#owner-frame)).

```sql
SELECT tviews.pg_tviews_reregister('post');
```

### pg_tviews_reregister_all

```text
tviews.pg_tviews_reregister_all(strict boolean DEFAULT false)
    RETURNS TABLE(entity text, status text)
```

`pg_tviews_reregister` for every TVIEW, dependencies first, each in its own
subtransaction: `status` is `reregistered` or the error that stopped it. With
`strict`, it raises at the end when any failed. Run it after
`ALTER EXTENSION pg_tviews UPDATE` when the release notes say so or
`pg_tviews_check_health()` reports TVIEWs to re-register. Operator function.

```sql
SELECT * FROM tviews.pg_tviews_reregister_all();
```

## Refresh and repair

Writes refresh the TVIEWs by themselves. These functions repair an invalid TVIEW
([the invalid state](#the-invalid-state)) and refresh TVIEWs that read the current time.
In replica mode (`session_replication_role = replica`) they are refused (`55000`).

### pg_tviews_refresh

```text
tviews.pg_tviews_refresh(tview text) RETURNS void
```

Rebuilds the TVIEW from its view, then every TVIEW whose view reads it, directly or
through others, dependencies first. Each rebuild is a `TRUNCATE` and an
`INSERT … SELECT` holding an `ACCESS EXCLUSIVE` lock on that TVIEW until the
transaction ends, run as the TVIEW's owner. Requires owning the TVIEW (`42501`).
It repairs a TVIEW marked invalid by writes pg_tviews missed
([the invalid state](#the-invalid-state)) once their cause is gone, and refuses
(`55000`) while it is not, or when the TVIEW needs `pg_tviews_reregister`.

```sql
SELECT tviews.pg_tviews_refresh('user');   -- tv_user, then tv_post, which embeds it
```

### The invalid state

A TVIEW whose rows `pg_tviews` can no longer vouch for is **invalid**: every read
of its table (a query, a view, a function, a prepared statement, a cursor) raises
`55000`, naming why and what repairs it, instead of serving stale rows. A TVIEW
reading an invalid TVIEW is invalid too, without a mark of its own: repairing the
one marked repairs both. `tviews.registry.invalid` lists each TVIEW's marks.

| Cause | Set by | Maintained meanwhile | Repaired by |
|---|---|---|---|
| `triggers_disabled` | `ALTER TABLE … DISABLE TRIGGER` (`ALL`, `USER`, or a pg_tviews trigger by name) on a table the TVIEW reads, one of its partitions, or the TVIEW's own table | yes | `pg_tviews_refresh`, once every pg_tviews trigger fires again (refused while one is off) |
| `subscribed` | a logical replication subscription writing a table the TVIEW reads | yes | `pg_tviews_refresh`, once the table left the subscription |
| `refused` | a rule of this release refusing the definition | no: writes skip it | `pg_tviews_reregister`, once the definition passes |
| `unbound` | a restored catalog row whose plan names another database's objects | no: writes skip it | `pg_tviews_reregister` |
| `reset` (derived, not stored) | an UNLOGGED TVIEW emptied by a crash or a promotion | — | the next write to a table it reads, or `pg_tviews_refresh` |

The repair rebuilds the TVIEW and every TVIEW reading it, and clears exactly the
marks whose cause is gone, in one transaction. It locks the tables the TVIEW reads
in `SHARE UPDATE EXCLUSIVE` mode, which a concurrent `DISABLE TRIGGER` waits for
and writers do not. A query whose snapshot predates a repair still raises: its
snapshot sees the stale rows.

`COPY tv_x TO` is not a query and is not checked, so a plain `pg_dump` works on an
invalid TVIEW; `pg_dump --inserts`, `COPY (SELECT …) TO` and a logical replication
table sync with a row filter are queries, and fail. `EXPLAIN` without `ANALYZE`
runs nothing and is not checked.

### pg_tviews_refresh_time_dependent

```text
tviews.pg_tviews_refresh_time_dependent(tview text DEFAULT NULL) RETURNS SETOF text
```

Brings up to date the TVIEWs whose definitions read the current time
(`tviews.registry.time_dependent`): `tview`, or every such TVIEW the caller owns, in
the caller's transaction. Each TVIEW's rows are compared with its view's, as its
owner and without a lock, and the rows that differ are refreshed through the flush,
as a write's are, under their value locks; the TVIEWs reading them follow. Each
records the instant it was brought to, `tviews.registry.time_boundary`. Returns the
TVIEWs refreshed, dependencies first. A TVIEW that reads no time is `22023`.
Called with no TVIEW by a role that does not own every time-dependent TVIEW, it
refreshes those it owns and names the others in a WARNING.
`pg_tviews_refresh_time_dependent_all(tview)`, an operator's, refreshes them whoever
owns them, each as its owner ([operator role](../user-guides/operators.md#operator-role)).
Call it at the boundary the rows depend on, from pg_cron or the application
([Time-dependent TVIEWs](ddl.md#time-dependent-tviews)).

```sql
SELECT tviews.pg_tviews_create_or_replace('tv_recent_post', $$
    SELECT pk_post AS pk_recent_post, id,
           jsonb_build_object('title', title, 'today', CURRENT_DATE) AS data
    FROM tb_post $$, '{"time_refresh": "external"}');
SELECT * FROM tviews.pg_tviews_refresh_time_dependent();
```

### pg_tviews_time_boundary

```text
CALL tviews.pg_tviews_time_boundary()
```

The time refresh of every time-dependent TVIEW the caller owns, one transaction each,
dependencies first: `pg_tviews_refresh_time_dependent(<tview>)`, then `COMMIT`. A
writer waits at most for the rows of the TVIEW being refreshed. The others are named in a
WARNING. `CALL tviews.pg_tviews_time_boundary_all()`, an operator's, refreshes every
time-dependent TVIEW, each as its owner. A procedure: `CALL`
it outside a transaction block, from pg_cron or the application
([Time-dependent TVIEWs](ddl.md#time-dependent-tviews)).

### pg_tviews_refresh_all

```text
tviews.pg_tviews_refresh_all() RETURNS jsonb
```

Rebuilds every TVIEW once, dependencies first, each as its owner, and leaves nothing
queued. Returns `{"refreshed_count", "order", "duration_ms"}` and refuses to run while
refresh is suspended (`55000`). Operator function.

```sql
SELECT tviews.pg_tviews_refresh_all() ->> 'refreshed_count' AS refreshed;
```

### pg_tviews_show_cascade_path

```text
tviews.pg_tviews_show_cascade_path(tview text)
    RETURNS TABLE(depth integer, entity text, depends_on text)
```

The TVIEW at depth 0, then the TVIEWs that read it, with their depth: what
`pg_tviews_refresh(tview)` rebuilds. Requires owning the TVIEW.

```sql
SELECT * FROM tviews.pg_tviews_show_cascade_path('user');
```

### pg_tviews_show_mapping_query

```text
tviews.pg_tviews_show_mapping_query(tview text, base_table oid) RETURNS text
```

The query that maps the rows a statement changed in `base_table`, read from a
relation named `pg_tviews_delta`, to keys of `tview`, from the TVIEW's stored plan.
NULL when writes to that table do not map through a query of their own (a table
propagated through an embed, or one refreshing every key), or when the TVIEW does not
read the table. Requires owning the TVIEW. See
[How a write finds the TVIEW rows to refresh](ddl.md#how-a-write-finds-the-tview-rows-to-refresh).

```sql
SELECT tviews.pg_tviews_show_mapping_query('tv_user_summary', 'tb_post'::regclass);
-- SELECT DISTINCT "fk_user" FROM pg_tviews_delta
```

### pg_tviews_show_read_sets

```text
tviews.pg_tviews_show_read_sets(tview text, base_table oid)
    RETURNS TABLE(column_name text, query text)
```

What a refresh of `tview`'s rows reads of `base_table`, from the TVIEW's stored plan:
for each column of the table its mapping joins on, the query from the TVIEW's keys
(`$1`, an array of its identity's type) to the values that column is compared with.
A refresh takes a shared lock on each value before it computes the rows; a write to
the table takes an exclusive lock on its rows' values of the column
([Concurrency](../concurrency.md)). `column_name` and `query` are NULL when the table
is joined by no equality: the table is locked as a whole. No rows when writes to the
table map through no query of their own. Requires owning the TVIEW.

```sql
SELECT * FROM tviews.pg_tviews_show_read_sets('tv_post', 'tb_user'::regclass);
--  column_name | query
--  pk_user     | SELECT DISTINCT (o1.fk_user)::pg_catalog.text FROM public.tb_post o1
--              |   WHERE o1.pk_post OPERATOR(pg_catalog.=) ANY ($1::pg_catalog.int8[])
```

### pg_tviews_ensure_propagation_indexes

```text
tviews.pg_tviews_ensure_propagation_indexes(tview text,
                                            dry_run boolean DEFAULT false) RETURNS SETOF text
tviews.pg_tviews_ensure_propagation_indexes_all(dry_run boolean DEFAULT false) RETURNS SETOF text
```

Creates the missing propagation index of every column the plan looks the TVIEW's rows
up by: of `tview`, or of every TVIEW with the `_all` form. A column counts as covered
when any index leads with it. Returns one `CREATE INDEX IF NOT EXISTS …` per missing
index, executed unless `dry_run`. Idempotent. On large tables, take the dry-run output
and run it with `CREATE INDEX CONCURRENTLY`. The one-TVIEW form requires owning it;
`pg_tviews_ensure_propagation_indexes_all` is an operator function.

```sql
SELECT * FROM tviews.pg_tviews_ensure_propagation_indexes('post', dry_run => true);
SELECT * FROM tviews.pg_tviews_ensure_propagation_indexes_all(dry_run => true);
```

### pg_tviews_resolve

```text
tviews.pg_tviews_resolve(tview text) RETURNS text
```

The entity a TVIEW name names, in any of the [accepted forms](#naming-a-tview); `42704`
when it names no TVIEW. For tools that key on the entity.

```sql
SELECT tviews.pg_tviews_resolve('public.tv_post');   -- post
```

## Suspending refresh

```text
tviews.pg_tviews_suspend_triggers() RETURNS void
tviews.pg_tviews_resume_triggers() RETURNS void
tviews.pg_tviews_show_suspended() RETURNS text[]
```

`pg_tviews_suspend_triggers()` defers refreshes for a bulk load; calls nest and roll
back with a savepoint. When the outermost `pg_tviews_resume_triggers()` runs, every
TVIEW changed while suspended, and every TVIEW reading one of them, is brought to its
view: rebuilt (`TRUNCATE`) when the caller has the privileges of its owner, otherwise
row by row, without blocking its readers.
Resume without suspend is `55000`. Suspension ends with the transaction: an explicit
`COMMIT` statement catches up the same way. An implicit commit cannot (several
statements sent as one query string, a `COMMIT` inside a procedure): while writes are
suspended it fails with `55000` and the transaction rolls back, so a procedure resumes
before it commits. `pg_tviews_show_suspended()` lists the TVIEWs changed so far (an
empty array when none yet), and is NULL when the transaction is not suspended:
`pg_tviews_show_suspended() IS NOT NULL` tells whether it is.

```sql
BEGIN;
SELECT tviews.pg_tviews_suspend_triggers();
INSERT INTO tb_post (fk_user, title) SELECT 2, 'Bulk ' || g FROM generate_series(1, 1000) g;
SELECT tviews.pg_tviews_show_suspended();
SELECT tviews.pg_tviews_resume_triggers();
COMMIT;
```

## Change reports

### pg_tviews_flush_and_report

```text
tviews.pg_tviews_flush_and_report(max_entities integer DEFAULT 500,
                                  include_data boolean DEFAULT true,
                                  reset boolean DEFAULT true,
                                  types text[] DEFAULT NULL) RETURNS jsonb
```

Flushes the queue, then reports the TVIEW rows this transaction changed, for a GraphQL
cascade response: each entry carries its type name, `id` and (with `include_data`) the
row's `data`; a deleted entry is `{"__typename", "id"}`. The type name is the TVIEW's
`typename` option, or the PascalCase of its entity. Past `max_entities` entries,
or past the 10,000 changed rows a transaction journals, `truncated` is true and
`invalidated_types` lists the types left out. A type whose rows were not journaled one
by one (rebuilt or refilled in the transaction, or past the 10,000 journaled rows)
stands for all its rows: without `include_data` none of them is listed, since a row
journaled before a rebuild may no longer exist; with it, each listed row is read as it is
now. With `reset`, the next call reports only
later changes; a reset made in a subtransaction that rolls back is undone. With `types`
(type names), only rows of those types are reported and counted against
`max_entities`; the other changed types are listed in `omitted_types`; an unknown name
fails with `22023`. Rows of a TVIEW the caller may not read (no table-level `SELECT` on
it, or no `USAGE` on its schema), or of a TVIEW dropped since, are left out the same way,
asked for or not, and its type listed in `omitted_types`: the report discloses no more
than reading the TVIEWs would, and never fails on one the caller may not read. Under row
security, a changed row is listed only when a read as the caller returns it, with or
without `include_data`; deleted rows cannot be read any more. Every other change of a
readable TVIEW is listed or its type is in `invalidated_types`: a row under row security
the caller does not read back, deleted or not, names its type, never itself. When the rows were
written with `pg_tviews.publish_changes =
'rows'`, `collections` names the collections they left or joined, as the change feed's
`c` does: `{"Comment.fk_post": [<post id>, …]}`, ids in text order. A collection is
listed when the caller may read its child TVIEW without row security and its parent
TVIEW, and a read as the caller returns every parent it names; otherwise its child type
is in `invalidated_types`. A child type in `invalidated_types` (rows left out, a parent
the feed cannot list, or one the caller cannot read) stands for all its collections,
which are then not listed. Otherwise the key is absent: nothing was
captured. See [GraphQL cascade](../user-guides/graphql-cascade.md).

```sql
BEGIN;
UPDATE tb_user SET name = 'Alice B.' WHERE pk_user = 1;
SELECT tviews.pg_tviews_flush_and_report(include_data => false);
COMMIT;
```

## Storage, replication and recovery

```text
tviews.pg_tviews_show_replication()
    RETURNS TABLE(entity text, persistence text, replica_readable boolean,
                  is_empty boolean, needs_rebuild boolean)
tviews.pg_tviews_rebuild_all(only_empty boolean DEFAULT true) RETURNS TABLE(entity text, rows_inserted bigint)
```

- TVIEWs are LOGGED unless declared `logged: false`. Switch one with the `logged`
  option or `ALTER TABLE tv_<entity> SET [UN]LOGGED`.
- `pg_tviews_show_replication` reports every TVIEW, `replica_readable` true for a
  LOGGED one, and is safe on a standby. `is_empty` is answered as the caller reads
  the `tv_*` table: it is NULL unless the caller has `SELECT` on the table and
  `USAGE` on its schema, and no row security applies to its reads.
- `pg_tviews_rebuild_all` refills the UNLOGGED TVIEWs a crash restart, promotion or
  restore reset (`needs_rebuild`; every TVIEW with `only_empty => false`),
  dependencies first, each as its owner, and reports the rows each one inserted
  (`rows_inserted`: a full rebuild inserts every row of the view); it refuses to run
  during recovery. A TVIEW that is merely empty is not a reset one (its first write
  refills it if its view computes rows it lacks). Operator function: the caller needs
  no privilege on the `tv_*` tables.
- After a crash restart or a promotion, a background worker does the same in every
  database listed by `pg_tviews.auto_rebuild_databases` (`*`, the default: all). A
  reset TVIEW not yet refilled is filled by its first write.
- `needs_rebuild` is true for an UNLOGGED TVIEW missing from `tviews.pg_tview_valid`,
  the UNLOGGED table that a reset empties together with the TVIEWs
  ([Replication](../operations/replication.md#refilling-after-promotion-a-crash-or-a-restore)).

```sql
SELECT * FROM tviews.pg_tviews_show_replication();
SELECT * FROM tviews.pg_tviews_rebuild_all();
```

See [Replication](../operations/replication.md).

### pg_tviews_move_settled

```text
tviews.pg_tviews_move_settled(tview text DEFAULT NULL, max_rows integer DEFAULT 10000) RETURNS bigint
```

Moves settled rows of a tiered TVIEW ([Storage tiers](ddl.md#storage-tiers)) from its hot
partition to its cold one: up to `max_rows` per TVIEW, in identity order, for `tview` or,
with NULL, for every tiered TVIEW the caller has the owner's privileges of. Returns how
many rows it moved. It never waits: a row another transaction holds, and a TVIEW under a
full refresh, are skipped until the next call; an invalid TVIEW is not moved. A move
changes no content: no reader recomputes, nothing is published, no report row is added,
and `tviews.stats` counts only `demotions`. `tview` not tiered and `max_rows` below 1 are
`22023`. Revoked from PUBLIC: grant it to the role that schedules it.

```sql fragment
SELECT tviews.pg_tviews_move_settled();                    -- every tiered TVIEW
SELECT tviews.pg_tviews_move_settled('app.tv_order', 500);  -- one, 500 rows at most
```

## Monitoring

### pg_tviews_check_health

```text
tviews.pg_tviews_check_health()
    RETURNS TABLE(status text, component text, message text, severity text)
```

One row per check. `status` is `OK`, `WARNING` or `ERROR`; `severity` is `info`,
`warning` or `error`; `component` is one of `extension`, `catalog`, `metadata`,
`plans` (stored plans that do not decode), `columns` (column numbers a plan holds that
no longer match the table), `seq_scans`, `freshness`, `function_paths`, `owner_reads`,
`tv_policies`, `frame_settings`, `full_refresh_routes`, `tv_writers`, `tier_grants`,
`tier_partitions`, `tier_placement`, `tier_identity`, `tv_triggers`, `change_feed`,
`time_handoff`, `reregister` (TVIEWs marked `needs_reregister`: an `ERROR`), `invalid`
(TVIEWs marked invalid, and those reading one, refusing reads: an `ERROR`), `triggers` and
`tviews`. A check
that cannot run is an `ERROR` row.

`function_paths` is an `ERROR` listing the functions a TVIEW's refresh runs (those its
definition calls, through operators, aggregates and views, and the user triggers on its
table) whose `search_path` setting does not end in `pg_temp`, with the setting that
fixes each. Creating or replacing such a TVIEW is refused (`42P13`); one registered
before the rule stays, and is reported here and warned about whenever it is re-derived.

`frame_settings` lists, per TVIEW, the custom settings its definition reads by name and the
value its refreshes read (its `settings` option's, else the server's, the database's or `ALTER
ROLE ALL`'s), never a session's; a `WARNING` when one is unset there.

`full_refresh_routes` lists, per TVIEW a write refreshes in full (a table no cascade reaches,
under the `full_refresh` policy), the relations that refresh locks as a whole: the tables it
joins and the TVIEWs it embeds. A write by a role other than the owner that may not write
(`INSERT` or `UPDATE`) each of them is refused with `42501` before any lock is taken, since the
lock would block that relation's writers to the end of the writer's transaction.

`tv_writers` is a `WARNING` listing, per TVIEW table, each role other than its owner
granted `INSERT`, `UPDATE`, `DELETE` or `TRUNCATE` on it (`PUBLIC` included). pg_tviews is a
TVIEW table's only writer and its guard refuses every other write: revoke them.

`tier_grants` is a `WARNING` listing, per partition of a tiered TVIEW (`__hot`, `__cold`),
each role other than its owner holding a privilege on it. A TVIEW is read through its table,
where its grants and row security apply. pg_tviews refuses a `GRANT` naming a partition and
takes back what a blanket one (`ON ALL TABLES IN SCHEMA`) or default privileges give it,
so one found here was granted with its hook off: revoke it.

`tier_partitions` is an `ERROR` naming each tiered TVIEW missing its `__hot` or `__cold`
partition, dropped or detached with pg_tviews' hook off: its rows of that tier have nowhere to
go. Drop the TVIEW and create it again.

`tier_placement` is a `WARNING` naming each tier partition or index outside its declared
tablespace: `__hot` in the table's (`tablespace`), every index in its primary key's
(`index_tablespace`). The cold partition's place is `cold_tablespace` itself, which the
registry reads there.

`tier_identity` is an `ERROR` naming each tiered TVIEW with an identity that has a row in both
tiers, which pg_tviews' key locks prevent. It reads from the hot partition, probing the cold
one's primary key: its cost follows the hot tier, never a scan of the cold one. A TVIEW the
caller may not read whole is listed as not checked (a `WARNING`).

`tv_triggers` is a `WARNING` naming each user trigger or rule on a TVIEW table (not
pg_tviews' own triggers): it changes what pg_tviews writes there.

`change_feed` is `OK` while `pg_tviews.publish_changes` is `off` or `types`. With `rows`, it
is a `WARNING` naming each login role, not a superuser, that may connect to the database
but not `SELECT` a TVIEW, with the TVIEWs: `LISTEN` takes no privilege, so it receives the
keys of their changed rows.

`time_handoff` counts the keys written across a time boundary by a transaction older
than it, which the drain worker refreshes again once that transaction commits: `OK`
while there are none or the oldest is under a minute old, then a `WARNING` (the worker
did not run; the next time refresh of each TVIEW refreshes its keys).

`owner_reads` is an `ERROR` listing the TVIEWs read for by a role that may no longer read
what it reads: the TVIEW's owner or the owner of a view it reads through, lacking
`SELECT` on a relation or `USAGE` on its schema (a privilege revoked after the create).
Such a TVIEW's next refresh fails, and re-deriving it (`pg_tviews_reregister()`, every
update) refuses it (`42501`): grant each privilege named, or drop the TVIEW.

`freshness` compares each TVIEW's stored rows with what its definition yields, as the
TVIEW's owner, both sides in one statement, by binary image. A TVIEW (and each table its
key comes from) under 1,000 rows is compared whole; a larger one by a sample: up to 32
keys drawn from the TVIEW's table and 32 from those tables (`TABLESAMPLE SYSTEM`, sized
from their statistics), so a TVIEW emptied by hand is found too. A sample misses a single
stale row of a large TVIEW: [`pg_tviews_verify`](#pg_tviews_verify) compares every row.
A difference is an `ERROR` naming each TVIEW and up to five keys; `OK` says how many rows
were compared whole and how many keys were sampled. Work the calling transaction queued
is refreshed first, as a read of a TVIEW does. Not compared, and listed with the reason:
`time-dependent` (its rows change at each boundary, until the time refresh), `unlogged,
refill pending` (an UNLOGGED TVIEW PostgreSQL reset; its next write refills it),
`re-registration pending`, `invalid` and an owner that may not read what the TVIEW reads
(reported by `reregister`, `invalid` and `owner_reads`), and
`pending in this transaction` (the caller suspended refresh). A TVIEW the caller may not be
told about is listed as `owner's privileges required`, and makes the row a `WARNING`: a
TVIEW is compared for a caller that has its owner's privileges, or that may read the whole
TVIEW table (`SELECT` on it, `USAGE` on its schema, and no row security applying to the
caller). On a standby in recovery nothing is read. On 20 TVIEWs of 100,000 rows each, the
whole health check takes about 0.1 s.

`seq_scans` is a `WARNING` listing the TVIEWs whose mapping query (how writes to a base
table map to TVIEW keys) plans a sequential scan of a table above 1,000 estimated rows.
It is planned again on each call, with the current indexes and statistics, so an index
dropped after registration is reported.

```sql
SELECT component, status, message FROM tviews.pg_tviews_check_health()
WHERE status <> 'OK';
```

### pg_tviews_verify

```text
tviews.pg_tviews_verify(tview text) RETURNS TABLE(key text, stored jsonb, defined jsonb)
```

Every row of the TVIEW whose stored image differs from what its definition yields: its
key, the stored row and the defined row as `jsonb`, `NULL` for the side that has none (a
row the TVIEW lacks, or one it should no longer hold). Compares the whole TVIEW as its
owner, in one statement: about the read of one full refresh (1,000,000 rows in about 1 s,
where the refresh takes about 5 s). Requires owning the TVIEW (`42501`). No rows means the
TVIEW holds exactly what its definition yields; `pg_tviews_refresh` repairs one that does
not.

```sql
SELECT * FROM tviews.pg_tviews_verify('post');
```

### tviews.stats and pg_tviews_reset_stats

```text
tviews.stats  -- view: schema, name, entity, view_recomputes, noop_skipped,
              --   patch_captured, patch_applied, patch_fallbacks, propagation_pruned,
              --   rows_written, rows_deleted, full_refreshes, refresh_ms,
              --   stats_reset, untracked, promotions, demotions, rows_hot,
              --   rows_cold, settled_hot (the last five for a tiered TVIEW)
tviews.pg_tviews_reset_stats(tview text) RETURNS void
tviews.pg_tviews_reset_stats_all() RETURNS void
```

Refresh statistics per TVIEW of the database, readable from any session by any role
([ADR 0221](../adr/0221-observability.md)). Counters are cumulative since the server
started or the TVIEW's last reset, and counted when each transaction ends. They live in
shared memory (4096 TVIEWs per cluster): reading the view without
`shared_preload_libraries = 'pg_tviews'` fails with a hint, and a TVIEW that finds the
table full is `untracked`, with NULL counters (dropping a TVIEW, or its database, frees
its slot). The columns are described in the
[contract for tools](read-contract.md#tviewsstats).
`pg_tviews_reset_stats` zeroes one TVIEW and requires owning it;
`pg_tviews_reset_stats_all` zeroes every TVIEW of the database and is an operator
function.

```sql
SELECT entity, view_recomputes, rows_written, full_refreshes FROM tviews.stats
ORDER BY entity;
SELECT tviews.pg_tviews_reset_stats('post');
```

### pg_tviews_show_queue

```text
tviews.pg_tviews_show_queue() RETURNS jsonb
```

Counters of the calling backend, for debugging. Queue, flush and cache counters cover
the current transaction; the `direct_patch_*`, `view_recomputes`,
`refresh_noop_skipped`, `catalog_lookups`, `plans_prepared`, `per_execution_plans` and `propagation_pruned` counters accumulate
over the session. Read it from the session doing the writes: another session sees its
own, usually zero. Per-TVIEW counters for every session are in `tviews.stats`.
`queued` lists the keys queued in the transaction; it is empty between statements,
since every statement flushes. It lists only the keys of TVIEWs the caller may read
(`SELECT` on the `tv_*` table and `USAGE` on its schema) with no row security applying to
the caller; the types of the others are in `omitted_types`. `queue_size` counts every
key.

| Key | Meaning |
|---|---|
| `queue_size` | refreshes queued now |
| `flushes` | flushes that refreshed something in this transaction |
| `total_refreshes` | TVIEW rows refreshed by flushes |
| `total_iterations`, `max_iterations` | propagation rounds in all flushes, and in the longest |
| `total_timing_ms` | time spent flushing |
| `graph_cache_hits`, `graph_cache_misses`, `graph_cache_hit_rate` | dependency-graph cache |
| `table_cache_hits`, `table_cache_misses`, `table_cache_hit_rate` | catalog-row cache |
| `direct_patch_captured`, `direct_patches_applied`, `direct_patch_fallbacks` | direct patches captured, applied, and fallen back to a recompute |
| `view_recomputes` | rows recomputed from the backing view |
| `refresh_noop_skipped` | recomputed rows not rewritten because their content was unchanged |
| `catalog_lookups` | catalog reads by writes (TVIEWs' catalog rows, mapping-query names, columns, keys); none on a warm write |
| `plans_prepared` | statements the backend prepared and kept: refresh statements and catalog reads, each once per backend, again after its plan was freed for the budget |
| `kept_plans`, `kept_plan_bytes` | the plans the backend keeps now and the memory they took when prepared: at most 64 MB, the least recently used freed first |
| `per_execution_plans` | lookups planned at their execution: those by more than 128 keys, and statements compared with the latest snapshot without a kept plan ([how statements are planned](../benchmarks/write-path.md#how-pg_tviews-plans-its-statements)) |
| `propagation_pruned` | cascades skipped because the changed columns are not read by the parent |
| `value_locks`, `value_lock_escalations` | value and key locks this transaction took, and relations it locked in place of their values ([Concurrency](../concurrency.md)) |
| `value_lock_waits`, `value_lock_wait_ms` | of those, the locks that weren't granted at once, and the time spent waiting for them |
| `queued` | the keys queued in the transaction, as `[{"entity": …, "pk": …}, …]` |
| `omitted_types` | the GraphQL type names of queued TVIEWs whose keys `queued` leaves out; absent when none is |

```sql
BEGIN;
UPDATE tb_post SET title = 'Hello again' WHERE pk_post = 1;
SELECT tviews.pg_tviews_show_queue() ->> 'flushes' AS flushes;
SELECT tviews.pg_tviews_show_queue() -> 'queued';
COMMIT;
```

### pg_tviews_count_feed_gaps

```text
tviews.pg_tviews_count_feed_gaps() RETURNS bigint
```

The transactions the cluster committed without publishing their changes on the
[change feed](../user-guides/change-feed.md), the NOTIFY queue being over 90 % full,
since the server started. Monotonic; any session reads it. A listener reads it when it
connects and on each heartbeat, and evicts everything when it moved
([gaps](../user-guides/change-feed.md#gaps-while-connected)). Without
`shared_preload_libraries = 'pg_tviews'` nothing is counted and it fails with `55000`.

### pg_tviews_value_lock_tag

```text
tviews.pg_tviews_value_lock_tag(relation regclass, column_name text, value text) RETURNS bigint
```

The `objid` of the value lock on `value` of `column_name` of `relation` (a table a
TVIEW reads; a partitioned table's root), or, with `column_name` NULL, of the key
`value` of the TVIEW table `relation` while a row is being created, to match against
`pg_locks` ([Concurrency](../concurrency.md)). A value lock's tag is a hash keyed with
a secret the server makes at start, so that no other role can tell which value a lock
is on: `EXECUTE` is revoked from `PUBLIC`, and a caller that is not a superuser gets
`42501`. A column `relation` lacks is `22023`.

```sql
SELECT l.pid, l.mode, l.granted
FROM pg_locks l
WHERE l.locktype = 'advisory' AND l.objsubid = 21622
  AND l.objid::bigint = tviews.pg_tviews_value_lock_tag('tb_user', 'pk_user', '1');
```

### pg_tviews_profile

```text
tviews.pg_tviews_profile(tview text DEFAULT NULL, fanout_warn bigint DEFAULT 1000)
    RETURNS TABLE(entity text, schema text, name text, persistence text,
                  replica_readable boolean, rows_estimate bigint, heap_bytes bigint,
                  index_bytes bigint, toast_bytes bigint, avg_row_width integer,
                  data_avg_width integer, fillfactor integer, n_tup_upd bigint,
                  n_tup_hot_upd bigint, hot_ratio double precision, n_dead_tup bigint,
                  last_vacuum timestamptz, last_autovacuum timestamptz,
                  all_visible_fraction double precision, unused_indexes text[],
                  missing_propagation_indexes text[], fanout jsonb, warnings text[])
```

The per-TVIEW physical health report (`tview`, or every TVIEW when NULL); see
[profile.md](profile.md).

```sql
SELECT entity, persistence, hot_ratio, warnings FROM tviews.pg_tviews_profile();
```

### Version and catalog

```text
tviews.pg_tviews_version() RETURNS text            -- the library version
tviews.pg_tviews_catalog_revision() RETURNS integer  -- catalog revision of the installed extension SQL
tviews.contract_version() RETURNS integer           -- version of the read contract (3)
```

```sql
SELECT tviews.pg_tviews_version(), tviews.pg_tviews_catalog_revision(),
       tviews.contract_version();
```

## Privileges

pg_tviews follows the rules of `ALTER TABLE` and `REFRESH MATERIALIZED VIEW`
([ADR 0136](../adr/0136-tool-facing-surface.md), last amendment).

- **Owner.** Every function that acts on one TVIEW requires owning its `tv_*` table:
  being its owner or a member of the owning role, or of the role that owns the
  extension (superusers pass). The check runs before any lock is taken. Anyone else
  gets SQLSTATE `42501` (`must be owner of TVIEW tv_<entity>`). This covers
  `pg_tviews_create_or_replace` (on an existing TVIEW), `pg_tviews_drop`,
  `pg_tviews_reregister`, `pg_tviews_refresh`, `pg_tviews_refresh_time_dependent`,
  `pg_tviews_ensure_propagation_indexes`, `pg_tviews_reset_stats`, `pg_tviews_verify`, and
  the functions showing one TVIEW's internals: `pg_tviews_show_cascade_path`,
  `pg_tviews_show_mapping_query` and `pg_tviews_show_read_sets`.
- **Creators.** A creator without `CREATE` on pg_tviews' schema is granted it for the
  statement that creates (or renames) its backing view, and loses it right after. Such
  grants take turns: two creators at once wait for each other (an advisory lock with
  `objsubid` 21626 on the schema, held to the end of the transaction), where the second
  used to fail with `XX000` ("tuple concurrently updated"). Another change of the
  schema's row at the same moment (an administrator's `GRANT … ON SCHEMA tviews`,
  `ALTER SCHEMA tviews OWNER TO`) does not take the lock and can still meet that error:
  retry it.
- **Rebuilds run as the TVIEW's owner.** Every refresh, single or bulk, reads the
  backing view and writes the `tv_*` table as the owner of that `tv_*` table, in a
  security-restricted operation with `search_path = pg_catalog, pg_temp` and fixed
  rendering settings (`TimeZone` `UTC`, `DateStyle` `ISO, YMD`). A function the
  backing view calls never runs with the caller's privileges.
- **Operator.** The functions acting on every TVIEW end in `_all` and are revoked
  from `PUBLIC`: `pg_tviews_refresh_all()`, `pg_tviews_rebuild_all(boolean)`,
  `pg_tviews_reregister_all(boolean)`,
  `pg_tviews_ensure_propagation_indexes_all(boolean)` and
  `pg_tviews_reset_stats_all()`, with the internal `pg_tviews_invalidate_caches(oid)`
  and `pg_tviews_audit_write(jsonb)`. Superusers and the extension's owner may run
  them; any other role needs `GRANT EXECUTE` (an operator role, see
  [Operator role](../user-guides/operators.md#operator-role)).
  `pg_tviews_reregister_all` also checks ownership of each TVIEW it touches.
- **Writing.** A write to a table a TVIEW reads needs what the write needs without
  pg_tviews: the DML privilege on that table and `USAGE` on its schema, plus `USAGE`
  on `tviews`. Nothing else, whatever TVIEWs exist in other schemas and whatever the
  write cascades into: the cascade refreshes each TVIEW as its owner, the catalog is
  readable by every role, and no catalog read on the write path resolves an object
  by name (which would check `USAGE` on that object's schema). The same holds for an
  explicit `COMMIT`, `pg_tviews.publish_changes`, `pg_tviews_count_feed_gaps()`,
  `tviews.registry` and `pg_tviews_flush_and_report(include_data => false)`. With
  `include_data` (the default), the report reads each reported row's `data` as the
  caller. Whatever a function returns about rows (the report, `pg_tviews_show_queue`,
  `pg_tviews_show_replication`) comes only from `tv_*` tables the caller may read:
  `SELECT` on the table and `USAGE` on its schema; under row security, only the rows a
  read as the caller returns, or nothing. The others are left out, never an error
  ([caller visibility](../security/architecture.md#caller-visibility)).
- **Creating** a TVIEW requires `CREATE` on the schema of its `tv_*` table, and
  `TRIGGER` on every table its definition reads, another role's `tv_*` table included;
  the caller becomes its owner.
- **Reading.** `tviews.registry` and `tviews.stats` are readable by any role.
- **Errors.** An error raised while work runs as a TVIEW's owner reaches a caller
  without the owner's privileges with its SQLSTATE and condition only; the server log
  has it whole.

A role that owns nothing is refused, and an operator is refused acting on one TVIEW
it does not own:

```sql
CREATE ROLE api_doc_operator;
GRANT EXECUTE ON FUNCTION tviews.pg_tviews_refresh_all() TO api_doc_operator;
SET ROLE api_doc_operator;
SELECT tviews.pg_tviews_refresh_all() ->> 'refreshed_count' AS refreshed;  -- allowed
DO $$
BEGIN
    PERFORM tviews.pg_tviews_refresh('post');                             -- not the owner
EXCEPTION WHEN insufficient_privilege THEN
    RAISE NOTICE '%', SQLERRM;                                            -- must be owner of TVIEW tv_post
END $$;
RESET ROLE;
DROP OWNED BY api_doc_operator;
DROP ROLE api_doc_operator;
```

## Errors

Every pg_tviews error carries a specific SQLSTATE, a one-line message, the query or
definition in `DETAIL` and the fix in `HINT`. Every message is listed in the
[error reference](../error-reference.md).

| SQLSTATE | Condition name | Raised when |
|---|---|---|
| `42704` | `undefined_object` | a `tview` argument names no TVIEW (`pg_tviews_drop` without `if_exists`, …); option `tablespace` or `index_tablespace` names no tablespace |
| `42P07` | `duplicate_table` | the TVIEW already exists (`pg_tviews_create`, `CREATE TABLE tv_* AS`) |
| `42710` | `duplicate_object` | another TVIEW's rows already have the GraphQL type name (`pg_tviews_create`, `pg_tviews_create_or_replace`) |
| `42601` | `syntax_error` | the definition does not parse, or is more than one `SELECT` |
| `0A000` | `feature_not_supported` | a definition pg_tviews cannot maintain: a composite or expression `DISTINCT ON` key, a table read with its inheritance children, a table a logical replication subscription writes, nesting over 32 query levels, a `CREATE TABLE tv_* AS` form it cannot turn into a TVIEW, … ([Supported shapes](shapes.md)); `ALTER … SET TABLESPACE` of a TVIEW's table or of its indexes ([Tablespaces](ddl.md#tablespaces)) |
| `42804` | `datatype_mismatch` | a `pk_<entity>` that is not an integer, or an `id` that is not a `uuid` ([Keys](ddl.md#keys)) |
| `42501` | `insufficient_privilege` | the caller does not own the TVIEW, or may not execute the function; a creator without `TRIGGER` on a table the definition reads; a temporary relation or type of the session named like one a TVIEW's owner resolves; an owner without `CREATE` on the tablespace an option names |
| `42P13` | `invalid_function_definition` | a function the TVIEW's refresh runs (one its definition calls, a trigger on its table) sets a `search_path` that does not end in `pg_temp` |
| `42P17` | `invalid_object_definition` | TVIEWs would read each other in a cycle |
| `42703` | `undefined_column` | a required column (`pk_<entity>`, …) is missing |
| `54001` | `statement_too_complex` | a flush over 1,000 entity batches (a loop: a trigger on a TVIEW table writing back what the refresh reads), or backing views nested more than 64 deep |
| `54000` | `program_limit_exceeded` | refresh queue backpressure (`pg_tviews.max_queue_size`), a statement's refresh over `pg_tviews.max_refresh_rows`, or more rows linked in one transaction than a role without `INSERT` or `UPDATE` on a table a TVIEW reads may lock one by one |
| `55000` | `object_not_in_prerequisite_state` | the library is not in `shared_preload_libraries`, resume without suspend, refresh-all while suspended, a commit with refresh work still queued, an implicit commit with suspended writes, a write a TVIEW's stored mapping cannot follow because a relation it reads no longer exists (`pg_tviews_reregister` re-derives it) |
| `25000` | `invalid_transaction_state` | `PREPARE TRANSACTION` of a transaction that refilled a reset UNLOGGED TVIEW, or that changed TVIEW rows while `pg_tviews.publish_changes` is on |
| `42883` | `undefined_function` | `jsonb_delta` is missing |
| `22023` | `invalid_parameter_value` | an invalid argument or option; a definition reading a table no cascade reaches, a function that may read tables or the current time, without declaring what to do about it |
| `21000` | `cardinality_violation` | two rows for one key: a UNION, or a table joined by a column that is not a key of it (ADR 0216) |
| `XX000` | `internal_error` | internal failures |

```sql
DO $$
BEGIN
    PERFORM tviews.pg_tviews_refresh('no_such_entity');
EXCEPTION WHEN undefined_object THEN
    RAISE NOTICE 'not a TVIEW: %', SQLERRM;
END $$;
```

## Catalog

- `tviews.registry`: the versioned read contract for tools, one row per TVIEW (schema,
  name, entity, normalized query, every option, base tables, `needs_reregister`, …).
  Stable under `contract_version()`; see [the contract for tools](read-contract.md).
- `tviews.stats`: per-TVIEW refresh statistics, part of the same contract; see
  [above](#tviewsstats-and-pg_tviews_reset_stats).
- `tviews.pg_tview_meta`: the registration catalog. One row per entity: `view_oid`,
  `table_oid` (the `tv_*` table), `definition`, the stored propagation `plan` (jsonb,
  [ADR 0203](../adr/0203-propagation-plan.md)), `group_keys`, `identity`, the policy
  and declaration columns, `needs_reregister`. Written only by pg_tviews; read
  `tviews.registry` from tools.
- `tviews.pg_tview_audit_log`: one row per create, drop and refresh while
  `pg_tviews.audit_enabled` is on.

```sql
SELECT entity, view, base_tables, options->>'uncascaded_policy' AS uncascaded_policy,
       needs_reregister
FROM tviews.registry ORDER BY entity;
```

## Configuration

The settings are listed, with types and defaults, in the
[README's configuration table](../../README.md#configuration). None changes what a
TVIEW is: that comes only from its definition and its [options](#options). There are
five: `pg_tviews.publish_changes` (what other sessions observe,
[change feed](../user-guides/change-feed.md)), `pg_tviews.max_refresh_rows`,
`pg_tviews.audit_enabled` and `pg_tviews.lock_escalation_threshold` are a
superuser's; `pg_tviews.auto_rebuild_databases` is read at server start.

The superuser-only diagnostics `pg_tviews.graph_cache_enabled`,
`pg_tviews.table_cache_enabled`, `pg_tviews.direct_patch_enabled` and
`pg_tviews.max_queue_size` are hidden from `SHOW ALL` and `pg_settings`. Other limits
are fixed and named by their errors: a flush applies at most 1,000 entity batches,
backing views nest at most 64 deep, bulk refreshes run in batches of 1,000 keys, each
in-memory memo keeps 10,000 entries per backend, and the report of
`pg_tviews_flush_and_report()` keeps 10,000 changed rows per transaction. The
`pg_tviews.` prefix is reserved: setting a name that is not a setting fails.
Diagnostics are `DEBUG1` messages: `SET client_min_messages = debug1` shows them.

```sql
SHOW pg_tviews.max_refresh_rows;
```

## Two-phase commit

pg_tviews refreshes the TVIEWs before `PREPARE TRANSACTION`, so the refresh writes
belong to the prepared transaction: `COMMIT PREPARED` applies them and
`ROLLBACK PREPARED` discards them. Prepared transactions require
`max_prepared_transactions > 0`. A transaction that refilled a reset UNLOGGED TVIEW, or
that has TVIEW changes to publish ([change feed](../user-guides/change-feed.md)), cannot
be prepared (`25000`).

```text
BEGIN;
INSERT INTO tb_post (fk_user, title) VALUES (1, 'Prepared');
PREPARE TRANSACTION 'post-42';   -- TVIEWs refreshed as part of the transaction
COMMIT PREPARED 'post-42';       -- or ROLLBACK PREPARED 'post-42'
```

## Internal functions

Called by triggers, event triggers, views and restore; do not call them:
`pg_tviews_audit_write` and `pg_tviews_invalidate_caches` (both revoked from
`PUBLIC`), `pg_tviews_handle_dropped`,
`pg_tviews_meta_changed`, `pg_tviews_meta_rebind`, `pg_tviews_stats_rows` (behind
`tviews.stats`), the event-trigger functions
`pg_tviews_handle_ddl_event` and `pg_tviews_handle_drop_event`, and the trigger
functions `pg_tview_trigger_handler`, `pg_tview_delta_trigger`,
`pg_tview_flush_trigger` and `pg_tview_truncate_trigger`.

## See also

- [DDL reference](ddl.md)
- [Supported shapes](shapes.md)
- [Contract for tools](read-contract.md)
- [Operator guide](../user-guides/operators.md)
- [Monitoring](../operations/monitoring.md)
- [Troubleshooting](../operations/troubleshooting.md)
