-- The health components of tiered TVIEWs (ADR 0318 "Observability"):
-- tier_identity (an identity with a row in both tiers), tier_placement (a tier
-- partition or index off its declared tablespace), tier_partitions (a tier
-- partition missing or detached). A clean tiered TVIEW is OK in all three; each
-- planted defect is reported by its component. The duplicate is planted with
-- pg_tviews' triggers off (test_skip_capture, not DISABLE TRIGGER, which marks
-- the TVIEW invalid), the detach with the tier DDL refusal off.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_health.sql
-- expect-output: tiers health: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP TABLESPACE IF EXISTS regress_tier_ts;
SET allow_in_place_tablespaces = on;
CREATE TABLESPACE regress_tier_ts LOCATION '';
RESET allow_in_place_tablespaces;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

-- The status of `component`, and its message when it is not `want`.
CREATE FUNCTION health_is(component text, want text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE got text; message text;
BEGIN
    SELECT h.status, h.message INTO got, message FROM tviews.pg_tviews_check_health() h
    WHERE h.component = health_is.component;
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION 'FAIL: %: % (%), want %', component, got, message, want;
    END IF;
    RETURN component || ': ' || got;
END $$;
CREATE FUNCTION health_says(component text, needle text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE message text;
BEGIN
    SELECT h.message INTO message FROM tviews.pg_tviews_check_health() h
    WHERE h.component = health_says.component;
    IF position(needle IN message) = 0 THEN
        RAISE EXCEPTION 'FAIL: % does not name %: %', component, needle, message;
    END IF;
    RETURN component || ' names ' || needle;
END $$;

SELECT health_is('tier_identity', 'OK');

CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       status text NOT NULL, total int);
INSERT INTO tb_order (pk_order, status, total) VALUES (1, 'closed', 10), (2, 'open', 20);
SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "regress_tier_ts", "settled": [{"path": "status", "in": ["closed"]}]}}');

-- Clean.
SELECT health_is('tier_identity', 'OK');
SELECT health_is('tier_placement', 'OK');
SELECT health_is('tier_partitions', 'OK');

-- An identity in both tiers.
SET pg_tviews.test_skip_capture = on;
INSERT INTO tv_order__hot (pk_order, id, data, tviews_tier)
    SELECT pk_order, id, data, 'h' FROM tv_order__cold WHERE pk_order = 1;
RESET pg_tviews.test_skip_capture;
SELECT health_is('tier_identity', 'ERROR');
SELECT health_says('tier_identity', 'public.tv_order');
SET pg_tviews.test_skip_capture = on;
DELETE FROM tv_order__hot WHERE pk_order = 1;
RESET pg_tviews.test_skip_capture;
SELECT health_is('tier_identity', 'OK');

-- An index moved off its declared tablespace by a superuser.
SELECT i.indexrelid::regclass::text AS cold_pk FROM pg_index i
WHERE i.indrelid = 'tv_order__cold'::regclass AND i.indisprimary \gset
ALTER INDEX :"cold_pk" SET TABLESPACE regress_tier_ts;
SELECT health_is('tier_placement', 'WARNING');
SELECT health_says('tier_placement', :'cold_pk');
ALTER INDEX :"cold_pk" SET TABLESPACE pg_default;
SELECT health_is('tier_placement', 'OK');

-- A detached partition.
SET pg_tviews.test_allow_tier_ddl = on;
ALTER TABLE tv_order DETACH PARTITION tv_order__cold;
RESET pg_tviews.test_allow_tier_ddl;
SELECT health_is('tier_partitions', 'ERROR');
SELECT health_says('tier_partitions', 'public.tv_order (cold)');
SET pg_tviews.test_allow_tier_ddl = on;
ALTER TABLE tv_order ATTACH PARTITION tv_order__cold FOR VALUES IN ('c');
RESET pg_tviews.test_allow_tier_ddl;
SELECT health_is('tier_partitions', 'OK');

DROP TABLE tv_order;
DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_order;
DROP TABLESPACE regress_tier_ts;
SELECT 'tiers health: PASS';
