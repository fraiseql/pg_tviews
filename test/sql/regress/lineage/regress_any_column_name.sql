-- Regression test: no column name clashes with pg_tviews' own SQL.
--
-- A bare name in a value reads a column before a whole row. The images of an
-- updated row were written `to_jsonb(o)`, `to_jsonb(n)`, so an UPDATE of a mapped
-- table with a column `n` or `o` failed ("column reference "o" is ambiguous"),
-- and pg_tviews_verify returned the column of a TVIEW column named `t` or `v`.
-- Every single letter, and every longer name the generated SQL gives a relation or
-- a column, is a column here: of a TVIEW's own table, of a joined one and of tv_*.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_any_column_name.sql

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE names AS
SELECT name, row_number() OVER (ORDER BY name) AS nr
  FROM (SELECT chr(i) AS name FROM generate_series(ascii('a'), ascii('z')) i
        UNION ALL
        SELECT unnest(ARRAY['pk', 'ord', 'old', 'new', 'own', 'key', 'keys', 'value', 'vals',
                            'row', 'changed', 'stored', 'fresh', 'entity', 'user', 'unnest',
                            'A b', 'tab"le'])) all_names;

DO $$
DECLARE
    declared text := (SELECT string_agg(format('%I text', name), ', ' ORDER BY nr) FROM names);
    listed   text := (SELECT string_agg(format('%I', name), ', ' ORDER BY nr) FROM names);
    valued   text := (SELECT string_agg(quote_literal(name), ', ' ORDER BY nr) FROM names);
    own      text := (SELECT string_agg(format('li.%I', name), ', ' ORDER BY nr) FROM names);
    own_doc  text := (SELECT string_agg(format('%L, li.%I', name, name), ', ' ORDER BY nr) FROM names);
    par_doc  text := (SELECT string_agg(format('%L, pa.%I', name, name), ', ' ORDER BY nr) FROM names);
BEGIN
    EXECUTE format('CREATE TABLE tb_parent (pk_parent int PRIMARY KEY,
        id uuid NOT NULL DEFAULT gen_random_uuid(), %s)', declared);
    EXECUTE format('CREATE TABLE tb_line (pk_line int PRIMARY KEY,
        id uuid NOT NULL DEFAULT gen_random_uuid(), fk_parent int, %s)', declared);
    EXECUTE format('INSERT INTO tb_parent (pk_parent, %s) SELECT i, %s FROM generate_series(1, 2) i',
                   listed, valued);
    EXECUTE format('INSERT INTO tb_line (pk_line, fk_parent, %s)
        SELECT i, 1 + i %% 2, %s FROM generate_series(1, 4) i', listed, valued);
    -- The parent's fields are patched into every line; both tables are read by
    -- columns of every name, and tv_line has them all.
    PERFORM pg_tviews_create('tv_line', format(
        'SELECT li.pk_line, li.id, li.fk_parent, %s,
                jsonb_build_object(''own'', jsonb_build_object(%s),
                                   ''parent'', jsonb_build_object(%s)) AS data
           FROM tb_line li JOIN tb_parent pa ON pa.pk_parent = li.fk_parent', own, own_doc, par_doc));
    -- A collection: a line's write maps to its parent.
    PERFORM pg_tviews_create('tv_parent', format(
        'SELECT pa.pk_parent, pa.id,
                jsonb_build_object(''parent'', jsonb_build_object(%s),
                    ''lines'', (SELECT jsonb_agg(jsonb_build_object(%s) ORDER BY li.pk_line)
                                  FROM tb_line li WHERE li.fk_parent = pa.pk_parent)) AS data
           FROM tb_parent pa', par_doc, own_doc));
END $$;

CREATE FUNCTION fresh_after(step text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM assert_fresh('tv_line', 'pk_line', step);
    PERFORM assert_fresh('tv_parent', 'pk_parent', step);
END $$;

DO $$
DECLARE c text;
BEGIN
    FOR c IN SELECT name FROM names ORDER BY nr LOOP
        EXECUTE format('UPDATE tb_parent SET %I = ''changed'' WHERE pk_parent = 1', c);
        PERFORM fresh_after(format('an UPDATE of tb_parent.%I', c));
        EXECUTE format('UPDATE tb_line SET %I = ''changed'' WHERE pk_line = 1', c);
        PERFORM fresh_after(format('an UPDATE of tb_line.%I', c));
    END LOOP;
END $$;

INSERT INTO tb_line (pk_line, fk_parent, a, n, o) VALUES (5, 1, 'x', 'y', 'z');
SELECT fresh_after('an INSERT');
UPDATE tb_line SET fk_parent = 2 WHERE pk_line = 5;
SELECT fresh_after('a move');
DELETE FROM tb_line WHERE pk_line = 2;
SELECT fresh_after('a DELETE');
SELECT count(*) AS refreshed FROM pg_tviews_refresh('tv_line') \gset
SELECT fresh_after('a full refresh');

-- A stale row is reported whole, both ways.
SET pg_tviews.test_skip_capture = on;
UPDATE tb_line SET t = 'unseen', v = 'unseen' WHERE pk_line = 1;
RESET pg_tviews.test_skip_capture;
DO $$
DECLARE bad record;
BEGIN
    SELECT * INTO STRICT bad FROM pg_tviews_verify('line');
    IF bad.key <> '1' OR bad.stored->>'t' IS DISTINCT FROM 'changed'
       OR bad.defined->>'t' IS DISTINCT FROM 'unseen'
       OR (bad.stored->>'pk_line') IS DISTINCT FROM '1' THEN
        RAISE EXCEPTION 'pg_tviews_verify reported %', bad;
    END IF;
END $$;

SELECT 'any column name: PASS' AS result;
-- expect-output: any column name: PASS
