-- The write path of a tiered TVIEW (ADR 0318 "Writes"), per engine: a write to
-- an active row leaves it hot; to a settled cold row, cold, written in place; a
-- reopen moves the row to hot in the write's transaction (a promotion); a new
-- row lands hot, settled or not. A fill (create, refill, rebuild) places each row
-- by its document. After each: stored = view, one row per identity, and the
-- health component tier_identity OK.
-- Engines: the direct patch, the recompute (direct patches off), the fan-out
-- patch of a parent's column, and the write's full refresh (policy full_refresh).
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_write.sql
-- expect-output: tiers write: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE FUNCTION expect(what text, got text, want text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION 'FAIL: %: got %, want %', what, got, want;
    END IF;
    RETURN what || ': ok';
END $$;
-- Each row's identity and tier, and the check every case ends with.
CREATE FUNCTION placed(tv regclass, key text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE got text;
BEGIN
    EXECUTE format('SELECT string_agg(%I || '':'' || tviews_tier::text, '' '' ORDER BY %I) FROM %s', key, key, tv)
        INTO got;
    RETURN got;
END $$;
CREATE FUNCTION checked(tv regclass, key text, label text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE rows bigint; identities bigint; health text;
BEGIN
    SELECT status || ': ' || message INTO health FROM tviews.pg_tviews_check_health()
    WHERE component = 'tier_identity';
    IF health NOT LIKE 'OK:%' THEN
        RAISE EXCEPTION 'FAIL: %: tier_identity %', label, health;
    END IF;
    PERFORM assert_fresh(tv, key, label);
    EXECUTE format('SELECT count(*), count(DISTINCT %I) FROM %s', key, tv) INTO rows, identities;
    IF rows <> identities THEN
        RAISE EXCEPTION 'FAIL: %: % rows for % identities', label, rows, identities;
    END IF;
    RETURN label || ': fresh';
END $$;

CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          name text NOT NULL, state text NOT NULL DEFAULT 'live');
CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       fk_customer int NOT NULL REFERENCES tb_customer, status text NOT NULL, total int);
INSERT INTO tb_customer (pk_customer, name) VALUES (1, 'ada'), (2, 'bob');
INSERT INTO tb_order (pk_order, fk_customer, status, total)
    VALUES (1, 1, 'open', 10), (2, 1, 'closed', 20), (3, 2, 'closed', 30), (4, 2, 'open', 40);

SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id, o.fk_customer,
    jsonb_build_object('status', o.status, 'total', o.total,
                       'customer', jsonb_build_object('name', c.name)) AS data
    FROM tb_order o JOIN tb_customer c ON c.pk_customer = o.fk_customer $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');
SELECT expect('filled by document', placed('tv_order', 'pk_order'), '1:h 2:c 3:c 4:h');

-- The move: settled hot rows go cold, and only those.
UPDATE tb_order SET status = 'closed' WHERE pk_order = 4;
SELECT expect('a settled row written stays hot', placed('tv_order', 'pk_order'), '1:h 2:c 3:c 4:h');
SELECT expect('moved', pg_tviews_move_settled('tv_order')::text, '1');
SELECT expect('after the move', placed('tv_order', 'pk_order'), '1:h 2:c 3:c 4:c');
SELECT expect('nothing left to move', pg_tviews_move_settled()::text, '0');
SELECT checked('tv_order', 'pk_order', 'move');
UPDATE tb_order SET status = 'open' WHERE pk_order = 4;

-- Direct patch (the TVIEW's own columns).
SELECT (pg_tviews_show_queue()->>'direct_patches_applied')::bigint AS direct_before \gset
UPDATE tb_order SET total = 11 WHERE pk_order = 1;
SELECT expect('direct: active stays hot', placed('tv_order', 'pk_order'), '1:h 2:c 3:c 4:h');
UPDATE tb_order SET total = 21 WHERE pk_order = 2;
SELECT expect('direct: settled cold stays cold', placed('tv_order', 'pk_order'), '1:h 2:c 3:c 4:h');
BEGIN;
UPDATE tb_order SET status = 'open' WHERE pk_order = 3;
SELECT expect('direct: reopened, hot in the same transaction', placed('tv_order', 'pk_order'), '1:h 2:c 3:h 4:h');
COMMIT;
INSERT INTO tb_order (pk_order, fk_customer, status, total) VALUES (5, 1, 'closed', 50);
SELECT expect('direct: a new row lands hot', placed('tv_order', 'pk_order'), '1:h 2:c 3:h 4:h 5:h');
SELECT expect('direct patches ran', ((pg_tviews_show_queue()->>'direct_patches_applied')::bigint
    > :direct_before)::text, 'true');
SELECT checked('tv_order', 'pk_order', 'direct');
SELECT expect('moved again', pg_tviews_move_settled('tv_order')::text, '1');

-- Recompute.
SET pg_tviews.direct_patch_enabled = off;
UPDATE tb_order SET total = 12 WHERE pk_order = 1;
SELECT expect('recompute: active stays hot', placed('tv_order', 'pk_order'), '1:h 2:c 3:h 4:h 5:c');
UPDATE tb_order SET total = 22 WHERE pk_order = 2;
SELECT expect('recompute: settled cold stays cold', placed('tv_order', 'pk_order'), '1:h 2:c 3:h 4:h 5:c');
BEGIN;
UPDATE tb_order SET status = 'open' WHERE pk_order = 5;
SELECT expect('recompute: reopened, hot in the same transaction', placed('tv_order', 'pk_order'),
    '1:h 2:c 3:h 4:h 5:h');
COMMIT;
INSERT INTO tb_order (pk_order, fk_customer, status, total) VALUES (6, 2, 'closed', 60);
SELECT expect('recompute: a new row lands hot', placed('tv_order', 'pk_order'), '1:h 2:c 3:h 4:h 5:h 6:h');
-- Several keys in one statement: some promoted, some in place, some hot.
SELECT pg_tviews_move_settled('tv_order');
UPDATE tb_order SET total = total + 1;
UPDATE tb_order SET status = 'open' WHERE pk_order IN (2, 6);
SELECT expect('recompute: many keys', placed('tv_order', 'pk_order'), '1:h 2:h 3:h 4:h 5:h 6:h');
RESET pg_tviews.direct_patch_enabled;
SELECT checked('tv_order', 'pk_order', 'recompute');
-- A deleted cold row leaves.
UPDATE tb_order SET status = 'closed' WHERE pk_order = 6;
SELECT pg_tviews_move_settled('tv_order');
DELETE FROM tb_order WHERE pk_order = 6;
SELECT expect('a cold row deleted', placed('tv_order', 'pk_order'), '1:h 2:h 3:h 4:h 5:h');
SELECT checked('tv_order', 'pk_order', 'delete');

-- Fan-out: a parent's column written into every child, in place; a child the
-- write unsettles is promoted.
CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_customer int NOT NULL REFERENCES tb_customer, label text);
INSERT INTO tb_item (pk_item, fk_customer, label) VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c');
SELECT pg_tviews_create('tv_item', $d$ SELECT i.pk_item, i.id, i.fk_customer,
    jsonb_build_object('label', i.label, 'customer', jsonb_build_object('name', c.name, 'state', c.state)) AS data
    FROM tb_item i JOIN tb_customer c ON c.pk_customer = i.fk_customer $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "customer.state", "in": ["archived"]}]}}');
