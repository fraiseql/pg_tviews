-- pg_tviews 0.1.0-beta.45 → 0.1.0-beta.46
--
-- Pending upgrade script: a pull request that changes the extension SQL adds its
-- statements above the re-derivation (docs/development/extension-versioning.md).
-- Released scripts are never edited.

CREATE OR REPLACE FUNCTION @extschema@.pg_tviews_catalog_revision()
RETURNS integer
LANGUAGE sql IMMUTABLE PARALLEL SAFE
AS 'SELECT 17';

-- Every TVIEW is re-derived inside the update, as its owner. The update does not
-- depend on what a TVIEW's owner chose: a TVIEW that cannot be re-derived keeps
-- needs_reregister (its refreshes skip and patch nothing), is marked invalid
-- (cause refused: its reads fail until pg_tviews_reregister passes) and is named
-- in a WARNING; the health check lists it as an ERROR (docs/operations/upgrade.md).
-- A TVIEW whose backing view stays locked past the session's lock_timeout (10 s
-- when it set none) is left so too: a lock never holds the update.
--
-- Beta.45 could leave rows stale. Those of a TVIEW whose plan the new analysis
-- changes were kept by the old plan, and beta.45 updated a column copied to several
-- keys of `data` under the first alone, whatever the plan. Each such TVIEW and every
-- TVIEW reading it is rebuilt here from its definition, one by one, those it reads
-- first: one that cannot be, and what reads it, is left as above, the others are not
-- held by it.
DO $reregister$
DECLARE
    left_behind TEXT[];
    session_lock_timeout TEXT := pg_catalog.current_setting('lock_timeout');
    -- Each TVIEW's plan as beta.45 kept its rows by it.
    old_plans JSONB := (
        SELECT pg_catalog.jsonb_object_agg(m.entity, m.plan)
          FROM @extschema@.pg_tview_meta m);
    to_rebuild TEXT[];
    waits_for TEXT;
    rebuilt TEXT[];
    tview RECORD;
