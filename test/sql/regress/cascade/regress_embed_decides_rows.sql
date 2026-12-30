-- Regression test: a TVIEW that decides which rows another one holds.
--
-- A change of an embedded row was followed by looking its key up in the stored
-- rows. A row the change makes appear is not stored yet, and one whose lookup
-- column is NULL holds no key: a filter on the embedded document, NOT EXISTS, a
-- DISTINCT ON ordered by it, or a key projected from an outer join left the TVIEW
-- stale. Those changes are mapped from the definition.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/cascade/regress_embed_decides_rows.sql

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_team (
    pk_team int PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    name    text
);
CREATE TABLE tb_user (
    pk_user int PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    name    text,
    status  text,
    active  boolean DEFAULT true,
    fk_team int
);
CREATE TABLE tb_post (
    pk_post   int PRIMARY KEY,
    id        uuid NOT NULL DEFAULT gen_random_uuid(),
    title     text,
    published boolean,
    fk_user   int,
    fk_editor int
);
INSERT INTO tb_team SELECT g, gen_random_uuid(), 't' || g FROM generate_series(1, 3) g;
INSERT INTO tb_user SELECT g, gen_random_uuid(), 'n' || g, 'active', g <> 2, g FROM generate_series(1, 3) g;
INSERT INTO tb_post VALUES
    (1, DEFAULT, 'a', true, 1, 2), (2, DEFAULT, 'b', false, 2, 1),
    (3, DEFAULT, 'c', true, 3, 1), (4, DEFAULT, 'd', false, NULL, 3);

SELECT pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('name', name, 'status', status) AS data FROM tb_user $$);

