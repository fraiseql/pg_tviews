-- The order rule (docs/reference/dialect.toml, order-rule) for window frames
-- and order-sensitive aggregates (#330 W3): a ROWS frame not unbounded at both
-- ends, any_value() and the float statistics depend on the order rows arrive
-- in, which a CLUSTER changes without a write. Refused at create (0A000),
-- naming the function, unless an ORDER BY determines every row. A RANGE frame
-- over ties takes the peers whole and stays accepted.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_order_rule_frames.sql
-- expect-output: order rule frames: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE FUNCTION refused(tview text, definition text, needle text) RETURNS text
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_tviews_create(tview, definition);
    RAISE EXCEPTION 'FAIL: % was created', tview;
EXCEPTION WHEN feature_not_supported THEN
    IF position(needle IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: % refused without naming %: %', tview, needle, SQLERRM;
    END IF;
    RETURN tview || ' refused';
END $$;

CREATE TABLE tb_g (pk_g int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid());
CREATE TABLE tb_i (pk_i int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                   fk_g int REFERENCES tb_g, grp int, v int, f float8);
INSERT INTO tb_g (pk_g) VALUES (1);
INSERT INTO tb_i (pk_i, fk_g, grp, v, f) SELECT i, 1, i % 3, i, i / 7.0 FROM generate_series(1, 20) i;

-- Refused: a running sum over ties, any_value, a float statistic.
SELECT refused('tv_run', $d$
    SELECT g.pk_g AS pk_run, g.id, jsonb_build_object('run', (SELECT jsonb_agg(s ORDER BY s) FROM
        (SELECT sum(i.v) OVER (ORDER BY i.grp ROWS UNBOUNDED PRECEDING) AS s
         FROM tb_i i WHERE i.fk_g = g.pk_g) w)) AS data
    FROM tb_g g $d$, 'sum over a ROWS frame');
SELECT refused('tv_any', $d$
    SELECT g.pk_g AS pk_any, g.id, jsonb_build_object('any',
        (SELECT any_value(i.v) FROM tb_i i WHERE i.fk_g = g.pk_g)) AS data
    FROM tb_g g $d$, 'any_value');
SELECT refused('tv_dev', $d$
    SELECT g.pk_g AS pk_dev, g.id, jsonb_build_object('dev',
        (SELECT stddev(i.f) FROM tb_i i WHERE i.fk_g = g.pk_g)) AS data
    FROM tb_g g $d$, 'stddev of a float');

-- Accepted: the same frame over an ORDER BY that determines every row; a RANGE
-- frame over ties; the default frame; numeric statistics.
SELECT pg_tviews_create('tv_run', $d$
    SELECT g.pk_g AS pk_run, g.id, jsonb_build_object('run', (SELECT jsonb_agg(s ORDER BY s) FROM
        (SELECT sum(i.v) OVER (ORDER BY i.grp, i.pk_i ROWS UNBOUNDED PRECEDING) AS s
         FROM tb_i i WHERE i.fk_g = g.pk_g) w)) AS data
    FROM tb_g g $d$);
SELECT pg_tviews_create('tv_range', $d$
    SELECT g.pk_g AS pk_range, g.id, jsonb_build_object('run', (SELECT jsonb_agg(s ORDER BY s) FROM
        (SELECT sum(i.v) OVER (ORDER BY i.grp RANGE UNBOUNDED PRECEDING) AS s
         FROM tb_i i WHERE i.fk_g = g.pk_g) w)) AS data
    FROM tb_g g $d$);
SELECT pg_tviews_create('tv_whole', $d$
    SELECT g.pk_g AS pk_whole, g.id, jsonb_build_object('run', (SELECT jsonb_agg(s ORDER BY s) FROM
        (SELECT sum(i.v) OVER (PARTITION BY i.grp ROWS BETWEEN UNBOUNDED PRECEDING
                               AND UNBOUNDED FOLLOWING) AS s
         FROM tb_i i WHERE i.fk_g = g.pk_g) w)) AS data
    FROM tb_g g $d$);
SELECT pg_tviews_create('tv_ndev', $d$
    SELECT g.pk_g AS pk_ndev, g.id, jsonb_build_object('dev',
        (SELECT stddev(i.v) FROM tb_i i WHERE i.fk_g = g.pk_g)) AS data
    FROM tb_g g $d$);

CREATE INDEX tb_i_v_desc ON tb_i (v DESC);
CLUSTER tb_i USING tb_i_v_desc;
SELECT assert_fresh('tv_run', 'pk_run', 'a determined ROWS frame after CLUSTER');
SELECT assert_fresh('tv_range', 'pk_range', 'a RANGE frame over ties after CLUSTER');
SELECT assert_fresh('tv_whole', 'pk_whole', 'a whole ROWS frame after CLUSTER');
SELECT assert_fresh('tv_ndev', 'pk_ndev', 'a numeric stddev after CLUSTER');
UPDATE tb_i SET v = v + 1 WHERE pk_i = 3;
SELECT assert_fresh('tv_run', 'pk_run', 'a write');

SELECT 'order rule frames: PASS';
