-- With session_replication_role = replica, pg_tviews' triggers do not fire: a
-- write to a table a TVIEW reads, or to a TVIEW's table, committed and left the
-- TVIEW stale with nothing recording it (#331.6). Every such write now fails
-- with 55000 naming the TVIEW and the mode: INSERT, UPDATE, DELETE, MERGE,
-- INSERT … ON CONFLICT, a writable CTE, a write inside a function, a role
-- switched inside the statement, COPY FROM and TRUNCATE. Writes to other
-- tables, reads, and the local role are unaffected.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/triggers/regress_replica_role_refused.sql
-- expect-output: replica role: watched writes refused, TVIEW fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_z (pk_z int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), t int);
INSERT INTO tb_z (pk_z, t) VALUES (1, 1);
SELECT pg_tviews_create('tv_z', $d$
    SELECT z.pk_z, z.id, jsonb_build_object('t', z.t) AS data FROM tb_z z $d$);
CREATE TABLE tb_p (pk_p int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   t int, PRIMARY KEY (pk_p, part)) PARTITION BY LIST (part);
CREATE TABLE tb_p_1 PARTITION OF tb_p FOR VALUES IN (1);
ALTER TABLE tb_p_1 ADD UNIQUE (pk_p);
INSERT INTO tb_p (pk_p, part, t) VALUES (1, 1, 1);
SELECT pg_tviews_create('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('t', p.t) AS data FROM tb_p p WHERE p.part = 1 $d$);
CREATE TABLE tb_free (k int PRIMARY KEY, t int);
CREATE FUNCTION write_z() RETURNS void LANGUAGE sql AS $$ UPDATE tb_z SET t = t + 1 $$;

-- `stmt` runs in replica mode and must fail with 55000 naming tv_<entity>.
CREATE FUNCTION expect_refused(label text, stmt text, entity text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('session_replication_role', 'replica', true);
    BEGIN
        EXECUTE stmt;
    EXCEPTION WHEN object_not_in_prerequisite_state THEN
        IF position('tv_' || entity IN SQLERRM) = 0 OR position('replica' IN SQLERRM) = 0 THEN
            RAISE EXCEPTION 'FAIL: % refused without naming tv_% and the mode: %', label, entity, SQLERRM;
        END IF;
        PERFORM set_config('session_replication_role', 'origin', true);
        RETURN;
    END;
    RAISE EXCEPTION 'FAIL: % went through in replica mode', label;
END $$;

SELECT expect_refused('UPDATE', 'UPDATE tb_z SET t = 2', 'z');
SELECT expect_refused('INSERT', 'INSERT INTO tb_z (pk_z, t) VALUES (2, 2)', 'z');
SELECT expect_refused('DELETE', 'DELETE FROM tb_z', 'z');
SELECT expect_refused('MERGE (update)',
  'MERGE INTO tb_z z USING (VALUES (1, 9)) v(k, t) ON z.pk_z = v.k WHEN MATCHED THEN UPDATE SET t = v.t', 'z');
SELECT expect_refused('MERGE (insert)',
  'MERGE INTO tb_z z USING (VALUES (7, 9)) v(k, t) ON z.pk_z = v.k WHEN NOT MATCHED THEN INSERT (pk_z, t) VALUES (v.k, v.t)', 'z');
SELECT expect_refused('MERGE (delete)',
  'MERGE INTO tb_z z USING (VALUES (1)) v(k) ON z.pk_z = v.k WHEN MATCHED THEN DELETE', 'z');
SELECT expect_refused('INSERT ON CONFLICT',
  'INSERT INTO tb_z (pk_z, t) VALUES (1, 5) ON CONFLICT (pk_z) DO UPDATE SET t = excluded.t', 'z');
SELECT expect_refused('a writable CTE',
  'WITH w AS (UPDATE tb_z SET t = 3 RETURNING 1) SELECT count(*) FROM w', 'z');
SELECT expect_refused('a write inside a function', 'SELECT write_z()', 'z');
SELECT expect_refused('a write to a partition', 'UPDATE tb_p_1 SET t = 2', 'p');
SELECT expect_refused('a write through the root', 'UPDATE tb_p SET t = 2', 'p');
SELECT expect_refused('a write to the TVIEW''s table', 'UPDATE tv_z SET data = ''{}''', 'z');
SELECT expect_refused('TRUNCATE', 'TRUNCATE tb_z', 'z');
SELECT expect_refused('TRUNCATE of a partition', 'TRUNCATE tb_p_1', 'p');

-- COPY FROM (from a program here: a refused COPY FROM STDIN leaves psql
-- reading its data as SQL).
SELECT expect_refused('COPY FROM', $q$COPY tb_z (pk_z, t) FROM PROGRAM 'echo 3,3' (FORMAT csv)$q$, 'z');

-- The role switched inside the statement: the write is caught when it finishes.
\set ON_ERROR_STOP off
WITH s AS (SELECT set_config('session_replication_role', 'replica', true))
UPDATE tb_z SET t = 4 FROM s;
\set ON_ERROR_STOP on
RESET session_replication_role;
SELECT CASE WHEN :'LAST_ERROR_SQLSTATE' = '55000' THEN 'switched role refused 55000'
            ELSE 'FAIL: switched role ' || :'LAST_ERROR_SQLSTATE' END AS switched;

SELECT assert_fresh('tv_z', 'pk_z', 'every write refused in replica mode');
SELECT assert_fresh('tv_p', 'pk_p', 'every write refused in replica mode');

-- Maintenance in replica mode: a refresh writes tv_z, whose readers' triggers
-- would not fire, and a create fills a table the same way. Refused.
SELECT pg_tviews_create('tv_zz', $d$
    SELECT z.pk_z AS pk_zz, z.id, jsonb_build_object('z', z.data) AS data FROM tv_z z $d$);
CREATE FUNCTION expect_maintenance_refused(label text, stmt text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('session_replication_role', 'replica', true);
    BEGIN
        EXECUTE stmt;
    EXCEPTION WHEN object_not_in_prerequisite_state THEN
        IF position('replica' IN SQLERRM) = 0 THEN
            RAISE EXCEPTION 'FAIL: % refused without naming the mode: %', label, SQLERRM;
        END IF;
        PERFORM set_config('session_replication_role', 'origin', true);
        RETURN;
    END;
    RAISE EXCEPTION 'FAIL: % went through in replica mode', label;
END $$;
SELECT expect_maintenance_refused('pg_tviews_refresh', $q$SELECT pg_tviews_refresh('tv_z')$q$);
SELECT expect_maintenance_refused('pg_tviews_refresh_all', 'SELECT pg_tviews_refresh_all()');
SELECT expect_maintenance_refused('pg_tviews_rebuild_all', 'SELECT pg_tviews_rebuild_all()');
SELECT expect_maintenance_refused('pg_tviews_create', $q$
    SELECT pg_tviews_create('tv_z2', 'SELECT pk_z AS pk_z2, id, jsonb_build_object(''t'', t) AS data FROM tb_z')$q$);
SELECT assert_fresh('tv_zz', 'pk_zz', 'maintenance refused in replica mode');

-- A tiered TVIEW's partition is that TVIEW's table (ADR 0318).
CREATE TABLE tb_t (pk_t int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), s text);
INSERT INTO tb_t (pk_t, s) VALUES (1, 'a');
SELECT pg_tviews_create('tv_t', $d$SELECT t.pk_t, t.id, jsonb_build_object('s', t.s) AS data FROM tb_t t$d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "s", "in": ["z"]}]}}');
SELECT expect_refused('a tier partition', 'DELETE FROM tv_t__hot', 't');
SELECT expect_refused('the tiered table', 'DELETE FROM tv_t', 't');
SELECT pg_tviews_drop('t');
DROP TABLE tb_t;

-- Unaffected: a table no TVIEW reads, reads, COPY TO, and the local role.
SET session_replication_role = replica;
INSERT INTO tb_free VALUES (1, 1);
UPDATE tb_free SET t = 2;
COPY tb_free FROM STDIN;
2	2
\.
TRUNCATE tb_free;
SELECT count(*) = 1 AS reads_served FROM tv_z;
COPY tb_z TO STDOUT;
SET session_replication_role = local;
UPDATE tb_z SET t = 6;
RESET session_replication_role;
SELECT assert_fresh('tv_z', 'pk_z', 'a write in the local role');

SELECT 'replica role: watched writes refused, TVIEW fresh';
