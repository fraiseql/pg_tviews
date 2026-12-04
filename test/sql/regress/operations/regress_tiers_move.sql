-- pg_tviews_move_settled (ADR 0318 "Demotion"): it moves a tiered TVIEW's
-- settled hot rows to __cold, at most max_rows, and returns how many; it skips a
-- row another transaction holds without waiting (a prepared transaction holds
-- it here); and it is invisible to everything but storage: a TVIEW reading this
-- one does not recompute and stays fresh, nothing is published with
-- publish_changes on, the transaction reports no rows, tviews.stats counts no
-- write. An invalid TVIEW is not moved (D18). NULL moves every tiered TVIEW.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_move.sql
-- expect-output: tiers move: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql
SELECT current_database() AS db \gset
\setenv PGTV_DB :db

CREATE FUNCTION expect(what text, got text, want text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION 'FAIL: %: got %, want %', what, got, want;
    END IF;
    RETURN what || ': ok';
END $$;
CREATE FUNCTION sqlstate_of(sql text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE sql;
    RETURN '';
EXCEPTION WHEN OTHERS THEN
    RETURN SQLSTATE;
END $$;
CREATE FUNCTION placed() RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    RETURN (SELECT string_agg(pk_order || ':' || tviews_tier::text, ' ' ORDER BY pk_order) FROM tv_order);
END $$;
CREATE FUNCTION stat(entity text, counter text) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE n bigint;
BEGIN
    EXECUTE format('SELECT coalesce(sum(%I), 0) FROM tviews.stats WHERE entity = $1', counter)
        INTO n USING entity;
    RETURN n;
END $$;

CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          name text NOT NULL);
CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       fk_customer int NOT NULL REFERENCES tb_customer, status text NOT NULL);
INSERT INTO tb_customer VALUES (1, DEFAULT, 'ada'), (2, DEFAULT, 'bob');
INSERT INTO tb_order (pk_order, fk_customer, status)
    SELECT g, 1 + g % 2, 'open' FROM generate_series(1, 6) g;
SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id, o.fk_customer,
    jsonb_build_object('status', o.status) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');
SELECT pg_tviews_create('tv_customer', $d$ SELECT c.pk_customer, c.id,
    jsonb_build_object('name', c.name, 'orders',
        COALESCE((SELECT jsonb_agg(o.data ORDER BY o.pk_order) FROM tv_order o
                  WHERE o.fk_customer = c.pk_customer), '[]'::jsonb)) AS data
    FROM tb_customer c $d$);
UPDATE tb_order SET status = 'closed' WHERE pk_order <> 3;
SELECT expect('written settled, all hot', placed(), '1:h 2:h 3:h 4:h 5:h 6:h');

-- At most max_rows, in identity order.
SELECT expect('max_rows', pg_tviews_move_settled('tv_order', 2)::text, '2');
SELECT expect('the first two', placed(), '1:c 2:c 3:h 4:h 5:h 6:h');
SELECT expect('max_rows below 1 refused',
    (SELECT sqlstate_of('SELECT pg_tviews_move_settled(''tv_order'', 0)')), '22023');

-- A row another transaction holds is skipped, without waiting.
SET lock_timeout = '2s';
BEGIN;
SELECT pk_order FROM tv_order WHERE pk_order = 4 FOR UPDATE;
PREPARE TRANSACTION 'regress_tiers_hold';
SELECT expect('the held row skipped', pg_tviews_move_settled('tv_order')::text, '2');
SELECT expect('the others moved', placed(), '1:c 2:c 3:h 4:h 5:c 6:c');
COMMIT PREPARED 'regress_tiers_hold';
RESET lock_timeout;

-- Invisible but for storage: the reader recomputes nothing and stays fresh; no
-- report row; nothing counted; nothing published.
SELECT stat('customer', 'view_recomputes') AS reader_before,
       stat('order', 'rows_written') AS written_before \gset
BEGIN;
SELECT expect('moved', pg_tviews_move_settled('tv_order')::text, '1');
SELECT expect('no report row', (pg_tviews_flush_and_report()->'updated')::text, '[]');
COMMIT;
SELECT expect('reader not recomputed', (stat('customer', 'view_recomputes') - :reader_before)::text, '0');
SELECT expect('no write counted', (stat('order', 'rows_written') - :written_before)::text, '0');
SELECT assert_fresh('tv_customer', 'pk_customer', 'reader after the move');
SELECT assert_fresh('tv_order', 'pk_order', 'after the move');
UPDATE tb_order SET status = 'open' WHERE pk_order = 1;
UPDATE tb_order SET status = 'closed' WHERE pk_order = 1;
\set notes `psql -X -q -d "$PGTV_DB" -c "LISTEN tviews_changes" -c "SET pg_tviews.publish_changes = rows" -c "SELECT tviews.pg_tviews_move_settled('tv_order')" -c "SELECT 1" 2>&1 | grep -c 'Asynchronous notification'`
SELECT expect('nothing published', :'notes', '0');
SELECT expect('moved by the listener', placed(), '1:c 2:c 3:h 4:c 5:c 6:c');

-- NULL: every tiered TVIEW; one not tiered is refused by name.
UPDATE tb_order SET status = 'open' WHERE pk_order = 2;
UPDATE tb_order SET status = 'closed' WHERE pk_order = 2;
SELECT expect('every tiered TVIEW', pg_tviews_move_settled()::text, '1');
SELECT expect('not tiered', (SELECT sqlstate_of('SELECT pg_tviews_move_settled(''tv_customer'')')), '22023');

-- An invalid TVIEW is not moved (D18).
UPDATE tb_order SET status = 'open' WHERE pk_order = 3;
UPDATE tb_order SET status = 'closed' WHERE pk_order = 3;
SELECT t.tgname AS capture FROM pg_trigger t WHERE t.tgrelid = 'tb_order'::regclass
    AND t.tgname LIKE 'trg_tview_row%' LIMIT 1 \gset
ALTER TABLE tb_order DISABLE TRIGGER :"capture";
ALTER TABLE tb_order ENABLE TRIGGER :"capture";
SELECT expect('invalid: not moved', pg_tviews_move_settled('tv_order')::text, '0');
SELECT pg_tviews_refresh('tv_order');
SELECT expect('repaired, moved', pg_tviews_move_settled('tv_order')::text, '0');
SELECT expect('the rebuild placed it', placed(), '1:c 2:c 3:c 4:c 5:c 6:c');
SELECT assert_fresh('tv_customer', 'pk_customer', 'reader at the end');

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_order, tb_customer;
SELECT 'tiers move: PASS';
