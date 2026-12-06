-- A TVIEW reading a tiered TVIEW (ADR 0318 "Writes": every content write names
-- the parent, where the reader's triggers are). The reader stays fresh after each
-- engine's write to the tiered TVIEW's source and after a promotion, including
-- one whose re-inserted row links another reader key. Mutant T03, a promotion
-- that deletes from the cold partition by name (past the test builds' oracle),
-- leaves the old reader key stale: the test can fail.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_reader.sql
-- expect-output: tiers reader: PASS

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
CREATE FUNCTION both_fresh(label text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    PERFORM assert_fresh('tv_order', 'pk_order', label || ', tv_order');
    PERFORM assert_fresh('tv_customer', 'pk_customer', label || ', tv_customer');
    RETURN label || ': fresh';
END $$;
-- Whether tv_customer differs from its definition, without raising.
CREATE FUNCTION reader_stale() RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN
    PERFORM assert_fresh('tv_customer', 'pk_customer', 'probe');
    RETURN false;
EXCEPTION WHEN OTHERS THEN
    RETURN true;
END $$;

CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          name text NOT NULL);
CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       fk_customer int NOT NULL REFERENCES tb_customer, status text NOT NULL, total int);
INSERT INTO tb_customer (pk_customer, name) VALUES (1, 'ada'), (2, 'bob');
INSERT INTO tb_order (pk_order, fk_customer, status, total)
    VALUES (1, 1, 'open', 10), (2, 1, 'closed', 20), (3, 2, 'closed', 30);

SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id, o.fk_customer,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');
-- The reader: each customer with the orders of the tiered TVIEW.
SELECT pg_tviews_create('tv_customer', $d$ SELECT c.pk_customer, c.id,
    jsonb_build_object('name', c.name, 'orders',
        COALESCE((SELECT jsonb_agg(o.data ORDER BY o.pk_order) FROM tv_order o
                  WHERE o.fk_customer = c.pk_customer), '[]'::jsonb)) AS data
    FROM tb_customer c $d$);
SELECT expect('placed', (SELECT string_agg(pk_order || ':' || tviews_tier::text, ' ' ORDER BY pk_order)
    FROM tv_order), '1:h 2:c 3:c');
SELECT both_fresh('created');

-- Each engine's write to the tiered TVIEW's source.
UPDATE tb_order SET total = 11 WHERE pk_order = 1;
SELECT both_fresh('direct, hot row');
UPDATE tb_order SET total = 21 WHERE pk_order = 2;
SELECT both_fresh('direct, cold row in place');
SET pg_tviews.direct_patch_enabled = off;
UPDATE tb_order SET total = 31 WHERE pk_order = 3;
SELECT both_fresh('recompute, cold row in place');
INSERT INTO tb_order (pk_order, fk_customer, status, total) VALUES (4, 2, 'open', 40);
SELECT both_fresh('recompute, new row');
RESET pg_tviews.direct_patch_enabled;

-- A promotion, then one that moves the order to another customer: the delete
-- reaches customer 1's row, the insert customer 2's.
UPDATE tb_order SET status = 'open' WHERE pk_order = 2;
SELECT expect('promoted', (SELECT tviews_tier::text FROM tv_order WHERE pk_order = 2), 'h');
SELECT both_fresh('promotion');
UPDATE tb_order SET status = 'closed' WHERE pk_order = 2;
SELECT pg_tviews_move_settled('tv_order');
SELECT expect('cold again', (SELECT tviews_tier::text FROM tv_order WHERE pk_order = 2), 'c');
SELECT both_fresh('after the move');
UPDATE tb_order SET status = 'open', fk_customer = 2 WHERE pk_order = 2;
SELECT both_fresh('promotion to another customer');

-- The same promotion by the recompute, deleting from the cold partition by name:
-- customer 1's row still lists the order. Rolled back.
UPDATE tb_order SET status = 'closed', fk_customer = 1 WHERE pk_order = 2;
SELECT pg_tviews_move_settled('tv_order');
BEGIN;
SET LOCAL pg_tviews.test_mutant = 'T03';
SET LOCAL pg_tviews.direct_patch_enabled = off;
UPDATE tb_order SET status = 'open', fk_customer = 2 WHERE pk_order = 2;
SELECT expect('T03 leaves the reader stale', reader_stale()::text, 'true');
ROLLBACK;
SELECT both_fresh('after the rollback');

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_order, tb_customer;
SELECT 'tiers reader: PASS';
