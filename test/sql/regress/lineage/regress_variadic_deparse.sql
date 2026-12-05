-- A call written with VARIADIC keeps it when the walker writes the call back as
-- SQL (#330 W2). Here the child is mapped to its parent through a computed key,
-- num_nulls(VARIADIC c.arr): without VARIADIC the array counts as one argument,
-- the write maps to the wrong parent and the right one stays stale.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_variadic_deparse.sql
-- expect-output: variadic deparse: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_p (pk_p int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid());
CREATE TABLE tb_c (pk_c int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), arr int[]);
INSERT INTO tb_p (pk_p) VALUES (0), (1), (2);
INSERT INTO tb_c VALUES (1, gen_random_uuid(), '{1,1}');

SELECT pg_tviews_create('tv_p', $d$
    SELECT p.pk_p, p.id, jsonb_build_object('c',
        (SELECT jsonb_agg(c.pk_c ORDER BY c.pk_c) FROM tb_c c
         WHERE num_nulls(VARIADIC c.arr) = p.pk_p)) AS data
    FROM tb_p p $d$);

UPDATE tb_c SET arr = '{NULL,1}' WHERE pk_c = 1;
SELECT assert_fresh('tv_p', 'pk_p', 'a child moved by its VARIADIC key');
INSERT INTO tb_c VALUES (2, gen_random_uuid(), '{NULL,NULL}');
SELECT assert_fresh('tv_p', 'pk_p', 'a child inserted under its VARIADIC key');
DELETE FROM tb_c WHERE pk_c = 1;
SELECT assert_fresh('tv_p', 'pk_p', 'a child deleted');

SELECT 'variadic deparse: PASS';
