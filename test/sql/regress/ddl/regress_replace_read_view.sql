-- CREATE OR REPLACE VIEW of a view a TVIEW's definition reads (#328.2): the
-- TVIEW is re-derived in the statement (its plan, and its triggers on what
-- the view now reads) and its rows recomputed. Writes to the new source then
-- refresh it; writes to the old one change nothing. Through a chain of views
-- too, and a TVIEW reading the re-derived one is refreshed. An identical
-- replace re-derives nothing.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_replace_read_view.sql
-- expect-output: replace of a read view: followed

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_x (pk_s int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), val text);
CREATE TABLE tb_y (pk_s int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), val text);
INSERT INTO tb_x (pk_s, val) VALUES (1, 'x');
INSERT INTO tb_y (pk_s, val) VALUES (1, 'y');
CREATE VIEW v_src AS SELECT pk_s, id, val FROM tb_x;
SELECT pg_tviews_create('tv_s', $$
    SELECT s.pk_s, s.id, jsonb_build_object('val', s.val) AS data FROM v_src s $$);
-- A TVIEW reading tv_s.
CREATE TABLE tb_r (pk_r int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), fk_s int);
INSERT INTO tb_r (pk_r, fk_s) VALUES (1, 1);
SELECT pg_tviews_create('tv_r', $$
    SELECT r.pk_r, r.id, r.fk_s, jsonb_build_object('s', s.data) AS data
    FROM tb_r r JOIN tv_s s ON s.pk_s = r.fk_s $$);

CREATE OR REPLACE VIEW v_src AS SELECT pk_s, id, val FROM tb_y;
SELECT assert_fresh('tv_s', 'pk_s', 'the replace');
SELECT assert_fresh('tv_r', 'pk_r', 'the reader of the re-derived TVIEW');
UPDATE tb_y SET val = 'y2';
SELECT assert_fresh('tv_s', 'pk_s', 'a write to the new source');
SELECT assert_fresh('tv_r', 'pk_r', 'a write to the new source, under the reader');
UPDATE tb_x SET val = 'x2';
SELECT assert_fresh('tv_s', 'pk_s', 'a write to the old source');

-- A chain: v_outer reads v_inner; the TVIEW reads v_outer.
CREATE TABLE tb_z (pk_c int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), val text);
INSERT INTO tb_z (pk_c, val) VALUES (1, 'z');
CREATE VIEW v_inner AS SELECT pk_s AS pk_c, id, val FROM tb_x;
CREATE VIEW v_outer AS SELECT pk_c, id, upper(val) AS val FROM v_inner;
SELECT pg_tviews_create('tv_c', $$
    SELECT c.pk_c, c.id, jsonb_build_object('val', c.val) AS data FROM v_outer c $$);
CREATE OR REPLACE VIEW v_inner AS SELECT pk_c, id, val FROM tb_z;
SELECT assert_fresh('tv_c', 'pk_c', 'a replace of an inner view');
UPDATE tb_z SET val = 'z2';
SELECT assert_fresh('tv_c', 'pk_c', 'a write to the inner view''s new source');

-- An identical replace re-derives nothing: the plan's row is not rewritten.
SELECT xmin::text AS before FROM tviews.pg_tview_meta WHERE entity = 's' \gset
CREATE OR REPLACE VIEW v_src AS SELECT pk_s, id, val FROM tb_y;
SELECT set_config('regress.before', :'before', false) IS NOT NULL AS noted;
DO $$ BEGIN
    IF (SELECT xmin::text FROM tviews.pg_tview_meta WHERE entity = 's')
       <> current_setting('regress.before') THEN
        RAISE EXCEPTION 'FAIL: an identical replace re-derived tv_s';
    END IF;
END $$;

SELECT 'replace of a read view: followed';
