-- A read of a TVIEW under a parallel plan: the read check runs in the leader
-- and in each worker, where no new snapshot may be taken. It reads the catalog
-- on the active snapshot there: a valid TVIEW is served, an invalid one still
-- refuses its reads (55000).
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/freshness/regress_parallel_read.sql
-- expect-output: parallel read: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_p (pk_p int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_p (pk_p, v) SELECT i, i FROM generate_series(1, 1000) i;
SELECT pg_tviews_create('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('v', p.v) AS data FROM tb_p p $d$);
CREATE FUNCTION count_tv_p() RETURNS bigint LANGUAGE sql STABLE PARALLEL SAFE
    AS 'SELECT count(*) FROM public.tv_p';

SET debug_parallel_query = on;
SET max_parallel_workers_per_gather = 2;
-- Top-level statements: PL/pgSQL's SELECT INTO runs no parallel plan.
SELECT count(*) AS n FROM tv_p \gset
SELECT CASE WHEN :n = 1000 THEN 'a parallel read' ELSE 1 / 0 || '' END;
SELECT count(*) AS n FROM (SELECT * FROM tv_p EXCEPT ALL SELECT * FROM tviews.public__tv_p) d \gset
SELECT CASE WHEN :n = 0 THEN 'a parallel EXCEPT ALL' ELSE 1 / 0 || '' END;
SELECT sum(count_tv_p()) AS n FROM generate_series(1, 3) \gset
SELECT CASE WHEN :n = 3000 THEN 'reads in parallel calls' ELSE 1 / 0 || '' END;

-- Invalid: still refused under a parallel plan.
RESET debug_parallel_query;
ALTER TABLE tb_p DISABLE TRIGGER USER;
SET debug_parallel_query = on;
\set ON_ERROR_STOP off
SELECT count(*) FROM tv_p;
\set ON_ERROR_STOP on
SELECT CASE WHEN :'LAST_ERROR_SQLSTATE' = '55000' THEN 'an invalid TVIEW refused under a parallel plan'
            ELSE 1 / 0 || '' END;

SELECT 'parallel read: PASS';
