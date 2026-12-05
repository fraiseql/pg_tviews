-- A TVIEW marked invalid (pg_tview_meta.invalid) refuses every read with 55000
-- until it is repaired: through every way a query reaches it, and through a
-- TVIEW reading it (derived, never marked). Writes go on: a TVIEW whose plan is
-- sound (triggers_disabled, subscribed) is still maintained; one whose plan is
-- not (refused, unbound) is skipped. pg_tviews_refresh repairs the first kind
-- once its cause is gone; pg_tviews_reregister the second, leaving the rows
-- fresh. The marks are set here as a superuser's UPDATE of the catalog: the DDL
-- that sets them is tested where it is handled.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/catalog/regress_invalid_state.sql
-- expect-output: invalid state: reads refused, writes kept, repaired fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_a (pk_a int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
CREATE TABLE tb_b (pk_b int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                   fk_a int REFERENCES tb_a);
INSERT INTO tb_a (pk_a, v) VALUES (1, 1), (2, 2);
INSERT INTO tb_b (pk_b, fk_a) VALUES (1, 1), (2, 2);
SELECT pg_tviews_create('tv_a', $$
    SELECT pk_a, id, jsonb_build_object('v', v) AS data FROM tb_a $$);
SELECT pg_tviews_create('tv_b', $$
    SELECT b.pk_b, b.id, b.fk_a, jsonb_build_object('a', a.data) AS data
    FROM tb_b b JOIN tv_a a ON a.pk_a = b.fk_a $$);

CREATE FUNCTION sql_read() RETURNS bigint LANGUAGE sql AS $$ SELECT count(*) FROM tv_a $$;
CREATE FUNCTION plpgsql_read() RETURNS bigint LANGUAGE plpgsql AS $$
BEGIN RETURN (SELECT count(*) FROM tv_a); END $$;
CREATE VIEW v_a AS SELECT * FROM tv_a;
PREPARE prepared_read AS SELECT count(*) FROM tv_a;
EXECUTE prepared_read;

CREATE FUNCTION set_mark(entity text, mark text) RETURNS void LANGUAGE sql AS $$
    UPDATE tviews.pg_tview_meta m
       SET invalid = m.invalid || jsonb_build_object(mark, jsonb_build_object('sqlstate', NULL))
     WHERE m.entity = set_mark.entity $$;
CREATE FUNCTION drop_mark(entity text, mark text) RETURNS void LANGUAGE sql AS $$
    UPDATE tviews.pg_tview_meta m SET invalid = m.invalid - mark
     WHERE m.entity = drop_mark.entity $$;

-- Run `query`; it must raise 55000 with `needle` in the message.
CREATE FUNCTION expect_invalid(label text, query text, needle text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE query;
    RAISE EXCEPTION 'FAIL: % was served', label;
EXCEPTION WHEN object_not_in_prerequisite_state THEN
    IF position(needle IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: % refused without naming %: %', label, needle, SQLERRM;
    END IF;
END $$;

-- Valid: every read is served.
SELECT count(*) = 2 AS served FROM tv_a;

-- triggers_disabled: every path to tv_a's rows is refused, naming the cause.
SELECT set_mark('a', 'triggers_disabled:public.tb_a');
SELECT expect_invalid('a plain SELECT', 'SELECT * FROM tv_a', 'triggers_disabled (public.tb_a)');
SELECT expect_invalid('a SQL function', 'SELECT sql_read()', 'triggers_disabled');
SELECT expect_invalid('a plpgsql function', 'SELECT plpgsql_read()', 'triggers_disabled');
SELECT expect_invalid('a view', 'SELECT * FROM v_a', 'triggers_disabled');
SELECT expect_invalid('a prepared statement', 'EXECUTE prepared_read', 'triggers_disabled');
SELECT expect_invalid('a subquery', 'SELECT 1 WHERE EXISTS (SELECT 1 FROM tv_a)', 'triggers_disabled');
-- A TVIEW reading tv_a is invalid too, without a mark of its own.
SELECT expect_invalid('a reader of tv_a', 'SELECT * FROM tv_b', 'reads tv_a');
SELECT invalid = '{}' AS reader_not_marked FROM tviews.pg_tview_meta WHERE entity = 'b';
-- The registry lists the mark.
SELECT invalid ? 'triggers_disabled:public.tb_a' AS listed FROM tviews.registry WHERE entity = 'a';
-- The hint names the repair.
\set ON_ERROR_STOP off
SELECT * FROM tv_a;
\set ON_ERROR_STOP on
SELECT CASE WHEN :'LAST_ERROR_SQLSTATE' = '55000' THEN 'read refused 55000'
            ELSE 'FAIL: ' || :'LAST_ERROR_SQLSTATE' END AS read;
-- A cursor: refused when it opens.
BEGIN;
\set ON_ERROR_STOP off
DECLARE c CURSOR FOR SELECT * FROM tv_a;
\set ON_ERROR_STOP on
ROLLBACK;
SELECT CASE WHEN :'LAST_ERROR_SQLSTATE' = '55000' THEN 'cursor refused 55000'
            ELSE 'FAIL: cursor ' || :'LAST_ERROR_SQLSTATE' END AS cursor;
-- COPY tv_a TO is no executor read: a plain pg_dump still works.
COPY tv_a (pk_a) TO STDOUT;

-- Still maintained: a write goes through, and is refreshed.
UPDATE tb_a SET v = 10 WHERE pk_a = 1;
SELECT drop_mark('a', 'triggers_disabled:public.tb_a');
SELECT assert_fresh('tv_a', 'pk_a', 'a write to a TVIEW marked triggers_disabled');
SELECT assert_fresh('tv_b', 'pk_b', 'a write under a reader of a marked TVIEW');

-- Two marks; clearing one leaves the other refusing.
SELECT set_mark('a', 'triggers_disabled:public.tb_a');
SELECT set_mark('a', 'subscribed:public.tb_a');
SELECT drop_mark('a', 'subscribed:public.tb_a');
SELECT expect_invalid('one of two marks cleared', 'SELECT * FROM tv_a', 'triggers_disabled');

-- pg_tviews_refresh is refused while a trigger is disabled, and repairs after.
ALTER TABLE tb_a DISABLE TRIGGER ALL;
UPDATE tb_a SET v = 11 WHERE pk_a = 1;
SELECT expect_invalid('a refresh with triggers disabled', $q$SELECT pg_tviews_refresh('tv_a')$q$,
                      'still misses writes');
-- A reader's refresh is allowed while tv_a is invalid, and it still refuses.
SELECT pg_tviews_refresh('tv_b');
SELECT expect_invalid('a refreshed reader of an invalid TVIEW', 'SELECT * FROM tv_b', 'reads tv_a');
ALTER TABLE tb_a ENABLE TRIGGER ALL;
SELECT pg_tviews_refresh('tv_a');
SELECT invalid = '{}' AS cleared FROM tviews.pg_tview_meta WHERE entity = 'a';
SELECT assert_fresh('tv_a', 'pk_a', 'the repair of triggers_disabled');
SELECT assert_fresh('tv_b', 'pk_b', 'the repair under a reader');

-- refused: not maintained, not repaired by a refresh; pg_tviews_reregister
-- repairs it and leaves the rows fresh.
SELECT set_mark('a', 'refused:a rule of this release');
UPDATE tb_a SET v = 20 WHERE pk_a = 2;
INSERT INTO tb_a (pk_a, v) VALUES (3, 3);
SELECT expect_invalid('a refused TVIEW', 'SELECT * FROM tv_a', 'refused (a rule of this release)');
SELECT expect_invalid('a refresh of a refused TVIEW', $q$SELECT pg_tviews_refresh('tv_a')$q$,
                      'refused');
SELECT pg_tviews_reregister('tv_a');
SELECT invalid = '{}' AS cleared FROM tviews.pg_tview_meta WHERE entity = 'a';
SELECT assert_fresh('tv_a', 'pk_a', 'the reregistration of a refused TVIEW');
SELECT assert_fresh('tv_b', 'pk_b', 'the reregistration under a reader');

-- A read of a tiered TVIEW's partition reads that TVIEW (ADR 0318).
CREATE TABLE tb_q (pk_q int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), s text);
INSERT INTO tb_q (pk_q, s) VALUES (1, 'a');
SELECT pg_tviews_create('tv_q', $d$SELECT q.pk_q, q.id, jsonb_build_object('s', q.s) AS data FROM tb_q q$d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "s", "in": ["z"]}]}}');
SELECT set_mark('q', 'triggers_disabled:public.tb_q');
SELECT expect_invalid('a tiered TVIEW', 'SELECT * FROM tv_q', 'triggers_disabled');
SELECT expect_invalid('a tier partition', 'SELECT * FROM tv_q__hot', 'triggers_disabled');
SELECT drop_mark('q', 'triggers_disabled:public.tb_q');
SELECT count(*) = 1 AS partition_served FROM tv_q__hot;
SELECT pg_tviews_drop('q');
DROP TABLE tb_q;

-- reset: an UNLOGGED TVIEW emptied by a crash refuses reads until a write
-- refills it.
CREATE TABLE tb_u (pk_u int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_u (pk_u, v) VALUES (1, 1);
SELECT pg_tviews_create('tv_u', $$
    SELECT pk_u, id, jsonb_build_object('v', v) AS data FROM tb_u $$, '{"logged": false}');
SELECT count(*) = 1 AS served FROM tv_u;
DELETE FROM tviews.pg_tview_valid WHERE entity = 'u';
-- A crash ends every session: a new one.
\c
SET client_min_messages TO WARNING;
SELECT expect_invalid('a reset UNLOGGED TVIEW', 'SELECT * FROM tv_u', 'reset');
UPDATE tb_u SET v = 2;
SELECT assert_fresh('tv_u', 'pk_u', 'the refill of a reset TVIEW');

SELECT 'invalid state: reads refused, writes kept, repaired fresh';
