-- CREATE OR REPLACE FUNCTION or ALTER FUNCTION of a function a TVIEW's
-- definition calls (#328.2b): the TVIEW is re-derived and its rows recomputed
-- in the statement, and the TVIEWs reading it refreshed. Through a view that
-- calls the function too. An identical replace re-derives nothing. A change
-- that makes the definition refused fails the statement when its issuer has
-- the privileges of the TVIEW's owner; another role's statement goes through,
-- and the TVIEW is marked invalid (refused) until it is re-registered (D3).
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_replace_read_function.sql
-- expect-output: replace of a called function: followed

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP ROLE IF EXISTS regress_fn_owner;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_f (pk_f int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_f (pk_f, v) VALUES (1, 1), (2, 2);
CREATE FUNCTION dbl(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1 * 2';
SELECT pg_tviews_create('tv_f', $$
    SELECT f.pk_f, f.id, jsonb_build_object('v', dbl(f.v)) AS data FROM tb_f f $$);
CREATE TABLE tb_g (pk_g int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), fk_f int);
INSERT INTO tb_g (pk_g, fk_f) VALUES (1, 1);
SELECT pg_tviews_create('tv_g', $$
    SELECT g.pk_g, g.id, g.fk_f, jsonb_build_object('f', f.data) AS data
    FROM tb_g g JOIN tv_f f ON f.pk_f = g.fk_f $$);

CREATE OR REPLACE FUNCTION dbl(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1 * 3';
SELECT assert_fresh('tv_f', 'pk_f', 'a replace of a called function');
SELECT assert_fresh('tv_g', 'pk_g', 'the reader of the re-derived TVIEW');

-- Through a view calling the function.
CREATE FUNCTION tag(text) RETURNS text IMMUTABLE LANGUAGE sql AS $$ SELECT '<' || $1 || '>' $$;
CREATE TABLE tb_t (pk_t int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), s text);
INSERT INTO tb_t (pk_t, s) VALUES (1, 'a');
CREATE VIEW v_tagged AS SELECT pk_t, id, tag(s) AS s FROM tb_t;
SELECT pg_tviews_create('tv_t', $$
    SELECT t.pk_t, t.id, jsonb_build_object('s', t.s) AS data FROM v_tagged t $$);
CREATE OR REPLACE FUNCTION tag(text) RETURNS text IMMUTABLE LANGUAGE sql AS $$ SELECT '[' || $1 || ']' $$;
SELECT assert_fresh('tv_t', 'pk_t', 'a replace of a function a read view calls');

-- An identical replace re-derives nothing.
SELECT xmin::text AS before FROM tviews.pg_tview_meta WHERE entity = 'f' \gset
SELECT set_config('regress.before', :'before', false) IS NOT NULL AS noted;
CREATE OR REPLACE FUNCTION dbl(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1 * 3';
DO $$ BEGIN
    IF (SELECT xmin::text FROM tviews.pg_tview_meta WHERE entity = 'f')
       <> current_setting('regress.before') THEN
        RAISE EXCEPTION 'FAIL: an identical replace re-derived tv_f';
    END IF;
END $$;

-- ALTER FUNCTION … VOLATILE: a definition calling a volatile function is
-- refused, so the TVIEW's owner's ALTER fails, naming it.
DO $$ BEGIN
    ALTER FUNCTION dbl(int) VOLATILE;
    RAISE EXCEPTION 'FAIL: ALTER FUNCTION … VOLATILE went through';
EXCEPTION WHEN OTHERS THEN
    IF position('tv_f' IN SQLERRM) = 0 OR position('ALTER FUNCTION' IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: the refusal does not name the statement and tv_f: % %', SQLSTATE, SQLERRM;
    END IF;
END $$;
SELECT provolatile = 'i' AS still_immutable FROM pg_proc WHERE oid = 'dbl(int)'::regprocedure;
SELECT assert_fresh('tv_f', 'pk_f', 'the refused ALTER');

-- Another role owns the function: its change goes through, and tv_f is
-- marked invalid until re-registered.
CREATE ROLE regress_fn_owner;
ALTER FUNCTION dbl(int) OWNER TO regress_fn_owner;
SET ROLE regress_fn_owner;
ALTER FUNCTION dbl(int) VOLATILE;
RESET ROLE;
SELECT invalid ? 'refused:public.dbl' AS marked_refused FROM tviews.pg_tview_meta WHERE entity = 'f';
DO $$ BEGIN
    PERFORM count(*) FROM tv_f;
    RAISE EXCEPTION 'FAIL: tv_f was read after its definition was refused';
EXCEPTION WHEN object_not_in_prerequisite_state THEN NULL;
END $$;
-- A replace of the TVIEW repairs it too, once the cause is gone; while it
-- holds, the replace fails and the mark stays.
DO $$ BEGIN
    PERFORM pg_tviews_create_or_replace('tv_f', $d$
        SELECT f.pk_f, f.id, jsonb_build_object('v', dbl(f.v)) AS data FROM tb_f f $d$);
    RAISE EXCEPTION 'FAIL: tv_f was replaced over a volatile function';
EXCEPTION WHEN feature_not_supported THEN NULL;
END $$;
SET ROLE regress_fn_owner;
ALTER FUNCTION dbl(int) IMMUTABLE;
RESET ROLE;
SELECT pg_tviews_create_or_replace('tv_f', $d$
    SELECT f.pk_f, f.id, jsonb_build_object('v', dbl(f.v)) AS data FROM tb_f f $d$) IS NOT NULL AS replaced;
SELECT invalid = '{}' AS repaired_by_replace FROM tviews.pg_tview_meta WHERE entity = 'f';
SELECT assert_fresh('tv_f', 'pk_f', 'the replace');
-- Marked again, then re-registered.
SET ROLE regress_fn_owner;
ALTER FUNCTION dbl(int) VOLATILE;
ALTER FUNCTION dbl(int) IMMUTABLE;
RESET ROLE;
SELECT invalid ? 'refused:public.dbl' AS marked_again FROM tviews.pg_tview_meta WHERE entity = 'f';
SELECT pg_tviews_reregister('tv_f');
SELECT invalid = '{}' AS repaired FROM tviews.pg_tview_meta WHERE entity = 'f';
SELECT assert_fresh('tv_f', 'pk_f', 'the re-registration');
SELECT assert_fresh('tv_g', 'pk_g', 'the re-registration, under the reader');
ALTER FUNCTION dbl(int) OWNER TO CURRENT_USER;
DROP ROLE regress_fn_owner;

SELECT 'replace of a called function: followed';
