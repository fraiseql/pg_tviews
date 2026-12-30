-- Regression test: a column under several keys of `data` is patched under each.
--
-- The direct-patch map holds one entry per key; the row trigger took the first,
-- so an UPDATE of `name` in jsonb_build_object('n', name, 'x', name) left "x" with
-- the old value.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/direct_patch/regress_direct_patch_several_keys.sql

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_user (
    pk_user int PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    name    text,
    bio     text
);
CREATE TABLE tb_post (
    pk_post int PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_user int NOT NULL
);
INSERT INTO tb_user SELECT g, gen_random_uuid(), 'n' || g, 'b' || g FROM generate_series(1, 5) g;
INSERT INTO tb_post SELECT g, gen_random_uuid(), 1 + g % 5 FROM generate_series(1, 10) g;

SELECT pg_tviews_create('tv_user', $$
    SELECT u.pk_user, u.id,
           jsonb_build_object('name', u.name, 'label', u.name, 'bio', u.bio, 'title', u.name) AS data
    FROM tb_user u $$);
SELECT pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user, jsonb_build_object('author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user $$);

CREATE FUNCTION applied() RETURNS bigint LANGUAGE sql AS
    $$ SELECT (pg_tviews_show_queue()->>'direct_patches_applied')::bigint $$;
CREATE FUNCTION fresh(step text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM assert_fresh('tv_user', 'pk_user', step);
    PERFORM assert_fresh('tv_post', 'pk_post', step);
END $$;

-- One row, still by the direct patch.
DO $$
DECLARE before bigint := applied();
BEGIN
    UPDATE tb_user SET name = 'one' WHERE pk_user = 1;
    IF applied() <= before THEN
        RAISE EXCEPTION 'several keys FAIL: the update did not use the direct patch';
    END IF;
END $$;
SELECT fresh('one row');
UPDATE tb_user SET name = name || '!', bio = 'c';
SELECT fresh('every row, two columns');
UPDATE tb_user SET name = NULL WHERE pk_user = 2;
SELECT fresh('NULL');
BEGIN;
UPDATE tb_user SET name = 'a' WHERE pk_user = 3;
SAVEPOINT s;
UPDATE tb_user SET name = 'b' WHERE pk_user = 3;
ROLLBACK TO s;
UPDATE tb_user SET bio = 'd' WHERE pk_user = 3;
COMMIT;
SELECT fresh('two statements around a savepoint');

SELECT 'direct patch under several keys: PASS' AS result;
-- expect-output: direct patch under several keys: PASS
