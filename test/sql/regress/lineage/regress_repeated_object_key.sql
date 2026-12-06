-- A jsonb_build_object naming one literal key twice (#331): the object keeps
-- the last value, while the lineage could follow the first, so a write to the
-- column behind the first value left the row stale. Refused at create (0A000),
-- naming the key; nested objects and json_build_object alike. One key per
-- object level stays accepted, the same key at two levels included.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_repeated_object_key.sql
-- expect-output: repeated object key: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE FUNCTION refused(tview text, definition text, needle text) RETURNS text
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_tviews_create(tview, definition);
    RAISE EXCEPTION 'FAIL: % was created', tview;
EXCEPTION WHEN feature_not_supported THEN
    IF position(needle IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: % refused without naming %: %', tview, needle, SQLERRM;
    END IF;
    RETURN tview || ' refused';
END $$;

CREATE TABLE tb_l (pk_l int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), label text);
INSERT INTO tb_l (pk_l, label) VALUES (1, 'a');

SELECT refused('tv_l', $d$ SELECT l.pk_l, l.id,
    jsonb_build_object('label', l.label, 'label', 'const') AS data FROM tb_l l $d$, '"label" twice');
SELECT refused('tv_l', $d$ SELECT l.pk_l, l.id,
    jsonb_build_object('meta', jsonb_build_object('x', l.label, 'x', 1)) AS data FROM tb_l l $d$,
    '"x" twice');
SELECT refused('tv_l', $d$ SELECT l.pk_l, l.id,
    jsonb_build_object('j', json_build_object('k', l.label, 'k', 2)) AS data FROM tb_l l $d$,
    'json_build_object() names the key "k" twice');

SELECT pg_tviews_create('tv_l', $d$ SELECT l.pk_l, l.id,
    jsonb_build_object('label', l.label, 'meta', jsonb_build_object('label', upper(l.label))) AS data
    FROM tb_l l $d$);
UPDATE tb_l SET label = 'b';
SELECT assert_fresh('tv_l', 'pk_l', 'the same key at two levels');

SELECT 'repeated object key: PASS';
