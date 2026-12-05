-- A crash or a promotion empties an UNLOGGED table without firing a trigger: a
-- LOGGED TVIEW reading one would keep rows whose sources are gone. Refused
-- (0A000), naming the table: creating such a TVIEW, over an UNLOGGED table or
-- an UNLOGGED TVIEW; making a table a LOGGED TVIEW reads UNLOGGED (SET
-- UNLOGGED of the table, or of a partition of a root it reads); adding an
-- UNLOGGED partition under that root (CREATE … PARTITION OF, ATTACH). An
-- UNLOGGED TVIEW over UNLOGGED tables is accepted: both empty together, and
-- the next write refills it.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_unlogged_source_refused.sql
-- expect-output: unlogged sources: refused under a LOGGED TVIEW

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION refused(label text, stmt text, needle text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE stmt;
    RAISE EXCEPTION 'FAIL: % was accepted', label;
EXCEPTION WHEN feature_not_supported THEN
    IF position(needle IN SQLERRM) = 0 OR position('UNLOGGED' IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: % refused without naming % as UNLOGGED: %', label, needle, SQLERRM;
    END IF;
END $$;

CREATE UNLOGGED TABLE tb_u (pk_u int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_u (pk_u, v) VALUES (1, 1);
SELECT refused('a LOGGED TVIEW over an UNLOGGED table', $s$
    SELECT pg_tviews_create('tv_u', 'SELECT pk_u, id, jsonb_build_object(''v'', v) AS data FROM tb_u') $s$,
    'tb_u');
-- UNLOGGED over UNLOGGED: accepted.
SELECT pg_tviews_create('tv_u', 'SELECT pk_u, id, jsonb_build_object(''v'', v) AS data FROM tb_u',
                        options => '{"logged": false}') IS NOT NULL AS unlogged_accepted;
-- A LOGGED TVIEW over that UNLOGGED TVIEW: refused.
CREATE TABLE tb_w (pk_w int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), fk_u int);
INSERT INTO tb_w (pk_w, fk_u) VALUES (1, 1);
-- An UNLOGGED TVIEW over it, then switched to LOGGED: refused.
SELECT pg_tviews_create('tv_v', 'SELECT u.pk_u AS pk_v, u.id, jsonb_build_object(''u'', u.data) AS data FROM tv_u u',
                        options => '{"logged": false}') IS NOT NULL AS unlogged_reader_accepted;
SELECT refused('SET LOGGED of a TVIEW reading an UNLOGGED one', 'ALTER TABLE tv_v SET LOGGED', 'tv_u');
SELECT refused('a LOGGED TVIEW over an UNLOGGED TVIEW', $s$
    SELECT pg_tviews_create('tv_w', 'SELECT w.pk_w, w.id, w.fk_u, jsonb_build_object(''u'', u.data) AS data
                                     FROM tb_w w JOIN tv_u u ON u.pk_u = w.fk_u') $s$,
    'tv_u');

-- SET UNLOGGED of a table a LOGGED TVIEW reads.
CREATE TABLE tb_l (pk_l int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_l (pk_l, v) VALUES (1, 1);
SELECT pg_tviews_create('tv_l', 'SELECT pk_l, id, jsonb_build_object(''v'', v) AS data FROM tb_l');
SELECT refused('SET UNLOGGED of a source', 'ALTER TABLE tb_l SET UNLOGGED', 'tb_l');
SELECT relpersistence = 'p' AS still_logged FROM pg_class WHERE oid = 'tb_l'::regclass;
-- SET UNLOGGED of the TVIEW's own table: it is the reader, not a source.
ALTER TABLE tv_l SET UNLOGGED;
ALTER TABLE tv_l SET LOGGED;

-- A partitioned root a LOGGED TVIEW reads.
CREATE TABLE tb_p (pk_p int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   v int, PRIMARY KEY (pk_p, part)) PARTITION BY LIST (part);
CREATE TABLE tb_p_1 PARTITION OF tb_p FOR VALUES IN (1);
INSERT INTO tb_p (pk_p, part, v) VALUES (1, 1, 1);
SELECT pg_tviews_create('tv_p', $d$
    SELECT pk_p, id, jsonb_build_object('v', v) AS data FROM tb_p WHERE part = 1 $d$);
SELECT refused('SET UNLOGGED of a partition', 'ALTER TABLE tb_p_1 SET UNLOGGED', 'tb_p_1');
SELECT refused('an UNLOGGED partition created', $s$
    CREATE UNLOGGED TABLE tb_p_2 PARTITION OF tb_p FOR VALUES IN (2) $s$, 'tb_p_2');
CREATE UNLOGGED TABLE tb_p_3 (pk_p int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                              v int, PRIMARY KEY (pk_p, part));
SELECT refused('an UNLOGGED partition attached',
               'ALTER TABLE tb_p ATTACH PARTITION tb_p_3 FOR VALUES IN (3)', 'tb_p_3');
-- A LOGGED partition is still accepted.
CREATE TABLE tb_p_4 PARTITION OF tb_p FOR VALUES IN (4);

-- Over an UNLOGGED partition already there: refused at create.
CREATE TABLE tb_q (pk_q int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   v int, PRIMARY KEY (pk_q, part)) PARTITION BY LIST (part);
CREATE UNLOGGED TABLE tb_q_1 PARTITION OF tb_q FOR VALUES IN (1);
SELECT refused('a LOGGED TVIEW over a root with an UNLOGGED partition', $s$
    SELECT pg_tviews_create('tv_q', 'SELECT pk_q, id, jsonb_build_object(''v'', v) AS data FROM tb_q') $s$,
    'tb_q_1');

SELECT 'unlogged sources: refused under a LOGGED TVIEW';
