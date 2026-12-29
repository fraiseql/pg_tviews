-- After the update of fixtures_stale.sql: every TVIEW equals its definition, stays so
-- under writes, and the rows of a TVIEW no defect touched were not rewritten.

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
SET search_path TO "$user", public, tviews;

CREATE FUNCTION all_fresh(step text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE m record; diff text;
BEGIN
    FOR m IN SELECT table_oid::oid::regclass AS tv, entity FROM tviews.pg_tview_meta LOOP
        diff := fresh_diff(m.tv, 'pk_' || m.entity);
        IF diff IS NOT NULL THEN
            RAISE EXCEPTION 'upgrade check: % is stale after %: %', m.tv, step, diff;
        END IF;
    END LOOP;
END $$;
SELECT all_fresh('the update');
DO $$ BEGIN
    IF EXISTS (SELECT version, pk_area FROM area_rows_before
               EXCEPT SELECT xmin::text, pk_area FROM tv_area) THEN
        RAISE EXCEPTION 'upgrade check: the update rewrote tv_area, which was fresh';
    END IF;
END $$;
UPDATE tb_user SET status = 'banned' WHERE pk_user IN (3, 4);
SELECT all_fresh('a ban');
UPDATE tb_user SET status = 'active', name = name || '*', rank = rank + 1;
SELECT all_fresh('an UPDATE of every user');
UPDATE tb_post SET fk_area = 1 + fk_area % 4;
SELECT all_fresh('an UPDATE of every post');
