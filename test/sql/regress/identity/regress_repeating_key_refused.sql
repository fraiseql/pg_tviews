-- A definition joining a table by columns no unique key covers may return one
-- key twice: refused when it is created (#331.2), naming the table and the
-- columns, rather than failing the day a duplicate is written. A unique index
-- on those columns, or a partial one the definition's conditions imply, makes
-- it accepted; one whose predicate the definition does not imply does not.
-- Set operations with disjoint keys stay accepted and checked at write.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/identity/regress_repeating_key_refused.sql
-- expect-output: repeating keys: refused at create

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

CREATE TABLE tb_u (pk_u int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                   email text, name text, active bool NOT NULL DEFAULT true);
CREATE TABLE tb_p (pk_p int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), email text);
INSERT INTO tb_u (pk_u, email, name) VALUES (1, 'a@x', 'A');
INSERT INTO tb_p (pk_p, email) VALUES (1, 'a@x'), (2, 'b@x');

-- (1) The issue's shape: refused, naming tb_u and the column it is joined by.
SELECT refused('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('name', u.name) AS data
    FROM tb_p p JOIN tb_u u ON u.email = p.email $d$, 'public.tb_u u (u.email)');
SELECT refused('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('name', u.name) AS data
    FROM tb_p p LEFT JOIN tb_u u ON u.email = p.email $d$, 'jsonb_agg');

-- (2) A partial unique index the definition does not imply: still refused.
CREATE UNIQUE INDEX tb_u_active_email ON tb_u (email) WHERE active;
SELECT refused('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('name', u.name) AS data
    FROM tb_p p JOIN tb_u u ON u.email = p.email $d$, 'tb_u');
-- One it implies: accepted.
SELECT pg_tviews_create('tv_pa', $d$
    SELECT p.pk_p AS pk_pa, p.id, jsonb_build_object('name', u.name) AS data
    FROM tb_p p JOIN tb_u u ON u.email = p.email AND u.active $d$);
INSERT INTO tb_u (pk_u, email, name, active) VALUES (2, 'b@x', 'B', true), (3, 'b@x', 'old', false);
SELECT assert_fresh('tv_pa', 'pk_pa', 'a partial unique key implied');

-- (3) A unique index on the joined column: accepted, fresh after writes.
SELECT pg_tviews_drop('tv_pa');
DROP INDEX tb_u_active_email;
DELETE FROM tb_u WHERE pk_u = 3;
CREATE UNIQUE INDEX tb_u_email ON tb_u (email);
SELECT pg_tviews_create('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('name', u.name) AS data
    FROM tb_p p JOIN tb_u u ON u.email = p.email $d$);
UPDATE tb_u SET name = 'A2' WHERE pk_u = 1;
INSERT INTO tb_p (pk_p, email) VALUES (3, 'a@x');
SELECT assert_fresh('tv_p', 'pk_p', 'a unique key joined');
SELECT plan->>'keys_may_repeat' = 'false' AS determined FROM tviews.pg_tview_meta WHERE entity = 'p';

-- The aggregated and DISTINCT ON forms the hint names: accepted.
CREATE TABLE tb_c (pk_c int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), email text, note text);
INSERT INTO tb_c (pk_c, email, note) VALUES (1, 'a@x', 'n1'), (2, 'a@x', 'n2');
SELECT pg_tviews_create('tv_pc', $d$
    SELECT p.pk_p AS pk_pc, p.id, jsonb_build_object('notes',
        (SELECT jsonb_agg(c.note ORDER BY c.pk_c) FROM tb_c c WHERE c.email = p.email)) AS data
    FROM tb_p p $d$);
SELECT assert_fresh('tv_pc', 'pk_pc', 'aggregated');
SELECT pg_tviews_create('tv_pd', $d$
    SELECT DISTINCT ON (p.pk_p) p.pk_p AS pk_pd, p.id, jsonb_build_object('note', c.note) AS data
    FROM tb_p p JOIN tb_c c ON c.email = p.email ORDER BY p.pk_p, c.pk_c DESC $d$);
SELECT assert_fresh('tv_pd', 'pk_pd', 'DISTINCT ON');

-- (4) A UNION ALL with disjoint keys: accepted, checked at write as before.
SELECT pg_tviews_create('tv_both', $d$
    SELECT p.pk_p AS pk_both, p.id, jsonb_build_object('kind', 'p') AS data FROM tb_p p
    UNION ALL
    SELECT -u.pk_u, u.id, jsonb_build_object('kind', 'u') FROM tb_u u $d$);
SELECT assert_fresh('tv_both', 'pk_both', 'a UNION with disjoint keys');

-- With the DDL follow-up: dropping the unique index tv_p relies on is refused, naming it.
DO $$ BEGIN
    DROP INDEX tb_u_email;
    RAISE EXCEPTION 'FAIL: the unique index tv_p relies on was dropped';
EXCEPTION WHEN feature_not_supported THEN
    IF position('tv_p' IN SQLERRM) = 0 OR position('DROP INDEX' IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: the refusal does not name DROP INDEX and tv_p: %', SQLERRM;
    END IF;
END $$;

SELECT 'repeating keys: refused at create';
