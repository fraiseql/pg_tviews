-- tviews.stats for tiered TVIEWs (ADR 0318 "Observability"): promotions (a
-- write reopening a settled row, by the patch and by the recompute), demotions
-- (rows pg_tviews_move_settled moved), counted only when the transaction
-- commits; rows_hot and rows_cold (the partitions' estimates) and settled_hot
-- (the move's backlog, counted for its owner). A TVIEW that is not tiered shows
-- NULL in all five.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_stats.sql
-- expect-output: tiers stats: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP ROLE IF EXISTS regress_tiers_stats_reader;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION expect(what text, got text, want text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION 'FAIL: %: got %, want %', what, got, want;
    END IF;
    RETURN what || ': ok';
END $$;
-- The five tier columns of entity's row, as one text.
CREATE FUNCTION tiers_of(entity text) RETURNS text LANGUAGE sql AS $$
    SELECT concat_ws(' ', 'p=' || coalesce(promotions::text, '-'), 'd=' || coalesce(demotions::text, '-'),
                     'hot=' || coalesce(rows_hot::text, '-'), 'cold=' || coalesce(rows_cold::text, '-'),
                     'backlog=' || coalesce(settled_hot::text, '-'))
    FROM tviews.stats s WHERE s.entity = tiers_of.entity
$$;

CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       status text NOT NULL, total int);
INSERT INTO tb_order (pk_order, status, total) SELECT g, 'closed', g FROM generate_series(1, 5) g;
SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');
CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
INSERT INTO tb_item (pk_item, name) VALUES (1, 'a');
SELECT pg_tviews_create('tv_item', $d$ SELECT i.pk_item, i.id,
    jsonb_build_object('name', i.name) AS data FROM tb_item i $d$);

SELECT expect('not tiered', tiers_of('item'), 'p=- d=- hot=- cold=- backlog=-');
ANALYZE tv_order;
SELECT expect('created', tiers_of('order'), 'p=0 d=0 hot=0 cold=5 backlog=0');

-- A reopen by the patch, one by the recompute: a promotion each.
UPDATE tb_order SET status = 'open' WHERE pk_order = 1;
SET pg_tviews.direct_patch_enabled = off;
UPDATE tb_order SET status = 'open' WHERE pk_order = 2;
RESET pg_tviews.direct_patch_enabled;
-- A write to a cold row that stays settled promotes nothing.
UPDATE tb_order SET total = 30 WHERE pk_order = 3;
SELECT expect('two promotions', tiers_of('order'), 'p=2 d=0 hot=0 cold=5 backlog=0');

-- A rolled-back promotion and a rolled-back move count nothing.
BEGIN;
UPDATE tb_order SET status = 'open' WHERE pk_order = 4;
ROLLBACK;
UPDATE tb_order SET status = 'closed' WHERE pk_order IN (1, 2);
BEGIN;
SELECT expect('moved, rolled back', pg_tviews_move_settled('tv_order')::text, '2');
ROLLBACK;
ANALYZE tv_order;
SELECT expect('rollbacks count nothing', tiers_of('order'), 'p=2 d=0 hot=2 cold=3 backlog=2');

-- A move counts its rows.
SELECT expect('moved', pg_tviews_move_settled('tv_order')::text, '2');
ANALYZE tv_order;
SELECT expect('two demotions', tiers_of('order'), 'p=2 d=2 hot=0 cold=5 backlog=0');

-- The backlog is its owner's to count.
UPDATE tb_order SET status = 'open' WHERE pk_order = 5;
UPDATE tb_order SET status = 'closed' WHERE pk_order = 5;
CREATE ROLE regress_tiers_stats_reader;
GRANT USAGE ON SCHEMA tviews TO regress_tiers_stats_reader;
SET ROLE regress_tiers_stats_reader;
SELECT expect('backlog withheld', (SELECT settled_hot IS NULL FROM tviews.stats WHERE entity = 'order')::text, 'true');
RESET ROLE;
SELECT expect('backlog counted', (SELECT settled_hot FROM tviews.stats WHERE entity = 'order')::text, '1');

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_order, tb_item;
REVOKE USAGE ON SCHEMA tviews FROM regress_tiers_stats_reader;
DROP ROLE regress_tiers_stats_reader;
SELECT 'tiers stats: PASS';
