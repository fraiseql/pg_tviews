-- The tablespace and index_tablespace options (ADR 0318, Decision 1): the heap
-- in `tablespace`, the primary key and pg_tviews' managed indexes in
-- `index_tablespace` (default: `tablespace`). An unknown tablespace is 42704,
-- one the owner may not create in 42501. A replace with another tablespace
-- moves the table and its indexes (`altered`). The user's ALTER … SET
-- TABLESPACE of a TVIEW's table or of its indexes, ALTER … ALL IN TABLESPACE
-- that would move one, and CTAS … TABLESPACE are refused, naming the option.
-- Placement survives pg_dump / pg_restore. Tablespaces are in place
-- (allow_in_place_tablespaces), inside the data directory.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tablespace_options.sql
-- expect-output: tablespace options: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
SELECT current_setting('server_version_num')::int / 10000 AS server_major \gset
\setenv PGTV_SERVER_MAJOR :server_major
\set dumpdir `mktemp -d`
\setenv PGTV_DUMPDIR :dumpdir

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP TABLE IF EXISTS tb_x, tb_y CASCADE;
DROP ROLE IF EXISTS regress_ts_owner;
DROP TABLESPACE IF EXISTS regress_ts1;
DROP TABLESPACE IF EXISTS regress_ts2;
SET allow_in_place_tablespaces = on;
CREATE TABLESPACE regress_ts1 LOCATION '';
CREATE TABLESPACE regress_ts2 LOCATION '';
RESET allow_in_place_tablespaces;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_x (pk_x int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                   fk_y int, v int);
CREATE TABLE tb_y (pk_y int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_y (pk_y, v) VALUES (1, 1);
INSERT INTO tb_x (pk_x, fk_y, v) VALUES (1, 1, 1), (2, 1, 2);

-- Where each of the TVIEW's relations is: heap, primary key, managed indexes.
CREATE FUNCTION placed(tv regclass) RETURNS text LANGUAGE sql AS $$
    SELECT 'heap=' || COALESCE(t.spcname, '-') || ' indexes=' || COALESCE(string_agg(DISTINCT
           COALESCE(it.spcname, '-'), ','), 'none')
    FROM pg_class c LEFT JOIN pg_tablespace t ON t.oid = c.reltablespace
    LEFT JOIN pg_index i ON i.indrelid = c.oid
    LEFT JOIN pg_class ic ON ic.oid = i.indexrelid
    LEFT JOIN pg_tablespace it ON it.oid = ic.reltablespace
    WHERE c.oid = tv GROUP BY t.spcname $$;
CREATE FUNCTION expect(what text, got text, want text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION 'FAIL: %: got %, want %', what, got, want;
    END IF;
    RETURN what || ': ok';
END $$;
CREATE FUNCTION refused(what text, stmt text, state text, pattern text) RETURNS text
LANGUAGE plpgsql AS $$
BEGIN
    BEGIN
        EXECUTE stmt;
    EXCEPTION WHEN OTHERS THEN
        IF SQLSTATE <> state OR SQLERRM !~ pattern THEN
            RAISE EXCEPTION 'FAIL: % failed with % %', what, SQLSTATE, SQLERRM;
        END IF;
        RETURN what || ': refused';
    END;
    RAISE EXCEPTION 'FAIL: % was accepted', what;
END $$;

-- Cycle 1: the heap in `tablespace`, the indexes follow it.
SELECT pg_tviews_create('tv_x', $d$ SELECT x.pk_x, x.id, x.fk_y,
    jsonb_build_object('v', x.v, 'y', y.v) AS data FROM tb_x x JOIN tb_y y ON y.pk_y = x.fk_y $d$,
    '{"tablespace": "regress_ts1", "data_gin_index": true}');
SELECT expect('tablespace', placed('tv_x'), 'heap=regress_ts1 indexes=regress_ts1');
SELECT expect('registry', (SELECT options->>'tablespace' || '/' || (options->>'index_tablespace')
    FROM tviews.registry WHERE entity = 'x'), 'regress_ts1/regress_ts1');
SELECT expect('rows', (SELECT count(*)::text FROM tv_x), '2');

SELECT refused('unknown tablespace', $s$SELECT pg_tviews_create('tv_y',
    'SELECT pk_y, id, jsonb_build_object(''v'', v) AS data FROM tb_y', '{"tablespace": "regress_nope"}')$s$,
    '42704', 'regress_nope');
CREATE ROLE regress_ts_owner;
GRANT CREATE ON SCHEMA public TO regress_ts_owner;
ALTER TABLE tb_y OWNER TO regress_ts_owner;
SET ROLE regress_ts_owner;
SELECT refused('no CREATE on the tablespace', $s$SELECT pg_tviews_create('tv_y',
    'SELECT pk_y, id, jsonb_build_object(''v'', v) AS data FROM tb_y', '{"tablespace": "regress_ts2"}')$s$,
    '42501', 'regress_ts2');
RESET ROLE;

-- Cycle 2: index_tablespace on its own.
SELECT pg_tviews_create('tv_y', 'SELECT pk_y, id, jsonb_build_object(''v'', v) AS data FROM tb_y',
    '{"index_tablespace": "regress_ts2", "indexes": [["v"]]}');
SELECT expect('index_tablespace', placed('tv_y'), 'heap=- indexes=regress_ts2');
SELECT expect('registry default heap', (SELECT (options->'tablespace')::text || '/' ||
    (options->>'index_tablespace') FROM tviews.registry WHERE entity = 'y'), 'null/regress_ts2');
-- An index ensured later follows the others.
SELECT pg_tviews_ensure_propagation_indexes('x');
SELECT expect('later index', placed('tv_x'), 'heap=regress_ts1 indexes=regress_ts1');

-- Cycle 3: a replace moves heap and indexes.
SELECT expect('replace', pg_tviews_create_or_replace('tv_x', $d$ SELECT x.pk_x, x.id, x.fk_y,
    jsonb_build_object('v', x.v, 'y', y.v) AS data FROM tb_x x JOIN tb_y y ON y.pk_y = x.fk_y $d$,
    '{"tablespace": "regress_ts2", "index_tablespace": "regress_ts1", "data_gin_index": true}'),
    'altered');
SELECT expect('moved', placed('tv_x'), 'heap=regress_ts2 indexes=regress_ts1');
SELECT expect('back to default', pg_tviews_create_or_replace('tv_y',
    'SELECT pk_y, id, jsonb_build_object(''v'', v) AS data FROM tb_y',
    '{"indexes": [["v"]]}'), 'altered');
SELECT expect('default', placed('tv_y'), 'heap=- indexes=-');
UPDATE tb_x SET v = 5 WHERE pk_x = 1;
SELECT expect('writes after a move', (SELECT data->>'v' FROM tv_x WHERE pk_x = 1), '5');

-- The user's own moves are refused, naming the option.
SELECT refused('ALTER TABLE SET TABLESPACE', 'ALTER TABLE tv_x SET TABLESPACE regress_ts1',
    '0A000', 'option "tablespace"');
SELECT refused('ALTER INDEX SET TABLESPACE', format('ALTER INDEX %s SET TABLESPACE regress_ts2',
    (SELECT i.indexrelid::regclass FROM pg_index i WHERE i.indrelid = 'tv_x'::regclass AND i.indisprimary)),
    '0A000', 'option "index_tablespace"');
SELECT refused('ALTER TABLE ALL IN TABLESPACE', 'ALTER TABLE ALL IN TABLESPACE regress_ts2 SET TABLESPACE pg_default',
    '0A000', 'tv_x');
SELECT refused('ALTER INDEX ALL IN TABLESPACE', 'ALTER INDEX ALL IN TABLESPACE regress_ts1 SET TABLESPACE pg_default',
    '0A000', 'tv_x');
-- One that moves no TVIEW relation runs: tb_x's own index, and a user index on tv_x.
ALTER INDEX tb_x_pkey SET TABLESPACE regress_ts1;
ALTER INDEX tb_x_pkey SET TABLESPACE pg_default;
CREATE INDEX tv_x_user ON tv_x (fk_y);
ALTER INDEX tv_x_user SET TABLESPACE regress_ts2;
DROP INDEX tv_x_user;
ALTER TABLE ALL IN TABLESPACE regress_ts1 OWNED BY regress_ts_owner SET TABLESPACE pg_default;
SELECT refused('CTAS TABLESPACE', $s$CREATE TABLE tv_z TABLESPACE regress_ts1 AS
    SELECT pk_y AS pk_z, id, jsonb_build_object() AS data FROM tb_y$s$, '0A000', 'option "tablespace"');

-- Dump and restore keep the placement.
\setenv PGTV_SRC :DBNAME
\! test "$(pg_dump --version | sed -E 's/^[^0-9]*([0-9]+).*/\1/')" = "$PGTV_SERVER_MAJOR" && dropdb --if-exists "${PGTV_SRC}_ts" && createdb "${PGTV_SRC}_ts" && pg_dump -Fc -f "$PGTV_DUMPDIR/ts.dump" "$PGTV_SRC" && pg_restore --exit-on-error -d "${PGTV_SRC}_ts" "$PGTV_DUMPDIR/ts.dump"
\if :SHELL_ERROR
  DO $$ BEGIN RAISE EXCEPTION 'FAIL: pg_dump / pg_restore round trip failed'; END $$;
\endif
\set restored :DBNAME '_ts'
\set src :DBNAME
\c :restored
SET client_min_messages TO WARNING;
DO $$ BEGIN
    IF placed('tv_x') <> 'heap=regress_ts2 indexes=regress_ts1' THEN
        RAISE EXCEPTION 'FAIL: restored placement %', placed('tv_x');
    END IF;
    IF (SELECT options->>'tablespace' FROM tviews.registry WHERE entity = 'x') <> 'regress_ts2' THEN
        RAISE EXCEPTION 'FAIL: restored registry';
    END IF;
END $$;
\c :src
SET client_min_messages TO WARNING;
\! dropdb --if-exists "${PGTV_SRC}_ts"; rm -rf "$PGTV_DUMPDIR"

DROP TABLE tv_x, tv_y;
DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_x, tb_y;
REVOKE CREATE ON SCHEMA public FROM regress_ts_owner;
DROP ROLE regress_ts_owner;
DROP TABLESPACE regress_ts1;
DROP TABLESPACE regress_ts2;
SELECT 'tablespace options: PASS';
