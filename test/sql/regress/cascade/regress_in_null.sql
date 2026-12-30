-- Regression test: `x IN (SELECT y …)` shown as a value, or under NOT, where a side
-- may be NULL.
--
-- A NULL among the y turns false into NULL for every row, and an x that is NULL
-- changes with whether there is any y: a write reached only the rows whose x equals
-- the y written, and the others stayed stale, without an error. Such a read is not
-- mapped any more. With both sides NOT NULL it still is, and dropping a NOT NULL
-- it relies on is followed.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/cascade/regress_in_null.sql

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_set (pk_set int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), n int, m int NOT NULL);
CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      k int, r int NOT NULL);
INSERT INTO tb_set (pk_set, n, m) VALUES (1, 1, 1), (2, 2, 2);
INSERT INTO tb_post (pk_post, k, r) VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3), (4, NULL, 4);

CREATE FUNCTION fresh(step text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE t record;
BEGIN
    FOR t IN SELECT m.table_oid::oid::regclass AS tv, m.entity FROM tviews.pg_tview_meta m ORDER BY 2 LOOP
        PERFORM assert_fresh(t.tv, 'pk_' || t.entity, step);
    END LOOP;
END $$;
CREATE FUNCTION expect_kind(tv text, kind text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE found text := (SELECT cascade_kinds->>'tb_set' FROM tviews.registry WHERE name = tv);
BEGIN
    IF found IS DISTINCT FROM kind THEN
        RAISE EXCEPTION 'FAIL: tb_set is % in %, not %', found, tv, kind;
    END IF;
END $$;

-- Refused under the default policy, saying why.
DO $$
BEGIN
    PERFORM pg_tviews_create('tv_refused', $d$
        SELECT pk_post AS pk_refused, id, jsonb_build_object('in', k IN (SELECT n FROM tb_set)) AS data FROM tb_post $d$);
    RAISE EXCEPTION 'FAIL: a nullable IN shown as a value was accepted';
EXCEPTION WHEN OTHERS THEN
    IF SQLERRM NOT LIKE '%may be NULL%' THEN RAISE EXCEPTION 'FAIL: the refusal does not say why: %', SQLERRM; END IF;
END $$;

SELECT pg_tviews_create('tv_value', $$
    SELECT pk_post AS pk_value, id, jsonb_build_object('in', r IN (SELECT n FROM tb_set)) AS data FROM tb_post $$,
    '{"uncascaded_policy": "full_refresh"}');
SELECT pg_tviews_create('tv_left', $$
    SELECT pk_post AS pk_left, id, jsonb_build_object('in', k IN (SELECT m FROM tb_set)) AS data FROM tb_post $$,
    '{"uncascaded_policy": "full_refresh"}');
SELECT pg_tviews_create('tv_not', $$
    SELECT pk_post AS pk_not, id, jsonb_build_object('k', k) AS data FROM tb_post
     WHERE r NOT IN (SELECT n FROM tb_set) $$, '{"uncascaded_policy": "full_refresh"}');
-- NULL only by an outer join, on either side.
SELECT pg_tviews_create('tv_outer', $$
    SELECT p.pk_post AS pk_outer, p.id, jsonb_build_object('in', o.r IN (SELECT m FROM tb_set)) AS data
      FROM tb_post p LEFT JOIN tb_post o ON o.pk_post = p.k + 1 $$, '{"uncascaded_policy": "full_refresh"}');
SELECT pg_tviews_create('tv_outer_set', $$
    SELECT pk_post AS pk_outer_set, id, jsonb_build_object('in', r IN
               (SELECT s.m FROM tb_post q LEFT JOIN tb_set s ON s.pk_set = q.pk_post)) AS data
      FROM tb_post $$, '{"uncascaded_policy": "full_refresh"}');
-- Neither side can be NULL, or NULL and false keep the same rows: mapped.
SELECT pg_tviews_create('tv_mapped', $$
    SELECT pk_post AS pk_mapped, id, jsonb_build_object('in', r IN (SELECT m FROM tb_set)) AS data FROM tb_post $$);
SELECT pg_tviews_create('tv_mapped_not', $$
    SELECT pk_post AS pk_mapped_not, id, jsonb_build_object('k', k) AS data FROM tb_post
     WHERE r NOT IN (SELECT m FROM tb_set) $$);
SELECT pg_tviews_create('tv_filter', $$
    SELECT pk_post AS pk_filter, id, jsonb_build_object('k', k) AS data FROM tb_post
     WHERE k IN (SELECT n FROM tb_set) $$);
SELECT pg_tviews_create('tv_or', $$
    SELECT pk_post AS pk_or, id, jsonb_build_object('k', k) AS data FROM tb_post
     WHERE k IN (SELECT n FROM tb_set) OR k = 3 $$);
-- A WHERE leaves the NULLs out, or the test takes NULL for false: mapped.
SELECT pg_tviews_create('tv_where', $$
    SELECT pk_post AS pk_where, id, jsonb_build_object('k', k) AS data FROM tb_post
     WHERE k IS NOT NULL AND k NOT IN (SELECT n FROM tb_set WHERE n IS NOT NULL) $$);
SELECT pg_tviews_create('tv_where_value', $$
    SELECT pk_post AS pk_where_value, id, jsonb_build_object('in', r IN
               (SELECT n + 1 FROM tb_set WHERE n + 1 IS NOT NULL)) AS data FROM tb_post $$);
SELECT pg_tviews_create('tv_case', $$
    SELECT pk_post AS pk_case, id, jsonb_build_object('in',
               CASE WHEN k IN (SELECT n FROM tb_set) THEN 'yes' ELSE 'no' END) AS data FROM tb_post $$);
SELECT pg_tviews_create('tv_true', $$
    SELECT pk_post AS pk_true, id, jsonb_build_object('in', (k IN (SELECT n FROM tb_set)) IS TRUE,
               'or', coalesce(k IN (SELECT n FROM tb_set), false)) AS data FROM tb_post $$);
SELECT pg_tviews_create('tv_agg', $$
    SELECT p.pk_post AS pk_agg, p.id, jsonb_build_object('c',
               (SELECT count(*) FILTER (WHERE o.k IN (SELECT n FROM tb_set)) FROM tb_post o WHERE o.pk_post = p.pk_post)) AS data
      FROM tb_post p $$);
CREATE VIEW set_of_n AS SELECT n FROM tb_set WHERE n IS NOT NULL;
SELECT pg_tviews_create('tv_below', $$
    SELECT pk_post AS pk_below, id, jsonb_build_object('view', r IN (SELECT n FROM set_of_n),
               'cte', r IN (WITH s AS (SELECT n FROM tb_set WHERE n > 0) SELECT n FROM s),
               'union', r NOT IN (SELECT n FROM tb_set WHERE n > 1 UNION ALL SELECT m FROM tb_set)) AS data
      FROM tb_post $$, '{"uncascaded_policy": "full_refresh"}');
-- The NULLs of one side left out, not those of the other; or NULL taken for true.
SELECT pg_tviews_create('tv_where_one', $$
    SELECT pk_post AS pk_where_one, id, jsonb_build_object('in', k IN
               (SELECT n FROM tb_set WHERE n IS NOT NULL)) AS data FROM tb_post $$,
    '{"uncascaded_policy": "full_refresh"}');
SELECT pg_tviews_create('tv_where_or', $$
    SELECT pk_post AS pk_where_or, id, jsonb_build_object('in', r IN
               (SELECT n FROM tb_set WHERE n IS NOT NULL OR m > 0)) AS data FROM tb_post $$,
    '{"uncascaded_policy": "full_refresh"}');
SELECT pg_tviews_create('tv_below_outer', $$
    SELECT pk_post AS pk_below_outer, id, jsonb_build_object('in', r IN
               (SELECT s.n FROM tb_post q LEFT JOIN set_of_n s ON s.n = q.r),
               'union', r IN (SELECT n FROM tb_set WHERE n > 1 UNION ALL SELECT n FROM tb_set)) AS data
      FROM tb_post $$, '{"uncascaded_policy": "full_refresh"}');
SELECT pg_tviews_create('tv_untrue', $$
    SELECT pk_post AS pk_untrue, id, jsonb_build_object('in', coalesce(r IN (SELECT n FROM tb_set), true),
               'case', CASE WHEN r NOT IN (SELECT n FROM tb_set) THEN 1 END) AS data FROM tb_post $$,
    '{"uncascaded_policy": "full_refresh"}');
SELECT expect_kind(tv, 'mapped') FROM unnest(ARRAY['tv_where', 'tv_where_value', 'tv_case', 'tv_true', 'tv_agg', 'tv_below']) tv;
SELECT expect_kind(tv, 'all_keys') FROM unnest(ARRAY['tv_where_one', 'tv_where_or', 'tv_below_outer', 'tv_untrue']) tv;
SELECT expect_kind(tv, 'all_keys') FROM unnest(ARRAY['tv_value', 'tv_left', 'tv_not', 'tv_outer', 'tv_outer_set']) tv;
SELECT expect_kind(tv, 'mapped') FROM unnest(ARRAY['tv_mapped', 'tv_mapped_not', 'tv_filter', 'tv_or']) tv;

UPDATE tb_set SET n = NULL WHERE pk_set = 2;
SELECT fresh('a NULL in the set');
UPDATE tb_set SET n = 3, m = 3 WHERE pk_set = 2;
SELECT fresh('no NULL in the set');
DELETE FROM tb_set;
SELECT fresh('an empty set');
INSERT INTO tb_set (pk_set, n, m) VALUES (1, 1, 1);
SELECT fresh('one in the set');
TRUNCATE tb_set;
SELECT fresh('the set truncated');

-- The NOT NULL relied on is dropped: re-derived, refused by the default policy.
\set ON_ERROR_STOP off
ALTER TABLE tb_set ALTER COLUMN m DROP NOT NULL;
\set state :LAST_ERROR_SQLSTATE
\set ON_ERROR_STOP on
SELECT CASE WHEN :'state' <> '22023' THEN 1 / 0 END AS "refused while a TVIEW relies on it";
SELECT pg_tviews_drop('tv_mapped_not');
SELECT pg_tviews_create_or_replace('tv_mapped', $$
    SELECT pk_post AS pk_mapped, id, jsonb_build_object('in', r IN (SELECT m FROM tb_set)) AS data FROM tb_post $$,
    options => '{"uncascaded_policy": "full_refresh"}');
SELECT expect_kind('tv_mapped', 'mapped');
ALTER TABLE tb_set ALTER COLUMN m DROP NOT NULL;
SELECT expect_kind('tv_mapped', 'all_keys');
INSERT INTO tb_set (pk_set, m) VALUES (5, 1), (6, NULL);
SELECT fresh('a NULL after DROP NOT NULL');
-- A constraint not validated proves nothing of the rows before it.
ALTER TABLE tb_set ADD CONSTRAINT m_not_null NOT NULL m NOT VALID;
SELECT pg_tviews_reregister('tv_mapped');
SELECT expect_kind('tv_mapped', 'all_keys');
DELETE FROM tb_set WHERE m IS NULL;
ALTER TABLE tb_set VALIDATE CONSTRAINT m_not_null;
SELECT pg_tviews_reregister('tv_mapped');
SELECT expect_kind('tv_mapped', 'mapped');
ALTER TABLE tb_set DROP CONSTRAINT m_not_null;
SELECT expect_kind('tv_mapped', 'all_keys');
INSERT INTO tb_set (pk_set, m) VALUES (6, NULL);
SELECT fresh('a NULL after DROP CONSTRAINT');

-- A child's NOT NULL goes with its parent's.
CREATE TABLE tb_parent (n int NOT NULL);
CREATE TABLE tb_child () INHERITS (tb_parent);
INSERT INTO tb_child VALUES (1);
SELECT pg_tviews_create('tv_child', $$
    SELECT pk_post AS pk_child, id, jsonb_build_object('in', r IN (SELECT n FROM tb_child)) AS data FROM tb_post $$,
    '{"uncascaded_policy": "full_refresh"}');
ALTER TABLE tb_parent ALTER COLUMN n DROP NOT NULL;
INSERT INTO tb_child VALUES (NULL);
SELECT fresh('a NULL after the parent''s DROP NOT NULL');
