-- A write that refreshes a TVIEW in full locks every table it joins as a whole.
-- A role without the owner's privileges must be able to write each of them, or
-- its write is refused with 42501 before any lock, the relation named. Every
-- route converges on the flush's full refresh: a table under the full_refresh
-- policy and a TRUNCATE are both checked there. The health check's
-- full_refresh_routes names the relations.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/privileges/regress_full_refresh_privileges.sql
-- expect-output: full refresh privileges: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'full refresh privileges FAIL: %', what; END IF; END $$;

DROP ROLE IF EXISTS regress_frp_writer;
CREATE ROLE regress_frp_writer;
CREATE TABLE tb_flag (pk_flag int PRIMARY KEY, on_off boolean NOT NULL);
CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_user int NOT NULL REFERENCES tb_user, name text);
INSERT INTO tb_flag VALUES (1, true);
INSERT INTO tb_user (pk_user, name) VALUES (1, 'u');
INSERT INTO tb_item (pk_item, fk_user, name) VALUES (1, 1, 'a');
SELECT tviews.pg_tviews_create_or_replace('tv_item', $$
    SELECT i.pk_item, i.id, i.fk_user, jsonb_build_object('name', i.name, 'user', u.name,
           'flags', (SELECT count(*) FROM tb_flag WHERE on_off)) AS data
    FROM tb_item i JOIN tb_user u ON u.pk_user = i.fk_user $$,
    '{"uncascaded_policy": "full_refresh"}');
GRANT INSERT, TRUNCATE ON tb_flag TO regress_frp_writer;
GRANT SELECT ON tb_flag TO regress_frp_writer;

-- The health check names what a full refresh of tv_item locks whole.
SELECT (SELECT severity || ' ' || message FROM tviews.pg_tviews_check_health()
        WHERE component = 'full_refresh_routes') AS health \gset
SELECT must(:'health' LIKE 'info tv_item locks public.tb_user: %', 'full_refresh_routes: ' || :'health');

-- The refresh runs at the end of the statement: its error is read from psql.
\set ON_ERROR_STOP off
SET ROLE regress_frp_writer;
INSERT INTO tb_flag VALUES (2, true);
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
SELECT must(:'state' = '42501' AND :'message' LIKE '%locks public.tb_user as a whole%may not write public.tb_user%',
            'a full_refresh write: ' || :'state' || ' ' || :'message');
\set LAST_ERROR_SQLSTATE 00000
TRUNCATE tb_flag;
SELECT :'LAST_ERROR_SQLSTATE' AS state, :'LAST_ERROR_MESSAGE' AS message \gset
SELECT must(:'state' = '42501' AND :'message' LIKE '%locks public.tb_user as a whole%',
            'a TRUNCATE: ' || :'state' || ' ' || :'message');
\set ON_ERROR_STOP on
RESET ROLE;
SELECT must((SELECT count(*) FROM tb_flag) = 1, 'a refused write stayed');

-- Granted the joined tables, the same writer refreshes in full.
GRANT UPDATE ON tb_user TO regress_frp_writer;
SET ROLE regress_frp_writer;
INSERT INTO tb_flag VALUES (2, true);
RESET ROLE;
SELECT must((SELECT data->>'flags' FROM tv_item WHERE pk_item = 1) = '2', 'the full refresh ran');

-- The owner's own writes are unchanged.
TRUNCATE tb_flag;
SELECT must((SELECT data->>'flags' FROM tv_item WHERE pk_item = 1) = '0', 'the owner''s refresh ran');

-- Without a full-refresh route, the component says so.
SELECT tviews.pg_tviews_drop('tv_item');
SELECT (SELECT severity || ' ' || message FROM tviews.pg_tviews_check_health()
        WHERE component = 'full_refresh_routes') AS health \gset
SELECT must(:'health' = 'info No write refreshes a TVIEW in full', 'no route: ' || :'health');

DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_item, tb_user, tb_flag;
DROP ROLE regress_frp_writer;
\echo 'full refresh privileges: PASS'
