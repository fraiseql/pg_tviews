-- A column read inside the body of a function a definition calls has no
-- dependency PostgreSQL records, so ALTER COLUMN … TYPE of it runs. The
-- TVIEWs declaring that the function reads the table (function_reads) are
-- refreshed in the statement: the values the function returns may change
-- with the type.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_retype_function_read.sql
-- expect-output: retype of a function's read: fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_setting (k text PRIMARY KEY, v numeric);
INSERT INTO tb_setting VALUES ('rate', 1.50);
CREATE FUNCTION rate() RETURNS text STABLE LANGUAGE sql AS $$
    SELECT v::text FROM public.tb_setting WHERE k = 'rate' $$;
CREATE TABLE tb_c (pk_c int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
INSERT INTO tb_c (pk_c, name) VALUES (1, 'c');
SELECT pg_tviews_create_or_replace('public.tv_c', $q$
    SELECT pk_c, id, jsonb_build_object('label', name || '@' || rate()) AS data FROM tb_c $q$, '{
  "function_reads": {"public.rate()": ["public.tb_setting"]},
  "uncascaded_tables": {"public.tb_setting": "full_refresh"}
}');
ALTER TABLE tb_setting ALTER COLUMN v TYPE numeric(10, 0);
SELECT assert_fresh('tv_c', 'pk_c', 'a retype of a column a called function reads');

SELECT 'retype of a function''s read: fresh';
