-- Regression test: a condition reads a row that an outer join left out, from
-- another query level than the join's.
--
-- The rows a change reaches were found as if the join were inner: when it is one
-- level down (a sub-select, a view, a CTE), or the condition is inside a LATERAL
-- of the join's level. A TVIEW stayed stale, without an error.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/cascade/regress_nested_conditions.sql

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
CREATE TABLE tb_link (pk_link int PRIMARY KEY, fk_user int, n int);
CREATE TABLE tb_note (pk_note int PRIMARY KEY, n int, name text);
CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_link int, fk_user int, title text);
INSERT INTO tb_user (pk_user, name) VALUES (1, 'u1'), (2, 'u2');
INSERT INTO tb_link VALUES (1, 1, 1), (2, 2, 2);
INSERT INTO tb_note VALUES (1, 1, 'one'), (2, 0, 'none');
INSERT INTO tb_post (pk_post, fk_link, fk_user, title) VALUES (1, 1, 1, 'p1'), (2, 2, 2, 'p2'), (3, NULL, NULL, 'p3');
CREATE FUNCTION or_zero(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS
    'BEGIN RETURN CASE WHEN $1 IS NULL THEN 0 ELSE $1 END; END';

SELECT pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('name', name) AS data FROM tb_user $$);
-- The join a level down, the test above it.
SELECT pg_tviews_create('tv_sub', $$
    SELECT s.pk_post AS pk_sub, s.id, s.fk_user, jsonb_build_object('t', s.title, 'u', s.data) AS data
      FROM (SELECT p.pk_post, p.id, p.title, l.pk_link, l.fk_user, u.data
              FROM tb_post p LEFT JOIN (tb_link l JOIN tv_user u ON u.pk_user = l.fk_user)
                ON l.pk_link = p.fk_link) s
     WHERE s.pk_link IS NULL $$);
SELECT pg_tviews_create('tv_cte', $$
    WITH s AS (SELECT p.pk_post, p.id, p.title, l.pk_link, l.fk_user, u.data
                 FROM tb_post p LEFT JOIN (tb_link l JOIN tv_user u ON u.pk_user = l.fk_user)
                   ON l.pk_link = p.fk_link)
    SELECT s.pk_post AS pk_cte, s.id, s.fk_user, jsonb_build_object('t', s.title, 'u', s.data) AS data
      FROM s WHERE s.pk_link IS NULL $$);
CREATE VIEW post_links AS
    SELECT p.pk_post, p.id, p.title, l.pk_link, l.fk_user, u.data
      FROM tb_post p LEFT JOIN (tb_link l JOIN tv_user u ON u.pk_user = l.fk_user)
        ON l.pk_link = p.fk_link;
SELECT pg_tviews_create('tv_view', $$
    SELECT s.pk_post AS pk_view, s.id, s.fk_user, jsonb_build_object('t', s.title, 'u', s.data) AS data
      FROM post_links s WHERE s.pk_link IS NULL $$);
-- The test inside a LATERAL beside the join.
SELECT pg_tviews_create('tv_lateral', $$
    SELECT p.pk_post AS pk_lateral, p.id, l.fk_user, jsonb_build_object('t', p.title, 'u', u.data) AS data
      FROM tb_post p LEFT JOIN (tb_link l JOIN tv_user u ON u.pk_user = l.fk_user) ON l.pk_link = p.fk_link
     CROSS JOIN LATERAL (SELECT 1 WHERE l.pk_link IS NULL) z $$);
-- A table joined on the embedded row's key: absent with it, and so what tests it.
SELECT pg_tviews_create('tv_beside', $$
    SELECT p.pk_post AS pk_beside, p.id, p.fk_user, jsonb_build_object('u', u.data) AS data
      FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
      LEFT JOIN tb_link l ON l.pk_link = u.pk_user
     WHERE l.n IS NULL $$);
SELECT pg_tviews_create('tv_beside_lateral', $$
    SELECT p.pk_post AS pk_beside_lateral, p.id, p.fk_user, jsonb_build_object('u', u.data) AS data
      FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
      LEFT JOIN tb_link l ON l.pk_link = u.pk_user
     CROSS JOIN LATERAL (SELECT 1 WHERE l.n IS NULL) z $$);
-- The same, only shown: the embed decides nothing and stays propagated.
SELECT pg_tviews_create('tv_shown', $$
    SELECT p.pk_post AS pk_shown, p.id, p.fk_user, jsonb_build_object('u', u.data, 'n', l.n) AS data
      FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
      LEFT JOIN tb_link l ON l.pk_link = u.pk_user $$);
-- A condition a NULL meets, inside a LATERAL: tb_note's changes reach the posts
-- without a link.
SELECT pg_tviews_create('tv_strictless', $$
    SELECT p.pk_post AS pk_strictless, p.id, jsonb_build_object('note', x.name) AS data
      FROM tb_post p LEFT JOIN tb_link l ON l.pk_link = p.fk_link
      LEFT JOIN LATERAL (SELECT max(o.name) AS name FROM tb_note o WHERE o.n = or_zero(l.n)) x ON true $$,
    '{"uncascaded_policy": "full_refresh"}');

CREATE FUNCTION fresh(step text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE t record;
BEGIN
    FOR t IN SELECT m.table_oid::oid::regclass AS tv, m.entity FROM tviews.pg_tview_meta m ORDER BY 2 LOOP
        PERFORM assert_fresh(t.tv, 'pk_' || t.entity, step);
    END LOOP;
END $$;
CREATE FUNCTION kind(tv text) RETURNS text LANGUAGE sql AS
    $$ SELECT cascade_kinds->>'tv_user' FROM tviews.registry WHERE name = tv $$;
DO $$
DECLARE tv text;
BEGIN
    FOREACH tv IN ARRAY ARRAY['tv_sub', 'tv_cte', 'tv_view', 'tv_lateral', 'tv_beside', 'tv_beside_lateral'] LOOP
        IF kind(tv) IS DISTINCT FROM 'mapped' THEN
            RAISE EXCEPTION 'FAIL: % decides rows by tv_user, read as %', tv, kind(tv);
        END IF;
    END LOOP;
    IF kind('tv_shown') IS DISTINCT FROM 'propagated' THEN
        RAISE EXCEPTION 'FAIL: tv_shown only shows tv_user, read as %', kind('tv_shown');
    END IF;
END $$;

DELETE FROM tb_user WHERE pk_user = 1;
SELECT fresh('a user deleted');
INSERT INTO tb_user (pk_user, name) VALUES (1, 'again');
SELECT fresh('the user inserted again');
UPDATE tb_link SET n = NULL WHERE pk_link = 2;
SELECT fresh('a link without n');
UPDATE tb_user SET name = name || '*';
SELECT fresh('users renamed');
UPDATE tb_note SET name = 'changed' WHERE pk_note = 2;
SELECT fresh('the note of posts without a link');
DELETE FROM tb_link;
SELECT fresh('no link');
