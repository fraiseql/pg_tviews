-- Disabling pg_tviews' triggers on a table a TVIEW reads lets writes past it:
-- the TVIEWs reading the table are marked invalid in the same statement (cause
-- triggers_disabled), their reads raise until pg_tviews_refresh repairs them
-- once the triggers fire again. A table owner who is not the TVIEW's owner
-- marks it too. Switching a pg_tviews trigger to ENABLE REPLICA or ENABLE
-- ALWAYS, or dropping one, is refused.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/triggers/regress_disable_triggers_marks.sql
-- expect-output: disabled triggers: readers marked, repaired fresh

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
\set VERBOSITY terse
DROP EXTENSION IF EXISTS pg_tviews CASCADE;
DROP EXTENSION IF EXISTS jsonb_delta CASCADE;
DROP ROLE IF EXISTS invalid_table_owner;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
\ir ../../lib/assert_fresh.sql

CREATE TABLE tb_z (pk_z int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
CREATE TABLE tb_y (pk_y int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                   fk_z int REFERENCES tb_z);
INSERT INTO tb_z (pk_z, v) VALUES (1, 1), (2, 2);
INSERT INTO tb_y (pk_y, fk_z) VALUES (1, 1);
SELECT pg_tviews_create('tv_z', $$
    SELECT pk_z, id, jsonb_build_object('v', v) AS data FROM tb_z $$);
-- B reads A: a two-level chain.
SELECT pg_tviews_create('tv_y', $$
    SELECT y.pk_y, y.id, y.fk_z, jsonb_build_object('z', z.data) AS data
    FROM tb_y y JOIN tv_z z ON z.pk_z = y.fk_z $$);

CREATE FUNCTION marks(entity text) RETURNS text LANGUAGE sql AS $$
    SELECT coalesce(string_agg(k, ', ' ORDER BY k), '')
    FROM tviews.pg_tview_meta m, jsonb_object_keys(m.invalid) k WHERE m.entity = marks.entity $$;
CREATE FUNCTION expect_invalid(label text, query text, needle text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE query;
    RAISE EXCEPTION 'FAIL: % was served', label;
EXCEPTION WHEN object_not_in_prerequisite_state THEN
    IF position(needle IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: % refused without naming %: %', label, needle, SQLERRM;
    END IF;
END $$;
CREATE FUNCTION expect_refused(label text, query text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE query;
    RAISE EXCEPTION 'FAIL: % was accepted', label;
EXCEPTION WHEN feature_not_supported THEN
    IF position('pg_tviews trigger' IN SQLERRM) = 0 THEN
        RAISE EXCEPTION 'FAIL: % refused for another reason: %', label, SQLERRM;
    END IF;
END $$;

-- DISABLE TRIGGER ALL marks the reader before any write, in the same statement.
ALTER TABLE tb_z DISABLE TRIGGER ALL;
SELECT marks('z') = 'triggers_disabled:public.tb_z' AS marked_at_disable;
-- Its reader is not marked: it is invalid through tv_z.
SELECT marks('y') = '' AS reader_not_marked;
SELECT expect_invalid('the reader of a marked TVIEW', 'SELECT * FROM tv_y', 'reads tv_z');
-- The mark carries no error text: every role reads the catalog.
SELECT invalid->'triggers_disabled:public.tb_z' ?& ARRAY['sqlstate', 'since']
       AND NOT invalid->'triggers_disabled:public.tb_z' ? 'message' AS no_text
FROM tviews.pg_tview_meta WHERE entity = 'z';
UPDATE tb_z SET v = 10 WHERE pk_z = 1;
INSERT INTO tb_z (pk_z, v) VALUES (3, 3);
ALTER TABLE tb_z ENABLE TRIGGER ALL;
-- Enabling does not repair: the writes made meanwhile were missed.
SELECT expect_invalid('a TVIEW after ENABLE', 'SELECT * FROM tv_z', 'triggers_disabled');
SELECT pg_tviews_refresh('tv_z');
SELECT marks('z') = '' AS repaired;
SELECT assert_fresh('tv_z', 'pk_z', 'the repair after DISABLE TRIGGER ALL');
SELECT assert_fresh('tv_y', 'pk_y', 'the repair under the reader');

-- USER, and one pg_tviews trigger by name.
ALTER TABLE tb_z DISABLE TRIGGER USER;
SELECT marks('z') = 'triggers_disabled:public.tb_z' AS marked_by_user;
ALTER TABLE tb_z ENABLE TRIGGER USER;
SELECT pg_tviews_refresh('tv_z');
SELECT tgname AS row_trigger FROM pg_trigger
 WHERE tgrelid = 'tb_z'::regclass AND tgname LIKE 'trg_tview_row%' \gset
ALTER TABLE tb_z DISABLE TRIGGER :"row_trigger";
SELECT marks('z') = 'triggers_disabled:public.tb_z' AS marked_by_name;
ALTER TABLE tb_z ENABLE TRIGGER :"row_trigger";
SELECT pg_tviews_refresh('tv_z');

-- A user trigger disabled alone marks nothing.
CREATE FUNCTION noop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
CREATE TRIGGER app_trigger AFTER UPDATE ON tb_z FOR EACH ROW EXECUTE FUNCTION noop();
ALTER TABLE tb_z DISABLE TRIGGER app_trigger;
SELECT marks('z') = '' AS user_trigger_marks_nothing;

-- The guard on tv_z disabled: tv_z is marked.
ALTER TABLE tv_z DISABLE TRIGGER ALL;
SELECT marks('z') = 'triggers_disabled:public.tv_z' AS guard_marks;
ALTER TABLE tv_z ENABLE TRIGGER ALL;
SELECT pg_tviews_refresh('tv_z');
SELECT assert_fresh('tv_z', 'pk_z', 'the repair after the guard was disabled');

-- A partition's cloned trigger disabled alone marks the readers of the root.
CREATE TABLE tb_p (pk_p int, id uuid NOT NULL DEFAULT gen_random_uuid(), part int NOT NULL,
                   v int, PRIMARY KEY (pk_p, part)) PARTITION BY LIST (part);
CREATE TABLE tb_p_1 PARTITION OF tb_p FOR VALUES IN (1);
ALTER TABLE tb_p_1 ADD UNIQUE (pk_p);
INSERT INTO tb_p (pk_p, part, v) VALUES (1, 1, 1);
SELECT pg_tviews_create('tv_p', $$
    SELECT pk_p, id, jsonb_build_object('v', v) AS data FROM tb_p WHERE part = 1 $$);
ALTER TABLE tb_p_1 DISABLE TRIGGER ALL;
SELECT marks('p') = 'triggers_disabled:public.tb_p' AS partition_marks_root_reader;
UPDATE tb_p SET v = 2;
SELECT expect_invalid('a refresh while a partition trigger is off',
                      $q$SELECT pg_tviews_refresh('tv_p')$q$, 'still misses writes');
ALTER TABLE tb_p_1 ENABLE TRIGGER ALL;
SELECT pg_tviews_refresh('tv_p');
SELECT assert_fresh('tv_p', 'pk_p', 'the repair after a partition trigger was disabled');

-- A table owner who is not the TVIEW's owner marks it too.
CREATE ROLE invalid_table_owner;
ALTER TABLE tb_z OWNER TO invalid_table_owner;
-- (USER: ALL also names the foreign keys' system triggers, which only a
-- superuser may disable.)
SET ROLE invalid_table_owner;
ALTER TABLE tb_z DISABLE TRIGGER USER;
ALTER TABLE tb_z ENABLE TRIGGER USER;
RESET ROLE;
SELECT marks('z') = 'triggers_disabled:public.tb_z' AS marked_by_table_owner;
SELECT pg_tviews_refresh('tv_z');
ALTER TABLE tb_z OWNER TO CURRENT_USER;

-- ENABLE REPLICA / ENABLE ALWAYS and DROP TRIGGER of a pg_tviews trigger: refused.
SELECT expect_refused('ENABLE REPLICA', format('ALTER TABLE tb_z ENABLE REPLICA TRIGGER %I', :'row_trigger'));
SELECT expect_refused('ENABLE ALWAYS', format('ALTER TABLE tb_z ENABLE ALWAYS TRIGGER %I', :'row_trigger'));
SELECT expect_refused('DROP TRIGGER', format('DROP TRIGGER %I ON tb_z', :'row_trigger'));
-- Of another trigger: accepted.
ALTER TABLE tb_z ENABLE ALWAYS TRIGGER app_trigger;
DROP TRIGGER app_trigger ON tb_z;
SELECT marks('z') = '' AS clean;
SELECT assert_fresh('tv_z', 'pk_z', 'the end');

DROP ROLE invalid_table_owner;
SELECT 'disabled triggers: readers marked, repaired fresh';