-- Every TVIEW equals its view.
CREATE FUNCTION fresh(step text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE t record;
BEGIN
    FOR t IN SELECT c.relname, a.attname
             FROM tviews.pg_tview_meta m
             JOIN pg_class c ON c.oid = m.table_oid::oid
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = 1
             ORDER BY 1
    LOOP
        PERFORM assert_fresh(t.relname::text, t.attname::text, step);
    END LOOP;
END $$;
-- The lookup columns by which tv finds the rows showing a row of child, and the
-- path of the child's document it patches; NULL when the change is mapped from the
-- definition.
CREATE FUNCTION embed(tv text, child text) RETURNS text LANGUAGE sql AS $$
    SELECT concat_ws(' ', e->>'lookups', nullif(e->>'path', '[]'))
    FROM tviews.pg_tview_meta m, jsonb_array_elements(m.plan->'embeds') e
    WHERE m.table_oid::oid = tv::regclass AND e->>'entity' = child
$$;
CREATE FUNCTION expect_embed(tv text, child text, want text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF embed(tv, child) IS DISTINCT FROM want THEN
        RAISE EXCEPTION '% embeds %: expected %, got %', tv, child, want, embed(tv, child);
    END IF;
END $$;

-- A filter on the document: in WHERE, in ON, in EXISTS, and in a nested join.
SELECT pg_tviews_create('tv_where', $$
    SELECT p.pk_post AS pk_where, p.id, p.fk_user, jsonb_build_object('author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user WHERE u.data->>'status' = 'active' $$);
SELECT pg_tviews_create('tv_on', $$
    SELECT p.pk_post AS pk_on, p.id, u.pk_user AS author, jsonb_build_object('author', u.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user AND u.data->>'status' = 'active' $$);
SELECT pg_tviews_create('tv_exists', $$
    SELECT p.pk_post AS pk_exists, p.id, p.fk_user, jsonb_build_object('title', p.title) AS data
    FROM tb_post p WHERE EXISTS (SELECT 1 FROM tv_user u
        WHERE u.pk_user = p.fk_user AND u.data->>'status' = 'active') $$);
SELECT pg_tviews_create('tv_nested', $$
    SELECT p.pk_post AS pk_nested, p.id, x.fk_editor AS editor, jsonb_build_object('editor', u.data) AS data
    FROM tb_post p LEFT JOIN (tb_post x JOIN tv_user u
        ON u.pk_user = x.fk_editor AND u.data->>'status' = 'active') ON x.pk_post = p.pk_post $$);
-- Rows that exist without it.
SELECT pg_tviews_create('tv_not_exists', $$
    SELECT p.pk_post AS pk_not_exists, p.id, p.fk_user, jsonb_build_object('title', p.title) AS data
    FROM tb_post p WHERE NOT EXISTS (SELECT 1 FROM tv_user u WHERE u.pk_user = p.fk_user) $$);
SELECT pg_tviews_create('tv_anti_join', $$
    SELECT p.pk_post AS pk_anti_join, p.id, p.fk_user, jsonb_build_object('title', p.title) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user WHERE u.pk_user IS NULL $$);
SELECT pg_tviews_create('tv_anti_view', $$
    SELECT p.pk_post AS pk_anti_view, p.id, p.fk_user, jsonb_build_object('title', p.title) AS data
    FROM tb_post p LEFT JOIN tviews.public__tv_user u ON u.pk_user = p.fk_user WHERE u.data IS NULL $$);
SELECT pg_tviews_create('tv_beside', $$
    SELECT p.pk_post AS pk_beside, p.id, p.fk_user, jsonb_build_object('title', p.title) AS data
    FROM tb_post p LEFT JOIN (tb_post x JOIN tv_user u ON u.pk_user = x.fk_user)
        ON x.pk_post = p.pk_post AND x.fk_user = p.fk_user WHERE x.pk_post IS NULL $$);
-- One row chosen by it.
SELECT pg_tviews_create('tv_chosen', $$
    SELECT DISTINCT ON (p.fk_editor) p.fk_editor AS pk_chosen, p.fk_user,
           jsonb_build_object('author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user
    ORDER BY p.fk_editor, u.data->>'name', p.pk_post $$);
-- The key read through another outer join, NULL where that one finds nothing.
SELECT pg_tviews_create('tv_other_key', $$
    SELECT p.pk_post AS pk_other_key, p.id, a.pk_user AS author, jsonb_build_object('author', u.data) AS data
    FROM tb_post p LEFT JOIN tb_user a ON a.pk_user = p.fk_user AND a.active
    LEFT JOIN tv_user u ON u.pk_user = p.fk_user $$);
-- What decides no row leaves the lookup: a value, an inner join's key.
SELECT pg_tviews_create('tv_value', $$
    SELECT p.pk_post AS pk_value, p.id, p.fk_user, jsonb_build_object('author',
        (SELECT u.data FROM tv_user u WHERE u.pk_user = p.fk_user AND u.data->>'status' = 'active')) AS data
    FROM tb_post p $$);
SELECT pg_tviews_create('tv_present', $$
    SELECT p.pk_post AS pk_present, p.id, p.fk_user, jsonb_build_object('title', p.title) AS data
    FROM tb_post p WHERE EXISTS (SELECT 1 FROM tv_user u WHERE u.pk_user = p.fk_user) $$);

UPDATE tb_user SET status = 'banned' WHERE pk_user = 1;
SELECT fresh('one user banned');
UPDATE tb_user SET status = 'active' WHERE pk_user = 1;
SELECT fresh('active again');
UPDATE tb_user SET name = 'zz' WHERE pk_user = 1;
SELECT fresh('last by name');
UPDATE tb_user SET name = 'a' WHERE pk_user = 1;
SELECT fresh('first by name');
UPDATE tb_user SET active = NOT active;
SELECT fresh('active flipped');
UPDATE tb_user SET name = name || '!';
SELECT fresh('every user renamed');
DELETE FROM tb_user WHERE pk_user = 3;
SELECT fresh('a user deleted');
INSERT INTO tb_user VALUES (3, DEFAULT, 'n3', 'active', true, 3);
SELECT fresh('a user inserted');
BEGIN;
UPDATE tb_user SET status = 'banned';
DELETE FROM tb_user WHERE pk_user = 2;
UPDATE tb_post SET fk_user = 1 + pk_post % 3;
COMMIT;
SELECT fresh('several writes in a transaction');
UPDATE tb_user SET status = 'active';
SELECT fresh('every user active');

SELECT expect_embed(tv, 'user', NULL)
FROM unnest(ARRAY['tv_where', 'tv_on', 'tv_exists', 'tv_nested', 'tv_not_exists', 'tv_anti_join',
                  'tv_anti_view', 'tv_beside', 'tv_chosen', 'tv_other_key']) tv;
SELECT expect_embed('tv_value', 'user', '["fk_user"]');
SELECT expect_embed('tv_present', 'user', '["fk_user"]');

SELECT 'embed decides rows: PASS' AS result;
-- expect-output: embed decides rows: PASS
