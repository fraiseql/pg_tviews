-- pg_tviews_check_health()'s `freshness` component compares each TVIEW's stored
-- rows with what its definition yields: every row of a small TVIEW (under 1,000
-- rows), a sample of keys of a large one, both sides in one statement. A
-- difference is an ERROR naming the TVIEW and up to five keys. A time-dependent
-- TVIEW (its rows change at each boundary) is not compared, and said so.
-- Staleness is made with the test build's pg_tviews.test_skip_capture: the
-- writes it covers are not captured.
--
--   PGTZ=UTC psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_health_freshness.sql
-- expect-output: health freshness: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'health freshness FAIL: %', what; END IF; END $$;
CREATE FUNCTION freshness() RETURNS TABLE (status text, message text) LANGUAGE plpgsql AS $$
BEGIN
    RETURN QUERY SELECT h.status, h.message FROM tviews.pg_tviews_check_health() h
                 WHERE h.component = 'freshness';
    IF NOT FOUND THEN RAISE EXCEPTION 'health freshness FAIL: no freshness component'; END IF;
END $$;

CREATE TABLE tb_small (pk_small int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_small (pk_small, v) SELECT i, i FROM generate_series(1, 10) i;
CREATE TABLE tb_large (pk_large int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_large (pk_large, v) SELECT i, i FROM generate_series(1, 5000) i;
ANALYZE tb_large;
CREATE TABLE tb_clock (pk_clock int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       ends date);
INSERT INTO tb_clock (pk_clock, ends) VALUES (1, current_date + 1);
SELECT pg_tviews_create('tv_small', $d$
    SELECT s.pk_small, s.id, jsonb_build_object('v', s.v) AS data FROM tb_small s $d$);
SELECT pg_tviews_create('tv_large', $d$
    SELECT l.pk_large, l.id, jsonb_build_object('v', l.v) AS data FROM tb_large l $d$);
SELECT pg_tviews_create('tv_clock', $d$
    SELECT c.pk_clock, c.id, jsonb_build_object('open', c.ends >= CURRENT_DATE) AS data
    FROM tb_clock c $d$, '{"time_refresh": "external"}');
ANALYZE tv_large;

SELECT must(status = 'OK' AND message LIKE '%all 10 rows of 1 TVIEW compared%'
            AND message LIKE '%of 1 TVIEW sampled%'
            AND message LIKE '%not compared: public.tv_clock (time-dependent%',
            'fresh: ' || status || ' ' || message) FROM freshness();

-- One stale row of the small TVIEW.
SET pg_tviews.test_skip_capture = on;
UPDATE tb_small SET v = 100 WHERE pk_small = 7;
RESET pg_tviews.test_skip_capture;
SELECT must(status = 'ERROR' AND message LIKE 'stored rows differ from their definition: public.tv_small (keys 7)%',
            'one stale row: ' || status || ' ' || message) FROM freshness();
SELECT pg_tviews_refresh('tv_small');

-- Every row of the large TVIEW stale: any sample finds it.
SET pg_tviews.test_skip_capture = on;
UPDATE tb_large SET v = v + 1;
RESET pg_tviews.test_skip_capture;
SELECT must(status = 'ERROR' AND message LIKE '%public.tv_large (keys %and % more)%'
            AND message NOT LIKE '%tv_small%',
            'a stale large TVIEW: ' || status || ' ' || message) FROM freshness();
SELECT pg_tviews_refresh('tv_large');

-- Emptied: the root sample finds the rows the TVIEW should hold.
SET pg_tviews.test_skip_capture = on;
DELETE FROM tv_large;
RESET pg_tviews.test_skip_capture;
SELECT must(status = 'ERROR' AND message LIKE '%public.tv_large (keys %',
            'an emptied large TVIEW: ' || status || ' ' || message) FROM freshness();
SELECT pg_tviews_refresh('tv_large');

-- The time-dependent TVIEW is stale after its boundary, and not flagged.
SET pg_tviews.test_skip_capture = on;
UPDATE tb_clock SET ends = current_date - 1;
RESET pg_tviews.test_skip_capture;
SELECT must(status = 'OK', 'a time-dependent TVIEW flagged: ' || message) FROM freshness();

-- Work queued by the caller's own transaction is flushed first, never stale.
BEGIN;
UPDATE tb_small SET v = 200 WHERE pk_small = 3;
SELECT must(status = 'OK', 'own queued work reported stale: ' || message) FROM freshness();
ROLLBACK;

SELECT 'health freshness: PASS';