UPDATE tb_customer SET state = 'archived' WHERE pk_customer = 1;
SELECT pg_tviews_move_settled('tv_item');
SELECT expect('fan-out: settled', placed('tv_item', 'pk_item'), '1:c 2:c 3:h');
SELECT (pg_tviews_show_queue()->>'direct_patches_applied')::bigint AS fanout_before \gset
UPDATE tb_customer SET name = 'ada lovelace' WHERE pk_customer = 1;
SELECT expect('fan-out: settled cold stays cold', placed('tv_item', 'pk_item'), '1:c 2:c 3:h');
UPDATE tb_customer SET state = 'live' WHERE pk_customer = 1;
SELECT expect('fan-out: reopened', placed('tv_item', 'pk_item'), '1:h 2:h 3:h');
SELECT expect('fan-out patches ran', ((pg_tviews_show_queue()->>'direct_patches_applied')::bigint
    > :fanout_before)::text, 'true');
SELECT checked('tv_item', 'pk_item', 'fan-out');
SELECT checked('tv_order', 'pk_order', 'fan-out, tv_order');

-- The write's full refresh: a table no cascade reaches, under full_refresh,
-- whose value decides whether a row is settled.
CREATE TABLE tb_rate (code text PRIMARY KEY, grade text NOT NULL);
INSERT INTO tb_rate VALUES ('x', 'new');
SELECT pg_tviews_create('tv_rated', $d$ SELECT o.pk_order AS pk_rated, o.id,
    jsonb_build_object('total', o.total, 'grade', (SELECT r.grade FROM tb_rate r WHERE r.code = 'x')) AS data
    FROM tb_order o $d$,
    '{"uncascaded_policy": "full_refresh",
      "tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "grade", "in": ["old"]}]}}');
UPDATE tb_rate SET grade = 'old';
SELECT expect('full: settled rows written stay hot', placed('tv_rated', 'pk_rated'), '1:h 2:h 3:h 4:h 5:h');
SELECT expect('full: moved', pg_tviews_move_settled('tv_rated')::text, '5');
UPDATE tb_order SET total = total + 1 WHERE pk_order = 3;
SELECT expect('full: settled cold stays cold', placed('tv_rated', 'pk_rated'), '1:c 2:c 3:c 4:c 5:c');
SELECT checked('tv_rated', 'pk_rated', 'full, settled');
UPDATE tb_rate SET grade = 'new';
SELECT expect('full: reopened', placed('tv_rated', 'pk_rated'), '1:h 2:h 3:h 4:h 5:h');
SELECT checked('tv_rated', 'pk_rated', 'full, reopened');

-- The refill of a TVIEW its owner emptied lands every row hot, as a write does;
-- the move demotes the settled ones.
-- (Each backend checks a TVIEW once: a new connection.)
UPDATE tb_order SET status = 'closed' WHERE pk_order = 2;
TRUNCATE tv_order;
\c
SET client_min_messages TO WARNING;
\set VERBOSITY terse
UPDATE tb_order SET total = total + 1 WHERE pk_order = 1;
SELECT expect('refilled', placed('tv_order', 'pk_order'), '1:h 2:h 3:h 4:h 5:h');
SELECT checked('tv_order', 'pk_order', 'refill');
SELECT expect('refilled, moved', pg_tviews_move_settled('tv_order')::text, '1');
UPDATE tb_order SET status = 'open' WHERE pk_order = 2;
SELECT expect('refilled, reopened', placed('tv_order', 'pk_order'), '1:h 2:h 3:h 4:h 5:h');

-- A rebuild places every row by its document.
UPDATE tb_order SET status = 'closed' WHERE pk_order = 2;
SELECT expect('written settled, still hot', placed('tv_order', 'pk_order'), '1:h 2:h 3:h 4:h 5:h');
SELECT pg_tviews_refresh('tv_order');
SELECT expect('rebuilt', placed('tv_order', 'pk_order'), '1:h 2:c 3:h 4:h 5:h');
SELECT checked('tv_order', 'pk_order', 'rebuild');

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_item, tb_order, tb_customer, tb_rate;
SELECT 'tiers write: PASS';
