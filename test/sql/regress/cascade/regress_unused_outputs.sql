-- Issue #344: a column of a subquery, CTE or view in FROM that no enclosing level
-- reads, and that decides no row, is not in the read set, so a write to it skips
-- the TVIEW. The same column kept by a DISTINCT, a GROUP BY, a set-returning
-- function or a UNION decides rows: it stays in the read set, and a write to it
-- refreshes. Every TVIEW stays fresh after every write.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/cascade/regress_unused_outputs.sql
-- expect-output: issue #344 unused outputs: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION '#344 FAIL: %', what; END IF; END $$;

-- Whether TVIEW tv's plan reads column col of table tb (an unknown read set
-- reads every column).
CREATE FUNCTION reads(tv regclass, tb regclass, col text) RETURNS boolean LANGUAGE sql AS $$
    SELECT bool_or(x->'read_set' IS NULL OR jsonb_typeof(x->'read_set') = 'null'
                   OR x->'read_set' @> to_jsonb(a.attnum::int))
      FROM tviews.pg_tview_meta m, jsonb_array_elements(m.plan->'tables') x,
           pg_attribute a
     WHERE m.table_oid::oid = tv::oid AND (x->>'relid')::oid = tb::oid
       AND a.attrelid = tb AND a.attname = col
$$;

CREATE TABLE tb_shop (pk_shop int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      name text NOT NULL, amount int NOT NULL, deleted_at timestamptz);
INSERT INTO tb_shop (pk_shop, name, amount) VALUES (1, 'a', 1), (2, 'b', 2), (3, 'c', 3);
CREATE VIEW v_shop_all AS SELECT pk_shop, id, name, amount, deleted_at FROM tb_shop;

-- Unused: a subquery, a view, a CTE the planner inlines.
SELECT tviews.pg_tviews_create('tv_sub', $$
    SELECT x.pk_shop AS pk_sub, x.id, jsonb_build_object('name', x.name) AS data
    FROM (SELECT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t) x $$);
SELECT tviews.pg_tviews_create('tv_view', $$
    SELECT s.pk_shop AS pk_view, s.id, jsonb_build_object('name', s.name) AS data
    FROM v_shop_all s $$);
SELECT tviews.pg_tviews_create('tv_cte', $$
    WITH c AS (SELECT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t)
    SELECT c.pk_shop AS pk_cte, c.id, jsonb_build_object('name', c.name) AS data FROM c $$);

-- Kept: the same output decides rows, or the planner computes it (a CTE it
-- materializes computes every output).
SELECT tviews.pg_tviews_create('tv_ctem', $$
    WITH c AS MATERIALIZED (SELECT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t)
    SELECT c.pk_shop AS pk_ctem, c.id, jsonb_build_object('name', c.name) AS data FROM c $$);
SELECT tviews.pg_tviews_create('tv_distinct', $$
    SELECT x.pk_shop AS pk_distinct, x.id, jsonb_build_object('name', x.name) AS data
    FROM (SELECT DISTINCT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t) x $$);
SELECT tviews.pg_tviews_create('tv_grouped', $$
    SELECT x.pk_shop AS pk_grouped, x.id, jsonb_build_object('name', x.name) AS data
    FROM (SELECT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t
          GROUP BY t.pk_shop, t.id, t.name, t.amount) x $$);
SELECT tviews.pg_tviews_create('tv_srf', $$
    SELECT x.pk_shop AS pk_srf, x.id, jsonb_build_object('name', x.name) AS data
    FROM (SELECT t.pk_shop, t.id, t.name,
                 unnest(CASE WHEN t.amount > 0 THEN ARRAY[1] ELSE ARRAY[]::int[] END) AS g
          FROM tb_shop t) x $$);
SELECT tviews.pg_tviews_create('tv_union', $$
    SELECT x.pk_shop AS pk_union, x.id, jsonb_build_object('name', x.name) AS data
    FROM (SELECT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t WHERE t.pk_shop <= 2
          UNION
          SELECT t.pk_shop, t.id, t.name, t.amount FROM tb_shop t WHERE t.pk_shop > 2) x $$);

SELECT must(NOT reads(tv, 'tb_shop', 'amount'), tv || ' reads tb_shop.amount, which nothing reads')
  FROM unnest(ARRAY['tv_sub', 'tv_view', 'tv_cte']) tv;
SELECT must(NOT reads(tv, 'tb_shop', 'deleted_at'), tv || ' reads tb_shop.deleted_at')
  FROM unnest(ARRAY['tv_view']) tv;
SELECT must(reads(tv, 'tb_shop', 'name'), tv || ' does not read tb_shop.name')
  FROM unnest(ARRAY['tv_sub', 'tv_view', 'tv_ctem', 'tv_cte', 'tv_distinct', 'tv_grouped',
                    'tv_srf', 'tv_union']) tv;
SELECT must(reads(tv, 'tb_shop', 'amount'), tv || ' does not read tb_shop.amount, which it keeps')
  FROM unnest(ARRAY['tv_ctem', 'tv_distinct', 'tv_grouped', 'tv_srf', 'tv_union']) tv;

CREATE FUNCTION all_fresh(what text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE tv text; diff text;
BEGIN
    FOREACH tv IN ARRAY ARRAY['sub', 'view', 'ctem', 'cte', 'distinct', 'grouped', 'srf', 'union'] LOOP
        diff := fresh_diff(('tv_' || tv)::regclass, 'pk_' || tv);
        PERFORM must(diff IS NULL, format('tv_%s after %s: %s', tv, what, diff));
    END LOOP;
END $$;

UPDATE tb_shop SET amount = amount + 10 WHERE pk_shop = 1;
SELECT all_fresh('a write to amount');
UPDATE tb_shop SET deleted_at = now() WHERE pk_shop = 2;
SELECT all_fresh('a write to deleted_at');
-- amount 0: the set-returning function returns no row for shop 3.
UPDATE tb_shop SET amount = 0 WHERE pk_shop = 3;
SELECT all_fresh('amount set to 0');
SELECT must((SELECT count(*) FROM tv_srf) = 2, 'tv_srf kept the row amount 0 drops');
UPDATE tb_shop SET name = 'z' WHERE pk_shop = 1;
SELECT all_fresh('a write to name');
SELECT must((SELECT data->>'name' FROM tv_sub WHERE pk_sub = 1) = 'z', 'tv_sub missed a write to name');

SELECT 'issue #344 unused outputs: PASS' AS result;

DROP EXTENSION pg_tviews CASCADE;
