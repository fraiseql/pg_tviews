-- pg_tviews 0.1.0-beta.44 → 0.1.0-beta.45
--
-- Pending upgrade script: a pull request that changes the extension SQL adds its
-- statements above the re-derivation (docs/development/extension-versioning.md).
-- Released scripts are never edited.

-- Every TVIEW is re-derived inside the update, as its owner. The update does not
-- depend on what a TVIEW's owner chose: a TVIEW that cannot be re-derived keeps
-- needs_reregister (its refreshes skip and patch nothing), is marked invalid
-- (cause refused: its reads fail until pg_tviews_reregister passes) and is named
-- in a WARNING; the health check lists it as an ERROR (docs/operations/upgrade.md).
-- A TVIEW whose backing view stays locked past the session's lock_timeout (10 s
-- when it set none) is left so too: a lock never holds the update.
UPDATE @extschema@.pg_tview_meta SET needs_reregister = true;
DO $reregister$
DECLARE
    left_behind TEXT[];
    session_lock_timeout TEXT := pg_catalog.current_setting('lock_timeout');
BEGIN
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
