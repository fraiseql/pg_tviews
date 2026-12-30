-- Regression test: a TVIEW read more than once, one read of which no stored
-- column names.
--
-- The rows to refresh were looked up by the columns of the reads that have one;
-- the rows showing the changed row by another read alone stayed stale. Unless every
-- read has its column, the changes are mapped from the definition.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/cascade/regress_embed_read_twice.sql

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

SELECT pg_tviews_create('tv_condition', $$
    SELECT p.pk_post AS pk_condition, p.id, p.fk_user, jsonb_build_object('author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user
    WHERE EXISTS (SELECT 1 FROM tv_user e WHERE e.pk_user = p.fk_editor AND e.data->>'status' = 'active') $$);
SELECT pg_tviews_create('tv_unprojected', $$
    SELECT p.pk_post AS pk_unprojected, p.id, p.fk_user,
           jsonb_build_object('author', u.data, 'editor', e.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
    LEFT JOIN tv_user e ON e.pk_user = p.fk_editor $$);
SELECT pg_tviews_create('tv_by_view', $$
    SELECT p.pk_post AS pk_by_view, p.id, p.fk_user,
           jsonb_build_object('author', u.data->>'name', 'editor', e.data->>'name') AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
    LEFT JOIN tviews.public__tv_user e ON e.pk_user = p.fk_editor $$);
SELECT pg_tviews_create('tv_member', $$
    SELECT p.pk_post AS pk_member, p.id, p.fk_user, p.fk_editor, jsonb_build_object('author', u.data,
               'banned', EXISTS (SELECT 1 FROM tv_user e WHERE e.pk_user = p.fk_editor AND e.data->>'status' = 'banned')) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user $$);
-- Both reads have their column.
SELECT pg_tviews_create('tv_both', $$
    SELECT p.pk_post AS pk_both, p.id, p.fk_user, p.fk_editor,
           jsonb_build_object('author', u.data, 'editor', e.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
    LEFT JOIN tviews.public__tv_user e ON e.pk_user = p.fk_editor $$);
-- A read inside the view of another embedded TVIEW is followed through that one.
SELECT pg_tviews_create('tv_squad', $$
    SELECT t.pk_team AS pk_squad, t.id, t.pk_team AS fk_lead, jsonb_build_object('lead', u.data) AS data
    FROM tb_team t JOIN tv_user u ON u.pk_user = t.pk_team WHERE u.data->>'status' = 'active' $$);
SELECT pg_tviews_create('tv_through', $$
    SELECT p.pk_post AS pk_through, p.id, p.fk_user, p.fk_editor,
           jsonb_build_object('author', u.data, 'squad', s.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user
    LEFT JOIN tviews.public__tv_squad s ON s.pk_squad = p.fk_editor $$);

UPDATE tb_user SET name = 'N1' WHERE pk_user = 1;
SELECT fresh('a user renamed');
UPDATE tb_user SET status = 'banned' WHERE pk_user = 1;
SELECT fresh('a user banned');
UPDATE tb_user SET status = 'active', name = name || '!';
SELECT fresh('every user');
DELETE FROM tb_user WHERE pk_user = 1;
SELECT fresh('a user deleted');
INSERT INTO tb_user VALUES (1, DEFAULT, 'n1', 'active', true, 1);
SELECT fresh('a user inserted');
UPDATE tb_post SET fk_user = fk_editor, fk_editor = fk_user;
SELECT fresh('author and editor swapped');
UPDATE tb_user SET name = name || '?';
SELECT fresh('every user after the swap');

SELECT expect_embed(tv, 'user', NULL)
FROM unnest(ARRAY['tv_condition', 'tv_unprojected', 'tv_by_view']) tv;
SELECT expect_embed(tv, 'user', '["fk_user", "fk_editor"]') FROM unnest(ARRAY['tv_both', 'tv_member']) tv;
SELECT expect_embed('tv_through', 'user', '["fk_user"]');
SELECT expect_embed('tv_through', 'squad', '["fk_editor"] ["squad"]');

SELECT 'embed read twice: PASS' AS result;
-- expect-output: embed read twice: PASS
