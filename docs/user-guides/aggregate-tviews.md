# Aggregate TVIEWs

An aggregate TVIEW materializes the `GROUP BY` groups of its source tables: one row per
group, keyed by `pk_<entity>`. Its rows are groups, not the rows of one table.

The examples on this page run in order in one database:

```sql
CREATE EXTENSION IF NOT EXISTS jsonb_delta;
CREATE EXTENSION IF NOT EXISTS pg_tviews CASCADE;

CREATE TABLE tb_user (
    pk_user BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id UUID NOT NULL DEFAULT gen_random_uuid() UNIQUE,
    name TEXT NOT NULL
);
CREATE TABLE tb_order (
    pk_order BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    fk_user BIGINT NOT NULL REFERENCES tb_user (pk_user),
    total NUMERIC NOT NULL
);

INSERT INTO tb_user (name) VALUES ('Alice'), ('Bob'), ('Carol');
INSERT INTO tb_order (fk_user, total) VALUES (1, 10), (1, 20), (2, 5);
```

Create it with `tviews.pg_tviews_create()` and the `group_keys` option:

```sql
SELECT tviews.pg_tviews_create('tv_user_summary', $$
    SELECT o.fk_user AS pk_user_summary,
           u.id,
           jsonb_build_object('name', u.name, 'orders', count(*), 'total', sum(o.total)) AS data
    FROM tb_order o JOIN tb_user u ON u.pk_user = o.fk_user
    GROUP BY o.fk_user, u.id, u.name
$$, '{"group_keys": {"tb_order": "fk_user", "tb_user": "pk_user"}}');
```

The `group_keys` option names for each source table the column whose value
**is** the group key: a change to a `tb_order` row affects the group `fk_user`, a change
to a `tb_user` row the group `pk_user`. pg_tviews finds the same columns in the
definition's query tree (each table whose column equals `pk_<entity>` through the
`GROUP BY` and its joins) and checks the declaration against them; a table the
declaration does not list but whose column equals the key (read in a subquery
correlated on it, say) refreshes its groups too. The columns may have any names;
`tviews.registry` shows the declaration in `options`:

```sql
SELECT options->'group_keys' AS group_keys FROM tviews.registry
WHERE entity = 'user_summary';
```

## How it stays in sync

A write to a listed source table refreshes the groups its row belongs to, before and
after the write: an UPDATE that moves an order to another user refreshes both users.
Each touched group is recomputed from the backing view: a group that
appears is inserted, one that changes is updated, one that empties is deleted.

```sql
UPDATE tb_order SET fk_user = 2 WHERE total = 20;   -- moves an order: groups 1 and 2
INSERT INTO tb_order (fk_user, total) VALUES (3, 7); -- a new group
DELETE FROM tb_order WHERE fk_user = 1;              -- empties group 1

SELECT pk_user_summary, data->>'orders' AS orders, data->>'total' AS total
FROM tv_user_summary ORDER BY pk_user_summary;
```

The refresh narrows the aggregate with `WHERE pk_<entity> = ANY(…)`, which PostgreSQL
pushes below the `GROUP BY`, so only the touched groups are aggregated. The cost of a
write is therefore the cost of recomputing its group: small groups are cheap, a group
with millions of rows is recomputed in full on every write to it
(`tviews.pg_tviews_profile()` reports the fan-out).

## Rules

A TVIEW with `group_keys` refuses a definition it cannot maintain group by group:

- The definition is a single `SELECT … GROUP BY` (no UNION).
- `pk_<entity>` is a plain column that is also a `GROUP BY` key (not an expression).
- No window functions (`OVER (…)`): a window spans rows of other groups, so a group
  cannot be recomputed on its own.
- Every table in `group_keys` must be read by the definition, have the named column,
  and that column must equal the group key in the definition.

Renaming a group key column keeps the aggregate maintained (`group_keys` follows).

## Embedding an aggregate in another TVIEW

Another TVIEW can embed an aggregate by joining its table `tv_<entity>` (or its backing
view) with an equality on `pk_<entity>`:

```sql
CREATE TABLE tv_user AS
SELECT u.pk_user, u.id,
       jsonb_build_object('name', u.name, 'summary', s.data) AS data
FROM tb_user u LEFT JOIN tv_user_summary s ON s.pk_user_summary = u.pk_user;

INSERT INTO tb_order (fk_user, total) VALUES (1, 42);  -- Alice's group appears again

SELECT data->'summary'->>'total' AS total FROM tv_user WHERE pk_user = 1;
```

When a group changes, the rows whose output column on the other side of that equality
holds the group key are refreshed: here `tv_user` rows with `pk_user` equal to the group
key, including a user whose first order just created the group. The column is recorded
in the TVIEW's propagation plan and indexed if it is not the primary key.

Project that column (`u.pk_user` above, possibly under an alias). Without it, or when the
aggregate decides which rows there are (`WHERE (s.data->>'total')::numeric > 100`), the
TVIEW stays as fresh, but every write to the aggregate's source tables runs a mapping
query ([Embedding another TVIEW](../reference/ddl.md#keys)). Create the aggregate before
the TVIEWs that embed it.