BEGIN
    -- The analysis reads the plans of the other TVIEWs on a table, in this release's
    -- version only. No write runs one meanwhile, nor one left behind (invalid).
    UPDATE @extschema@.pg_tview_meta m
       SET needs_reregister = true, plan = m.plan || '{"version": 4}';
    IF session_lock_timeout = '0' THEN
        PERFORM pg_catalog.set_config('lock_timeout', '10s', true);
    END IF;
    SELECT pg_catalog.array_agg(pg_catalog.format('%s: %s', m.table_oid::pg_catalog.regclass,
                                                  pg_catalog.split_part(r.status, E'\n', 1))
                                ORDER BY r.entity)
      INTO left_behind
      FROM @extschema@.pg_tviews_reregister_all(strict => false) r
      JOIN @extschema@.pg_tview_meta m ON m.entity = r.entity
     WHERE r.status <> 'reregistered';
    -- Marked until rebuilt: the rebuild of one leaves those reading it to their turn.
    WITH RECURSIVE reads(reader, entity) AS (
        SELECT DISTINCT r.entity, m.entity
          FROM @extschema@.reads r
          JOIN @extschema@.pg_tview_meta m ON r.relid IN (m.view_oid::oid, m.table_oid::oid)
         WHERE m.entity <> r.entity
    ),
    stale(entity) AS (
        SELECT m.entity
          FROM @extschema@.pg_tview_meta m
         -- Version 4 on entry: this library derived it already, and what changed of
         -- the plan beta.45 kept the rows by is not known.
         WHERE old_plans->m.entity->>'version' = '4'
            OR (m.plan - 'version') IS DISTINCT FROM ((old_plans->m.entity) - 'version')
            OR EXISTS (SELECT 1
                         FROM pg_catalog.jsonb_array_elements(old_plans->m.entity->'direct') d
                        GROUP BY d->>0 HAVING pg_catalog.count(*) > 1)
        UNION
        SELECT r.reader FROM reads r JOIN stale s ON s.entity = r.entity
    ),
    depth(entity, level) AS (
        SELECT s.entity, 0 FROM stale s
        UNION
        SELECT r.reader, d.level + 1 FROM depth d JOIN reads r ON r.entity = d.entity
         WHERE d.level < 100
    ),
    marked AS (
        UPDATE @extschema@.pg_tview_meta m SET needs_reregister = true
          FROM stale s WHERE s.entity = m.entity AND NOT m.needs_reregister
        RETURNING m.entity
    )
    SELECT pg_catalog.array_agg(k.entity ORDER BY d.level, k.entity)
      INTO to_rebuild
      FROM marked k
      JOIN (SELECT entity, pg_catalog.max(level) AS level FROM depth GROUP BY entity) d
           ON d.entity = k.entity;
    FOR tview IN
        SELECT m.entity, m.table_oid::pg_catalog.regclass::TEXT AS relation
          FROM pg_catalog.unnest(to_rebuild) WITH ORDINALITY t(entity, place)
          JOIN @extschema@.pg_tview_meta m ON m.entity = t.entity
         ORDER BY t.place
    LOOP
        SELECT pg_catalog.string_agg(m.table_oid::pg_catalog.regclass::TEXT, ', ' ORDER BY m.entity)
          INTO waits_for
          FROM @extschema@.pg_tview_meta m
         WHERE m.needs_reregister AND m.entity <> tview.entity
           AND EXISTS (SELECT 1 FROM @extschema@.reads r
                        WHERE r.entity = tview.entity
                          AND r.relid IN (m.view_oid::oid, m.table_oid::oid));
        IF waits_for IS NOT NULL THEN
            left_behind := left_behind || pg_catalog.format('%s: reads %s', tview.relation, waits_for);
            CONTINUE;
        END IF;
        BEGIN
            UPDATE @extschema@.pg_tview_meta m SET needs_reregister = false
             WHERE m.entity = tview.entity;
            PERFORM @extschema@.pg_tviews_refresh(tview.relation);
            rebuilt := rebuilt || tview.relation;
        -- catches every error: the TVIEW is left to re-register, and named.
        EXCEPTION WHEN OTHERS THEN
            left_behind := left_behind || pg_catalog.format('%s: %s', tview.relation,
                                                            pg_catalog.split_part(SQLERRM, E'\n', 1));
        END;
    END LOOP;
    IF rebuilt IS NOT NULL THEN
        RAISE WARNING 'pg_tviews: % TVIEW(s) rebuilt, as 0.1.0-beta.45 may have left rows of them stale: %',
            pg_catalog.cardinality(rebuilt), pg_catalog.array_to_string(rebuilt, ', ')
            USING HINT = 'Nothing is left to do here; an application that caches their documents '
                         'drops them.';
    END IF;
    -- Fail loud: a TVIEW this release refuses serves no row it cannot vouch for.
    UPDATE @extschema@.pg_tview_meta m
       SET invalid = m.invalid || pg_catalog.jsonb_build_object(
               'refused:' || pg_catalog.format('%I.%I', n.nspname, c.relname),
               pg_catalog.jsonb_build_object('sqlstate', NULL, 'since', pg_catalog.now()))
      FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
     WHERE c.oid = m.table_oid AND m.needs_reregister;
    PERFORM pg_catalog.set_config('lock_timeout', session_lock_timeout, true);
    IF left_behind IS NOT NULL THEN
        RAISE WARNING 'pg_tviews: % TVIEW(s) could not be re-derived and need re-registration: %',
            pg_catalog.cardinality(left_behind), pg_catalog.array_to_string(left_behind, '; ')
            USING HINT = 'Fix each and run SELECT @extschema@.pg_tviews_reregister(''<TVIEW>''); '
                         'until then it is marked invalid: its reads fail and writes to what it '
                         'reads do not refresh it. @extschema@.pg_tviews_check_health() lists '
                         'them (components reregister and invalid).';
    END IF;
END
$reregister$;
