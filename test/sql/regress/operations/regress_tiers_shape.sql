-- A tiered TVIEW's table (ADR 0318, Decision 2 "The table"): partitioned by
-- LIST (tviews_tier) into <table>__hot, in `tablespace`, and <table>__cold, in
-- the tiers' cold_tablespace, keyed on (identity, tviews_tier), every index in
-- index_tablespace. Readers read the parent; new rows are hot. Refused: a
-- definition output named tviews_tier, tiers on an UNLOGGED TVIEW, a settled
-- path the definition does not produce, no cold_tablespace. Writes to a tiered
-- TVIEW's sources are refused until its write path exists.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_tiers_shape.sql
-- expect-output: tiers shape: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
SELECT current_setting('server_version_num')::int / 10000 AS server_major \gset
\setenv PGTV_SERVER_MAJOR :server_major
\set dumpdir `mktemp -d`
\setenv PGTV_DUMPDIR :dumpdir
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP TABLE IF EXISTS tb_order CASCADE;
DROP TABLESPACE IF EXISTS regress_tier_hot;
DROP TABLESPACE IF EXISTS regress_tier_cold;
DROP TABLESPACE IF EXISTS regress_tier_idx;
SET allow_in_place_tablespaces = on;
CREATE TABLESPACE regress_tier_hot LOCATION '';
CREATE TABLESPACE regress_tier_cold LOCATION '';
CREATE TABLESPACE regress_tier_idx LOCATION '';
RESET allow_in_place_tablespaces;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       status text NOT NULL, total int);
INSERT INTO tb_order (pk_order, status, total) VALUES (1, 'open', 10), (2, 'closed', 20), (3, 'open', 30);

CREATE FUNCTION expect(what text, got text, want text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    IF got IS DISTINCT FROM want THEN
        RAISE EXCEPTION 'FAIL: %: got %, want %', what, got, want;
    END IF;
    RETURN what || ': ok';
END $$;
CREATE FUNCTION refused(what text, stmt text, state text, pattern text) RETURNS text
LANGUAGE plpgsql AS $$
BEGIN
    BEGIN
        EXECUTE stmt;
    EXCEPTION WHEN OTHERS THEN
        IF SQLSTATE <> state OR SQLERRM !~ pattern THEN
            RAISE EXCEPTION 'FAIL: % failed with % %', what, SQLSTATE, SQLERRM;
        END IF;
        RETURN what || ': refused';
    END;
    RAISE EXCEPTION 'FAIL: % was accepted', what;
END $$;
-- Each relation of a TVIEW's tree: name, kind, tablespace.
CREATE FUNCTION tree(tv regclass) RETURNS text LANGUAGE sql AS $$
    SELECT string_agg(c.relname || ':' || c.relkind::text || ':' || COALESCE(t.spcname, '-'), ' ' ORDER BY c.relname)
    FROM pg_class c LEFT JOIN pg_tablespace t ON t.oid = c.reltablespace
    WHERE c.oid = tv OR c.oid IN (SELECT inhrelid FROM pg_inherits WHERE inhparent = tv)
       OR c.oid IN (SELECT indexrelid FROM pg_index WHERE indrelid = tv
                    OR indrelid IN (SELECT inhrelid FROM pg_inherits WHERE inhparent = tv)) $$;

SELECT pg_tviews_create('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tablespace": "regress_tier_hot", "index_tablespace": "regress_tier_idx",
      "tiers": {"cold_tablespace": "regress_tier_cold",
                "settled": [{"path": "status", "in": ["closed", "cancelled"]}]}}');
SELECT expect('tree', tree('tv_order'),
    'idx_tv_order_id:I:regress_tier_idx tv_order:p:regress_tier_hot tv_order__cold:r:regress_tier_cold '
    || 'tv_order__cold_id_idx:i:regress_tier_idx tv_order__cold_pkey:i:regress_tier_idx '
    || 'tv_order__hot:r:regress_tier_hot tv_order__hot_id_idx:i:regress_tier_idx '
    || 'tv_order__hot_pkey:i:regress_tier_idx tv_order_pkey:I:regress_tier_idx');
SELECT expect('primary key', (SELECT string_agg(a.attname, ',' ORDER BY a.attnum) FROM pg_index i
    JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY (i.indkey)
    WHERE i.indrelid = 'tv_order'::regclass AND i.indisprimary), 'pk_order,tviews_tier');
SELECT expect('rows, all hot', (SELECT string_agg(pk_order || ':' || tableoid::regclass, ' ' ORDER BY pk_order)
    FROM tv_order), '1:tv_order__hot 2:tv_order__hot 3:tv_order__hot');
SELECT expect('registry', (SELECT options->'tiers' FROM tviews.registry WHERE entity = 'order')::text,
    '{"settled": [{"in": ["closed", "cancelled"], "path": "status"}], "cold_tablespace": "regress_tier_cold"}');
SELECT expect('readers read the parent', (SELECT data->>'total' FROM tv_order WHERE pk_order = 3), '30');
-- Every TVIEW-level fact holds of the parent.
SELECT expect('fresh', (SELECT count(*)::text FROM tviews.pg_tviews_verify('order')), '0');

-- In the database's default, which a partitioned relation may not name: the
-- session's default_tablespace does not place it either.
SET default_tablespace = regress_tier_idx;
SELECT pg_tviews_create('tv_plain_tiers', $d$ SELECT o.pk_order AS pk_plain_tiers, o.id,
    jsonb_build_object('status', o.status) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');
RESET default_tablespace;
SELECT expect('default tree', tree('tv_plain_tiers'),
    'idx_tv_plain_tiers_id:I:- tv_plain_tiers:p:- tv_plain_tiers__cold:r:- tv_plain_tiers__cold_id_idx:i:- '
    || 'tv_plain_tiers__cold_pkey:i:- tv_plain_tiers__hot:r:- tv_plain_tiers__hot_id_idx:i:- '
    || 'tv_plain_tiers__hot_pkey:i:- tv_plain_tiers_pkey:I:-');
SELECT expect('default registry', (SELECT options->'tiers'->>'cold_tablespace' IS NULL
    AND options->'tablespace' = 'null' FROM tviews.registry WHERE entity = 'plain_tiers')::text, 'true');
SELECT pg_tviews_drop('plain_tiers');

-- Refusals.
SELECT refused('tviews_tier as an output', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, ''h''::"char" AS tviews_tier, jsonb_build_object() AS data FROM tb_order',
    '{"tiers": {"cold_tablespace": "regress_tier_cold", "settled": [{"path": "s", "in": ["x"]}]}}')$s$,
    '0A000', 'tviews_tier');
SELECT refused('UNLOGGED', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, jsonb_build_object(''status'', status) AS data FROM tb_order',
    '{"logged": false, "tiers": {"cold_tablespace": "regress_tier_cold", "settled": [{"path": "status", "in": ["x"]}]}}')$s$,
    '22023', 'logged');
