# DDL Reference

Creating, changing and dropping TVIEWs, and what a definition may contain.

## Overview

A TVIEW is a table `tv_<entity>` kept equal to its definition, a single `SELECT`, by
triggers on the tables the definition reads. pg_tviews reads the definition from
PostgreSQL's query tree ([ADR 0157](../adr/0157-cascade-key-mapping.md), [ADR
0203](../adr/0203-propagation-plan.md)): what each base table's writes refresh is
derived from the joins and conditions as PostgreSQL analyzed them, not from table or
column names.

## Creating TVIEWs

### `CREATE TABLE tv_<entity> AS SELECT`

```sql fragment
CREATE TABLE tv_<entity> AS
SELECT
    <key>       AS pk_<entity>,  -- required: names the TVIEW's rows
    <columns>,                   -- optional: any other columns
    <jsonb>     AS data          -- optional: the JSONB read model
FROM <tables> …;
```

The `ProcessUtility` hook turns the statement into a TVIEW, also inside a `DO` block,
a function or a multi-statement batch. It needs the library loaded in the session
(`shared_preload_libraries`); a `tv_*` CTAS that reaches the server without being
intercepted fails, naming the table, instead of leaving a plain table behind. Forms
pg_tviews cannot turn into a TVIEW (`WITH NO DATA`, a temporary table, a column list,
`TABLESPACE`, …) fail with SQLSTATE `0A000` ([error reference](../error-reference.md)).

The TVIEW gets the default options, so it is LOGGED. `CREATE UNLOGGED TABLE
tv_<entity> AS SELECT …` makes an UNLOGGED one (`logged: false`), and
`WITH (fillfactor = n, toast_tuple_target = n)` sets those two options.

### `pg_tviews_create()` and `pg_tviews_create_or_replace()`

```sql fragment
SELECT tviews.pg_tviews_create('tv_<entity>', $$ SELECT … $$,
                               options => '{}');                          -- returns text
SELECT tviews.pg_tviews_create_or_replace('tv_<entity>', $$ SELECT … $$,
                                          options => '{}');               -- created | unchanged | altered | replaced | rebuilt
```

