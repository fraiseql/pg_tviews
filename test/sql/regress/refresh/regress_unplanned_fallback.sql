-- A write whose stored mapping cannot run is refused (#331): the mapping of a
-- table names a relation that is gone, which a current plan never does (every
-- relation it reads is one the backing view depends on). It used to refresh the
-- TVIEW in full, silently but for one LOG line; now each path raises 55000
-- naming the TVIEW and pg_tviews_reregister, which re-derives the plan. The
-- plan is made stale here by editing the catalog. The two remaining sites, a
-- TVIEW its table's triggers serve whose plan does not map the table, cannot
-- be reached even so: the triggers' readers come from the same plans
-- (TableReaders::from_plans), so they are internal errors.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/refresh/regress_unplanned_fallback.sql
-- expect-output: unplanned fallback: PASS

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP TABLE IF EXISTS tb_ev_new, tb_ev_part, tb_ev_plain, tb_item, tb_cat CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_cat (pk_cat int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
INSERT INTO tb_cat (pk_cat, name) VALUES (1, 'a'), (2, 'b');
CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_cat int NOT NULL REFERENCES tb_cat);
INSERT INTO tb_item (pk_item, fk_cat) VALUES (1, 1), (2, 2);
CREATE TABLE tb_ev_plain (pk_ev_plain int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          fk_item int NOT NULL REFERENCES tb_item, v int);
CREATE TABLE tb_ev_part (pk_ev_part int NOT NULL, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_item int NOT NULL REFERENCES tb_item, v int, PRIMARY KEY (pk_ev_part))
    PARTITION BY RANGE (pk_ev_part);
CREATE TABLE tb_ev_part_1 PARTITION OF tb_ev_part FOR VALUES FROM (0) TO (100);
CREATE TABLE tb_ev_new (pk_ev_part int NOT NULL, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        fk_item int NOT NULL, v int);
INSERT INTO tb_ev_new (pk_ev_part, fk_item, v) VALUES (150, 1, 1);

SELECT pg_tviews_create('tv_catplain', $d$
    SELECT c.pk_cat AS pk_catplain, c.id, jsonb_build_object('n', (SELECT count(*) FROM tb_ev_plain e
        JOIN tb_item i ON i.pk_item = e.fk_item WHERE i.fk_cat = c.pk_cat)) AS data FROM tb_cat c $d$);
SELECT pg_tviews_create('tv_catpart', $d$
    SELECT c.pk_cat AS pk_catpart, c.id, jsonb_build_object('n', (SELECT count(*) FROM tb_ev_part e
        JOIN tb_item i ON i.pk_item = e.fk_item WHERE i.fk_cat = c.pk_cat)) AS data FROM tb_cat c $d$);

-- Each mapping of an event table now reads relation 1, which does not exist.
UPDATE tviews.pg_tview_meta SET plan = jsonb_set(plan, '{tables}', (
    SELECT jsonb_agg(CASE WHEN t->>'kind' = 'mapped'
        THEN jsonb_set(t, '{sql}', to_jsonb(replace(t->>'sql', '{r:' || 'tb_item'::regclass::oid || '}', '{r:1}')))
        ELSE t END)
    FROM jsonb_array_elements(plan->'tables') t))
WHERE entity IN ('catplain', 'catpart');
\c

CREATE FUNCTION refused(what text, stmt text) RETURNS text LANGUAGE plpgsql AS $f$
BEGIN
    BEGIN
        EXECUTE stmt;
    EXCEPTION WHEN object_not_in_prerequisite_state THEN
        IF SQLERRM !~ 'pg_tviews_reregister' THEN
            RAISE EXCEPTION 'FAIL: % named no repair: %', what, SQLERRM;
        END IF;
        RETURN what || ': refused';
    END;
    RAISE EXCEPTION 'FAIL: % was accepted (refreshed in full)', what;
END $f$;

-- A plain table, mapped once per statement (delta trigger).
SELECT refused('statement mapping', 'INSERT INTO tb_ev_plain (pk_ev_plain, fk_item, v) VALUES (1, 1, 1)');
-- A partition, mapped row by row.
SELECT refused('row mapping', 'INSERT INTO tb_ev_part (pk_ev_part, fk_item, v) VALUES (1, 1, 1)');
-- A partition attached with its rows.
SELECT refused('attached partition',
    'ALTER TABLE tb_ev_part ATTACH PARTITION tb_ev_new FOR VALUES FROM (100) TO (200)');

-- pg_tviews_reregister re-derives the plan, and writes map again.
SELECT pg_tviews_reregister('catplain');
SELECT pg_tviews_reregister('catpart');
INSERT INTO tb_ev_plain (pk_ev_plain, fk_item, v) VALUES (1, 1, 1);
INSERT INTO tb_ev_part (pk_ev_part, fk_item, v) VALUES (1, 2, 1);
DO $$
BEGIN
    IF (SELECT data->>'n' FROM tv_catplain WHERE pk_catplain = 1) <> '1'
       OR (SELECT data->>'n' FROM tv_catpart WHERE pk_catpart = 2) <> '1' THEN
        RAISE EXCEPTION 'FAIL: rows not refreshed after reregister';
    END IF;
END $$;

DROP TABLE tv_catplain, tv_catpart;
DROP EXTENSION pg_tviews CASCADE;
DROP TABLE tb_ev_new, tb_ev_part, tb_ev_plain, tb_item, tb_cat CASCADE;
SELECT 'unplanned fallback: PASS';