SELECT refused('unknown settled path', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, jsonb_build_object(''status'', status) AS data FROM tb_order',
    '{"tiers": {"cold_tablespace": "regress_tier_cold", "settled": [{"path": "state", "in": ["x"]}]}}')$s$,
    '22023', '"state"');
SELECT refused('time-dependent', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, jsonb_build_object(''status'', status, ''at'', now()) AS data FROM tb_order',
    '{"tiers": {"cold_tablespace": "regress_tier_cold", "settled": [{"path": "status", "in": ["x"]}]}}')$s$,
    '0A000', 'current time');
SELECT refused('no cold tablespace', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, jsonb_build_object(''status'', status) AS data FROM tb_order',
    '{"tiers": {"settled": [{"path": "status", "in": ["x"]}]}}')$s$,
    '22023', 'cold_tablespace');
SELECT refused('no settled condition', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, jsonb_build_object(''status'', status) AS data FROM tb_order',
    '{"tiers": {"cold_tablespace": "regress_tier_cold", "settled": []}}')$s$,
    '22023', 'settled');
SELECT refused('unknown cold tablespace', $s$SELECT pg_tviews_create('tv_t2',
    'SELECT pk_order AS pk_t2, id, jsonb_build_object(''status'', status) AS data FROM tb_order',
    '{"tiers": {"cold_tablespace": "regress_nope", "settled": [{"path": "status", "in": ["x"]}]}}')$s$,
    '42704', 'regress_nope');

-- Not yet maintained: a write to a source is refused, not left stale. At top
-- level: inside a function the flush waits for the function to return.
\set ON_ERROR_STOP off
UPDATE tb_order SET total = 11 WHERE pk_order = 1;
\set ON_ERROR_STOP on
SELECT expect('a write to a source', :'LAST_ERROR_SQLSTATE' || ' ' || (:'LAST_ERROR_MESSAGE' ~ 'tiered')::text,
    '0A000 true');
