-- A setting read in a key that decides which rows exist is refused as one read
-- in a WHERE is (#330 W7): an ORDER BY key under LIMIT or DISTINCT ON picks the
-- row kept, a GROUP BY or DISTINCT key the rows there are. Every refresh reads
-- the setting in the owner frame, so a per-session value would never be the
-- one the rows were chosen by. An ORDER BY alone, or the setting read for a
-- value (in a scalar subquery too), stays accepted.
--
--   psql -v ON_ERROR_STOP=1 -f test/sql/regress/lineage/regress_settings_order_keys.sql
-- expect-output: settings order keys: PASS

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
        PERFORM pg_tviews_create('tv_g', definition);
    EXCEPTION WHEN feature_not_supported THEN
        IF SQLERRM !~ 'decides which rows it holds on the setting app.lang' THEN
            RAISE EXCEPTION 'FAIL: % refused for another reason: %', what, SQLERRM;
        END IF;
        RETURN what || ': refused';
    END;
    RAISE EXCEPTION 'FAIL: % was accepted', what;
END $f$;

CREATE TABLE tb_g (pk_g int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid());
CREATE TABLE tb_lbl (pk_lbl int PRIMARY KEY, fk_g int REFERENCES tb_g, lang text, label text);
INSERT INTO tb_g (pk_g) VALUES (1);
INSERT INTO tb_lbl VALUES (1, 1, 'en', 'one'), (2, 1, 'fr', 'un');

SELECT refused('an ORDER BY key under LIMIT', $d$ SELECT g.pk_g, g.id, jsonb_build_object('label', s.label) AS data
    FROM tb_g g CROSS JOIN LATERAL (SELECT l.label FROM tb_lbl l WHERE l.fk_g = g.pk_g
     ORDER BY l.lang = current_setting('app.lang', true) DESC, l.pk_lbl LIMIT 1) s $d$);
SELECT refused('a DISTINCT ON key', $d$ SELECT g.pk_g, g.id, jsonb_build_object('label', s.label) AS data
    FROM tb_g g JOIN (SELECT DISTINCT ON (l.fk_g) l.fk_g, l.label FROM tb_lbl l
        ORDER BY l.fk_g, l.lang = current_setting('app.lang', true) DESC, l.pk_lbl) s
    ON s.fk_g = g.pk_g $d$);
SELECT refused('a GROUP BY key', $d$ SELECT g.pk_g, g.id, jsonb_build_object('mine', s.mine) AS data
    FROM tb_g g JOIN (SELECT l.fk_g, bool_or(l.lang = current_setting('app.lang', true)) AS mine
        FROM tb_lbl l GROUP BY l.fk_g, current_setting('app.lang', true)) s
    ON s.fk_g = g.pk_g $d$);

-- Read for a value (a scalar subquery picks a value, not a row of the TVIEW),
-- or ordering without a cut: accepted.
SELECT pg_tviews_create('tv_g', $d$ SELECT g.pk_g, g.id, jsonb_build_object('labels',
    (SELECT jsonb_agg(l.label ORDER BY l.lang = current_setting('app.lang', true) DESC, l.pk_lbl)
     FROM tb_lbl l WHERE l.fk_g = g.pk_g),
    'label', (SELECT l.label FROM tb_lbl l WHERE l.fk_g = g.pk_g
     ORDER BY l.lang = current_setting('app.lang', true) DESC, l.pk_lbl LIMIT 1)) AS data
    FROM tb_g g $d$);

SELECT 'settings order keys: PASS';
