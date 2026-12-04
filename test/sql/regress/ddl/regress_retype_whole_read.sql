-- A column read whole (to_jsonb(t)) has no dependency PostgreSQL tracks, so
-- ALTER COLUMN … TYPE runs: the values in the TVIEW change with it (#328.1),
-- and its readers are refreshed in the statement, as for ADD and DROP COLUMN.
-- A column read by name cannot be retyped: PostgreSQL refuses it (0A000),
-- because the backing view depends on it.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_retype_whole_read.sql
-- expect-output: retype of a whole read: fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_a (pk_a int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), n int);
INSERT INTO tb_a (pk_a, n) VALUES (1, 5), (2, 6);
SELECT pg_tviews_create('tv_a', $$
    SELECT t.pk_a, t.id, jsonb_build_object('row', to_jsonb(t)) AS data FROM tb_a t $$);
ALTER TABLE tb_a ALTER COLUMN n TYPE text;
SELECT assert_fresh('tv_a', 'pk_a', 'a retype of a column read whole');
UPDATE tb_a SET n = 'x' WHERE pk_a = 1;
SELECT assert_fresh('tv_a', 'pk_a', 'a write after the retype');

-- Read by name: PostgreSQL refuses the retype.
CREATE TABLE tb_b (pk_b int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), n int);
SELECT pg_tviews_create('tv_b', $$
    SELECT pk_b, id, jsonb_build_object('n', n) AS data FROM tb_b $$);
DO $$ BEGIN
    ALTER TABLE tb_b ALTER COLUMN n TYPE text;
    RAISE EXCEPTION 'FAIL: a retype of a column read by name went through';
EXCEPTION WHEN feature_not_supported THEN NULL;
END $$;

SELECT 'retype of a whole read: fresh';
