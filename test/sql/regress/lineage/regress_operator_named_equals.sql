-- An operator named `=` is not equality unless it is the equality of its type's
-- default operator family (#330 W4). Here w4.= means <=: a child joined to its
-- parent by it was mapped as if equal, so a write to a child whose level is below
-- the parent's reached no parent key. It is now an opaque condition: the parent
-- is refreshed whole, and stays fresh. A unique index on a non-default operator
-- class does not determine rows for the order rule either.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_operator_named_equals.sql
-- expect-output: operator named equals: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

DROP SCHEMA IF EXISTS w4 CASCADE;
CREATE SCHEMA w4;
CREATE FUNCTION w4.le(int, int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT $1 <= $2';
CREATE OPERATOR w4.= (LEFTARG = int, RIGHTARG = int, FUNCTION = w4.le);

CREATE TABLE tb_o (pk_o int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), lvl int);
CREATE TABLE tb_n (pk_n int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                   fk_o int, lvl int, t text);
INSERT INTO tb_o (pk_o, lvl) VALUES (1, 5), (2, 7);
INSERT INTO tb_n (pk_n, fk_o, lvl, t) VALUES (1, 1, 3, 'a'), (2, 2, 9, 'b');

-- From the child: the parents whose level is at most its own.
SELECT pg_tviews_create('tv_n', $d$
    SELECT n.pk_n, n.id, jsonb_build_object('t', n.t, 'o', (SELECT jsonb_agg(o.pk_o ORDER BY o.pk_o)
        FROM tb_o o WHERE o.lvl OPERATOR(w4.=) n.lvl)) AS data FROM tb_n n $d$);
-- A subquery through it.
SELECT pg_tviews_create('tv_o', $d$
    SELECT o.pk_o, o.id, jsonb_build_object('n', (SELECT jsonb_agg(n.t ORDER BY n.pk_n)
        FROM tb_n n WHERE n.lvl OPERATOR(w4.=) o.lvl)) AS data FROM tb_o o $d$);

UPDATE tb_n SET t = 'a2' WHERE pk_n = 1;
SELECT assert_fresh('tv_o', 'pk_o', 'a child below its parent''s level');
UPDATE tb_o SET lvl = 10 WHERE pk_o = 1;
SELECT assert_fresh('tv_n', 'pk_n', 'a parent level raised');
SELECT assert_fresh('tv_o', 'pk_o', 'a parent level raised');
INSERT INTO tb_n (pk_n, fk_o, lvl, t) VALUES (3, 1, 6, 'c');
SELECT assert_fresh('tv_n', 'pk_n', 'a child inserted');
SELECT assert_fresh('tv_o', 'pk_o', 'a child inserted');

-- The order rule: a key unique only by a non-default operator class names no
-- row by the default equality.
CREATE FUNCTION w4.abs_cmp(int, int) RETURNS int IMMUTABLE LANGUAGE sql
    AS 'SELECT btint4cmp(abs($1), abs($2))';
CREATE FUNCTION w4.abs_eq(int, int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT abs($1) = abs($2)';
CREATE FUNCTION w4.abs_lt(int, int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT abs($1) < abs($2)';
CREATE FUNCTION w4.abs_le(int, int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT abs($1) <= abs($2)';
CREATE FUNCTION w4.abs_gt(int, int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT abs($1) > abs($2)';
CREATE FUNCTION w4.abs_ge(int, int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT abs($1) >= abs($2)';
CREATE OPERATOR w4.<<< (LEFTARG = int, RIGHTARG = int, FUNCTION = w4.abs_lt);
CREATE OPERATOR w4.<<= (LEFTARG = int, RIGHTARG = int, FUNCTION = w4.abs_le);
CREATE OPERATOR w4.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = w4.abs_eq);
CREATE OPERATOR w4.>>= (LEFTARG = int, RIGHTARG = int, FUNCTION = w4.abs_ge);
CREATE OPERATOR w4.>>> (LEFTARG = int, RIGHTARG = int, FUNCTION = w4.abs_gt);
CREATE OPERATOR CLASS w4.abs_ops FOR TYPE int USING btree AS
    OPERATOR 1 w4.<<<, OPERATOR 2 w4.<<=, OPERATOR 3 w4.===, OPERATOR 4 w4.>>=,
    OPERATOR 5 w4.>>>, FUNCTION 1 w4.abs_cmp(int, int);
CREATE TABLE tb_tag (pk_tag int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                     code int, label text);
CREATE UNIQUE INDEX tb_tag_code_abs ON tb_tag (code w4.abs_ops);
CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), code int);
DO $$
BEGIN
    PERFORM pg_tviews_create('tv_item', $d$
        SELECT i.pk_item, i.id, jsonb_build_object('label', t.label) AS data
        FROM tb_item i JOIN tb_tag t ON t.code = i.code $d$);
    RAISE EXCEPTION 'FAIL: a join on a key unique only by abs_ops was accepted';
EXCEPTION WHEN feature_not_supported THEN
    NULL;
END $$;

SELECT 'operator named equals: PASS';
