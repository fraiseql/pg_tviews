-- A catalog whose rows the previous release left stale, for the upgrade check: one
-- TVIEW per defect fixed since, and one that embeds such a TVIEW, written to until
-- they differ from their definitions. The update must bring every row back
-- (verify_stale.sql). `stale_before` records which TVIEWs were stale: a release
-- without these defects leaves it empty.

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
SET search_path TO "$user", public, tviews;

CREATE TABLE tb_user (
    pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
    name text, status text, rank int
);
CREATE TABLE tb_area (pk_area int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
CREATE TABLE tb_post (
    pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_user int, fk_editor int, fk_area int, title text
);
INSERT INTO tb_user (pk_user, name, status, rank) SELECT i, 'u' || i, 'active', i FROM generate_series(1, 4) i;
INSERT INTO tb_area (pk_area, name) VALUES (1, 'a1'), (3, 'a3');
INSERT INTO tb_post (pk_post, fk_user, fk_editor, fk_area, title)
    SELECT i, 1 + i % 4, 1 + (i + 1) % 4, 1 + i % 4, 'p' || i FROM generate_series(1, 8) i;

-- Read by the others, itself always fresh.
SELECT pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('name', name, 'status', status) AS data FROM tb_user $$);
-- One column under two keys, and a TVIEW embedding its documents.
SELECT pg_tviews_create('tv_twokeys', $$
    SELECT pk_user AS pk_twokeys, id, jsonb_build_object('name', name, 'label', name) AS data FROM tb_user $$);
SELECT pg_tviews_create('tv_embeds_twokeys', $$
    SELECT p.pk_post AS pk_embeds_twokeys, p.id, p.fk_user, jsonb_build_object('user', u.data) AS data
      FROM tb_post p JOIN tv_twokeys u ON u.pk_twokeys = p.fk_user $$);
-- A cast that changes the column's JSON.
SELECT pg_tviews_create('tv_cast', $$
    SELECT pk_user AS pk_cast, id, jsonb_build_object('rank', rank::oid) AS data FROM tb_user $$);
-- An embedded document that decides which rows there are.
SELECT pg_tviews_create('tv_decided', $$
    SELECT p.pk_post AS pk_decided, p.id, p.fk_user, jsonb_build_object('user', u.data) AS data
      FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user
     WHERE u.data->>'status' = 'active' $$);
-- One TVIEW read twice, one read by a key no output holds.
SELECT pg_tviews_create('tv_twice', $$
    SELECT p.pk_post AS pk_twice, p.id, p.fk_user, jsonb_build_object('user', u.data) AS data
      FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user
     WHERE EXISTS (SELECT 1 FROM tv_user e WHERE e.pk_user = p.fk_editor
                                             AND e.data->>'status' = 'active') $$);
-- A lookup column that is NULL where another table has no row.
SELECT pg_tviews_create('tv_optional', $$
    SELECT p.pk_post AS pk_optional, p.id, a.pk_area AS ref, jsonb_build_object('user', u.data) AS data
      FROM tb_post p LEFT JOIN tb_area a ON a.pk_area = p.fk_area
      LEFT JOIN tv_user u ON u.pk_user = p.fk_area $$);
-- One of a role that lost a privilege reads a TVIEW to rebuild: it is left to
-- re-register, and holds back neither that TVIEW nor its other readers.
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'upgrade_other_owner') THEN
        CREATE ROLE upgrade_other_owner;
    END IF;
END $$;
GRANT CREATE ON SCHEMA public TO upgrade_other_owner;
GRANT USAGE ON SCHEMA tviews TO upgrade_other_owner;
GRANT SELECT, TRIGGER ON tb_post, tv_twokeys TO upgrade_other_owner;
SET ROLE upgrade_other_owner;
SELECT pg_tviews_create('tv_other', $$
    SELECT p.pk_post AS pk_other, p.id, p.fk_user, jsonb_build_object('title', p.title, 'user', u.data) AS data
      FROM public.tb_post p JOIN public.tv_twokeys u ON u.pk_twokeys = p.fk_user $$);
RESET ROLE;
-- A TVIEW of the same database no defect touches: its rows are left alone.
SELECT pg_tviews_create('tv_area', $$
    SELECT pk_area, id, jsonb_build_object('name', name) AS data FROM tb_area $$);

UPDATE tb_user SET status = 'banned' WHERE pk_user IN (1, 2);
UPDATE tb_user SET status = 'active', name = name || '+', rank = rank + 10 WHERE pk_user IN (1, 2);
UPDATE tb_user SET status = 'banned' WHERE pk_user = 4;

REVOKE SELECT ON tb_post FROM upgrade_other_owner;

\ir ../sql/lib/assert_fresh.sql
CREATE TABLE stale_before AS
SELECT c.relname, fresh_diff(c.oid::regclass, 'pk_' || m.entity) IS NOT NULL AS stale
  FROM tviews.pg_tview_meta m JOIN pg_class c ON c.oid = m.table_oid::oid
 WHERE m.entity <> 'other';
CREATE TABLE area_rows_before AS SELECT xmin::text AS version, * FROM tv_area;
