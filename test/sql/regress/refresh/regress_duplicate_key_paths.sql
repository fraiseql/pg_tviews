-- A definition that can return its key twice is refused on every path with the
-- same error, DuplicateKey (21000, the key named), never stored as one of the
-- rows (#327). Its identity does not determine its row: tb_tag, read through a
-- view, is joined by fk_post, which is not a key of it (joined directly, the
-- definition is refused at create: regress_repeating_key_refused.sql). Such a
-- TVIEW is recomputed, never patched, as a set operation is (ADR 0216).
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/refresh/regress_duplicate_key_paths.sql
-- expect-output: duplicate key paths: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'duplicate key paths FAIL: %', what; END IF; END $$;

CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      title text);
CREATE TABLE tb_tag (pk_tag int PRIMARY KEY, fk_post int NOT NULL REFERENCES tb_post,
                     name text);
CREATE INDEX ON tb_tag (fk_post);
CREATE VIEW v_tag AS SELECT pk_tag, fk_post, name FROM tb_tag;
INSERT INTO tb_post (pk_post, title) VALUES (1, 'a'), (2, 'b');
INSERT INTO tb_tag VALUES (1, 1, 'x');
SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, jsonb_build_object('title', p.title, 'tag', t.name) AS data
    FROM tb_post p LEFT JOIN v_tag t ON t.fk_post = p.pk_post $$);

-- Each write is its own statement; the refresh runs at its end, so its SQLSTATE
-- and message are read from psql.
\set ON_ERROR_STOP off

-- A second tag makes the view return pk_post 1 twice.
INSERT INTO tb_tag VALUES (2, 1, 'y');
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
SELECT must(:'state' = '21000' AND :'message' LIKE '%returned multiple rows for pk_post=1%',
            'a write making the key repeat: ' || :'state' || ' ' || :'message');
SELECT must((SELECT data->>'tag' FROM tv_post WHERE pk_post = 1) = 'x',
            'the refused write changed tv_post');

-- Suspended triggers catch up at COMMIT, and refuse it the same way.
BEGIN;
SELECT tviews.pg_tviews_suspend_triggers();
INSERT INTO tb_tag VALUES (3, 1, 'z');
COMMIT;
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
ROLLBACK;
SELECT must(:'state' = '21000' AND :'message' LIKE '%returned multiple rows for pk_post=1%',
            'the catch-up at COMMIT: ' || :'state' || ' ' || :'message');

-- A copied column of the identity's own table is not patched past the duplicate:
-- with the duplicate committed underneath (no trigger saw it: a test build's
-- pg_tviews.test_skip_capture), the write is refused, not patched into one of
-- the rows.
SET pg_tviews.test_skip_capture = on;
INSERT INTO tb_tag VALUES (3, 1, 'z');
RESET pg_tviews.test_skip_capture;
\set LAST_ERROR_SQLSTATE 00000
UPDATE tb_post SET title = 'a2' WHERE pk_post = 1;
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
SELECT must(:'state' = '21000' AND :'message' LIKE '%returned multiple rows for pk_post=1%',
            'a patchable write over a repeated key: ' || :'state' || ' ' || :'message');
SELECT must((SELECT data->>'title' FROM tv_post WHERE pk_post = 1) = 'a',
            'the refused write patched tv_post');

-- A full refresh: the same error, not 23505 from the TVIEW's primary key.
\set LAST_ERROR_SQLSTATE 00000
SELECT tviews.pg_tviews_refresh('tv_post');
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
SELECT must(:'state' = '21000' AND :'message' LIKE '%returned multiple rows for pk_post=1%',
            'a full refresh over a repeated key: ' || :'state' || ' ' || :'message');

-- The fill of a new TVIEW over the same rows: the same error.
\set LAST_ERROR_SQLSTATE 00000
SELECT tviews.pg_tviews_create('tv_post_copy', $$
    SELECT p.pk_post AS pk_post_copy, p.id, jsonb_build_object('tag', t.name) AS data
    FROM tb_post p LEFT JOIN v_tag t ON t.fk_post = p.pk_post $$);
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
SELECT must(:'state' = '21000' AND :'message' LIKE '%returned multiple rows for pk_post_copy=1%',
            'a fill over a repeated key: ' || :'state' || ' ' || :'message');
\set ON_ERROR_STOP on

-- Rows the key determines are written as before.
DELETE FROM tb_tag WHERE pk_tag IN (2, 3);
SELECT tviews.pg_tviews_refresh('tv_post');
UPDATE tb_post SET title = 'b2' WHERE pk_post = 2;
SELECT must((SELECT data->>'title' FROM tv_post WHERE pk_post = 2) = 'b2', 'a plain write');

-- A key the definition determines (tb_tag joined by its primary key) is patched
-- as before: only a definition whose key can repeat loses patches.
CREATE TABLE tb_note (pk_note int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_tag int REFERENCES tb_tag, body text);
INSERT INTO tb_note (pk_note, fk_tag, body) VALUES (1, 1, 'n');
SELECT tviews.pg_tviews_create('tv_note', $$
    SELECT n.pk_note, n.id, jsonb_build_object('body', n.body, 'tag', t.name) AS data
    FROM tb_note n LEFT JOIN tb_tag t ON t.pk_tag = n.fk_tag $$);
SELECT must(NOT (plan->>'keys_may_repeat')::boolean, 'tv_note''s keys may repeat')
FROM tviews.pg_tview_meta WHERE entity = 'note';
SELECT must((plan->>'keys_may_repeat')::boolean, 'tv_post''s keys cannot repeat')
FROM tviews.pg_tview_meta WHERE entity = 'post';

DROP EXTENSION pg_tviews CASCADE;
\echo 'duplicate key paths: PASS'
