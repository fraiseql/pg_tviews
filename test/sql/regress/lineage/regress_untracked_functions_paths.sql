-- A function the definition calls without naming it is tracked as a call is
-- (#330 W6): a STABLE function reading a table is refused unless its reads are
-- declared (function_reads), whether it backs a cast, a domain CHECK, a row
-- comparison, or the ordering operator of an ORDER BY … USING.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_untracked_functions_paths.sql
-- expect-output: untracked functions paths: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE FUNCTION refused(what text, definition text) RETURNS text LANGUAGE plpgsql AS $f$
BEGIN
    BEGIN
        PERFORM pg_tviews_create('tv_t', definition);
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM !~ 'declare them in function_reads' THEN
            RAISE EXCEPTION 'FAIL: % failed with another error: %', what, SQLERRM;
        END IF;
        RETURN what || ': refused';
    END;
    RAISE EXCEPTION 'FAIL: % was accepted', what;
END $f$;

CREATE TABLE tb_lbl (pk_lbl int PRIMARY KEY, label text);
CREATE TABLE tb_t (pk_t int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
INSERT INTO tb_lbl VALUES (1, 'one');
INSERT INTO tb_t (pk_t, v) VALUES (1, 1), (2, 2);

-- Each reads tb_lbl, which no write to tb_t changes.
CREATE FUNCTION lbl_ok(int) RETURNS boolean STABLE LANGUAGE sql
    AS $$ SELECT $1 IS NOT NULL OR EXISTS (SELECT FROM public.tb_lbl) $$;

-- A cast backed by a function.
CREATE TYPE tagged AS (v int);
CREATE FUNCTION tag_of(int) RETURNS tagged STABLE LANGUAGE sql
    AS $$ SELECT ROW($1 + (SELECT count(*)::int FROM public.tb_lbl))::public.tagged $$;
CREATE CAST (int AS tagged) WITH FUNCTION tag_of(int);
SELECT refused('a cast', $d$ SELECT t.pk_t, t.id,
    jsonb_build_object('v', (t.v::public.tagged).v) AS data FROM tb_t t $d$);

-- A domain CHECK.
CREATE DOMAIN checked AS int CHECK (lbl_ok(VALUE));
SELECT refused('a domain CHECK', $d$ SELECT t.pk_t, t.id,
    jsonb_build_object('v', t.v::public.checked) AS data FROM tb_t t $d$);

-- A non-default btree operator class whose operators read tb_lbl.
CREATE SCHEMA w6;
CREATE FUNCTION w6.cmp(int, int) RETURNS int STABLE LANGUAGE sql
    AS $$ SELECT btint4cmp($1, $2) + (SELECT count(*)::int * 0 FROM public.tb_lbl) $$;
CREATE FUNCTION w6.lt(int, int) RETURNS boolean STABLE LANGUAGE sql AS 'SELECT w6.cmp($1, $2) < 0';
CREATE FUNCTION w6.le(int, int) RETURNS boolean STABLE LANGUAGE sql AS 'SELECT w6.cmp($1, $2) <= 0';
CREATE FUNCTION w6.eq(int, int) RETURNS boolean STABLE LANGUAGE sql AS 'SELECT w6.cmp($1, $2) = 0';
CREATE FUNCTION w6.ge(int, int) RETURNS boolean STABLE LANGUAGE sql AS 'SELECT w6.cmp($1, $2) >= 0';
CREATE FUNCTION w6.gt(int, int) RETURNS boolean STABLE LANGUAGE sql AS 'SELECT w6.cmp($1, $2) > 0';
CREATE OPERATOR w6.<<< (LEFTARG = int, RIGHTARG = int, FUNCTION = w6.lt);
CREATE OPERATOR w6.<<= (LEFTARG = int, RIGHTARG = int, FUNCTION = w6.le);
CREATE OPERATOR w6.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = w6.eq);
CREATE OPERATOR w6.>>= (LEFTARG = int, RIGHTARG = int, FUNCTION = w6.ge);
CREATE OPERATOR w6.>>> (LEFTARG = int, RIGHTARG = int, FUNCTION = w6.gt);
CREATE OPERATOR CLASS w6.ops FOR TYPE int USING btree AS
    OPERATOR 1 w6.<<<, OPERATOR 2 w6.<<=, OPERATOR 3 w6.===, OPERATOR 4 w6.>>=,
    OPERATOR 5 w6.>>>, FUNCTION 1 w6.cmp(int, int);

SELECT refused('a row comparison', $d$ SELECT t.pk_t, t.id,
    jsonb_build_object('low', ROW(t.v, 1) OPERATOR(w6.<<<) ROW(2, 2)) AS data FROM tb_t t $d$);
SELECT refused('an aggregate ORDER BY USING', $d$ SELECT t.pk_t, t.id,
    jsonb_build_object('all', (SELECT jsonb_agg(u.v ORDER BY u.v USING OPERATOR(w6.<<<))
        FROM tb_t u)) AS data FROM tb_t t $d$);
SELECT refused('an ORDER BY USING under LIMIT', $d$ SELECT t.pk_t, t.id,
    jsonb_build_object('first', (SELECT u.v FROM tb_t u ORDER BY u.v USING OPERATOR(w6.<<<), u.pk_t
        LIMIT 1)) AS data FROM tb_t t $d$);

SELECT 'untracked functions paths: PASS';