SELECT expect('unchanged', (SELECT data->>'total' FROM tv_order WHERE pk_order = 1), '10');

-- A TVIEW may read a tiered TVIEW, through its parent.
SELECT pg_tviews_create('tv_order_total', $d$ SELECT o.pk_order AS pk_order_total, o.id,
    jsonb_build_object('total', o.data->'total') AS data FROM tv_order o $d$);
SELECT expect('reader rows', (SELECT count(*)::text FROM tv_order_total), '3');
SELECT expect('reader triggers on the parent', (SELECT string_agg(DISTINCT tgrelid::regclass::text, ' ')
    FROM pg_trigger WHERE NOT tgisinternal AND tgname LIKE 'trg_tview%' AND tgname <> 'trg_tview_guard'
    AND tgrelid IN ('tv_order'::regclass, 'tv_order__hot'::regclass, 'tv_order__cold'::regclass)), 'tv_order');
SELECT pg_tviews_drop('order_total');

-- The same options again change nothing: the storage a tiered table reports is
-- its partitions'.
SELECT expect('same options', pg_tviews_create_or_replace('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tablespace": "regress_tier_hot", "index_tablespace": "regress_tier_idx",
      "tiers": {"cold_tablespace": "regress_tier_cold",
                "settled": [{"path": "status", "in": ["closed", "cancelled"]}]}}'), 'unchanged');

-- User DDL on the partitions is refused; the TVIEW's are pg_tviews' own.
CREATE TABLE tv_order_extra (pk_order bigint, id uuid, data jsonb, tviews_tier "char" NOT NULL);
SELECT refused('PARTITION OF', $s$CREATE TABLE tv_order_z PARTITION OF tv_order FOR VALUES IN ('z')$s$,
    '0A000', 'pg_tviews'' own');
SELECT refused('ATTACH', $s$ALTER TABLE tv_order ATTACH PARTITION tv_order_extra FOR VALUES IN ('z')$s$,
    '0A000', 'ATTACH PARTITION');
SELECT refused('DETACH', 'ALTER TABLE tv_order DETACH PARTITION tv_order__cold', '0A000', 'DETACH PARTITION');
SELECT refused('DROP', 'DROP TABLE tv_order__cold', '0A000', 'DROP TABLE');
SELECT refused('RENAME', 'ALTER TABLE tv_order__hot RENAME TO tv_elsewhere', '0A000', 'RENAME');
SELECT refused('SET SCHEMA', 'ALTER TABLE tv_order__hot SET SCHEMA tviews', '0A000', 'SET SCHEMA');
DROP TABLE tv_order_extra;

-- The partitions are closed like the table: the guard refuses a direct write,
-- a GRANT naming one is refused, a blanket one's grants and an owner change follow.
SELECT expect('guards', (SELECT string_agg(tgrelid::regclass::text, ' ' ORDER BY tgrelid::regclass::text)
    FROM pg_trigger WHERE tgname = 'trg_tview_guard'), 'tv_order tv_order__cold tv_order__hot');
SELECT refused('a direct write', 'DELETE FROM tv_order__hot', '55000', 'written by pg_tviews only');
CREATE ROLE regress_tier_reader;
CREATE ROLE regress_tier_owner;
SELECT refused('GRANT on a partition', 'GRANT SELECT ON tv_order__hot TO regress_tier_reader', '0A000', 'GRANT');
GRANT SELECT ON ALL TABLES IN SCHEMA public TO regress_tier_reader;
SELECT expect('blanket grant taken back', (SELECT string_agg(c.relname || ':' || has_table_privilege(
    'regress_tier_reader', c.oid, 'SELECT')::text, ' ' ORDER BY c.relname) FROM pg_class c
    WHERE c.relname IN ('tv_order', 'tv_order__hot', 'tv_order__cold')),
    'tv_order:true tv_order__cold:false tv_order__hot:false');
REVOKE SELECT ON ALL TABLES IN SCHEMA public FROM regress_tier_reader;
SELECT expect('health tier_grants', (SELECT status FROM tviews.pg_tviews_check_health() WHERE component = 'tier_grants'), 'OK');
-- A grant made with the hook off (here written into the catalog) is reported.
UPDATE pg_class SET relacl = COALESCE(relacl, acldefault('r', relowner))
    || makeaclitem('regress_tier_reader'::regrole, relowner, 'SELECT', false)
    WHERE oid = 'tv_order__cold'::regclass;
SELECT expect('health reports it', (SELECT status || ' ' || (message ~ 'tv_order__cold: regress_tier_reader')::text
    FROM tviews.pg_tviews_check_health() WHERE component = 'tier_grants'), 'WARNING true');
REVOKE ALL ON tv_order__cold FROM regress_tier_reader;
ALTER TABLE tv_order OWNER TO regress_tier_owner;
SELECT expect('owner follows', (SELECT string_agg(DISTINCT relowner::regrole::text, ' ') FROM pg_class
    WHERE relname IN ('tv_order', 'tv_order__hot', 'tv_order__cold')), 'regress_tier_owner');
ALTER TABLE tv_order OWNER TO CURRENT_USER;
-- Default privileges do not reach a new partition.
ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO regress_tier_reader;
SELECT pg_tviews_create('tv_dp', $d$ SELECT o.pk_order AS pk_dp, o.id,
    jsonb_build_object('status', o.status) AS data FROM tb_order o $d$,
    '{"tiers": {"cold_tablespace": "pg_default", "settled": [{"path": "status", "in": ["closed"]}]}}');
ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM regress_tier_reader;
SELECT expect('default privileges', (SELECT string_agg(c.relname || ':' || has_table_privilege(
    'regress_tier_reader', c.oid, 'SELECT')::text, ' ' ORDER BY c.relname) FROM pg_class c
    WHERE c.relname LIKE 'tv_dp%' AND c.relkind IN ('r', 'p')),
    'tv_dp:true tv_dp__cold:false tv_dp__hot:false');
SELECT pg_tviews_drop('dp');
DROP ROLE regress_tier_reader;
DROP ROLE regress_tier_owner;

-- A rename or a schema move of the TVIEW's table takes its partitions along.
CREATE SCHEMA regress_tier_s;
ALTER TABLE tv_order RENAME TO tv_orders;
SELECT expect('renamed', (SELECT string_agg(inhrelid::regclass::text, ' ' ORDER BY inhrelid::regclass::text)
    FROM pg_inherits WHERE inhparent = 'tv_orders'::regclass), 'tv_orders__cold tv_orders__hot');
ALTER TABLE tv_orders SET SCHEMA regress_tier_s;
SELECT expect('moved', (SELECT string_agg(inhrelid::regclass::text, ' ' ORDER BY inhrelid::regclass::text)
    FROM pg_inherits WHERE inhparent = 'regress_tier_s.tv_orders'::regclass),
    'regress_tier_s.tv_orders__cold regress_tier_s.tv_orders__hot');
ALTER TABLE regress_tier_s.tv_orders SET SCHEMA public;
ALTER TABLE tv_orders RENAME TO tv_order;
SELECT expect('back', tree('tv_order'),
    'idx_tv_order_id:I:regress_tier_idx tv_order:p:regress_tier_hot tv_order__cold:r:regress_tier_cold '
    || 'tv_order__cold_id_idx:i:regress_tier_idx tv_order__cold_pkey:i:regress_tier_idx '
    || 'tv_order__hot:r:regress_tier_hot tv_order__hot_id_idx:i:regress_tier_idx '
    || 'tv_order__hot_pkey:i:regress_tier_idx tv_order_pkey:I:regress_tier_idx');
DROP SCHEMA regress_tier_s;

-- Tiered to plain and back are rewrites, keeping the rows.
SELECT expect('to plain', pg_tviews_create_or_replace('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tablespace": "regress_tier_hot", "index_tablespace": "regress_tier_idx"}'), 'rebuilt');
SELECT expect('plain tree', tree('tv_order'),
    'idx_tv_order_id:i:regress_tier_idx tv_order:r:regress_tier_hot tv_order_pkey:i:regress_tier_idx');
SELECT expect('plain registry', (SELECT options->>'tiers' IS NULL FROM tviews.registry WHERE entity = 'order')::text, 'true');
SELECT expect('plain rows', (SELECT count(*)::text FROM tv_order), '3');
SELECT expect('to tiered', pg_tviews_create_or_replace('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tablespace": "regress_tier_hot", "index_tablespace": "regress_tier_idx",
      "tiers": {"cold_tablespace": "regress_tier_cold", "settled": [{"path": "status", "in": ["closed"]}]}}'),
    'rebuilt');
SELECT expect('tiered again', (SELECT string_agg(pk_order || ':' || tableoid::regclass, ' ' ORDER BY pk_order)
    FROM tv_order), '1:tv_order__hot 2:tv_order__hot 3:tv_order__hot');
SELECT expect('conditions changed', (SELECT options->'tiers'->'settled' FROM tviews.registry WHERE entity = 'order')::text,
    '[{"in": ["closed"], "path": "status"}]');
-- A storage change of a tiered TVIEW is a rewrite: its parameters are its partitions'.
SELECT expect('fillfactor', pg_tviews_create_or_replace('tv_order', $d$ SELECT o.pk_order, o.id,
    jsonb_build_object('status', o.status, 'total', o.total) AS data FROM tb_order o $d$,
    '{"tablespace": "regress_tier_hot", "index_tablespace": "regress_tier_idx", "fillfactor": 80,
      "tiers": {"cold_tablespace": "regress_tier_cold", "settled": [{"path": "status", "in": ["closed"]}]}}'),
    'rebuilt');
SELECT expect('partitions carry it', (SELECT string_agg(c.relname || ':' || array_to_string(c.reloptions, ','), ' '
    ORDER BY c.relname) FROM pg_inherits h JOIN pg_class c ON c.oid = h.inhrelid WHERE h.inhparent = 'tv_order'::regclass),
    'tv_order__cold:fillfactor=80 tv_order__hot:fillfactor=80');
SELECT expect('reported', (SELECT options->>'fillfactor' FROM tviews.registry WHERE entity = 'order'), '80');

-- Dump and restore keep the tree, the placement and the tiers.
\setenv PGTV_SRC :DBNAME
\! test "$(pg_dump --version | sed -E 's/^[^0-9]*([0-9]+).*/\1/')" = "$PGTV_SERVER_MAJOR" && dropdb --if-exists "${PGTV_SRC}_tr" && createdb "${PGTV_SRC}_tr" && pg_dump -Fc -f "$PGTV_DUMPDIR/tr.dump" "$PGTV_SRC" && pg_restore --exit-on-error -d "${PGTV_SRC}_tr" "$PGTV_DUMPDIR/tr.dump"
\if :SHELL_ERROR
  DO $$ BEGIN RAISE EXCEPTION 'FAIL: pg_dump / pg_restore round trip failed'; END $$;
\endif
\set restored :DBNAME '_tr'
\set src :DBNAME
\c :restored
SET client_min_messages TO WARNING;
SELECT expect('restored tree', tree('tv_order'),
    'idx_tv_order_id:I:regress_tier_idx tv_order:p:regress_tier_hot tv_order__cold:r:regress_tier_cold '
    || 'tv_order__cold_id_idx:i:regress_tier_idx tv_order__cold_pkey:i:regress_tier_idx '
    || 'tv_order__hot:r:regress_tier_hot tv_order__hot_id_idx:i:regress_tier_idx '
    || 'tv_order__hot_pkey:i:regress_tier_idx tv_order_pkey:I:regress_tier_idx');
SELECT expect('restored registry', (SELECT options->'tiers' FROM tviews.registry WHERE entity = 'order')::text,
    '{"settled": [{"in": ["closed"], "path": "status"}], "cold_tablespace": "regress_tier_cold"}');
SELECT expect('restored rows', (SELECT string_agg(pk_order || ':' || tableoid::regclass, ' ' ORDER BY pk_order)
    FROM tv_order), '1:tv_order__hot 2:tv_order__hot 3:tv_order__hot');
SELECT expect('restored fresh', (SELECT count(*)::text FROM tviews.pg_tviews_verify('order')), '0');
SELECT refused('restored partition DDL', 'DROP TABLE tv_order__cold', '0A000', 'DROP TABLE');
\c :src
SET client_min_messages TO WARNING;
\! dropdb --if-exists "${PGTV_SRC}_tr"; rm -rf "$PGTV_DUMPDIR"

-- pg_tviews_drop removes the whole tree.
SELECT pg_tviews_drop('order');
SELECT expect('dropped', (SELECT count(*)::text FROM pg_class WHERE relname LIKE 'tv_order%'), '0');

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_order;
DROP TABLESPACE regress_tier_hot;
DROP TABLESPACE regress_tier_cold;
DROP TABLESPACE regress_tier_idx;
SELECT 'tiers shape: PASS';
