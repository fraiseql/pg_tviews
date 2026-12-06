-- pg_tviews 0.1.0-beta.42 → 0.1.0-beta.43
--
-- Pending upgrade script: a pull request that changes the extension SQL adds its
-- statements above the re-derivation (docs/development/extension-versioning.md).
-- Released scripts are never edited.

-- pg_tviews_resync is gone: a write pg_tviews' triggers would not see fails,
-- or marks the TVIEWs it reaches invalid until pg_tviews_refresh repairs them.
DROP FUNCTION @extschema@.pg_tviews_resync(regclass, bigint[]);

-- Every row of a TVIEW whose stored image differs from its definition's.
CREATE FUNCTION @extschema@."pg_tviews_verify"(
	"tview" TEXT
) RETURNS TABLE (
	"key" TEXT,
	"stored" jsonb,
	"defined" jsonb
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'pg_tviews_verify_wrapper';

-- Why a TVIEW's rows cannot be vouched for: a read raises until it is repaired.
ALTER TABLE @extschema@.pg_tview_meta ADD COLUMN invalid JSONB NOT NULL DEFAULT '{}';

-- BEGIN tiers (ADR 0318, Decision 2): a revert of the tiers removes this block,
-- the registry's options.tiers key and revision.rs's note, and keeps revision 16.
ALTER TABLE @extschema@.pg_tview_meta ADD COLUMN tiers JSONB;
-- Moves a tiered TVIEW's settled rows to its cold tier: an operator's.
CREATE FUNCTION @extschema@."pg_tviews_move_settled"(
	"tview" TEXT DEFAULT NULL,
	"max_rows" INT DEFAULT 10000
) RETURNS bigint
LANGUAGE c
AS 'MODULE_PATHNAME', 'pg_tviews_move_settled_wrapper';
REVOKE EXECUTE ON FUNCTION @extschema@.pg_tviews_move_settled(TEXT, INT) FROM PUBLIC;
-- tviews.stats shows each tiered TVIEW's tiers: added columns, the read
-- contract keeps its version.
DROP VIEW @extschema@.stats;
DROP FUNCTION @extschema@.pg_tviews_stats_rows();
CREATE FUNCTION @extschema@."pg_tviews_stats_rows"() RETURNS TABLE (
	"schema" TEXT,
	"name" TEXT,
	"entity" TEXT,
	"view_recomputes" bigint,
	"noop_skipped" bigint,
	"patch_captured" bigint,
	"patch_applied" bigint,
	"patch_fallbacks" bigint,
	"propagation_pruned" bigint,
	"rows_written" bigint,
	"rows_deleted" bigint,
	"full_refreshes" bigint,
	"refresh_ms" double precision,
	"stats_reset" timestamp with time zone,
	"untracked" bool,
	"promotions" bigint,
	"demotions" bigint,
	"rows_hot" bigint,
	"rows_cold" bigint,
	"settled_hot" bigint
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'pg_tviews_stats_rows_wrapper';
CREATE VIEW @extschema@.stats AS SELECT * FROM @extschema@.pg_tviews_stats_rows();
COMMENT ON VIEW @extschema@.stats IS
'Refresh statistics of each TVIEW since the server started or pg_tviews_reset_stats()';
GRANT SELECT ON @extschema@.stats TO PUBLIC;
-- END tiers

CREATE OR REPLACE FUNCTION @extschema@.pg_tviews_catalog_revision()
RETURNS integer
LANGUAGE sql IMMUTABLE PARALLEL SAFE
AS 'SELECT 16';

-- The registry publishes each TVIEW's invalid state (an added column: the read
-- contract keeps its version), and its tablespaces in options (NULL: the
-- database's default, where every existing TVIEW stays).
CREATE OR REPLACE VIEW @extschema@.registry AS
SELECT
    n.nspname::text AS schema,
    COALESCE(c.relname::text, 'tv_' || m.entity) AS name,
    m.entity,
    m.definition AS query,
    CASE WHEN c.oid IS NOT NULL THEN pg_catalog.jsonb_build_object(
        'logged', c.relpersistence = 'p',
        'fillfactor', COALESCE(
            (SELECT o.option_value::integer
             FROM pg_catalog.pg_options_to_table(CASE WHEN c.relkind = 'p' THEN (
                 SELECT p.reloptions FROM pg_catalog.pg_inherits h
                 JOIN pg_catalog.pg_class p ON p.oid = h.inhrelid
                 WHERE h.inhparent = c.oid
                   AND pg_catalog.pg_get_expr(p.relpartbound, p.oid) = 'FOR VALUES IN (''h'')')
               ELSE c.reloptions END) o
             WHERE o.option_name = 'fillfactor'),
            100),
        'data_gin_index', EXISTS (
            SELECT 1
            FROM pg_catalog.pg_index i
            JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
            JOIN pg_catalog.pg_am am ON am.oid = ic.relam AND am.amname = 'gin'
            JOIN pg_catalog.pg_attribute a
              ON a.attrelid = c.oid AND a.attname = 'data' AND a.attnum = i.indkey[0]
            WHERE i.indrelid = c.oid AND i.indnatts = 1 AND i.indpred IS NULL
              AND i.indisvalid AND ic.relname = ANY (m.managed_index_names)),
        'data_compression', (
            SELECT CASE a.attcompression WHEN 'l' THEN 'lz4' WHEN 'p' THEN 'pglz'
                   ELSE pg_catalog.current_setting('default_toast_compression') END
            FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'data'),
        'data_storage', (
            SELECT CASE a.attstorage WHEN 'm' THEN 'main' WHEN 'e' THEN 'external'
                   WHEN 'x' THEN 'extended' ELSE 'plain' END
            FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'data'),
        'toast_tuple_target',
            (SELECT o.option_value::integer
             FROM pg_catalog.pg_options_to_table(CASE WHEN c.relkind = 'p' THEN (
                 SELECT p.reloptions FROM pg_catalog.pg_inherits h
                 JOIN pg_catalog.pg_class p ON p.oid = h.inhrelid
                 WHERE h.inhparent = c.oid
                   AND pg_catalog.pg_get_expr(p.relpartbound, p.oid) = 'FOR VALUES IN (''h'')')
               ELSE c.reloptions END) o
             WHERE o.option_name = 'toast_tuple_target'),
        'tablespace', (SELECT t.spcname::text FROM pg_catalog.pg_tablespace t
                       WHERE t.oid = c.reltablespace),
        'index_tablespace', (
            SELECT t.spcname::text
            FROM pg_catalog.pg_index i
            JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
            JOIN pg_catalog.pg_tablespace t ON t.oid = ic.reltablespace
            WHERE i.indrelid = c.oid AND i.indisprimary),
        'tiers', CASE WHEN m.tiers IS NOT NULL THEN pg_catalog.jsonb_build_object(
            'cold_tablespace', (
                SELECT t.spcname::text
                FROM pg_catalog.pg_inherits h
                JOIN pg_catalog.pg_class p ON p.oid = h.inhrelid
                JOIN pg_catalog.pg_tablespace t ON t.oid = p.reltablespace
                WHERE h.inhparent = c.oid
                  AND pg_catalog.pg_get_expr(p.relpartbound, p.oid) = 'FOR VALUES IN (''c'')'),
            'settled', m.tiers->'settled') END,
        'indexes', m.declared_indexes,
        'group_keys', m.group_keys,
        'uncascaded_policy', m.uncascaded_policy,
        'uncascaded_tables', COALESCE(
            (SELECT pg_catalog.jsonb_object_agg(t.relation::pg_catalog.text, t.policy)
             FROM ROWS FROM (pg_catalog.unnest(m.uncascaded_table_oids),
                             pg_catalog.unnest(m.uncascaded_table_policies)) AS t(relation, policy)),
            '{}'),
        'function_reads', COALESCE(
            (SELECT pg_catalog.jsonb_object_agg(f.function, f.tables)
             FROM (SELECT r.function,
                          COALESCE(pg_catalog.jsonb_agg(r.relation::pg_catalog.text ORDER BY r.n)
                                       FILTER (WHERE r.relation IS NOT NULL),
                                   '[]') AS tables
                   FROM ROWS FROM (pg_catalog.unnest(m.function_read_functions),
                                   pg_catalog.unnest(m.function_read_tables))
                        WITH ORDINALITY AS r(function, relation, n)
                   GROUP BY r.function) f),
            '{}'),
        'time_refresh', m.time_refresh,
        'typename', m.graphql_typename,
        'settings', m.frame_settings) END AS options,
    v.oid::pg_catalog.regclass AS view,
    CASE WHEN m.identity IS NULL THEN ARRAY['pk_' || m.entity]
         ELSE ARRAY(SELECT c->>'name'
                    FROM pg_catalog.jsonb_array_elements(m.identity->'columns') c) END AS identity,
    COALESCE(
        (SELECT pg_catalog.array_agg(b.oid::pg_catalog.regclass ORDER BY bn.nspname, b.relname)
         FROM (SELECT DISTINCT r.relid FROM @extschema@.reads r
               WHERE r.entity = m.entity) x
         JOIN pg_catalog.pg_class b ON b.oid = x.relid AND b.relkind IN ('r', 'p', 'f', 'm')
         JOIN pg_catalog.pg_namespace bn ON bn.oid = b.relnamespace),
        '{}') AS base_tables,
    COALESCE(
        (SELECT pg_catalog.jsonb_object_agg(e.relid::pg_catalog.regclass::pg_catalog.text, e.kind)
         FROM @extschema@.pg_tviews_plan_tables(m.plan) e),
        '{}') AS cascade_kinds,
    m.uncascaded_oids AS uncascaded_tables,
    m.time_dependent,
    CASE WHEN c.oid IS NOT NULL THEN ARRAY(
        SELECT i.indexrelid::pg_catalog.regclass
        FROM pg_catalog.pg_index i
        JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
        WHERE i.indrelid = c.oid AND ic.relname = ANY (m.managed_index_names)
          AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k
                          WHERE k.conindid = i.indexrelid)
        ORDER BY ic.relname) END AS managed_indexes,
    m.needs_reregister,
    COALESCE(
        (SELECT pg_catalog.jsonb_object_agg(x.column_name, pg_catalog.jsonb_build_object(
                    'entity', x.parent, 'column', x.parent_column, 'unique', x.is_unique,
                    'nullable', x.is_nullable, 'index', x.index_name,
                    'order', pg_catalog.to_jsonb(x.order_by)))
         FROM @extschema@.references x
         WHERE x.entity = m.entity AND x.chosen),
        '{}') AS references,
    m.typename,
    (SELECT b.boundary FROM @extschema@.pg_tview_time_boundary b
     WHERE b.entity = m.entity) AS time_boundary,
    m.invalid
FROM @extschema@.pg_tview_meta m
LEFT JOIN pg_catalog.pg_class c ON c.oid = m.table_oid
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_class v ON v.oid = m.view_oid;

COMMENT ON VIEW @extschema@.registry IS
'One row per registered TVIEW; stable under contract_version()';

GRANT SELECT ON @extschema@.registry TO PUBLIC;

-- Every TVIEW is re-derived inside the update, as its owner. The update does not
-- depend on what a TVIEW's owner chose: a TVIEW that cannot be re-derived keeps
-- needs_reregister (its refreshes skip and patch nothing), is marked invalid
-- (cause refused: its reads fail until pg_tviews_reregister passes) and is named
-- in a WARNING; the health check lists it as an ERROR (docs/operations/upgrade.md). A TVIEW whose
-- backing view stays locked past the session's lock_timeout (10 s when it set
-- none) is left so too: a lock never holds the update.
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
