-- Regression test: a binary cast that changes the JSON of a column is no copy.
--
-- `n::oid` and `n::regclass` keep the integer's bytes (a RelabelType), and the walk
-- saw through them to the column: a patch wrote the number 5 where to_jsonb() of an
-- oid gives the string "5", and of a regclass a name. A binary cast between types of
-- one JSON form (varchar to text, a domain to its base type) is still a copy.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/direct_patch/regress_cast_not_a_copy.sql

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE DOMAIN label AS text;
CREATE TABLE tb_item (
    pk_item int PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    num     int,
    r       int,
    v       varchar(20),
    l       label
);
CREATE TABLE tb_line (
    pk_line int PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_item int NOT NULL
);
INSERT INTO tb_item SELECT g, gen_random_uuid(), g, g, 'v' || g, 'l' || g FROM generate_series(1, 4) g;
INSERT INTO tb_line SELECT g, gen_random_uuid(), 1 + g % 4 FROM generate_series(1, 8) g;

SELECT pg_tviews_create('tv_item', $$
    SELECT i.pk_item, i.id,
           jsonb_build_object('o', i.num::oid, 'r', i.r::regclass, 'v', i.v::text, 'l', i.l::text) AS data
    FROM tb_item i $$);
SELECT pg_tviews_create('tv_line', $$
    SELECT l.pk_line, l.id, l.fk_item,
           jsonb_build_object('item', jsonb_build_object(
               'o', i.num::oid, 'r', i.r::regclass, 'v', i.v::text, 'l', i.l::text)) AS data
    FROM tb_line l JOIN tb_item i ON i.pk_item = l.fk_item $$);

-- A column copied as it is under one key and cast under another: not patched at all.
SELECT pg_tviews_create('tv_mix', $$
    SELECT i.pk_item AS pk_mix, i.id, jsonb_build_object('n', i.num, 'o', i.num::oid) AS data
    FROM tb_item i $$);
SELECT pg_tviews_create('tv_mixline', $$
    SELECT l.pk_line AS pk_mixline, l.id, l.fk_item,
           jsonb_build_object('item', jsonb_build_object('n', i.num, 'o', i.num::oid)) AS data
    FROM tb_line l JOIN tb_item i ON i.pk_item = l.fk_item $$);

CREATE FUNCTION fresh(step text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM assert_fresh('tv_item', 'pk_item', step);
    PERFORM assert_fresh('tv_line', 'pk_line', step);
    PERFORM assert_fresh('tv_mix', 'pk_mix', step);
    PERFORM assert_fresh('tv_mixline', 'pk_mixline', step);
END $$;

UPDATE tb_item SET num = 1259 WHERE pk_item = 1;
SELECT fresh('int::oid');
UPDATE tb_item SET r = 'tb_item'::regclass::int WHERE pk_item = 2;
SELECT fresh('int::regclass');
UPDATE tb_item SET num = num + 1, r = NULL;
SELECT fresh('every row');

-- The casts that keep the JSON are copied still.
DO $$ BEGIN
    IF (SELECT plan->'direct' FROM pg_tview_meta WHERE entity = 'item') <> '[["v", "v"], ["l", "l"]]' THEN
        RAISE EXCEPTION 'cast FAIL: direct map is %', (SELECT plan->'direct' FROM pg_tview_meta WHERE entity = 'item');
    END IF;
END $$;
UPDATE tb_item SET v = 'w', l = 'm' WHERE pk_item = 3;
SELECT fresh('varchar and domain');

SELECT 'a cast that changes the JSON is no copy: PASS' AS result;
-- expect-output: a cast that changes the JSON is no copy: PASS
