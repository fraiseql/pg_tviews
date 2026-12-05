-- A Var inside a CTE body that reads an outer level (varlevelsup > 0) counts its
-- levels from the query that defines the CTE, not from the level that references
-- it. Resolved on the plain level stack, such a Var landed on an unrelated range
-- table entry of the referencing levels: when that entry was a table the
-- definition also read, the walker was confident, linked the wrong column, and a
-- write to the right one left the TVIEW stale.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_cte_outer_level.sql
-- expect-output: CTE outer level: all fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
INSERT INTO tb_user (pk_user, name) VALUES (1, 'u1'), (2, 'u2'), (10, 'u10'), (20, 'u20');

-- ── (a) the outer Var sits at attno 3; the referencing level has a table read
--        elsewhere at the same varno, whose attno 3 is another column ─────────
CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_user int REFERENCES tb_user);
CREATE TABLE tb_link (pk_link int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      other_user int);
INSERT INTO tb_post (pk_post, fk_user) VALUES (10, 1), (11, 2);
INSERT INTO tb_link (pk_link, other_user) VALUES (10, 2), (11, 1);
SELECT pg_tviews_create('tv_post', $d$
SELECT p.pk_post, p.id, jsonb_build_object('author',
  (WITH c AS (SELECT u.name FROM tb_user u WHERE u.pk_user = p.fk_user)
   SELECT (SELECT c.name FROM c) || '/' || l.other_user FROM tb_link l WHERE l.pk_link = p.pk_post)) AS data
FROM tb_post p $d$);
SELECT assert_fresh('tv_post', 'pk_post', '(a) create');
UPDATE tb_user SET name = 'u1-renamed' WHERE pk_user = 1;
SELECT assert_fresh('tv_post', 'pk_post', '(a) the author renamed');
UPDATE tb_post SET fk_user = 1 WHERE pk_post = 11;
SELECT assert_fresh('tv_post', 'pk_post', '(a) a post moved to another author');
UPDATE tb_link SET other_user = 20 WHERE pk_link = 10;
SELECT assert_fresh('tv_post', 'pk_post', '(a) the link changed');

-- ── (b) the same at attno 1: the outer Var is the post's key, and the entry the
--        plain stack would pick is the link's key, also read elsewhere ────────
CREATE TABLE tb_note (pk_note int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      title text);
CREATE TABLE tb_ref (pk_ref int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                     fk_note int);
INSERT INTO tb_note (pk_note, title) VALUES (10, 'n10'), (20, 'n20');
INSERT INTO tb_ref (pk_ref, fk_note) VALUES (1, 10), (2, 20);
SELECT pg_tviews_create('tv_note', $d$
SELECT n.pk_note, n.id, jsonb_build_object('owner',
  (WITH c AS (SELECT u.name FROM tb_user u WHERE u.pk_user = n.pk_note)
   SELECT (SELECT c.name FROM c) || '/' || r.pk_ref FROM tb_ref r WHERE r.fk_note = n.pk_note)) AS data
FROM tb_note n $d$);
SELECT assert_fresh('tv_note', 'pk_note', '(b) create');
UPDATE tb_user SET name = 'u10-renamed' WHERE pk_user = 10;
SELECT assert_fresh('tv_note', 'pk_note', '(b) the owner renamed');
UPDATE tb_user SET name = 'u20-renamed' WHERE pk_user = 20;
SELECT assert_fresh('tv_note', 'pk_note', '(b) the other owner renamed');

-- ── (c) the defining level has no range table entry at that index: the plain
--        stack found nothing there; the Var is still the post's column ───────
CREATE TABLE tb_memo (pk_memo int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_user int REFERENCES tb_user);
INSERT INTO tb_memo (pk_memo, fk_user) VALUES (1, 2), (2, 10);
SELECT pg_tviews_create('tv_memo', $d$
SELECT m.pk_memo, m.id, jsonb_build_object('author',
  (WITH c AS (SELECT u.name FROM tb_user u WHERE u.pk_user = m.fk_user)
   SELECT (SELECT c.name FROM c))) AS data
FROM tb_memo m $d$);
SELECT assert_fresh('tv_memo', 'pk_memo', '(c) create');
UPDATE tb_user SET name = 'u2-renamed' WHERE pk_user = 2;
SELECT assert_fresh('tv_memo', 'pk_memo', '(c) the author renamed');
UPDATE tb_memo SET fk_user = 1 WHERE pk_memo = 2;
SELECT assert_fresh('tv_memo', 'pk_memo', '(c) a memo moved to another author');

SELECT 'CTE outer level: all fresh';
