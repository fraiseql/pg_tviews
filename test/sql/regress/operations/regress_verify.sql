-- pg_tviews_verify(tview) compares a whole TVIEW with its definition: one row
-- per key that differs, with the stored and the defined row (NULL for the side
-- without one). It agrees with the tests' own fresh_diff, and is its owner's.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_verify.sql
-- expect-output: verify: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql
\ir ../../lib/who.sql

CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'verify FAIL: %', what; END IF; END $$;

CREATE TABLE tb_doc (pk_doc int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), title text);
INSERT INTO tb_doc (pk_doc, title) SELECT i, 't' || i FROM generate_series(1, 20) i;
SELECT pg_tviews_create('tv_doc', $d$
    SELECT d.pk_doc, d.id, jsonb_build_object('title', d.title) AS data FROM tb_doc d $d$);

SELECT must(NOT EXISTS (SELECT FROM pg_tviews_verify('tv_doc')), 'a fresh TVIEW listed rows');

SET pg_tviews.test_skip_capture = on;
UPDATE tb_doc SET title = 'changed' WHERE pk_doc = 4;
DELETE FROM tb_doc WHERE pk_doc = 9;
INSERT INTO tb_doc (pk_doc, title) VALUES (21, 'new');
RESET pg_tviews.test_skip_capture;

SELECT must(array_agg(key ORDER BY key) = '{21,4,9}', 'the keys: ' || array_agg(key ORDER BY key)::text)
FROM pg_tviews_verify('tv_doc');
SELECT must(stored->'data'->>'title' = 't4' AND defined->'data'->>'title' = 'changed',
            'the images of key 4') FROM pg_tviews_verify('tv_doc') WHERE key = '4';
SELECT must(stored IS NOT NULL AND defined IS NULL, 'a row only stored')
FROM pg_tviews_verify('tv_doc') WHERE key = '9';
SELECT must(stored IS NULL AND defined IS NOT NULL, 'a row only defined')
FROM pg_tviews_verify('tv_doc') WHERE key = '21';
-- The tests' own compare names the same rows.
SELECT must(fresh_diff('tv_doc', 'pk_doc') LIKE '%: ' || n_stored || ' row(s) only in the table%, '
                || n_defined || ' only in the view%',
            format('fresh_diff disagrees with verify (%s stored, %s defined): %s',
                   n_stored, n_defined, fresh_diff('tv_doc', 'pk_doc')))
FROM (SELECT count(stored) AS n_stored, count(defined) AS n_defined
      FROM pg_tviews_verify('tv_doc')) v;

-- The owner's: another role is refused.
SELECT regress_roles('regress_vfy');
SET ROLE regress_vfy_stranger;
\set ON_ERROR_STOP off
SELECT * FROM tviews.pg_tviews_verify('public.tv_doc');
\set ON_ERROR_STOP on
RESET ROLE;
SELECT must(:'LAST_ERROR_SQLSTATE' = '42501', 'a stranger verified: ' || :'LAST_ERROR_SQLSTATE');

SELECT pg_tviews_refresh('tv_doc');
SELECT must(NOT EXISTS (SELECT FROM pg_tviews_verify('tv_doc')), 'rows left after the refresh');

SELECT 'verify: PASS';
DROP EXTENSION pg_tviews CASCADE;
SELECT regress_drop_roles('regress_vfy');
