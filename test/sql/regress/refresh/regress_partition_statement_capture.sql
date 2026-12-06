-- A partitioned table a TVIEW reaches through a join (`mapped`) maps each
-- statement's rows once, from the transition tables of the statement triggers on
-- the table the statement names: the root, a middle level or a leaf (#341). Each
-- member of the tree carries those triggers. A partition whose columns are
-- numbered otherwise than the root's compares the columns the TVIEW reads by
-- name. A tree with a foreign partition keeps mapping row by row (PostgreSQL
-- collects no transition rows from a foreign partition), and switches once it
-- has none. The health check agrees in each state.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/refresh/regress_partition_statement_capture.sql
--
-- expect-output: partition statement capture: PASS
-- reject-output: not managed by pg_tviews

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

CREATE TABLE tb_cat (pk_cat bigint PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                     name text NOT NULL);
-- tv_cat reads tb_item through tb_shelf (mapped): fk_shelf is no key of tv_cat.
CREATE TABLE tb_shelf (pk_shelf bigint PRIMARY KEY, fk_cat bigint NOT NULL);
CREATE TABLE tb_item (pk_item bigint NOT NULL, fk_cat bigint NOT NULL, label text,
                      note text, PRIMARY KEY (pk_item)) PARTITION BY RANGE (pk_item);
CREATE TABLE tb_item_1 PARTITION OF tb_item FOR VALUES FROM (0) TO (100);
CREATE TABLE tb_item_2 PARTITION OF tb_item FOR VALUES FROM (100) TO (300)
    PARTITION BY RANGE (pk_item);
CREATE TABLE tb_item_2a PARTITION OF tb_item_2 FOR VALUES FROM (100) TO (200);
-- Laid out otherwise: a dropped column, then `note` where the root has `label`
-- (attnum 3) and `label` after it.
CREATE TABLE tb_item_2b (pk_item bigint NOT NULL, gone int, fk_cat bigint NOT NULL,
                         note text, label text, PRIMARY KEY (pk_item));
ALTER TABLE tb_item_2b DROP COLUMN gone;
ALTER TABLE tb_item_2 ATTACH PARTITION tb_item_2b FOR VALUES FROM (200) TO (300);

INSERT INTO tb_cat (pk_cat, name) VALUES (1, 'c1'), (2, 'c2');
INSERT INTO tb_shelf VALUES (1, 1), (2, 2);
INSERT INTO tb_item (pk_item, fk_cat, label, note)
VALUES (1, 1, 'a', 'x'), (150, 1, 'b', 'y'), (250, 2, 'c', 'z');

SELECT pg_tviews_create('tv_cat', $$
    SELECT c.pk_cat, c.id,
           jsonb_build_object('name', c.name,
                              'labels', (SELECT jsonb_agg(i.label ORDER BY i.pk_item)
                                         FROM tb_shelf s JOIN tb_item i ON i.fk_cat = s.pk_shelf
                                         WHERE s.fk_cat = c.pk_cat)) AS data
    FROM tb_cat c $$);

CREATE FUNCTION check_fresh(label text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM tv_cat t FULL JOIN tviews.public__tv_cat v USING (pk_cat)
               WHERE t.pk_cat IS NULL OR v.pk_cat IS NULL OR t.data IS DISTINCT FROM v.data) THEN
        RAISE EXCEPTION 'FAIL: tv_cat stale after %', label;
    END IF;
END $$;

-- The pg_tviews triggers each member of tb_item's tree carries itself.
CREATE FUNCTION ours(t regclass) RETURNS text[] LANGUAGE sql AS $$
    SELECT coalesce(array_agg(DISTINCT p.proname::text ORDER BY p.proname::text), '{}')
    FROM pg_trigger g JOIN pg_proc p ON p.oid = g.tgfoid
    WHERE g.tgrelid = t AND g.tgparentid = 0
      AND p.proname IN ('pg_tview_trigger_handler', 'pg_tview_flush_trigger',
                        'pg_tview_delta_trigger', 'pg_tview_truncate_trigger') $$;

CREATE FUNCTION check_health(label text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT status FROM pg_tviews_check_health() WHERE component = 'triggers') <> 'OK' THEN
        RAISE EXCEPTION 'FAIL: health check (%): %', label,
            (SELECT message FROM pg_tviews_check_health() WHERE component = 'triggers');
    END IF;
END $$;

-- ── the triggers: statement triggers over transition tables on every member ──
DO $$ BEGIN
    IF (SELECT kind FROM tviews.registry r, jsonb_each_text(r.cascade_kinds) k(t, kind)
        WHERE r.entity = 'cat' AND t LIKE '%tb_item') IS DISTINCT FROM 'mapped' THEN
        RAISE EXCEPTION 'FAIL: tb_item is not mapped for tv_cat: %',
            (SELECT cascade_kinds FROM tviews.registry WHERE entity = 'cat');
    END IF;
END $$;
DO $$
DECLARE
    want text[] := '{pg_tview_delta_trigger,pg_tview_flush_trigger,pg_tview_truncate_trigger}';
    t regclass;
BEGIN
    FOREACH t IN ARRAY ARRAY['tb_item', 'tb_item_1', 'tb_item_2', 'tb_item_2a',
                             'tb_item_2b']::regclass[] LOOP
        IF ours(t) IS DISTINCT FROM want THEN
            RAISE EXCEPTION 'FAIL: % carries %, want %', t, ours(t), want;
        END IF;
    END LOOP;
    -- No row trigger copied onto the partitions either.
    IF EXISTS (SELECT 1 FROM pg_trigger g JOIN pg_proc p ON p.oid = g.tgfoid
               WHERE p.proname = 'pg_tview_trigger_handler'
                 AND g.tgrelid IN (SELECT relid FROM pg_partition_tree('tb_item'))) THEN
        RAISE EXCEPTION 'FAIL: a row trigger on tb_item''s tree';
    END IF;
END $$;
SELECT check_health('statement triggers');

-- ── writes naming each level ─────────────────────────────────────────────────
INSERT INTO tb_item VALUES (2, 1, 'd', 'w'), (160, 2, 'e', 'v'), (260, 1, 'f', 'u');
SELECT check_fresh('insert into the root');
INSERT INTO tb_item_1 VALUES (3, 2, 'g', 't');
SELECT check_fresh('insert into a leaf');
INSERT INTO tb_item_2 VALUES (170, 1, 'h', 's'), (270, 2, 'i', 'r');
SELECT check_fresh('insert into a middle level');
INSERT INTO tb_item_2b (pk_item, fk_cat, label, note) VALUES (280, 1, 'j', 'q');
SELECT check_fresh('insert into the leaf laid out otherwise');
UPDATE tb_item SET label = label || '!' WHERE pk_item IN (1, 150, 250);
SELECT check_fresh('update of the root');
-- The read column changes in the leaf laid out otherwise, the unread one at the
-- attnum `label` has in the root stays: the comparison must go by name.
UPDATE tb_item_2b SET label = 'k' WHERE pk_item = 250;
SELECT check_fresh('update of a read column in the leaf laid out otherwise');
UPDATE tb_item_2 SET label = 'l' WHERE pk_item = 280;
SELECT check_fresh('update of a read column through a middle level');
UPDATE tb_item SET fk_cat = 3 - fk_cat WHERE pk_item IN (2, 260);
SELECT check_fresh('a link moved');
UPDATE tb_item SET pk_item = 120 WHERE pk_item = 3;
SELECT check_fresh('a row moved to another partition');
DELETE FROM tb_item_2a WHERE pk_item = 160;
SELECT check_fresh('delete from a leaf');
DELETE FROM tb_item WHERE pk_item = 270;
SELECT check_fresh('delete from the root');
COPY tb_item_1 (pk_item, fk_cat, label) FROM PROGRAM 'printf "4,1,m\n5,2,n\n"' (FORMAT csv);
SELECT check_fresh('COPY into a leaf');
BEGIN;
INSERT INTO tb_item_1 VALUES (6, 1, 'o', NULL);
UPDATE tb_item_2b SET label = 'p' WHERE pk_item = 280;
COMMIT;
SELECT check_fresh('two statements in one transaction');

-- ── a partition created later gets the same triggers ──────────────────────────
CREATE TABLE tb_item_3 PARTITION OF tb_item FOR VALUES FROM (300) TO (400);
DO $$ BEGIN
    IF ours('tb_item_3') IS DISTINCT FROM
       '{pg_tview_delta_trigger,pg_tview_flush_trigger,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: a new partition carries %', ours('tb_item_3');
    END IF;
END $$;
INSERT INTO tb_item_3 VALUES (300, 2, 'q', NULL);
SELECT check_fresh('insert into a new partition');
SELECT check_health('a new partition');

-- ── a foreign partition: row by row, until it leaves ──────────────────────────
-- PostgreSQL refuses a foreign partition under a unique index: another tree,
-- without one, that tv_cat reads through tb_shelf too.
CREATE TABLE tb_word (fk_cat bigint NOT NULL, word text) PARTITION BY RANGE (fk_cat);
CREATE TABLE tb_word_1 PARTITION OF tb_word FOR VALUES FROM (0) TO (100);
INSERT INTO tb_word VALUES (1, 'w1'), (2, 'w2');
SELECT pg_tviews_create('tv_shelf', $$
    SELECT s.pk_shelf, md5(s.pk_shelf::text)::uuid AS id,
           jsonb_build_object('words', (SELECT jsonb_agg(w.word ORDER BY w.word)
                                        FROM tb_cat c JOIN tb_word w ON w.fk_cat = c.pk_cat
                                        WHERE c.pk_cat = s.fk_cat)) AS data
    FROM tb_shelf s $$);
CREATE FUNCTION check_shelf(label text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM tv_shelf t FULL JOIN tviews.public__tv_shelf v USING (pk_shelf)
               WHERE t.pk_shelf IS NULL OR v.pk_shelf IS NULL OR t.data IS DISTINCT FROM v.data) THEN
        RAISE EXCEPTION 'FAIL: tv_shelf stale after %', label;
    END IF;
END $$;
DO $$ BEGIN
    IF ours('tb_word') IS DISTINCT FROM
       '{pg_tview_delta_trigger,pg_tview_flush_trigger,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: tb_word carries %', ours('tb_word');
    END IF;
END $$;
CREATE EXTENSION IF NOT EXISTS file_fdw;
CREATE SERVER regress_341_files FOREIGN DATA WRAPPER file_fdw;
CREATE FOREIGN TABLE tb_word_f PARTITION OF tb_word FOR VALUES FROM (900) TO (1000)
    SERVER regress_341_files OPTIONS (program 'echo 900,wf', format 'csv');
DO $$ BEGIN
    IF ours('tb_word') IS DISTINCT FROM
       '{pg_tview_flush_trigger,pg_tview_trigger_handler,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: the root of a tree with a foreign partition carries %',
            ours('tb_word');
    END IF;
    IF ours('tb_word_1') IS DISTINCT FROM
       '{pg_tview_flush_trigger,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: a member of a tree with a foreign partition carries %',
            ours('tb_word_1');
    END IF;
END $$;
SELECT check_health('a foreign partition');
INSERT INTO tb_word VALUES (1, 'w3');
UPDATE tb_word_1 SET word = 'w4' WHERE word = 'w2';
DELETE FROM tb_word_1 WHERE word = 'w1';
SELECT check_shelf('writes to a tree with a foreign partition');
ALTER TABLE tb_word DETACH PARTITION tb_word_f;
DO $$ BEGIN
    IF ours('tb_word') IS DISTINCT FROM
       '{pg_tview_delta_trigger,pg_tview_flush_trigger,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: the root after the foreign partition left carries %',
            ours('tb_word');
    END IF;
    IF ours('tb_word_1') IS DISTINCT FROM
       '{pg_tview_delta_trigger,pg_tview_flush_trigger,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: a member after the foreign partition left carries %',
            ours('tb_word_1');
    END IF;
END $$;
SELECT check_health('the foreign partition detached');
INSERT INTO tb_word_1 VALUES (2, 'w5');
UPDATE tb_word SET word = 'w6' WHERE word = 'w3';
SELECT check_shelf('writes after the foreign partition left');
DROP FOREIGN TABLE tb_word_f;
DROP SERVER regress_341_files;

-- ── a TVIEW reading the same tree by key: both sets, one mapping each ─────────
SELECT pg_tviews_create('tv_item', $$
    SELECT i.pk_item, md5(i.pk_item::text)::uuid AS id,
           jsonb_build_object('label', i.label) AS data
    FROM tb_item i $$);
DO $$ BEGIN
    IF ours('tb_item') IS DISTINCT FROM
       '{pg_tview_delta_trigger,pg_tview_flush_trigger,pg_tview_trigger_handler,pg_tview_truncate_trigger}' THEN
        RAISE EXCEPTION 'FAIL: the root read both ways carries %', ours('tb_item');
    END IF;
END $$;
SELECT check_health('read both ways');
INSERT INTO tb_item_2b (pk_item, fk_cat, label) VALUES (290, 2, 't');
UPDATE tb_item SET label = 'u' WHERE pk_item IN (1, 290);
DELETE FROM tb_item_1 WHERE pk_item = 4;
SELECT check_fresh('read both ways');
DO $$ BEGIN
    IF EXISTS (SELECT 1 FROM tv_item t FULL JOIN tviews.public__tv_item v USING (pk_item)
               WHERE t.pk_item IS NULL OR v.pk_item IS NULL OR t.data IS DISTINCT FROM v.data) THEN
        RAISE EXCEPTION 'FAIL: tv_item stale';
    END IF;
END $$;

\echo 'partition statement capture: PASS'
