-- The test builds' oracles of a tiered TVIEW's write path (ADR 0318, T1 and the
-- parent rule): a content write naming a tier partition, and an UPDATE changing
-- a row's tier, fail. Each is proved by a mutant of the promotion that breaks
-- it, spelled so the static checks (scripts/check-tier-*.sh) cannot see it. The
-- flag letting the move name the partitions is down again after a move that
-- failed inside a caught block.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_oracles.sql
-- expect-output: tiers oracles: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       status text NOT NULL, total int);
INSERT INTO tb_order (pk_order, status, total) VALUES (1, 'closed', 10), (2, 'closed', 20), (3, 'open', 30);
SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');

-- A write the mutant turns into one the oracle refuses, in a subtransaction.
CREATE FUNCTION caught(mutant text, stmt text, needle text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('pg_tviews.test_mutant', mutant, true);
    BEGIN
        EXECUTE stmt;
        PERFORM pg_tviews_flush_and_report();
    EXCEPTION WHEN OTHERS THEN
        PERFORM set_config('pg_tviews.test_mutant', '', true);
        IF position(needle IN SQLERRM) = 0 THEN
            RAISE EXCEPTION 'FAIL: % failed otherwise: %', mutant, SQLERRM;
        END IF;
        RETURN mutant || ': caught';
    END;
    RAISE EXCEPTION 'FAIL: % was not caught', mutant;
END $$;

-- The rows reopened below are cold.
SELECT pg_tviews_move_settled('tv_order');
SELECT caught('T01', $s$UPDATE tb_order SET status = 'open' WHERE pk_order = 1$s$,
    'named a tier partition');
SELECT caught('T02', $s$UPDATE tb_order SET status = 'open' WHERE pk_order = 1$s$,
    'changed the row''s tier');

-- A move failing inside a caught block leaves the flag down: T01 is still caught.
ALTER TABLE tv_order__cold ADD CONSTRAINT regress_no_more_cold CHECK (pk_order <> 3) NOT VALID;
UPDATE tb_order SET status = 'closed' WHERE pk_order = 3;
DO $$ BEGIN
    PERFORM pg_tviews_move_settled('tv_order');
    RAISE EXCEPTION 'FAIL: the move into a refusing partition went through';
EXCEPTION WHEN check_violation THEN
    NULL;
END $$;
SELECT caught('T01', $s$UPDATE tb_order SET status = 'open' WHERE pk_order = 2$s$,
    'named a tier partition');
ALTER TABLE tv_order__cold DROP CONSTRAINT regress_no_more_cold;

-- Without a mutant the same writes promote the rows.
UPDATE tb_order SET status = 'open' WHERE pk_order IN (1, 2);
SELECT string_agg(pk_order || ':' || tviews_tier::text, ' ' ORDER BY pk_order) = '1:h 2:h 3:h' AS promoted
FROM tv_order \gset
\if :promoted
\else
  DO $$ BEGIN RAISE EXCEPTION 'FAIL: the rows were not promoted'; END $$;
\endif

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_order;
SELECT 'tiers oracles: PASS';
