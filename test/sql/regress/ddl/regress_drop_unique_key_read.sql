-- A TVIEW joining by a column a unique index keys names one row per key; the
-- plan records that its keys never repeat. Dropping the index (DROP INDEX, or
-- ALTER TABLE … DROP CONSTRAINT) re-derives the TVIEW in the statement
-- (#331.2): the statement is refused, or the plan stops
-- relying on the key and a duplicate written later fails loudly (21000). Never
-- a duplicate stored silently. DROP INDEX CONCURRENTLY of such an index commits
-- on its own and is refused outright.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/ddl/regress_drop_unique_key_read.sql
-- expect-output: dropped unique key: never silent

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

-- Each case runs the DDL, then writes a duplicate, as statements of one
-- transaction rolled back after: the DDL is refused, or the write fails with
-- 21000 (a write's refresh runs at its statement's end: inside a function it
-- would be deferred past the function's exception block).
CREATE FUNCTION never_silent(label text, ddl_state text, write_state text) RETURNS text
LANGUAGE plpgsql AS $$
BEGIN
    IF ddl_state IN ('0A000', '42P17') THEN
        RETURN label || ': the DDL was refused';
    ELSIF ddl_state = '00000' AND write_state = '21000' THEN
        RETURN label || ': the duplicate''s write failed';
    END IF;
    RAISE EXCEPTION 'FAIL: % (DDL %, write %): never refused, a duplicate stored silently',
        label, ddl_state, write_state;
END $$;

CREATE TABLE tb_u (pk_u int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), email text, name text);
CREATE UNIQUE INDEX tb_u_email ON tb_u (email);
CREATE TABLE tb_p (pk_p int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), email text);
INSERT INTO tb_u (pk_u, email, name) VALUES (1, 'a@x', 'A');
INSERT INTO tb_p (pk_p, email) VALUES (1, 'a@x');
SELECT pg_tviews_create('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('name', u.name) AS data
    FROM tb_p p JOIN tb_u u ON u.email = p.email $d$);

-- CONCURRENTLY: refused outright.
\set ON_ERROR_STOP off
DROP INDEX CONCURRENTLY tb_u_email;
\set ON_ERROR_STOP on
SELECT :'LAST_ERROR_SQLSTATE' = '0A000' AS concurrent_refused,
       to_regclass('tb_u_email') IS NOT NULL AS index_kept;

\set ON_ERROR_STOP off
BEGIN;
\set LAST_ERROR_SQLSTATE 00000
DROP INDEX tb_u_email;
\set ddl_state :LAST_ERROR_SQLSTATE
INSERT INTO tb_u (pk_u, email, name) VALUES (2, 'a@x', 'B');
\set write_state :LAST_ERROR_SQLSTATE
ROLLBACK;
\set ON_ERROR_STOP on
SELECT never_silent('DROP INDEX', :'ddl_state', :'write_state');
SELECT assert_fresh('tv_p', 'pk_p', 'DROP INDEX');

ALTER TABLE tb_u ADD CONSTRAINT tb_u_email_key UNIQUE (email);
DROP INDEX tb_u_email;
SELECT pg_tviews_reregister('tv_p');
SELECT plan->>'keys_may_repeat' = 'false' AS keyed_again FROM tviews.pg_tview_meta WHERE entity = 'p';
\set ON_ERROR_STOP off
BEGIN;
\set LAST_ERROR_SQLSTATE 00000
ALTER TABLE tb_u DROP CONSTRAINT tb_u_email_key;
\set ddl_state :LAST_ERROR_SQLSTATE
INSERT INTO tb_u (pk_u, email, name) VALUES (2, 'a@x', 'B');
\set write_state :LAST_ERROR_SQLSTATE
ROLLBACK;
\set ON_ERROR_STOP on
SELECT never_silent('DROP CONSTRAINT', :'ddl_state', :'write_state');
SELECT assert_fresh('tv_p', 'pk_p', 'DROP CONSTRAINT');

-- (ALTER CONSTRAINT … DEFERRABLE of a unique key: PostgreSQL refuses it,
-- 42809; only a foreign key may be altered so.)
DO $$ BEGIN
    ALTER TABLE tb_u ALTER CONSTRAINT tb_u_email_key DEFERRABLE;
    RAISE EXCEPTION 'FAIL: a unique key was made deferrable: the plan relies on it';
EXCEPTION WHEN wrong_object_type THEN NULL;
END $$;

-- A concurrent drop of an index nothing relies on runs: the check before it
-- reads only, and DROP INDEX CONCURRENTLY must be its transaction's first action.
CREATE INDEX tb_p_email ON tb_p (email);
DROP INDEX CONCURRENTLY tb_p_email;
CREATE TABLE tb_other (a int);
CREATE UNIQUE INDEX tb_other_a ON tb_other (a);
DROP INDEX CONCURRENTLY tb_other_a;

SELECT 'dropped unique key: never silent';
