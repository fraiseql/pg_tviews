-- A TVIEW may not read a partition directly: a write routed through the root, a
-- TRUNCATE of the partition, or rows moved between partitions would reach it with
-- no trigger pg_tviews installed for that read, and the TVIEW would go stale
-- (#331). The definition must read the root, with a condition on the partition
-- key. Attaching a table a TVIEW reads directly as a partition is refused for
-- the same reason.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_partition_read_refused.sql
-- expect-output: partition reads: refused, root reader fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_m (pk_m int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   t int, PRIMARY KEY (pk_m, part)) PARTITION BY LIST (part);
CREATE TABLE tb_m_1 PARTITION OF tb_m FOR VALUES IN (1);
CREATE TABLE tb_m_2 PARTITION OF tb_m FOR VALUES IN (2, 3) PARTITION BY LIST (part);
CREATE TABLE tb_m_2a PARTITION OF tb_m_2 FOR VALUES IN (2);
ALTER TABLE tb_m_1 ADD UNIQUE (pk_m);
ALTER TABLE tb_m_2a ADD UNIQUE (pk_m);
INSERT INTO tb_m (pk_m, part, t) VALUES (1, 1, 1), (2, 2, 2);
CREATE TABLE tb_owner (pk_owner int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       fk_m int);
INSERT INTO tb_owner (pk_owner, fk_m) VALUES (1, 1), (2, 2);

-- Every way a definition can name a partition: refused with 0A000, naming the
-- partition and its root.
CREATE FUNCTION expect_refused(label text, def text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_tviews_create('tv_m', def);
    RAISE EXCEPTION 'FAIL: % was accepted', label;
EXCEPTION WHEN feature_not_supported THEN
    IF SQLERRM NOT LIKE '%tb_m_%' OR SQLERRM NOT LIKE '%partition of public.tb_m%' THEN
        RAISE EXCEPTION 'FAIL: % refused without naming the partition and its root: %', label, SQLERRM;
    END IF;
END $$;

SELECT expect_refused('FROM a partition',
  $d$SELECT m.pk_m, m.id, jsonb_build_object('t', m.t) AS data FROM tb_m_1 m$d$);
SELECT expect_refused('FROM a sub-partition',
  $d$SELECT m.pk_m, m.id, jsonb_build_object('t', m.t) AS data FROM tb_m_2a m$d$);
SELECT expect_refused('FROM a sub-partition that is itself partitioned',
  $d$SELECT m.pk_m, m.id, jsonb_build_object('t', m.t) AS data FROM tb_m_2 m$d$);
SELECT expect_refused('a JOIN',
  $d$SELECT m.pk_m, m.id, jsonb_build_object('o', o.pk_owner) AS data
     FROM tb_m m JOIN tb_m_1 m1 ON m1.pk_m = m.pk_m LEFT JOIN tb_owner o ON o.fk_m = m.pk_m$d$);
SELECT expect_refused('a correlated subquery',
  $d$SELECT o.pk_owner AS pk_m, o.id,
            jsonb_build_object('t', (SELECT m.t FROM tb_m_1 m WHERE m.pk_m = o.fk_m)) AS data
     FROM tb_owner o$d$);
SELECT expect_refused('a CTE',
  $d$WITH p AS (SELECT pk_m, id, t FROM tb_m_1)
     SELECT p.pk_m, p.id, jsonb_build_object('t', p.t) AS data FROM p$d$);
SELECT expect_refused('a LATERAL subquery',
  $d$SELECT o.pk_owner AS pk_m, o.id, jsonb_build_object('t', l.t) AS data
     FROM tb_owner o LEFT JOIN LATERAL (SELECT m.t FROM tb_m_1 m WHERE m.pk_m = o.fk_m) l ON true$d$);
CREATE VIEW v_m1 AS SELECT pk_m, id, t FROM tb_m_1;
SELECT expect_refused('a view',
  $d$SELECT v.pk_m, v.id, jsonb_build_object('t', v.t) AS data FROM v_m1 v$d$);

-- The hint says how to read the rows instead.
\set ON_ERROR_STOP off
SELECT pg_tviews_create('tv_m', $d$SELECT m.pk_m, m.id, jsonb_build_object('t', m.t) AS data FROM tb_m_1 m$d$);
\set ON_ERROR_STOP on
SELECT CASE WHEN :'LAST_ERROR_SQLSTATE' = '0A000' THEN 'refused 0A000'
            ELSE 'FAIL: ' || :'LAST_ERROR_SQLSTATE' END AS partition_read;

-- Reading the root with a condition on the partition key stays accepted and
-- fresh through every write the partition read missed.
SELECT pg_tviews_create('tv_m', $d$
  SELECT m.pk_m, m.id, jsonb_build_object('t', m.t) AS data FROM tb_m m WHERE m.part = 1$d$);
UPDATE tb_m_1 SET t = 101;
SELECT assert_fresh('tv_m', 'pk_m', 'a direct update of the partition');
UPDATE tb_m SET t = 102;
SELECT assert_fresh('tv_m', 'pk_m', 'an update through the root');
INSERT INTO tb_m (pk_m, part, t) VALUES (3, 1, 3);
SELECT assert_fresh('tv_m', 'pk_m', 'an insert through the root');
UPDATE tb_m SET part = 2 WHERE pk_m = 3;
SELECT assert_fresh('tv_m', 'pk_m', 'a row moved to another partition');
TRUNCATE tb_m_1;
SELECT assert_fresh('tv_m', 'pk_m', 'a TRUNCATE of the partition');

-- ATTACH: a table a TVIEW reads directly may not become a partition.
CREATE TABLE tb_n (pk_n int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   t int, PRIMARY KEY (pk_n, part));
ALTER TABLE tb_n ADD UNIQUE (pk_n);
INSERT INTO tb_n (pk_n, part, t) VALUES (1, 3, 1);
SELECT pg_tviews_create('tv_n', $d$
  SELECT n.pk_n, n.id, jsonb_build_object('t', n.t) AS data FROM tb_n n$d$);
CREATE TABLE tb_k (pk_n int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   t int, PRIMARY KEY (pk_n, part)) PARTITION BY LIST (part);
\set ON_ERROR_STOP off
ALTER TABLE tb_k ATTACH PARTITION tb_n FOR VALUES IN (3);
\set ON_ERROR_STOP on
SELECT CASE WHEN :'LAST_ERROR_SQLSTATE' = '0A000' THEN 'attach refused 0A000'
            ELSE 'FAIL: attach ' || :'LAST_ERROR_SQLSTATE' END AS attach;
SELECT count(*) = 0 AS not_attached FROM pg_inherits WHERE inhrelid = 'tb_n'::regclass;
DO $$ BEGIN
    IF EXISTS (SELECT 1 FROM pg_inherits WHERE inhrelid = 'tb_n'::regclass) THEN
        RAISE EXCEPTION 'FAIL: tb_n was attached while tv_n reads it';
    END IF;
END $$;
-- Attaching a table no TVIEW reads directly is unaffected.
CREATE TABLE tb_free (pk_n int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                      t int, PRIMARY KEY (pk_n, part));
ALTER TABLE tb_k ATTACH PARTITION tb_free FOR VALUES IN (4);

-- A tiered TVIEW's partitions are partitions too (ADR 0318): a definition reads
-- the TVIEW, not __hot or __cold.
CREATE TABLE tb_q (pk_q int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), s text);
INSERT INTO tb_q (pk_q, s) VALUES (1, 'a');
SELECT pg_tviews_create('tv_q', $d$SELECT q.pk_q, q.id, jsonb_build_object('s', q.s) AS data FROM tb_q q$d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "s", "in": ["z"]}]}}');
DO $$ BEGIN
    PERFORM pg_tviews_create('tv_qr',
        $d$SELECT h.pk_q AS pk_qr, h.id, h.data FROM tv_q__hot h$d$);
    RAISE EXCEPTION 'FAIL: a definition reading tv_q__hot was accepted';
EXCEPTION WHEN feature_not_supported THEN
    IF SQLERRM NOT LIKE '%tv_q__hot%' OR SQLERRM NOT LIKE '%partition of public.tv_q%' THEN
        RAISE EXCEPTION 'FAIL: tv_q__hot refused without naming it and its TVIEW: %', SQLERRM;
    END IF;
END $$;
SELECT pg_tviews_drop('q');

SELECT 'partition reads: refused, root reader fresh';
