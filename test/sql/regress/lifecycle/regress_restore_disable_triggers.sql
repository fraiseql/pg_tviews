-- A data-only restore with --disable-triggers, into a database whose schema a
-- schema-only restore made: the catalog rows it loads skip the rebind trigger,
-- so their plans keep the source database's relation OIDs. Every TVIEW it loads
-- is marked invalid (cause unbound): its reads raise 55000 instead of serving
-- rows no write would keep, until pg_tviews_reregister derives its plan again.
-- The repaired TVIEW holds the restored rows and keeps propagating.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lifecycle/regress_restore_disable_triggers.sql
-- expect-output: restore_disable_triggers: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

SELECT current_setting('server_version_num')::int / 10000 AS server_major \gset
\setenv PGTV_SERVER_MAJOR :server_major
\! test "$(pg_dump --version | sed -E 's/^[^0-9]*([0-9]+).*/\1/')" = "$PGTV_SERVER_MAJOR"
\if :SHELL_ERROR
  \echo 'SKIP: pg_dump on PATH is not the server''s major version'
  \quit
\endif
\set dumpdir `mktemp -d`
\setenv PGTV_DUMPDIR :dumpdir
\setenv PGTV_SRC :DBNAME
SELECT current_database() AS home, current_database() || '_dt' AS target \gset

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

-- OIDs the target will not reuse: the source's relations are created after
-- a few others.
CREATE TABLE pad_1 (a int); CREATE TABLE pad_2 (a int); CREATE TABLE pad_3 (a int);
CREATE TABLE tb_author (pk_author bigint PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        name text NOT NULL);
CREATE TABLE tb_book (pk_book bigint PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_author bigint NOT NULL REFERENCES tb_author, title text NOT NULL);
INSERT INTO tb_author (pk_author, name) VALUES (1, 'ann'), (2, 'bob');
INSERT INTO tb_book (pk_book, fk_author, title) VALUES (1, 1, 'b1'), (2, 2, 'b2');
SELECT tviews.pg_tviews_create('tv_author',
    $$SELECT pk_author, id, jsonb_build_object('name', name) AS data FROM tb_author$$);
SELECT tviews.pg_tviews_create('tv_book', $$
    SELECT b.pk_book, b.id, b.fk_author, jsonb_build_object('title', b.title, 'author', a.data) AS data
    FROM tb_book b JOIN tv_author a ON a.pk_author = b.fk_author $$);

\! pg_dump -Fc -f "$PGTV_DUMPDIR/src.dump" "$PGTV_SRC"
\if :SHELL_ERROR
  DO $$ BEGIN RAISE EXCEPTION 'restore_disable_triggers FAIL: pg_dump failed'; END $$;
\endif
\! dropdb --if-exists "${PGTV_SRC}_dt" && createdb "${PGTV_SRC}_dt" && psql -X -q -d "${PGTV_SRC}_dt" -c 'CREATE TABLE pad (a int)' && pg_restore --exit-on-error --schema-only -d "${PGTV_SRC}_dt" "$PGTV_DUMPDIR/src.dump" && pg_restore --exit-on-error --data-only --disable-triggers -d "${PGTV_SRC}_dt" "$PGTV_DUMPDIR/src.dump"
\if :SHELL_ERROR
  DO $$ BEGIN RAISE EXCEPTION 'restore_disable_triggers FAIL: the restore failed'; END $$;
\endif

\c :target
SET client_min_messages TO WARNING;
\ir ../../lib/assert_fresh.sql
CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'restore_disable_triggers FAIL: %', what; END IF; END $$;
CREATE FUNCTION raises(query text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE query;
    RETURN 'served';
EXCEPTION WHEN object_not_in_prerequisite_state THEN
    RETURN SQLERRM;
END $$;

SELECT must(invalid ? 'unbound:public.tv_author', 'tv_author marked unbound: ' || invalid::text)
FROM tviews.pg_tview_meta WHERE entity = 'author';
SELECT must(invalid ? 'unbound:public.tv_book', 'tv_book marked unbound: ' || invalid::text)
FROM tviews.pg_tview_meta WHERE entity = 'book';
SELECT must(raises('SELECT * FROM tv_author') LIKE '%unbound%',
            'a read of tv_author: ' || raises('SELECT * FROM tv_author'));
SELECT must(raises('SELECT * FROM tv_book') LIKE '%unbound%',
            'a read of tv_book: ' || raises('SELECT * FROM tv_book'));

SELECT tviews.pg_tviews_reregister('tv_author');
SELECT tviews.pg_tviews_reregister('tv_book');
SELECT must(invalid = '{}', 'marks after the repair: ' || invalid::text)
FROM tviews.pg_tview_meta;
SELECT assert_fresh('tv_author', 'pk_author', 'tv_author after the repair');
SELECT assert_fresh('tv_book', 'pk_book', 'tv_book after the repair');
UPDATE tb_author SET name = 'ann (renamed)' WHERE pk_author = 1;
INSERT INTO tb_book (pk_book, fk_author, title) VALUES (3, 1, 'b3');
SELECT assert_fresh('tv_author', 'pk_author', 'a write after the repair');
SELECT assert_fresh('tv_book', 'pk_book', 'a cascade after the repair');

\c :home
\! dropdb --if-exists "${PGTV_SRC}_dt"; rm -rf "$PGTV_DUMPDIR"
\echo 'restore_disable_triggers: PASS'