`pg_tviews_create_or_replace()` is the one tools should call: it creates the TVIEW, or
makes the smallest change to an existing one. It is declarative: the options passed
are the whole declaration, and an option not passed is at its default, also on an
existing TVIEW. Its contract is in
[Contract for tools](read-contract.md#tviewspg_tviews_create_or_replace).
`pg_tviews_create()` takes the same options; `CREATE TABLE … AS` takes the defaults.

A TVIEW is its definition and its options; no setting changes it
([ADR 0220](../adr/0220-settings.md)). Every option has one fixed default:

| Option | Default | Meaning |
|---|---|---|
| `logged` | `true` | the table is LOGGED (crash-safe, replicated); `false` for UNLOGGED. A LOGGED TVIEW may not read an UNLOGGED relation ([below](#unlogged-sources)) |
| `fillfactor` | `85` | heap fillfactor (room for HOT updates) |
| `data_gin_index` | `false` | pg_tviews' GIN index on `data` |
| `data_compression` | `lz4` (`pglz` on a server built without lz4) | how `data` is compressed ([below](#storage-of-data)) |
| `data_storage` | `"main"` | `data` kept inline, out of line only as a last resort ([below](#storage-of-data)) |
| `toast_tuple_target` | `null` (PostgreSQL's 2032) | row size above which `data` is compressed or moved out of line |
| `tablespace` | `null` (the database's default) | the table's tablespace ([below](#tablespaces)) |
| `index_tablespace` | `tablespace` | the tablespace of its primary key and of pg_tviews' indexes on it |
| `tiers` | `null` | hot and cold partitions: settled rows on a second tablespace ([below](#storage-tiers)) |
| `indexes` | `[]` | JSON-path btrees over `data` ([below](#json-path-indexes)) |
| `group_keys` | `null` | aggregate TVIEW keys |
| `uncascaded_policy` | `"error"` | what a write to a table no cascade reaches does ([below](#tables-no-cascade-reaches)) |
| `uncascaded_tables` | `{}` | a policy per table ([below](#a-policy-per-table)) |
| `function_reads` | `{}` | tables a non-immutable function reads ([below](#functions-that-read-tables)) |
| `time_refresh` | `null` | `"external"` for a definition that reads the current time ([below](#time-dependent-tviews)) |
| `typename` | `null` (the PascalCase of the entity) | the GraphQL type name in `pg_tviews_flush_and_report()`; unique among TVIEWs (`42710`) |
| `settings` | `{}` | custom settings pinned in the owner frames, `{"app.locale": "fr-FR"}` ([owner frame](owner-frame.md#custom-settings)) |

`tviews.registry.options` lists every option of a TVIEW, defaults included.

A name that already exists fails with `42P07`; a definition that is not exactly one
`SELECT` with `42601`.

### Naming

The only naming rule is the key column. The definition outputs a column
`pk_<entity>`; the first `pk_*` column names the entity, and the TVIEW's table is
`tv_<entity>`. `pg_tviews_create('tv_post', …)` and `pg_tviews_create('post', …)` name
the same TVIEW; a name that does not match the key fails (`TVIEW tv_foo does not match
its definition, which is keyed on pk_post`, SQLSTATE `22023`).

Nothing else is matched by name:

- base tables may have any name (`orders`, not only `tb_order`);
- the columns that link tables may have any name: a write is mapped through the join
  conditions themselves;
- a TVIEW whose rows are another table's is accepted (`pk_order_summary` over
  `tb_order`);
- the column holding an embedded TVIEW's key may have any name (`author_pk`, below).

### Keys

Three columns carry the identity of a TVIEW's rows. This is a contract:

- **`pk_<entity>` is the row key.** The definition gives it as `smallint`, `integer`,
  `bigint` or a domain over one; any other type is refused before anything is created
  (`42804`, `pk_x is uuid: a TVIEW's pk_<entity> must be an integer key …`, with the
  hint to keep a uuid in `id`). In `tv_<entity>` it is a `bigint` and the table's
  primary key, and refreshes carry it as a 64-bit integer.
- **`id` is the public identifier, a `uuid`.** `tv_<entity>.id` is `uuid NOT NULL`
  and indexed; `pg_tviews_flush_and_report()` and the change feed
  ([change feed](../user-guides/change-feed.md)) name rows by it. A definition whose
  `id` is another type fails filling the table (`42804`). A TVIEW without `id` is
  maintained, but the change feed can only name its type, not its rows.
- **`fk_<entity>` holds the `pk_<entity>` of the row it references**, and joins on it
  (`JOIN tb_user u ON u.pk_user = p.fk_user`). pg_tviews maps writes through the join
  conditions, not through this name; an `fk_*` column keeps the type the definition
  gives it. A `FOREIGN KEY` from the base table's column to another TVIEW's base
  table publishes the column in `tviews.registry.references`, which is what a reader
  composes by ([Contract for tools](read-contract.md)).

A `DISTINCT ON` TVIEW's rows are keyed on its `DISTINCT ON` key instead ([ADR
0169](../adr/0169-tview-row-identity.md)): that column is the table's primary key, and
`tviews.registry.identity` reports it. `pk_<entity>` still names the entity and must be
an integer, but it is an ordinary column there and may repeat.

FraiseQL's other identifiers, `identifier` (a text slug) and `<parent>_id` (a parent's
uuid, indexed for filtering), are ordinary columns.

**Backing view.** The definition is stored as a view `tviews.<schema>__tv_<entity>`
(in pg_tviews' own schema, named after the TVIEW's table and fitted to 63 bytes;
`tviews.registry.view` reports it). The application's own views are left alone: a
TVIEW can materialize one (`pg_tviews_create('tv_order', 'SELECT * FROM v_order')`) or
read views that read it. Whoever can `SELECT` from `tv_<entity>` can `SELECT` from the
backing view (see [Privileges](#privileges)).

**Embedding another TVIEW.** Read its table and join it on its key; the column that
holds the key may have any name:

```sql fragment
CREATE TABLE tv_post AS
SELECT p.pk_post, p.id, p.author AS author_pk,
       jsonb_build_object('title', p.title, 'author', u.data) AS data
FROM tb_post p
JOIN tv_user u ON u.pk_user = p.author;
```

`tv_user` is then `propagated` in `tviews.registry.cascade_kinds`: a refresh of
`tv_user` refreshes the posts that embed it, in the same flush. It is `propagated` when
an output column (`author_pk`) always equals the key the TVIEW is read by, and the read
only fills in the document: no other column of `tv_user` decides which posts there are,
in a `WHERE`, an `ON`, an `EXISTS`, a `DISTINCT ON` or a `LIMIT`. When a definition
reads `tv_user` twice, both reads must be so.

Every other read of another TVIEW (`WHERE u.data->>'active' = 'true'`, a key no output
column carries, a view aggregating `tv_line` by `order_id`, a correlated subquery on a
column other than its key) is traced like a read of a base table: `mapped`, or
`all_keys` under the `uncascaded_policy` when nothing links it to the key. It stays as
fresh; each write runs a mapping query, which needs an index on the base table's column
(`tb_post.author`). Creating the TVIEW names a missing one in a `NOTICE`.

### Columns

Every column of `tv_<entity>` has the type of the backing view's column, typmod
included (an enum, a domain, a composite, an array, `varchar(5)`, `numeric(6,2)`),
except columns whose names give them a fixed type:

| Column | Type | Notes |
|---|---|---|
| `pk_<entity>` (the first `pk_*`) | `bigint` | the primary key, unless the TVIEW is `DISTINCT ON`; the definition gives it as `smallint`, `integer`, `bigint` or a domain over one, else it is refused (`42804`) |
| `id` | `uuid` | `NOT NULL`, indexed; another type fails (`42804`) |
| `data` | `jsonb` | optional |
| `fk_*` | the view's type | indexed with `pk_<entity>` |
| `*_id` | the view's type | indexed |

The table's columns come in this order: `pk_<entity>`, `id`, `identifier`, `data`,
`fk_*`, `*_id`, then the others in definition order. pg_tviews adds no column of its
own: a definition can project a `created_at` or `updated_at` of the domain under those
names. Name columns in queries rather than relying on `SELECT *` order.

A definition with no `pk_*` column is rewritten to the shape `pk_<entity>, id, data`:
its column `pk`, else its first integer column, else `id`, becomes `pk_<entity>`, and
every column goes into `data` under its own name. `id` is the source's `uuid` column
`id` when it has one, else `tviews.pg_tviews_row_id('<entity>', <key>::text)`, a UUIDv5
of the entity and the key: the same at every evaluation, and different across entities. With none of
these, it fails (`no column to key the rows on`, `42601`). `tviews.registry.query`
shows the definition as stored.

The table is LOGGED unless the `logged` option is `false` (or it was created with
`CREATE UNLOGGED TABLE … AS`); its fillfactor is 85 unless the `fillfactor` option
says otherwise.

### Storage of `data`

A TVIEW's documents are read far more often than they are written, so `data` is stored
for reads by default: compressed with lz4 and kept inline (`STORAGE MAIN`), read back
without a TOAST lookup. lz4 is a build option of PostgreSQL: on a server built without
it, the default is pglz, and declaring `"data_compression": "lz4"` fails (`22023`). The
options use PostgreSQL's own words:

| Option | Values | Column or table setting |
|---|---|---|
| `data_compression` | `lz4`, `pglz` | `ALTER COLUMN data SET COMPRESSION` |
| `data_storage` | `main`, `extended`, `external` | `ALTER COLUMN data SET STORAGE` |
| `toast_tuple_target` | 128–8160 | `ALTER TABLE … SET (toast_tuple_target = n)` |

Measured on 4.4 kB FraiseQL documents (fraiseql/fraiseql#1553): lz4 + MAIN read 2.7×
faster than PostgreSQL's defaults (pglz, EXTENDED) at about the same disk use; storing
them uncompressed inline (`"data_storage": "main"` with a `toast_tuple_target` above the
document size and pglz failing to compress) is faster still but takes about 3× the heap.
A reader that detoasts `data` once per row already (FraiseQL since fraiseql#1554) gains
less.

PostgreSQL applies a compression or storage change to new values only. pg_tviews
writes the rows again when one changes, so the declared storage is the one every row
has; `tviews.registry.options` reads it back from the catalog.

### Tablespaces

`tablespace` places the table, `index_tablespace` its primary key and the indexes
pg_tviews keeps on it (`indexes`, `data_gin_index`, propagation indexes), and defaults to
`tablespace`. An archive-only TVIEW goes on slow disks, or any TVIEW's indexes on fast
ones in front of a heap on slow ones:

```sql fragment
SELECT tviews.pg_tviews_create('tv_archive', $$ SELECT … $$,
                               '{"tablespace": "hdd", "index_tablespace": "nvme"}');
```

The TVIEW's owner needs `CREATE` on each tablespace other than the database's default
(`42501`, naming the option); an unknown tablespace is `42704`. A replace with other
tablespaces moves the table (`ALTER TABLE … SET TABLESPACE`, which copies it under an
`ACCESS EXCLUSIVE` lock) or the indexes, and returns `altered`. `tviews.registry.options`
reads the placement back from the catalog, `null` for the database's default.

The options are the one place a TVIEW's placement is declared. Refused, naming the
option (`0A000`): `ALTER TABLE tv_x SET TABLESPACE`, `ALTER INDEX … SET TABLESPACE` of its
primary key or of a pg_tviews index, `ALTER TABLE` or `ALTER INDEX ALL IN TABLESPACE … SET
TABLESPACE` that would move one of them (add `OWNED BY` to leave them out), and `CREATE
TABLE tv_x … TABLESPACE … AS`. An index of your own on a TVIEW's table is yours to place.
`ALTER DATABASE … SET TABLESPACE` moves only the relations in the database's default:
a TVIEW without `tablespace` follows the database, one with it stays. `pg_dump` and
`pg_restore` keep the placement.

### Storage tiers

A TVIEW whose rows settle (orders closed, tickets resolved) can keep the settled ones on
another tablespace, slow disks, and the others on fast ones ([ADR
0318](../adr/0318-storage-tiers.md)):

```sql fragment
SELECT tviews.pg_tviews_create_or_replace('app.tv_order', $$ SELECT … $$, options => '{
  "tablespace": "nvme",
  "index_tablespace": "nvme",
  "tiers": {
    "cold_tablespace": "hdd",
    "settled": [{"path": "status", "in": ["closed", "cancelled"]}]
  }}');
```

- **The table.** `tv_order` is partitioned by `LIST (tviews_tier)` into `tv_order__hot`
  (in `tablespace`) and `tv_order__cold` (in `cold_tablespace`); every index of either is
  in `index_tablespace`. `tviews_tier` is a `"char"` column (`h` or `c`) pg_tviews writes;
  the definition may not output a column of that name. The primary key is
  `(<identity>, tviews_tier)`; one row per identity is kept by pg_tviews' key locks and
  checked by `pg_tviews_check_health()`. Readers read `tv_order` as before: a lookup by
  identity probes both partitions' indexes.
- **Settled.** Every condition must hold: `{"path": "a.b", "in": ["v", …]}` compares
  `data->'a'->>'b'` as text with the listed values. A path the definition's `data` does not
  produce is refused when the TVIEW is created.
- **Where a row lives.** A write that makes a cold row's document not settled moves it to
  the hot partition in the same transaction (a promotion). A settled hot row stays hot until
  `tviews.pg_tviews_move_settled()` moves it ([below](#moving-settled-rows)); a settled cold
  row written again stays cold. The create fill and a rebuild place each row by its
  document.
- **Refused:** `"tiers"` with `"logged": false` (a tiered TVIEW is LOGGED); a definition
  that reads the current time (its time refresh does not place rows); an unknown key, an
  empty `settled`, a condition other than `path` + `in` (`22023`). User DDL that adds,
  removes, renames or moves a partition, or grants on one, is refused (`0A000`): the
  partitions are pg_tviews' own, and grants and row security apply on `tv_order`.
- **Changing it.** A replace with other `tiers`, adding or removing them, or other
  tablespaces for a tiered TVIEW rebuilds it (`rebuilt`). `tviews.registry.options->'tiers'` reads it back.

#### Moving settled rows

`tviews.pg_tviews_move_settled(tview text DEFAULT NULL, max_rows int DEFAULT 10000)`
moves up to `max_rows` settled rows of each tiered TVIEW the caller owns (or of one) from
the hot partition to the cold one, in identity order, and returns how many it moved. It
never waits: a row another transaction holds is skipped, and a TVIEW under a full refresh
is skipped. A move changes no row's content: no trigger of a reader fires, nothing is
published, no report row is added and `tviews.stats` counts no write, only `demotions`.
It is revoked from PUBLIC: grant it to the role that schedules it (cron, `pg_cron`).

Tiers pay only when the active rows are spread over the table: when they are the recent
ones, PostgreSQL's cache already keeps them together, and a block cache in front of the slow
disks does as well. A block cache is not a safe substitute when they are spread: see
[SSD and HDD servers](../operations/ssd-hdd-servers.md).

### JSON-path indexes

The `indexes` option declares btree indexes over paths in `data`, written exactly as
FraiseQL writes its filters and sorts, so the planner uses them:

```sql fragment
SELECT tviews.pg_tviews_create_or_replace('tv_post', $$ … $$, options => '{
  "indexes": [
    ["status", "created_at"],
    ["author.id"],
    [{"path": "rating", "type": "numeric", "desc": true}]
  ]}');
```

An index is an array of keys; a key is a path (`"author.id"`) or an object with
`path`, `type` (`text`, the default, `bigint`, `numeric` or `boolean`) and `desc`.

| FraiseQL writes | Declare |
|---|---|
| `data->>'status' = $1`, `ORDER BY data->>'status'` | `"status"` |
| `data->'author'->>'id' = $1` | `"author.id"` |
| `(data->>'age')::bigint > $1`, `ORDER BY (data->>'age')::bigint` | `{"path": "age", "type": "bigint"}` |
| `(data->>'price')::numeric` | `{"path": "price", "type": "numeric"}` |
| `(data->>'active')::boolean = true` | `{"path": "active", "type": "boolean"}` |
| `ORDER BY data->>'name' DESC` | `{"path": "name", "desc": true}` |

`timestamptz`, `date` and `time` are refused: a cast from text to them depends on
settings (`TimeZone`, `DateStyle`), so it is not immutable and no index can be built
over it. pg_tviews renders timestamps as ISO 8601 text in UTC, which sorts
chronologically byte by byte: sort the text under `COLLATE "C"` (a linguistic collation
may not keep that order), or keep the value in a column of its own.

The indexes are pg_tviews' (`registry.managed_indexes`), named `idx_<tv>_data_<keys>`
(the name is reserved). A replace creates and drops only the difference, and
re-creates a declared index dropped by hand; a rebuild and a dump keep them. An index
on `data` makes every refresh of a row a non-HOT update, since a refresh rewrites
`data`: declare the paths your queries filter or sort on, not every path.

Because the backing view's columns depend on their types, `DROP TYPE … CASCADE` of a
type the view returns drops the view, and pg_tviews then drops the whole TVIEW (its
table, triggers and registration), as when a base table is dropped with `CASCADE`.

### Example

```sql fragment
CREATE TABLE tv_post AS
SELECT
    p.pk_post,
    p.id,
    p.fk_user,
    u.id AS user_id,
    jsonb_build_object(
        'id', p.id,
        'title', p.title,
        'author', jsonb_build_object('id', u.id, 'name', u.name),
        'comments', COALESCE(
            (SELECT jsonb_agg(jsonb_build_object('id', c.id, 'text', c.text)
                              ORDER BY c.pk_comment)
             FROM tb_comment c WHERE c.fk_post = p.pk_post),
            '[]'::jsonb)
    ) AS data
FROM tb_post p
JOIN tb_user u ON u.pk_user = p.fk_user;
```

### What happens during creation

1. PostgreSQL parses and analyzes the definition (exactly one `SELECT`), under the
   caller's `search_path`; `SELECT *` is written out with its columns.
2. The backing view `tviews.<schema>__tv_<entity>` is created, owned by the caller.
3. pg_tviews reads the view's query tree: the column that names the rows, and how a
   write to each table it reads maps to those rows. Definitions it cannot maintain
   are refused here, before anything else is created.
4. The table `tv_<entity>` is created and filled from the view.
5. The TVIEW is registered in `tviews.pg_tview_meta`, with what step 3 derived stored
   as one propagation plan (`plan`); tools read it through `tviews.registry`
   ([Contract for tools](read-contract.md)).
6. Triggers are installed on the tables the definition reads, and the table gets its
   guard (see [Triggers](#triggers)).

All of it happens in the caller's transaction: a rollback leaves nothing behind.

### Supported SQL features

[Supported shapes](shapes.md) sums this up in one table: each definition shape, how it
is maintained or why it is refused, and the test that proves it.

- **JOINs**: INNER, LEFT, RIGHT, FULL OUTER
- **Aggregations**: GROUP BY, HAVING, jsonb_agg(), array_agg()
- **Expressions**: CASE, COALESCE, NULLIF, FILTER
- **Subqueries** in the SELECT list or WHERE (`(SELECT …)`, `ARRAY(SELECT …)`,
  `EXISTS`, `IN (SELECT …)`), `LATERAL`, and plain views (with `GROUP BY` too):
  writes to the tables they read cascade when a condition links them to the TVIEW
  key (`l.fk_order = o.pk_order`, `l.pos > o.min_pos`). An uncorrelated subquery
  links nothing: see [Tables no cascade reaches](#tables-no-cascade-reaches)
- **Outer joins**: a table on the preserved side of a `LEFT`/`RIGHT JOIN` is linked
  through the nullable side when the key is on that side or the path goes on from it
  by an equality (a view
  `tb_line l LEFT JOIN tb_order o ON l.fk_order = o.pk_order` exposing `o.id AS
  order_id`, read by the TVIEW with `v.order_id = t.id`): a row with no match yields
  NULLs there and matches no key
- **`GROUP BY` / `DISTINCT ON` views**: a view column passes through when it is a
  grouping or `DISTINCT ON` key, or equal to one through a join condition
  (`DISTINCT ON (l.fk_order) o.pk_order` with `l.fk_order = o.pk_order`): its value
  is the key's on every row that can match
- **Window functions partitioned by a linked column**, in a view or subquery: a
  row's window values come from the rows of its partition, so a column in every
  window's `PARTITION BY` passes through like a `DISTINCT ON` key, and the other
  columns don't. "The first row per key", `ROW_NUMBER() OVER (PARTITION BY
  o.fk_customer ORDER BY …) … WHERE rn = 1` joined on `fk_customer`, refreshes the
  partitions a write leaves and enters, as `DISTINCT ON (o.fk_customer)` does; so do
  `RANK`, `DENSE_RANK`, `FIRST_VALUE` and other window functions, whatever filters
  their output. A table joined to **another** column of that first row (the product
  of each customer's first order, `LEFT JOIN tb_product p ON p.pk_product =
  f.fk_product`) is mapped in two hops: a write to it reaches every row of the
  subquery's table carrying it (a superset of the first rows), then their partition
  or `DISTINCT ON` key. The subquery's own table maps only through that key: a write
  that changes which row is first changes the partition it is in, while the other
  column can belong to a row that was not written. So a table linked to the TVIEW
  key *only* through such a column of its own first-row level stays `all_keys`
- **View columns the TVIEW doesn't read**: a view, subquery or CTE is followed only
  for the columns read from it (in the select list, `WHERE`, joins, or through a
  whole-row reference). The tables behind the other columns get no trigger, so
  writes to them cost nothing. A column used for sorting, grouping or `DISTINCT`,
  or returning a set, always counts
- **Functions**: jsonb_build_object(), jsonb_array_elements(), etc.
- **Operators**: Standard PostgreSQL operators
- **UNION / UNION ALL**: incremental refresh cascades to every branch's base
  table. Each branch derives `pk_<entity>` from its own table: a column, or an
  immutable expression of that table's row when two entities have their own key
  spaces (`p.pk_product` in one branch, `-l.pk_order_line` or
  `l.pk_order_line + 1000000000` in the other). The UNION may be the definition
  itself or a view it reads (`SELECT v.pk_attachment, … FROM v_attachment v`): a
  write to a branch's table refreshes that branch's keys, and a table joined to
  the union's output refreshes the keys of every branch. Branch keys must be
  disjoint: two rows for one key fail with `21000`, at the create, at the write
  that makes them share it, and at every refresh ([ADR 0216](../adr/0216-union-keys.md)).
  A definition joining a table by columns no unique key of it covers (`JOIN tb_u u ON
  u.email = p.email` with no unique index on `email`) is refused at create (`0A000`),
  naming the table and the columns: add a unique index on them (a partial one whose
  predicate the definition implies counts), aggregate the rows (`jsonb_agg` in a
  subquery), or keep one per key with `DISTINCT ON`. One reading such rows through a
  view or a subquery the analysis cannot show determined is accepted, and fails with
  `21000` once two rows share a key.
  To keep one row per key, say which in the definition: `SELECT DISTINCT ON
  (u.pk_x) u.pk_x, u.id, u.data FROM (<branch> UNION ALL <branch>) u ORDER BY
  u.pk_x, <preference>`. The `DISTINCT ON` key stands for a column of each
  branch's table, so a write to either refreshes it. A key computed from two tables (`COALESCE(p.pk_product,
  -l.pk_order_line)` over two outer joins) is no branch table's: put it in the
  branches instead. A key taken from one branch's table through an inner join
  holds only that branch's rows, as the definition says. A branch keyed by an
  expression is refreshed by filtering on it: an index on the expression
  (`CREATE INDEX ON tb_order_line ((-pk_order_line))`) keeps that cheap
- **INTERSECT / EXCEPT**: maintained branch by branch like UNION. A refresh
  recomputes the view's row for each changed key, and both operators compare whole
  rows, key included, so a row enters or leaves the TVIEW as the set operation says
- **CTEs (`WITH`)**: cascade paths resolve through a CTE whose body reads one or
  several joined base tables, reads earlier CTEs (a chain of any length) or
  subqueries in its `FROM`, or is a set operation. A CTE the view defines but never
  uses is accepted; the tables it reads get no trigger
- **Computed columns**: a view, subquery or CTE column computed by an immutable
  expression of base columns (`upper(n.name) AS code`) links like the expression
  itself: a join on it (`x.code = s.code`) maps writes through `x.code =
  upper(n.name)`. A column computed by a volatile or stable expression (`now()`,
  `random()`) links nothing
- **Arrays of keys**: `a.pk_node = ANY (<array>)`, a join on `unnest(<array>)` in a
  subquery's or CTE's select list, and `LATERAL unnest(<array>)` are the same
  condition: the array's element equals the key. A write to the joined table maps
  through `<array> @> ARRAY[<key>]`, which a GIN index on the array expression
  serves; the create-time notice names it (below). A cast of the element,
  `unnest(string_to_array(n.path, '.'))::bigint` or `u.x::bigint` for `LATERAL
  unnest(…) AS u(x)`, is an element of the cast array,
  `(string_to_array(n.path, '.'))::bigint[]`, and the index goes on that
- **Window functions, `LIMIT`/`OFFSET`, `GROUPING SETS`**: accepted, but a write to a
  table read under one of them can change rows other than its own (a window without
  `PARTITION BY`, or partitioned by a column nothing links to the key; any window in
  the backing view's own SELECT), so the table is
  `all_keys` and the TVIEW's `uncascaded_policy` decides (see [Tables no cascade
  reaches](#tables-no-cascade-reaches)). The same holds for a set-returning function
  in the backing view's own select list. In a subquery's select list a set-returning
  function only multiplies rows: the other columns pass through, and an `unnest`
  output is an array element (above)
- **Materialized views**: a materialized view the definition reads (directly or
  through a view) is `all_keys`: `REFRESH MATERIALIZED VIEW` replaces its rows and
  no trigger sees them. Under the default `error` policy the TVIEW is refused;
  under `full_refresh`, `REFRESH MATERIALIZED VIEW` (plain or `CONCURRENTLY`)
  refreshes the TVIEW in full, in the same transaction; under `warn` the TVIEW
  keeps the rows it had. `REFRESH … WITH NO DATA` makes the matview unreadable and
  refreshes nothing. No trigger is installed on a matview
- **Recursive CTEs (`WITH RECURSIVE`)**, in the definition or in a view it reads: a
  row of a recursive CTE comes from rows of the step before, so the tables read
  inside it are `all_keys` (`read in a recursive CTE (public.v_category_path)`) and
  the tables read outside it keep their mapping. A small lookup tree read by a large
  entity view is the usual case: create the TVIEW with the option
  `"uncascaded_policy": "full_refresh"`, and the entity's own writes stay incremental
- **DISTINCT ON**: deduplicated read models, keyed on their `DISTINCT ON` key
  ([ADR 0169](../adr/0169-tview-row-identity.md)): its value names the TVIEW's
  rows, it is the table's primary key, and `tviews.registry.identity` reports it.
  - The key is a column, projected (`DISTINCT ON (o.id) o.pk_order, o.id …`; it may
    be aliased, `DISTINCT ON (c.id_contract) c.id_contract AS pk_contract`) or equal
    through a join condition to a projected column (`DISTINCT ON (l.fk_order)
    o.pk_order` with `l.fk_order = o.pk_order`). Its type can be anything (`bigint`,
    `uuid`, `text`, `numeric`, `date`, a quoted mixed-case column…).
  - Tables read through joins are followed like any TVIEW's, whatever the key.
  - Writes are followed from the old and the new row: a row that changes its key
    leaves its old group and joins the new one, and a statement writing several
    groups refreshes each of them. The refresh filters on the key with its type, so
    PostgreSQL reaches the base table's index through the `DISTINCT ON`.
  - `pk_<entity>` is still required: it names the entity. It is an ordinary column
    here and may repeat; parents that embed the TVIEW join its table on it and follow
    the winning row when it changes.
  - Refused at create: a composite key (`DISTINCT ON (a, b)`: a TVIEW row is one
    entity with one key; model "one row per (a, b)" as an entity of its own), and a
    key that is an expression, or a column not projected that no projected column
    equals. The message names the key.

- **Generated columns**: `STORED` columns are ordinary columns. A **virtual**
  generated column (PostgreSQL 18's default) has no value in the rows a trigger
  sees, so pg_tviews follows its inputs instead: a TVIEW reading `code = upper(name)`
  refreshes when `name` changes. A key or join on a virtual column is mapped by
  computing the column from its expression over the changed rows, and the direct
  and fan-out patches never copy a virtual column or one of its inputs.

### Refused definitions

A definition is refused, nothing created, when:

- it is not exactly one `SELECT` (`42601`);
- it has no column to key the rows on, or its key does not match the TVIEW's name
  (above);
- its `DISTINCT ON` key is composite, an expression, or not projected (`0A000`);
- it would make TVIEWs read each other in a cycle (`42P17`), nests views, subqueries
  and CTEs more than 32 query levels deep (`0A000`), or views more than 64 deep
  (`54001`); flatten the views the TVIEW reads;
- it reads a table no cascade reaches, calls a function that may read tables, or reads
  the current time, without declaring what to do about it (`22023`; see the next
  sections);
- it reads a table with its inheritance children (no `ONLY`; `0A000`): a write to a
  child fires no trigger on the parent. Read `FROM ONLY` the table, or make it a
  partitioned table. A table a TVIEW reads gets no new inheritance child
  (`CREATE TABLE … INHERITS`, `ALTER TABLE … INHERIT` fail with `0A000`);
- it reads a table a logical replication subscription writes (`0A000`): the apply
  worker fires no statement trigger. Create the TVIEW on the publisher and publish its
  table ([Replication](../operations/replication.md));
- it reads who reads it, `CURRENT_USER`, `CURRENT_ROLE` or `USER`, at any level of
  its view chain (`0A000`): a TVIEW's rows are the same for every reader and are
  refreshed as its owner. Filter what each role reads with a row security policy on
  `tv_<entity>` ([Row-level security on `tv_*`](#row-level-security-on-tv_));
- it reads a system column that changes with no write pg_tviews sees, `ctid`,
  `xmax`, `cmin` or `cmax` (`VACUUM FULL`, `CLUSTER`, a row lock change them;
  `0A000`): read the key instead, or `xmin` for a row version (every `UPDATE`
  changes `xmin`, so a TVIEW reading it refreshes on every `UPDATE`);
- it calls a volatile function anywhere, in its output, a filter or a join, at any
  level of its view chain, an operator or a cast backed by one included
  (`random()`, `gen_random_uuid()`, `nextval()`, `clock_timestamp()`, a function of
  yours declared `VOLATILE`; `0A000`): two evaluations over the same rows may differ,
  and the TVIEW stores one. Compute the value when the row is written and store it
  in a column;
- it calls a built-in that reads something other than the rows: the session
  (`SESSION_USER`, `SYSTEM_USER`, `pg_backend_pid()`, `inet_client_addr()`), the
  transaction (`txid_current()`, `pg_current_xact_id()`), the server
  (`pg_postmaster_start_time()`), privileges (`has_table_privilege(…)`,
  `pg_has_role(…)`), statistics (`pg_stat_*`) or relations it does not name
  (`table_to_xml(…)`; `0A000`). Its value changes with no write, and no refresh
  follows it. Built-ins that read only their arguments and the settings the owner
  frame pins (`to_char`, casts, `current_database()`) are accepted. A function of
  yours is judged by its declared volatility, and its body is not read;
- the order of rows reaches its output and nothing fixes it (`0A000`, below);
- it reads a temporary table: PostgreSQL refuses the backing view it would need
  (`cannot create temporary relation in non-temporary schema`).

#### Row order

A TVIEW stores one result of its definition; where the definition's result depends on
the order rows are read in, an `UPDATE` that moves a row in the heap would change it
with no column changed. So wherever row order reaches the output, it must be total:

- an order-sensitive aggregate (`jsonb_agg`, `array_agg`, `json_agg`, `string_agg`,
  `jsonb_object_agg`, `xmlagg`, any aggregate of yours, `sum`/`avg` of a float);
- `LIMIT`, a non-zero `OFFSET`, and `ARRAY(SELECT …)`, whose rows become elements in
  order;
- `DISTINCT ON`, which keeps the first row of each group;
- `row_number()`, `ntile()`, `first_value()`, `last_value()`, `nth_value()`, `lag()`,
  `lead()`, and an order-sensitive aggregate used as a window function.
  (`rank()`, `dense_rank()`, `count()`, `min()`, `max()` are not order-sensitive.)

Such a place is accepted when one of these holds:

1. its `ORDER BY` determines every row it orders: with the `GROUP BY` or `PARTITION
   BY` keys and the outer query's columns, and the level's equalities (`WHERE` and
   inner `JOIN … ON` conditions `a.x = b.y`, `a.x = <constant>`, `a.x = (SELECT …)`
   reading known columns), it reaches a unique key of every table read there: its
   primary key, or a unique index (partial when the `WHERE`, or the `LEFT JOIN`
   condition the table is joined by, implies its predicate; over nullable columns when
   they are equated or filtered `IS NOT NULL`, since rows NULL in a sort key tie). A
   view, subquery or CTE counts as keyed by the outputs its own rows are determined by,
   or that fix its `GROUP BY` or `DISTINCT` columns; its other outputs are known where
   its known outputs fix them; a function `WITH ORDINALITY` by its ordinality. For an
   aggregate, `LIMIT`, `ARRAY(SELECT …)` or `DISTINCT ON`, it is enough that the rows
   the `ORDER BY` leaves tied are identical in what it reads;
2. at most one row reaches it (`WHERE c.pk_c = p.fk_c`);
3. an aggregate is ordered by every value it aggregates (or is `DISTINCT`), and equal
   values of their type render the same: integers, `bool`, `uuid`, `date`,
   `timestamp`, `timestamptz`, `bytea`, and text under a deterministic collation; not
   `numeric` (`1.0 = 1.00`), floats, `jsonb` or `interval`;
4. a `UNION ALL` of branches each keyed by its own rows is ordered by an output that
   holds a different constant in each branch, written there or in the subquery or CTE
   the branch reads (`SELECT 1 AS rank, … UNION ALL SELECT 2, … ORDER BY rank LIMIT 1`).

Otherwise the definition is refused, the message naming the place and a key to append:

```text
jsonb_agg() in the definition aggregates rows in an order nothing fixes, so the stored
document is one of several the view may return: give it an ORDER BY that determines
every row: public.tb_comment c (append c.pk_comment)
```

`ORDER BY c.created_at` becomes `ORDER BY c.created_at, c.pk_comment`. A top-level
`ORDER BY` is not such a place: the TVIEW is a set keyed by `pk_<entity>`.

The [error reference](../error-reference.md) lists every SQLSTATE.

### How a write finds the TVIEW rows to refresh

When a TVIEW is created, pg_tviews reads PostgreSQL's query tree of its backing view
(views, CTEs, subqueries and `UNION` branches included) and records, per base table,
how a changed row maps to TVIEW keys (`tviews.registry.cascade_kinds`): the key is a
column of the row (`local`), a generated query over the changed rows finds it
(`mapped`, for chains of joins and non-equality conditions), a TVIEW it embeds
refreshes it (`propagated`), or nothing selective links them (`all_keys`). A `mapped`
query that would scan a large table sequentially is reported at create time with
the index that avoids it:

```
NOTICE:  writes to public.tb_sku map to tv_order keys with a sequential scan of tb_line
         (about 20000 rows); an index on tb_line (fk_sku) would make them cheaper
```

A lookup by an expression (an array of keys, a computed column) names the index to
create:

```
NOTICE:  writes to public.tb_node map to tv_node keys with a sequential scan of tb_node
         (about 3000 rows); CREATE INDEX ON public.tb_node USING gin
         (((pg_catalog.string_to_array(path, '.'::pg_catalog.text))::bigint[])) would
         make them cheaper
```

`tviews.pg_tviews_show_mapping_query('tv_order', 'tb_sku'::regclass)` returns the query.

The triggers follow the kind of each table:

| Kind | Triggers on the base table | What a write does |
|---|---|---|
| `local` | row trigger | the key is read off each changed row (and its old image) |
| `mapped`, `all_keys` | three statement triggers with transition tables (`INSERT`, `UPDATE`, `DELETE`) | one mapping query over the statement's changed rows; under `full_refresh` an `all_keys` write refreshes the whole TVIEW |
| `propagated` | none | refreshing the embedded TVIEW refreshes this one |

Another TVIEW's table read as `mapped` or `all_keys` gets the three statement
triggers alone: they fire on the refreshes of that TVIEW, inside the flush, which
then refreshes the rows of this one they map to.

Every base table but a `propagated` one also gets an `AFTER TRUNCATE` trigger, which
refreshes the whole TVIEW. An `UPDATE` that changes none of the columns the TVIEW
reads refreshes none of its rows, whatever the kind: the changed rows are compared
with their old images before anything is queried. Writing a column's own value
(`SET name = name`) is no change.

**Patches instead of recomputes.** A refresh recomputes a row through the backing
view, unless the write only changed columns the TVIEW copies into `data` as they are
(a `jsonb_build_object` value, at any depth of nested `jsonb_build_object`s, read
nowhere else in the definition). Then the new values are written into `data` in
place: into the TVIEW's own row (a `local` table holding the key), or, for a `mapped`
table joined by one equality onto a column the TVIEW projects, into every row holding
that value, in one statement (`'author', jsonb_build_object('bio', u.bio)` gets the
user's new bio in each of its posts). A field computed from a column (`upper(u.bio)`,
`COALESCE(u.bio, '')`), an array of embedded rows (`jsonb_agg`) and an embed two joins
away are recomputed. `tviews.stats` counts both (`patch_applied`, `view_recomputes`).

**Partitioned tables.** Every member of a partitioned table's tree, leaf or middle
level, gets the triggers the partitioned table gets, because a statement trigger fires
only on the table the statement names. A table the TVIEW's key comes from (`local`)
gets the row trigger, which PostgreSQL copies onto every partition. One the TVIEW
reaches through a join (`mapped`, as `tviews.registry.cascade_kinds` says) gets the
delta triggers on every member: a statement naming the root, a middle level or a leaf
maps its rows once, from the transition tables of the table it names, as a plain table
does. So a write or a `TRUNCATE` that targets a partition directly refreshes the TVIEW
like one through the partitioned table, and a `TRUNCATE` of the partitioned table
refreshes it in full, once.

A tree with a foreign partition is the exception: PostgreSQL collects no transition
rows from a foreign partition, so such a tree keeps the row trigger and maps each changed
row on its own. That costs a mapping query per row (on 20,000 rows read through one join,
about 2.5 times a plain table's time for an `INSERT` and 3.7 times for an `UPDATE`).
pg_tviews switches a tree's triggers when a foreign partition is created, attached,
detached or dropped. A partition with columns in another order, or dropped ones, is
compared by column name.

A definition reads the partitioned table, never a partition: `pg_tviews_create`
refuses one that names a partition (`0A000`), in `FROM`, a join, a subquery, a CTE,
a `LATERAL` subquery or a view it reads, at any depth of the tree. Writes routed
through the root, rows moving between partitions and a `TRUNCATE` would reach a
partition read on its own past the triggers installed for that read. Read the root
with a condition on its partition key instead (`FROM tb_m m WHERE m.part = 1`), which
follows every write. For the same reason, `ALTER TABLE … ATTACH PARTITION` of a table
a TVIEW reads directly is refused, naming the TVIEW: re-create it over the root first.

Partitions created (`CREATE TABLE … PARTITION OF`, also from a function such as a
partition manager's) or attached after the TVIEW get the same triggers, and a
detached one loses them. `ATTACH`, `DETACH` and `DROP TABLE` of a partition move
rows in or out with no row trigger firing:

- A partition dropped (`DROP TABLE`, also several at once or a middle level),
  truncated (`TRUNCATE` of the partition) or detached (`DETACH PARTITION`) takes its
  rows out of every TVIEW over a table above it
  (the root, or a partitioned table in between) as a `DELETE` of them would: before the
  statement runs, the partition and everything below it are locked as the statement
  locks them, its rows are mapped to the TVIEW keys they reach, and those keys are
  refreshed once it has run. The cost follows the partition, not what remains, so a
  retention job that drops last year's partition refreshes last year's rows only.
- The TVIEW is refreshed in full instead when its owner cannot read the partition
  whole (partitions keep their own privileges and row security), when the partition is
  a foreign table (`DROP FOREIGN TABLE`; it is not read, as it may be unreachable), or
  when the table is `all_keys` under `full_refresh`.
- A partition attached (`ATTACH PARTITION`) brings its rows into every TVIEW over a
  table above it as an `INSERT` of them would: once attached, its rows are mapped to the
  keys they reach, with the same value locks a writer takes, and those keys are
  refreshed. The same cases as above refresh in full instead.
- `DETACH … CONCURRENTLY` (which commits in the middle, and its `FINALIZE`) refreshes
  the TVIEWs over that table in full.

`pg_tviews_check_health()` reports a partition whose triggers are missing, and
`pg_tviews_reregister_all()` puts them back.

### Tables no cascade reaches

A table classified `all_keys` has no condition linking its rows to the TVIEW key,
so a write to it could change any row. It is reported when the TVIEW is created and
listed in `tviews.registry.uncascaded_tables`. Common shapes:

- an uncorrelated subquery (`(SELECT count(*) FROM tb_flag)` in every row);
- a window function, `LIMIT`/`OFFSET`, a set-returning function in the select list,
  or `GROUPING SETS`, in the backing view's own SELECT (`count(*) OVER ()` changes
  every row when one is inserted; `ORDER BY … LIMIT 10` changes which rows are in):
  the reason reads `read under a window function in the top-level SELECT`;
- a subquery or view whose rows are not passed through to the key: under a window
  function that is not partitioned by a linked column, `LIMIT`/`OFFSET` or
  `GROUPING SETS`, or joined on a column computed by a volatile or stable
  expression;
- a materialized view (`a materialized view: REFRESH MATERIALIZED VIEW replaces its
  rows without firing triggers`). Under `full_refresh`, `REFRESH MATERIALIZED VIEW`
  rebuilds the TVIEW in the same transaction. A plain (not `CONCURRENTLY`) refresh
  writes the materialized view's new rows frozen, so a reader whose snapshot is older
  than its commit can see those new rows next to the TVIEW rows of before: PostgreSQL's
  MVCC caveat for `REFRESH MATERIALIZED VIEW`, gone once the reader takes a new snapshot;
- a foreign table (`a foreign table: its rows change on another server, which fires no
  trigger here`) or a sequence (`a sequence: nextval() changes it without firing a
  trigger`). Nothing pg_tviews sees tells it when they change, so `full_refresh` is
  refused for them: declare `warn` and call `pg_tviews_refresh()` when they change. A
  foreign *partition* of a partitioned table gets the triggers, but a write made on the
  remote server does not fire them either;
- the rows of a UNION branch whose key is not a column or expression of one of
  its tables (`the TVIEW key is not a column of a base table in every UNION
  branch`);
- a table read inside a recursive CTE (`read in a recursive CTE (…)`);
- a table read inside a function the definition calls, declared in
  `function_reads` (`read inside public.label_suffix()`, see [Functions that read
  tables](#functions-that-read-tables)).

A table read in several places is `all_keys` when one of them can't be traced, but
its other reads keep refreshing the rows they reach: a TVIEW's own table, read
where its key comes from, refreshes the row of each entity it writes. The reason
then ends with `the rows its other reads reach are still refreshed`, and the policy
decides only about the rest.

What happens is fixed per TVIEW by its `uncascaded_policy`, declared with the TVIEW
and stored with it:

| Policy | At create time | On a write to such a table |
|---|---|---|
| `error` (default) | `ERROR`: nothing is created; the HINT says what to declare | — |
| `full_refresh` | `NOTICE` | the whole TVIEW is brought up to date at flush, once per transaction or statement; unchanged rows are not rewritten |
| `warn` | `WARNING:  writes to public.tb_flag will not refresh public.tv_report (read in a subquery, with no condition linking it to the TVIEW key)` | nothing: the rows stay stale until a mapped table changes |

A TVIEW with such a table and no declared policy is refused:

```
ERROR:  writes to public.tb_flag would not refresh public.tv_report (read in a subquery, with no
        condition linking it to the TVIEW key): declare what such a write does with the TVIEW's
        uncascaded_policy
HINT:  To refresh public.tv_report in full on such writes: pg_tviews_create_or_replace(
       'public.tv_report', <definition>, options => '{"uncascaded_tables":
       {"public.tb_flag": "full_refresh"}}'), or for the whole TVIEW '{"uncascaded_policy":
       "full_refresh"}' (pg_tviews_create() takes the same options). "warn" accepts stale
       rows instead. Or join the tables on a column pg_tviews can trace.
```

Declare it with the TVIEW:

```sql fragment
SELECT pg_tviews_create_or_replace('tv_report', $$ … $$,
    options => '{"uncascaded_policy": "full_refresh"}');
```

`pg_tviews_create()` takes the same options. `CREATE TABLE … AS` creates the TVIEW
with the default, `error`.

Changing the option of an existing TVIEW with `pg_tviews_create_or_replace()` is an
`altered` change: the policy is stored and the TVIEW re-registered, with no rebuild.

`full_refresh` recomputes every row of the TVIEW on each flush that wrote to such a
table, so its cost grows with the TVIEW. Use it for small TVIEWs or small reference
tables ([a policy per table](#a-policy-per-table)), or rewrite the definition so that
the table is joined on a column pg_tviews can trace.

#### A policy per table

A TVIEW that reads a locale table or a small reference list nothing links to the key
can give that table its own policy, and keep refusing every other untraced read:

```sql fragment
SELECT pg_tviews_create_or_replace('public.tv_x', $q$ … $q$, '{
  "uncascaded_policy": "error",
  "uncascaded_tables": {"public.tb_locale": "full_refresh", "catalog.tb_currency": "full_refresh"}
}');
```

A write to a named table follows its policy; any other table no cascade reaches
follows `uncascaded_policy`, so a later edit of a view that adds an untraced read is
still refused. A named table the definition does not read, or whose writes it traces
(`local`, `mapped`, `propagated`), is refused, so the list cannot rot; so is one that
does not exist. `tviews.registry.options->'uncascaded_tables'` reports the map.
Leaving `uncascaded_tables` out of a later `pg_tviews_create_or_replace()` puts it back
to `{}`; passing another one is an `altered` change.

### Functions that read tables

A function the definition calls (directly, or in a view, subquery or CTE it reads)
that is not `IMMUTABLE` and lives outside `pg_catalog` may read tables pg_tviews
cannot see: a `STABLE` lookup of a setting, a translation. Writes to those tables
would leave the TVIEW stale, so under the `error` and `full_refresh` policies such a
call is refused unless it is declared, and under `warn` it is reported:

```
ERROR:  public.tv_contract calls public.label_suffix(), not immutable: the tables it reads are
        invisible to pg_tviews, and writes to them would not refresh public.tv_contract: declare
        them in function_reads
```

Declare the tables each function reads, naming the function with its argument types
(`[]` for a function that reads none, such as one reading a setting):

```sql fragment
SELECT pg_tviews_create_or_replace('public.tv_contract', $q$
    SELECT pk_contract, id, name || label_suffix() AS label FROM tb_contract $q$, '{
  "function_reads": {"public.label_suffix()": ["public.tb_setting"], "public.app_tag()": []},
  "uncascaded_tables": {"public.tb_setting": "full_refresh"}
}');
```

The declared tables become tables the TVIEW reads that no cascade reaches
(`all_keys`, `read inside public.label_suffix()`): they get the statement triggers,
appear in `base_tables`, `uncascaded_tables` and `cascade_kinds`, and their policy
decides what a write does. Above, `tb_setting` refreshes the TVIEW in full and any
other untraced read is still refused. A table the view also reads directly keeps
mapping the reads of it that can be traced. A declared function the definition does
not call, or that does not exist, is refused; `tviews.registry.options->'function_reads'`
reports the declarations.

Refreshes run as the TVIEW's owner with `search_path = pg_catalog, pg_temp`: a
function a definition calls must qualify the tables it reads (`public.tb_setting`) or
set its own path, with `pg_temp` last: `SET search_path = public, pg_temp`. The
refresh runs in the writer's session, and PostgreSQL looks up relations and types in
that session's temporary schema first unless the path names `pg_temp` later: a path
without `pg_temp` last would let the writer's temporary objects stand in for the
function's. Creating or replacing a TVIEW whose refresh runs such a function (one its
definition calls, directly or through an operator, aggregate or view, or a user
trigger on its table) is refused with `42P13`, whose hint gives the `ALTER FUNCTION`
that fixes it; the health check's `function_paths` lists the ones TVIEWs registered
earlier still run. pg_tviews sees calls, not function bodies: the time a function
reads (`now()` inside it) is not detected.

### Time-dependent TVIEWs

A definition that reads the current time (`CURRENT_DATE`, `CURRENT_TIME`,
`CURRENT_TIMESTAMP`, `LOCALTIME`, `LOCALTIMESTAMP`, `now()`, `clock_timestamp()`,
`statement_timestamp()`, `transaction_timestamp()`, `timeofday()`, one-argument
`age()`), directly or in a view, subquery or CTE it reads, has rows that change
with no write: `end_date >= CURRENT_DATE AS is_current` flips at midnight. Under the
`error` and `full_refresh` policies it is refused unless it declares who brings it
up to date; under `warn` it is created with a WARNING.

```sql fragment
SELECT pg_tviews_create_or_replace('public.tv_contract', $q$
    SELECT pk_contract, id, name, end_date >= CURRENT_DATE AS is_current FROM tb_contract $q$,
    '{"time_refresh": "external"}');
```

`tviews.registry.time_dependent` reports such TVIEWs (also one created under `warn`),
and `options->>'time_refresh'` the declaration. Writes refresh it as usual; at the boundary,
something outside calls

```sql fragment
CALL tviews.pg_tviews_time_boundary();                                   -- every one you own
SELECT * FROM tviews.pg_tviews_refresh_time_dependent('public.tv_contract');
```

Each compares the TVIEW's rows with its view's at that instant and refreshes the rows
that differ, as writes refresh theirs (the TVIEWs reading them follow): a writer waits
only when it writes a row the boundary changes, and only for that row. The procedure
refreshes every time-dependent TVIEW you own, dependencies first, and commits after
each; the function does one TVIEW, or all of them in your transaction
(`pg_tviews_refresh_time_dependent()`), and returns the TVIEWs refreshed.
`tviews.registry.time_boundary` is the instant each TVIEW was last brought to: the
refreshing transaction's `now()`. Every row equals the definition evaluated at an instant no
earlier than the last boundary, with one window: a transaction that began before the
boundary computes its rows with its own, earlier `now()`. If it writes the TVIEW after
the boundary was announced, its keys are recorded as it commits and a background worker
refreshes them again right after (the health component `time_handoff` counts them); if
it was writing the TVIEW already, the time refresh waits for it to end. A transaction
that only reads, such as `pg_dump`'s, is never waited for. With pg_cron, just after midnight:

```sql fragment
SELECT cron.schedule('tviews-day', '1 0 * * *', 'CALL tviews.pg_tviews_time_boundary()');
```

`time_refresh` on a definition that reads no time is refused, at creation as when
changing a TVIEW. A literal evaluated at run time (`'now'::timestamptz`) is not detected: pass
the date as data, or write `now()`.

### Rendering

A value's text depends on session settings: `to_jsonb(timestamptz)` on `TimeZone`,
`::text` of a date or time on `DateStyle` too, of an interval on `IntervalStyle`, of a
float on `extra_float_digits`, of a `bytea` on `bytea_output`. Every computation of a
TVIEW's rows (creation, refreshes on writes, `pg_tviews_refresh()`, the time refresh,
`create_or_replace`) runs under fixed values, whoever writes and from whatever session:

| Setting | Value |
|---|---|
| `TimeZone` | `UTC` |
| `DateStyle` | `ISO, YMD` |
| `IntervalStyle` | `postgres` |
| `extra_float_digits` | `1` |
| `bytea_output` | `hex` |
| `lc_monetary`, `lc_numeric`, `lc_time` | `C` |
| `timezone_abbreviations` | `Default` |
| `array_nulls` | `on` |
| `quote_all_identifiers` | `off` |
| `transform_null_equals` | `off` |
| `standard_conforming_strings` | `on` |
| `xmlbinary` | `base64` |
| `xmloption` | `content` |
| `gin_fuzzy_search_limit` | `0` |
| `plan_cache_mode` | `auto` |
| `jit` | `off` |
| the planner settings (`enable_*`, cost constants, `work_mem`, …) | the server's value: the configuration file's, the command line's or `ALTER DATABASE … SET`'s, else the built-in default |
| `default_text_search_config` | the creating session's, kept with the TVIEW |

so a TVIEW's rows don't depend on who wrote last, nor on settings a role carries
(`ALTER ROLE … SET`). The frame as a whole (role, `search_path`, these settings) is specified in
[owner-frame.md](owner-frame.md). The session's own settings are left
as they were. The definition itself is parsed under the caller's settings, as `CREATE
VIEW` parses it; a text-to-date conversion inside it runs at refresh time and reads
`ISO, YMD`.

`CURRENT_DATE` and `now()::date` in a refresh are the **UTC** day. For a local day,
write it in the definition, `(now() AT TIME ZONE 'Europe/Paris')::date`, and call
`pg_tviews_refresh_time_dependent()` just after that zone's midnight.

To compare a TVIEW with its definition, run the definition under the same settings:

```sql fragment
BEGIN;
SET LOCAL TimeZone = 'UTC'; SET LOCAL DateStyle = 'ISO, YMD'; SET LOCAL IntervalStyle = 'postgres';
SET LOCAL extra_float_digits = 1; SET LOCAL bytea_output = 'hex';
SELECT count(*) FROM (TABLE tv_event EXCEPT SELECT … ) d;
COMMIT;
```

## Privileges

A TVIEW's table is an ordinary table: grant on it as on any other, and row-level
security on it applies to its readers. Its backing view, in `tviews`, is its owner's
alone, because it reads the base tables with the owner's privileges (a reader granted
it would read every row the definition yields, whatever a policy on `tv_<entity>`
hides):

- no grant on the table reaches the view (`ON ALL TABLES IN SCHEMA app` and default
  privileges included); readers read `tv_<entity>`;
- a privilege granted on the view itself, or on one of its columns, is revoked when
  the TVIEW is created or rebuilt, and after every `GRANT`, `REVOKE`, `ALTER TABLE …
  OWNER TO` and `REASSIGN OWNED`;
- `ALTER TABLE tv_<entity> OWNER TO` (and `REASSIGN OWNED`) gives the view the new
  owner, who reads the base tables through it;
- whether a TVIEW holds what its definition yields (a restore that left the data out
  included) is the health check's `freshness` component, which reads each backing view
  as its owner, and `pg_tviews_verify(tview)`.

`USAGE` on `tviews` is granted to `PUBLIC` by the extension.

Creating a TVIEW needs `CREATE` on its schema, `SELECT` on what the definition reads
and `TRIGGER` on each base table. Replacing, dropping, refreshing or re-registering a
TVIEW requires owning it (or being a member of its owner, or of the extension's
owner), otherwise `42501`. The maintenance functions that act on every TVIEW are not
executable by `PUBLIC` ([Operator role](../user-guides/operators.md#operator-role)).

## Row-level security on `tv_*`

A TVIEW's rows are the same for every reader: pg_tviews computes them as the TVIEW's
owner. What each reader may read of them is the policies on `tv_<entity>`, as on any
table. The pattern:

```sql fragment
-- The scope columns, projected beside data.
SELECT tviews.pg_tviews_create('tv_contract', $$
    SELECT c.pk_contract, c.id, c.tenant_id, c.path,
           jsonb_build_object('name', c.name, 'sites', …) AS data
    FROM tb_contract c … $$);
ALTER TABLE tv_contract ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant ON tv_contract FOR SELECT
    USING (tenant_id = nullif(current_setting('app.tenant_id', true), '')::uuid);
```

- **What a reader reads of a row is everything in it.** A document embeds its children
  and copies columns whole: every embedded collection, and every copied column, must be
  readable by every reader of its parent row. Content scoped more narrowly than its
  parent (a child table whose policy is narrower, a column some readers may not
  select) is not embedded: make it a TVIEW of its own, read through its own table and
  policy. The health check's `tv_policies` component reports a TVIEW embedding rows of
  a table with row security whose policies differ from its own, and a TVIEW without row
  security that other roles read while a table it reads filters its readers.
- **The owner reads every row.** `ENABLE ROW LEVEL SECURITY` leaves the table's owner
  out of its policies, as PostgreSQL does. Under `FORCE ROW LEVEL SECURITY` a policy
  would hide rows from the refresh, which would leave them stale: every statement
  pg_tviews runs on the table (refreshes, the rebuild, the time refresh) fails with
  `55000` unless the owner has a permissive policy that filters nothing, and no
  restrictive policy applies to it:

  ```sql fragment
  CREATE POLICY tviews_owner ON tv_contract FOR ALL TO app_owner
      USING (true) WITH CHECK (true);
  ```

  `ALTER TABLE … FORCE ROW LEVEL SECURITY` is not refused, since `pg_restore` runs it
  before `CREATE POLICY`: it warns, and the health check's `tv_policies` component
  reports the table until it is fixed. pg_tviews' statements run with `row_security =
  on` whatever the session says ([The owner frame](owner-frame.md)).
- **A definition does not read its reader**: `CURRENT_USER`, `CURRENT_ROLE` and `USER`
  are refused ([Refused definitions](#refused-definitions)).
- **Indexes.** Every column whose name ends in `_id` gets a managed B-tree index,
  `tenant_id` included: add only what the policies need besides, such as a GiST index
  on `(tenant_id, path)` (`btree_gist`). A refresh that leaves `tenant_id` and `path`
  unchanged stays a HOT update with these indexes, as long as none is on `data`.
- **Changing the TVIEW.** A `pg_tviews_create_or_replace()` that rebuilds the table
  puts its row security and policies back on the new table; a policy naming a column
  the new definition dropped fails the change, naming the policy.

## DROP TABLE tv_*

```sql fragment
DROP TABLE [IF EXISTS] tv_<entity> [CASCADE];
-- or
SELECT tviews.pg_tviews_drop('tv_<entity>', if_exists => true, cascade => false);
```

Dropping a TVIEW's table removes its triggers, its backing view and its registration
with it.

A TVIEW that another TVIEW reads cannot be dropped alone: the other TVIEW's backing
view depends on its table, and PostgreSQL refuses (`cannot drop table tv_user because
other objects depend on it`). Drop the readers first, or use `CASCADE`, which drops
every TVIEW that reads it too. To list them:

```sql fragment
SELECT schema, name FROM tviews.registry
WHERE 'public.tv_user'::regclass = ANY (base_tables);
```

**Dropped with something else.** A TVIEW whose table goes as a dependent of another
object, its schema (`DROP SCHEMA app CASCADE`), a base table or view its definition
reads (`DROP TABLE tb_post CASCADE`), or its owner's objects (`DROP OWNED BY`), is
deregistered with it: its triggers are removed and its backing view in `tviews` is
dropped along with what depends on it, so the TVIEW can be created again under the
same name.

**`DROP EXTENSION pg_tviews CASCADE`** drops the triggers and every backing view; the
`tv_*` tables stay as plain tables with their rows. Recreating a TVIEW under the same
name needs the table out of the way first (drop it, or rename it and copy what you
need). A backing view left by a drop in a session that never loaded the library (no
`shared_preload_libraries`) is dropped by the next `pg_tviews_create()` of that
TVIEW, with a NOTICE, when no TVIEW is registered with it and nothing depends on it.

## Changing a TVIEW

Change a TVIEW's definition or storage with `pg_tviews_create_or_replace()`, which makes
the smallest change (`unchanged`, `altered`, `replaced` in place, or `rebuilt`). Pass
every option the TVIEW should have: one left out goes back to its default.

```sql fragment
SELECT tviews.pg_tviews_create_or_replace('tv_post', $$ SELECT … $$,
                                          '{"fillfactor": 90}');
```

`ALTER TABLE tv_<entity> SET LOGGED` or `SET UNLOGGED` switches the table like the
`logged` option; switching a reset UNLOGGED TVIEW to LOGGED fills it first.

### UNLOGGED sources

A crash or a promotion empties an UNLOGGED table without firing a trigger, so a
LOGGED TVIEW reading one would keep rows whose sources are gone. Refused
(`0A000`, naming the relation): creating a LOGGED TVIEW that reads an UNLOGGED
table, an UNLOGGED partition of a root it reads, or an UNLOGGED TVIEW; and, under
a LOGGED TVIEW, `ALTER TABLE … SET UNLOGGED` of a table it reads or of a
partition of one, `CREATE UNLOGGED TABLE … PARTITION OF` and `ATTACH PARTITION`
of an UNLOGGED table. An UNLOGGED TVIEW may read UNLOGGED tables: both are
emptied together, and its reads fail (`reset`) until the next write refills it.

A column rename on a table or view the definition reads (`ALTER TABLE tb_post RENAME
COLUMN title TO headline`) is followed: the stored definition and plan are rewritten
with the new name.

A retype or a drop of such a column is not followed: the TVIEW's backing view
(`tviews.<schema>__tv_<entity>`) reads it, so PostgreSQL refuses `ALTER COLUMN … TYPE`
(`0A000`, `cannot alter type of a column used by a view or rule`) and `DROP COLUMN`
(`2BP01`). Drop the TVIEW with `pg_tviews_drop()`, change the column, and create it
again with the new definition, which fills it from the view:

```sql fragment
SELECT tviews.pg_tviews_drop('tv_user');
ALTER TABLE tb_user ALTER COLUMN age TYPE bigint;
SELECT tviews.pg_tviews_create_or_replace('tv_user', $$ SELECT … $$);
```

`DROP COLUMN … CASCADE` drops the backing view, and with it the whole TVIEW: its
registration, `tv_<entity>` and its triggers.

### Changes to what a definition reads

A change PostgreSQL lets through to a view, function, column or key a definition
reads is followed in its statement: each TVIEW reaching it is re-derived as its
owner (its plan and triggers derived again, its rows recomputed), then the TVIEWs
reading those.

- `CREATE OR REPLACE VIEW` of a view the definition reads, directly or through
  other views; `CREATE OR REPLACE FUNCTION` and `ALTER FUNCTION` of a function it
  calls, directly, through a view, or from another such function. A replace that
  changes nothing (the same body and attributes) re-derives nothing.
- `ALTER COLUMN … TYPE` of a column read only as part of a whole row (`to_jsonb(t)`,
  `t::text`) or inside a declared function's body (`function_reads`), which
  PostgreSQL records no dependency on: the TVIEWs reading the table are refreshed.
- `ALTER TABLE … ALTER COLUMN … DROP NOT NULL` of a column a TVIEW's plan relies on
  never being `NULL` (an `IN (SELECT …)` shown as a value or under `NOT`), on its table or
  one that table inherits from: the TVIEW is
  re-derived without it, and the statement fails when its `uncascaded_policy` is then
  `error`.
- `DROP INDEX` of a unique index, or `ALTER TABLE … DROP CONSTRAINT` of a unique or
  primary key, on a table a TVIEW reads whose plan relies on its keys naming one
  row: the TVIEW is re-derived without it. A definition this release then refuses
  fails the statement (below); one it accepts with keys that may now repeat fails
  the write that brings a duplicate (`21000`), never storing it.
  `DROP INDEX CONCURRENTLY` of such an index commits on its own, so the TVIEW
  cannot be re-derived with it: it is refused (`0A000`); drop it without
  `CONCURRENTLY`.

When the definition no longer holds (the replaced function became `VOLATILE`, the
view now reads a partition), the statement fails (`0A000`), naming the statement,
the object and the TVIEW, when its issuer has the privileges of the TVIEW's owner.
Another role's statement (the owner of a function a TVIEW calls) goes through: the
TVIEW is marked invalid (`refused`, see [the invalid state](api.md#the-invalid-state))
with a WARNING, its reads fail until it is repaired with `pg_tviews_reregister()` or
replaced with `pg_tviews_create_or_replace()`.

Two statements change the values a TVIEW reads without writing a row, and refresh the
TVIEWs reading them in the statement: `ALTER TABLE … ALTER COLUMN … SET EXPRESSION`
on a generated column a definition reads, and
`ALTER TYPE … RENAME VALUE` of an enum a TVIEW shows (a column of it, of a domain or an
array over it, or a label named in the definition). `DROP EXPRESSION` keeps the
values: nothing to refresh.

The columns of `tv_<entity>` itself are its definition's: refreshes write each one
by name, with the backing view's type. `ALTER TABLE tv_<entity>` refuses (`42809`)
`RENAME COLUMN`, `DROP COLUMN`, and `ALTER COLUMN … TYPE` on `pk_<entity>`, `id` or
`data`, or to a type the view's column does not convert to on assignment. Change the
column in the definition with `pg_tviews_create_or_replace()` instead. Other `ALTER
TABLE` forms (storage, compression, fillfactor, a type the view's converts to) run.

## Triggers

Creating a TVIEW installs triggers on each table its definition reads, by the table's
kind in `tviews.registry.cascade_kinds` (see [How a write finds the TVIEW rows to
refresh](#how-a-write-finds-the-tview-rows-to-refresh)):

| Kind | Triggers |
|---|---|
| `local` | a row trigger (`tviews.pg_tview_trigger_handler`) that queues the keys of each changed row |
| `mapped`, `all_keys` | three statement triggers with transition tables (`tviews.pg_tview_delta_trigger`, one per `INSERT`, `UPDATE`, `DELETE`) |
| `propagated` | none |

Every table but a `propagated` one also gets a statement-level flush trigger
(`tviews.pg_tview_flush_trigger`), which refreshes the queued keys at the end of each
statement, and an `AFTER TRUNCATE` trigger (`tviews.pg_tview_truncate_trigger`).

A table carries one set of these, however many TVIEWs read it: the union of what its
readers need, named `trg_tview_<role>_on_<schema>_<table>`, without arguments. Each
trigger serves every TVIEW of its kind on the table. Creating a second TVIEW over a
table adds no trigger unless it needs a kind the table lacks, and dropping one removes
none until the last reader of the table goes. Each partition of a partitioned table
gets one flush and one truncate trigger. Creating a TVIEW still needs the `TRIGGER`
privilege on every table it reads, whether or not the set is already there.

`ALTER TABLE … DISABLE TRIGGER` of a pg_tviews trigger marks every TVIEW reading the
table invalid until it is refreshed ([the invalid state](api.md#the-invalid-state));
`ENABLE REPLICA`/`ALWAYS` and `DROP TRIGGER` of one are refused (`0A000`). Use
[`pg_tviews_suspend_triggers()`](api.md#suspending-refresh) to defer refreshes. Nothing
needs installing by hand: `tviews.pg_tviews_check_health()` reports missing, orphaned
or disabled triggers, and `SELECT * FROM tviews.pg_tviews_reregister_all()`
re-installs them.

### The TVIEW's own table

pg_tviews is the only writer of a TVIEW's table. Each `tv_<entity>` carries a statement
trigger, `trg_tview_guard` (`tviews.pg_tview_guard_trigger`), that refuses an `INSERT`,
`UPDATE`, `DELETE` or `TRUNCATE` from outside pg_tviews with `55000`, whoever runs it,
its owner and a superuser included: a row written by hand would leave the table, and
every document embedding the row, differing from the definition until the next refresh.

- **The owner's `TRUNCATE`** is allowed, to rebuild the table with
  `SELECT tviews.pg_tviews_refresh('tv_<entity>')`.
- **`pg_dump` and `pg_restore`**: a full restore creates the trigger after loading the
  data. A **data-only** restore into an existing schema is refused at the first TVIEW
  table: leave the TVIEW tables' data out (`pg_dump --exclude-table-data='*.tv_*'`), and
  pg_tviews refills each empty TVIEW from its definition. `--disable-triggers` also
  skips the rebind of pg_tviews' catalog rows: the TVIEWs it loads are marked invalid
  until `pg_tviews_reregister`.
- **Logical replication and `session_replication_role = replica`**: a write to a TVIEW's
  table in replica mode is refused like one to a table it reads. A subscription's apply
  worker bypasses the guard as it bypasses every ordinary trigger: a TVIEW table a
  subscription writes is reported by the health check (component `triggers`).
- The health check also reports a guard missing or disabled; `pg_tviews_reregister()`
  restores a missing one.

### Firing order

PostgreSQL fires the triggers of one timing and level on a table in name order (byte
order: `A`–`Z`, then `_`, then `a`–`z`), row triggers before statement triggers. The
order of pg_tviews' triggers relative to yours is part of its contract:

| Trigger | Level | Fires |
|---|---|---|
| `trg_tview_row_on_*` | `AFTER INSERT OR UPDATE OR DELETE`, row | queues the keys of the row, for every TVIEW reading it by key |
| `trg_tview_delta_i_on_*`, `trg_tview_delta_u_on_*`, `trg_tview_delta_d_on_*` | `AFTER INSERT`, `UPDATE`, `DELETE`, statement, with transition tables | queue the keys the statement's changed rows map to, for every TVIEW mapping the table |
| `trg_tview_flush_on_*` | `AFTER INSERT OR UPDATE OR DELETE`, statement | refreshes everything queued |
| `trg_tview_truncate_on_*` | `AFTER TRUNCATE`, statement | refreshes the TVIEWs over the table whole |

What a user trigger on a base table sees:

- A `BEFORE` trigger, or an `AFTER … FOR EACH ROW` trigger, fires before the flush:
  the TVIEWs are as they were before the statement.
- An `AFTER … FOR EACH STATEMENT` trigger whose name sorts before `trg_tview_flush_`
  (`audit_post`, `a_check`) fires before the flush: the TVIEWs are not refreshed for
  this statement yet.
- One whose name sorts after `trg_tview_flush_on_<schema>_<table>` (`zz_notify`,
  `u_sync`) fires after it: the TVIEWs are refreshed.
- A write such a trigger makes to a base table (a nested statement) is not flushed on
  its own: the enclosing statement refreshes it, at its flush when the write comes
  before it, or when the statement finishes when it comes after. Each TVIEW row is then
  refreshed once, from the final state
  (`test/sql/regress/transactions/regress_trigger_writes_own_table.sql`).

Keep your trigger names off the `trg_tview_` prefix, so the order stays plain.

A user trigger on a `tv_*` table fires during the flush, when pg_tviews inserts,
updates or deletes that row (a statement trigger there, for each statement of the
flush that writes the table). It runs
as the refresh does, as the TVIEW's owner with `search_path = pg_catalog, pg_temp`, so
it qualifies the names it uses. A write it makes to a base table is refreshed in the
same flush, together with every TVIEW reading the rows it changed, even those the flush
already refreshed. A trigger that keeps writing back what the refresh reads never
settles: the flush fails with `54001` after 1,000 entity batches, and the write with it
(`test/sql/regress/transactions/regress_trigger_writes_back_during_flush.sql`,
`regress_requeued_during_flush.sql`).

A commit with refresh work still queued (a flush trigger dropped or disabled) fails
with `55000`; a write whose row trigger cannot tell what to refresh (a plan that does
not decode) fails naming the TVIEW, with the `pg_tviews_reregister` hint.

## Troubleshooting

| Error | SQLSTATE | Fix |
|---|---|---|
| `TVIEW tv_foo does not match its definition, which is keyed on pk_post` | `22023` | name the TVIEW after the key, or alias the key `pk_foo` |
| `Invalid SELECT statement: no column to key the rows on …` | `42601` | output a `pk_<entity>` column |
| `Invalid SELECT statement: a TVIEW is defined by exactly one SELECT` | `42601` | remove the other statements |
| `TVIEW tv_post already exists` | `42P07` | use `pg_tviews_create_or_replace()` |
| `writes to … would not refresh …` | `22023` | declare an `uncascaded_policy` or `uncascaded_tables` ([Tables no cascade reaches](#tables-no-cascade-reaches)), or join on a traceable column |
| `relations would read each other in a cycle: …` | `42P17` | restructure the definitions so no TVIEW reads itself through others |
| `pk_x is uuid: a TVIEW's pk_<entity> must be an integer key …` | `42804` | key on an integer column, and keep the uuid in `id` |
| `RENAME COLUMN on TVIEW public.tv_x is refused …` | `42809` | change the definition with `pg_tviews_create_or_replace()` |
| `cannot drop table tv_user because other objects depend on it` | `2BP01` | drop the TVIEWs that read it first, or `DROP TABLE … CASCADE` |

See [Troubleshooting](../operations/troubleshooting.md) for refresh problems and the
[error reference](../error-reference.md) for every SQLSTATE.

## See also

- [Supported shapes](shapes.md): every definition shape, maintained or refused
- [Contract for tools](read-contract.md): `tviews.registry` and
  `pg_tviews_create_or_replace()`
- [API Reference](api.md)
- [FraiseQL Integration Guide](../getting-started/fraiseql-integration.md)
