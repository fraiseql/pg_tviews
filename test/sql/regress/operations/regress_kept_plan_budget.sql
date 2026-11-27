-- A backend's kept plans are bounded by the memory they take (#300): past the
-- budget the least recently used are freed, and prepared again when needed.
-- pg_tviews.test_kept_plan_budget_kb (test builds) lowers the budget to 1 MB, so
-- 50 TVIEWs written once go past it.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_kept_plan_budget.sql
-- expect-output: kept plan budget: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'kept plan budget FAIL: %', what; END IF; END $$;
CREATE FUNCTION stat(name text) RETURNS bigint LANGUAGE sql AS $$
    SELECT (tviews.pg_tviews_show_queue()->>name)::bigint $$;

DO $$ BEGIN
  FOR i IN 1..50 LOOP
    EXECUTE format('CREATE TABLE tb_e%s (pk_e%s int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text)', i, i);
    EXECUTE format('INSERT INTO tb_e%s (pk_e%s, name) VALUES (1, ''n'')', i, i);
    PERFORM tviews.pg_tviews_create(format('tv_e%s', i),
      format('SELECT pk_e%s, id, jsonb_build_object(''name'', name) AS data FROM tb_e%s', i, i));
  END LOOP;
END $$;

-- A fresh backend: its kept plans are this test's.
\c
SET client_min_messages TO WARNING;
SET pg_tviews.test_kept_plan_budget_kb = 1024;
DO $$ BEGIN
  FOR i IN 1..50 LOOP
    EXECUTE format('UPDATE tb_e%s SET name = name || ''.'' WHERE pk_e%s = 1', i, i);
  END LOOP;
END $$;
SELECT stat('kept_plans') AS kept, stat('kept_plan_bytes') AS bytes, stat('plans_prepared') AS prepared \gset
SELECT must(:bytes <= 1024 * 1024 + 256 * 1024,
            format('%s kept plans take %s bytes, past the 1 MB budget', :kept, :bytes));
SELECT must(:kept < :prepared, format('%s plans kept of %s prepared: none freed', :kept, :prepared));

-- The first TVIEW's plans were freed: written again, they are prepared again,
-- and the TVIEW is right.
UPDATE tb_e1 SET name = 'again' WHERE pk_e1 = 1;
SELECT must(stat('plans_prepared') > :prepared, 'tv_e1''s plans were not prepared again');
SELECT must((SELECT data->>'name' FROM tv_e1 WHERE pk_e1 = 1) = 'again', 'tv_e1 is stale');
SELECT must((SELECT data->>'name' FROM tv_e50 WHERE pk_e50 = 1) = 'n.', 'tv_e50 is stale');

-- With the built-in budget nothing is freed: 50 TVIEWs fit.
RESET pg_tviews.test_kept_plan_budget_kb;
\c
SET client_min_messages TO WARNING;
DO $$ BEGIN
  FOR i IN 1..50 LOOP
    EXECUTE format('UPDATE tb_e%s SET name = name || ''.'' WHERE pk_e%s = 1', i, i);
  END LOOP;
END $$;
SELECT must(stat('kept_plans') = stat('plans_prepared'),
            format('%s plans kept of %s prepared under the built-in budget',
                   stat('kept_plans'), stat('plans_prepared')));

DROP EXTENSION pg_tviews CASCADE;
\echo 'kept plan budget: PASS'
