-- A database without the extension, in a cluster preloading pg_tviews: its
-- statements run as without the library. Replica-mode writes, COPY FROM,
-- TRUNCATE, trigger DDL and subscriptions' DDL meet none of pg_tviews' checks,
-- which read its catalog.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/operations/regress_other_database.sql
-- expect-output: other database: untouched

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
SELECT current_database() AS home \gset
DROP DATABASE IF EXISTS regress_other_noext;
CREATE DATABASE regress_other_noext;
\c regress_other_noext
SET client_min_messages TO WARNING;
CREATE TABLE t (a int PRIMARY KEY);
CREATE FUNCTION noop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
CREATE TRIGGER app AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION noop();
INSERT INTO t VALUES (1);
SET session_replication_role = replica;
UPDATE t SET a = 2;
INSERT INTO t VALUES (3);
WITH d AS (DELETE FROM t WHERE a = 3 RETURNING 1) SELECT count(*) FROM d;
COPY t FROM PROGRAM 'echo 4';
TRUNCATE t;
RESET session_replication_role;
ALTER TABLE t DISABLE TRIGGER ALL;
ALTER TABLE t ENABLE ALWAYS TRIGGER app;
ALTER TABLE t ENABLE TRIGGER ALL;
DROP TRIGGER app ON t;
SELECT count(*) = 0 AS emptied FROM t;
\c :home
DROP DATABASE regress_other_noext;
SELECT 'other database: untouched';
