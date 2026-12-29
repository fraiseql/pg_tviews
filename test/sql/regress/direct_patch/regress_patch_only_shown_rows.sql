-- Regression test: a changed document or field is patched only into the rows that
-- show it.
--
-- A patch of a joined row was written into every row holding its key. Under
-- `LEFT JOIN tb_user u ON u.pk_user = p.fk_user AND p.published` an unpublished
-- post holds the key and shows no user, and got one; with two reads of tv_user it
-- was written at the first one's path for a change of the second. Such rows are
-- recomputed. An embed joined by its key alone keeps its patch.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/direct_patch/regress_patch_only_shown_rows.sql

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

-- A condition on the root row, over a table and over a TVIEW.
SELECT pg_tviews_create('tv_root_table', $$
    SELECT p.pk_post AS pk_root_table, p.id, p.fk_user,
           jsonb_build_object('author', jsonb_build_object('name', u.name)) AS data
    FROM tb_post p LEFT JOIN tb_user u ON u.pk_user = p.fk_user AND p.published $$);
SELECT pg_tviews_create('tv_root_tview', $$
    SELECT p.pk_post AS pk_root_tview, p.id, p.fk_user, jsonb_build_object('author', u.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user AND p.published $$);
-- A condition on the root row two joins up, and on the table in between.
SELECT pg_tviews_create('tv_root_two_hops', $$
    SELECT p.pk_post AS pk_root_two_hops, p.id, p.fk_user,
           jsonb_build_object('team', jsonb_build_object('name', t.name)) AS data
    FROM tb_post p LEFT JOIN tb_user u ON u.pk_user = p.fk_user AND p.published
    LEFT JOIN tb_team t ON t.pk_team = u.fk_team $$);
SELECT pg_tviews_create('tv_between', $$
    SELECT p.pk_post AS pk_between, p.id, p.fk_user,
           jsonb_build_object('team', jsonb_build_object('name', t.name)) AS data
    FROM tb_post p LEFT JOIN tb_user u ON u.pk_user = p.fk_user AND u.active
    LEFT JOIN tb_team t ON t.pk_team = u.fk_team $$);
-- One read shown as a document, the other as a field of it.
SELECT pg_tviews_create('tv_two_reads', $$
    SELECT p.pk_post AS pk_two_reads, p.id, p.fk_user, p.fk_editor,
           jsonb_build_object('author', a.data, 'editor', e.data->>'name') AS data
    FROM tb_post p LEFT JOIN tv_user a ON a.pk_user = p.fk_user
    LEFT JOIN tv_user e ON e.pk_user = p.fk_editor $$);
-- Joined by their key alone: patched.
SELECT pg_tviews_create('tv_plain', $$
    SELECT p.pk_post AS pk_plain, p.id, p.fk_user, jsonb_build_object('author', u.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user $$);
SELECT pg_tviews_create('tv_inner', $$
    SELECT p.pk_post AS pk_inner, p.id, p.fk_user, jsonb_build_object('author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user AND p.published $$);
SELECT pg_tviews_create('tv_own_key', $$
    SELECT p.pk_post AS pk_own_key, p.id, u.pk_user AS author, jsonb_build_object('author', u.data) AS data
    FROM tb_post p LEFT JOIN tv_user u ON u.pk_user = p.fk_user AND p.published $$);
SELECT pg_tviews_create('tv_field', $$
    SELECT p.pk_post AS pk_field, p.id, p.fk_user,
           jsonb_build_object('author', jsonb_build_object('name', u.name)) AS data
    FROM tb_post p LEFT JOIN tb_user u ON u.pk_user = p.fk_user $$);
SELECT pg_tviews_create('tv_fields', $$
    SELECT p.pk_post AS pk_fields, p.id, p.fk_user,
           jsonb_build_object('author', jsonb_build_object('name', u.name),
                              'team', jsonb_build_object('name', t.name)) AS data
    FROM tb_post p LEFT JOIN tb_user u ON u.pk_user = p.fk_user
    LEFT JOIN tb_team t ON t.pk_team = u.fk_team $$);

UPDATE tb_user SET name = 'N2' WHERE pk_user = 2;
SELECT fresh('the author of an unpublished post renamed');
UPDATE tb_user SET name = 'N1' WHERE pk_user = 1;
SELECT fresh('an author who is an editor elsewhere renamed');
UPDATE tb_team SET name = 'T2' WHERE pk_team = 2;
SELECT fresh('the team of an inactive user renamed');
UPDATE tb_user SET name = name || '!';
UPDATE tb_team SET name = name || '!';
SELECT fresh('every user, every team');
UPDATE tb_post SET published = NOT published;
SELECT fresh('published flipped');
UPDATE tb_user SET name = name || '?', active = NOT active;
UPDATE tb_team SET name = name || '?';
SELECT fresh('after the flip');

SELECT expect_embed('tv_root_tview', 'user', '["fk_user"]');
SELECT expect_embed('tv_two_reads', 'user', '["fk_user", "fk_editor"]');
SELECT expect_embed('tv_plain', 'user', '["fk_user"] ["author"]');
SELECT expect_embed('tv_inner', 'user', '["fk_user"] ["author"]');
SELECT expect_embed('tv_own_key', 'user', '["author"] ["author"]');
-- The fan-out of a table's fields, per TVIEW.
DO $$
DECLARE r record;
BEGIN
    FOR r IN
        SELECT x.tv, x.tbl, x.want,
               EXISTS (SELECT 1 FROM tviews.pg_tview_meta m, jsonb_array_elements(m.plan->'tables') t
                       WHERE m.table_oid::oid = x.tv::regclass AND t->>'table' LIKE '%' || x.tbl
                         AND jsonb_typeof(t->'fanout') = 'object') AS got
        FROM (VALUES ('tv_root_table', 'tb_user', false), ('tv_root_two_hops', 'tb_team', false),
                     ('tv_between', 'tb_team', false), ('tv_field', 'tb_user', true),
                     ('tv_fields', 'tb_team', true)) x(tv, tbl, want)
    LOOP
        IF r.got <> r.want THEN
            RAISE EXCEPTION '% patches the fields of %: expected %, got %', r.tv, r.tbl, r.want, r.got;
        END IF;
    END LOOP;
END $$;

SELECT 'patch only shown rows: PASS' AS result;
-- expect-output: patch only shown rows: PASS
