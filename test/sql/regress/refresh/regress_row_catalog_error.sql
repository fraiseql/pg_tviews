-- A row write whose TVIEW's catalog row cannot be read fails with that error
-- (#331): the row trigger read it to refuse a TVIEW over a table with row
-- security, and took a failed read for "no TVIEW", skipping the refusal. While
-- writes are suspended nothing else read the row, so the write went through.
-- The catalog row is made unreadable here by editing it.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/refresh/regress_row_catalog_error.sql
-- expect-output: row catalog error: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP TABLE IF EXISTS tb_x CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_x (pk_x int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
SELECT pg_tviews_create('tv_x', $d$ SELECT pk_x, id, jsonb_build_object('v', v) AS data FROM tb_x $d$);
UPDATE tviews.pg_tview_meta SET identity = '{"kind": "pk"}' WHERE entity = 'x';
\c

CREATE FUNCTION fails(what text, stmt text) RETURNS text LANGUAGE plpgsql AS $f$
BEGIN
    BEGIN
        EXECUTE stmt;
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM !~ 'row identity of tv_x' THEN
            RAISE EXCEPTION 'FAIL: % failed with another error: %', what, SQLERRM;
        END IF;
        RETURN what || ': failed';
    END;
    RAISE EXCEPTION 'FAIL: % was accepted', what;
END $f$;

SELECT fails('a write', 'INSERT INTO tb_x (pk_x, v) VALUES (1, 1)');
BEGIN;
SELECT pg_tviews_suspend_triggers();
SELECT fails('a suspended write', 'INSERT INTO tb_x (pk_x, v) VALUES (2, 1)');
ROLLBACK;

SELECT pg_tviews_reregister('x');
INSERT INTO tb_x (pk_x, v) VALUES (1, 1);
DO $$ BEGIN
    IF (SELECT count(*) FROM tv_x) <> 1 THEN RAISE EXCEPTION 'FAIL: not refreshed after reregister'; END IF;
END $$;

DROP TABLE tv_x;
DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_x;
SELECT 'row catalog error: PASS';
