-- Checks on the catalog of fixtures_left_behind.sql once ALTER EXTENSION
-- pg_tviews UPDATE completed (test/upgrade/upgrade_check.sh): the TVIEWs it
-- could not re-derive keep needs_reregister and are marked invalid (refused),
-- the health check names them as errors, their reads fail (55000) and writes to
-- the tables they read go through without refreshing them, and each is cleared
-- by a fix and a re-registration, which recomputes it.

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;
SET search_path TO pg_catalog;

CREATE FUNCTION pg_temp.must(ok boolean, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN IF ok IS NOT TRUE THEN RAISE EXCEPTION 'upgrade check: %', what; END IF; END $$;
CREATE FUNCTION pg_temp.in_sync(tview text, key text) RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE differ boolean;
BEGIN
    EXECUTE format('SELECT EXISTS (SELECT 1 FROM public.%1$I t FULL JOIN %2$s v USING (%3$I) '
                   'WHERE t.data IS DISTINCT FROM v.data)',
                   tview, (SELECT view FROM tviews.registry WHERE name = tview), key) INTO differ;
    RETURN NOT differ;
END $$;
CREATE FUNCTION pg_temp.reregister_health() RETURNS text LANGUAGE sql AS $$
    SELECT status || ' ' || message FROM tviews.pg_tviews_check_health()
    WHERE component = 'reregister' $$;
-- Left exactly the five it could not re-derive, each marked refused.
SELECT pg_temp.must(string_agg(name, ',' ORDER BY name) = 'tv_col,tv_forced,tv_lost,tv_part,tv_rls',
                    'left to re-register: ' || coalesce(string_agg(name, ',' ORDER BY name), 'none'))
FROM tviews.registry WHERE needs_reregister;
SELECT pg_temp.must(bool_and(m.invalid ? ('refused:' || m.table_oid::pg_catalog.oid::regclass::text))
                    AND count(*) = 5,
                    'marked refused: ' || string_agg(m.entity || '=' || m.invalid::text, ', '))
FROM tviews.pg_tview_meta m WHERE m.needs_reregister;

-- The health check names each, and why when it knows.
SELECT pg_temp.must(pg_temp.reregister_health() LIKE 'ERROR 5 TVIEWs left to re-register:%'
                    AND pg_temp.reregister_health() LIKE '%tv_col: upgrade_lost_owner lacks SELECT (title) on%'
                    AND pg_temp.reregister_health() LIKE '%tv_forced;%'
                    AND pg_temp.reregister_health() LIKE '%tv_lost: upgrade_lost_owner lacks SELECT on%'
                    AND pg_temp.reregister_health() LIKE '%tv_rls: row security applies to role upgrade_rls_owner%',
                    'health: ' || pg_temp.reregister_health());
SELECT pg_temp.must(status = 'ERROR' AND message LIKE '5 TVIEWs refusing reads%', 'invalid: ' || message)
FROM tviews.pg_tviews_check_health() WHERE component = 'invalid';

-- tv_kept was re-derived and follows its table.
UPDATE public.tb_kept SET title = 'k1b';
SELECT pg_temp.must(pg_temp.in_sync('tv_kept', 'pk_kept'), 'tv_kept after a write');

-- Their reads fail; writes to what they read go through and refresh nothing,
-- but for row security applying to a role tv_rls reads as, which refuses them.
CREATE FUNCTION pg_temp.read_state(tview text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('SELECT count(*) FROM public.%I', tview);
    RETURN 'read';
EXCEPTION WHEN OTHERS THEN RETURN SQLSTATE;
END $$;
SELECT pg_temp.must(pg_temp.read_state(t) = '55000', 'a read of ' || t || ': ' || pg_temp.read_state(t))
FROM unnest(ARRAY['tv_col', 'tv_forced', 'tv_lost', 'tv_part', 'tv_rls']) t;
UPDATE public.tb_forced SET name = 'f1b' WHERE pk_forced = 1;
UPDATE public.tb_lost SET title = 'l1b';
\set ON_ERROR_STOP off
\set LAST_ERROR_SQLSTATE none
UPDATE public.tb_rls SET title = 'r1b';
\set rls_state :LAST_ERROR_SQLSTATE
\set ON_ERROR_STOP on
SELECT pg_temp.must(:'rls_state' = '42P16', 'a write to tb_rls: ' || :'rls_state');
UPDATE public.tb_col SET title = 'c1b';
UPDATE public.tb_part SET title = 'p1b';

-- Fixed and re-registered, each is cleared.
UPDATE tviews.pg_tview_meta SET definition = left(definition, -length('; SELECT 1'))
 WHERE entity = 'forced';
GRANT SELECT ON public.tb_lost TO upgrade_lost_owner;
ALTER TABLE public.tb_rls DISABLE ROW LEVEL SECURITY;
GRANT SELECT ON public.tb_col TO upgrade_lost_owner;
SELECT pg_temp.must(status = 'reregistered', 'tv_' || entity || ': ' || status)
FROM tviews.pg_tviews_reregister_all() WHERE entity <> 'part';
-- tv_part is replaced by one reading the partitioned table.
SELECT tviews.pg_tviews_create_or_replace('public.tv_part', $$
    SELECT pk_part, id, jsonb_build_object('title', title) AS data
    FROM public.tb_part WHERE region = 'eu' $$);
SELECT pg_temp.must(pg_temp.reregister_health() LIKE 'OK %', 'health after the fixes: ' || pg_temp.reregister_health());
SELECT pg_temp.must(status = 'OK', 'invalid after the fixes: ' || message)
FROM tviews.pg_tviews_check_health() WHERE component = 'invalid';
SELECT pg_temp.must(pg_temp.in_sync(t, k), t || ' after the re-registration')
FROM (VALUES ('tv_col', 'pk_col'), ('tv_forced', 'pk_forced'), ('tv_lost', 'pk_lost'),
             ('tv_rls', 'pk_rls')) v(t, k);
SELECT pg_temp.must(data->>'title' = 'p1b', 'tv_part after its replace') FROM public.tv_part;
UPDATE public.tb_lost SET title = 'l1c';
UPDATE public.tb_rls SET title = 'r1c';
SELECT pg_temp.must(pg_temp.in_sync('tv_lost', 'pk_lost'), 'tv_lost after the fix');
SELECT pg_temp.must(pg_temp.in_sync('tv_rls', 'pk_rls'), 'tv_rls after the fix');
UPDATE public.tb_col SET title = 'c1c';
SELECT pg_temp.must(pg_temp.in_sync('tv_col', 'pk_col'), 'tv_col after the fix');
