//! Storage changes in place, and the rebuild of a TVIEW whose columns change.

use super::Declared;
use super::{invalid, pg_sys, spi};
use crate::catalog::TviewMeta;
use crate::ddl::create::{self, Compression, DataStorage, Storage};
use crate::error::{TViewError, TViewResult};
use crate::utils::ident;

/// The table's actual storage, as `tviews.registry` reports it. A TVIEW without
/// a `data` column stores no document: its `data` settings are `declared`'s.
pub(super) fn current_storage(entity: &str, declared: &Storage) -> TViewResult<Storage> {
    let row = crate::utils::spi::connect(|client| {
        let row = client
            .select(
                &format!(
                    "SELECT (options->>'logged')::boolean, (options->>'fillfactor')::integer, \
                            (options->>'data_gin_index')::boolean, \
                            options->>'data_compression', options->>'data_storage', \
                            (options->>'toast_tuple_target')::integer, \
                            options->>'tablespace', options->>'index_tablespace' \
                     FROM {}.registry WHERE entity = $1",
                    crate::utils::ext_schema()
                ),
                None,
                &[crate::utils::spi::text(entity)],
            )?
            .first();
        Ok::<_, pgrx::spi::Error>((
            row.get::<bool>(1)?,
            row.get::<i32>(2)?,
            row.get::<bool>(3)?,
            row.get::<String>(4)?,
            row.get::<String>(5)?,
            row.get::<i32>(6)?,
            row.get::<String>(7)?,
            row.get::<String>(8)?,
        ))
    })
    .map_err(|e| crate::utils::spi::catalog_error("Read TVIEW storage", &e))?;
    let (
        logged,
        fillfactor,
        data_gin_index,
        compression,
        data_storage,
        toast_tuple_target,
        tablespace,
        index_tablespace,
    ) = row;
    let placed = |name: Option<String>| {
        name.as_deref()
            .map_or(pg_sys::InvalidOid, create::tablespace_oid)
    };
    Ok(Storage {
        logged: logged.unwrap_or(true),
        fillfactor: fillfactor.unwrap_or(100),
        data_gin_index: data_gin_index.unwrap_or(false),
        data_compression: compression
            .as_deref()
            .and_then(Compression::parse)
            .unwrap_or(declared.data_compression),
        data_storage: data_storage
            .as_deref()
            .and_then(DataStorage::parse)
            .unwrap_or(declared.data_storage),
        toast_tuple_target,
        tablespace: placed(tablespace),
        index_tablespace: placed(index_tablespace),
    })
}

/// Change the storage of a TVIEW's table in place, keeping its rows.
pub(super) fn alter_storage(
    qualified_tv: &str,
    tv_name: &str,
    schema: &str,
    table: pg_sys::Oid,
    current: Storage,
    desired: Storage,
) -> TViewResult<()> {
    let placement = |s: &Storage| (s.tablespace, s.index_tablespace);
    if placement(&desired) != placement(&current) {
        // The owner keeps its TVIEW only where it may create.
        create::check_tablespaces(
            crate::owner::relation_owner(table)?,
            if desired.tablespace == current.tablespace {
                pg_sys::InvalidOid
            } else {
                desired.tablespace
            },
            if desired.index_tablespace == current.index_tablespace {
                pg_sys::InvalidOid
            } else {
                desired.index_tablespace
            },
        )?;
        create::move_relations(
            qualified_tv,
            table,
            placement(&current),
            placement(&desired),
        )?;
    }
    if desired.logged != current.logged {
        let entity = crate::catalog::TviewMeta::entity_of_table(table)?.unwrap_or_default();
        crate::lifecycle::validity::before_persistence_change(&entity, desired.logged)?;
        let persistence = if desired.logged { "LOGGED" } else { "UNLOGGED" };
        crate::utils::spi::run_ddl(&format!("ALTER TABLE {qualified_tv} SET {persistence}"))?;
        crate::lifecycle::validity::after_persistence_change(&entity, table, desired.logged)?;
    }
    if desired.fillfactor != current.fillfactor {
        if desired.fillfactor == 100 {
            crate::utils::spi::run_ddl(&format!("ALTER TABLE {qualified_tv} RESET (fillfactor)"))?;
        } else {
            crate::utils::spi::run_ddl(&format!(
                "ALTER TABLE {qualified_tv} SET (fillfactor = {})",
                desired.fillfactor
            ))?;
        }
    }
    if desired.data_compression != current.data_compression {
        desired.data_compression.check_available()?;
        crate::utils::spi::run_ddl(&format!(
            "ALTER TABLE {qualified_tv} ALTER COLUMN data SET COMPRESSION {}",
            desired.data_compression.name()
        ))?;
    }
    if desired.data_storage != current.data_storage {
        crate::utils::spi::run_ddl(&format!(
            "ALTER TABLE {qualified_tv} ALTER COLUMN data SET STORAGE {}",
            desired.data_storage.name().to_uppercase()
        ))?;
    }
    if desired.toast_tuple_target != current.toast_tuple_target {
        crate::utils::spi::run_ddl(&match desired.toast_tuple_target {
            Some(target) => {
                format!("ALTER TABLE {qualified_tv} SET (toast_tuple_target = {target})")
            }
            None => format!("ALTER TABLE {qualified_tv} RESET (toast_tuple_target)"),
        })?;
    }
    // PostgreSQL stores new values only the new way: the rows are written again,
    // so the declared storage is the one they have.
    if desired.rewrites_rows_from(&current) {
        let entity = crate::catalog::TviewMeta::entity_of_table(table)?.unwrap_or_default();
        crate::refresh::full::refill(&entity)?;
    }
    if desired.data_gin_index && !current.data_gin_index {
        let created = create::ManagedIndex::data_gin(tv_name, "data").create(schema, tv_name)?;
        crate::catalog::indexes::record(table, &created.into_iter().collect::<Vec<_>>())?;
    } else if !desired.data_gin_index && current.data_gin_index {
        // pg_tviews' GIN index on data, under whatever name it was renamed to.
        let gin = crate::utils::spi::strings(
            "SELECT ic.relname::pg_catalog.text FROM pg_catalog.pg_index i \
             JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
             JOIN pg_catalog.pg_am am ON am.oid = ic.relam AND am.amname = 'gin' \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid \
              AND a.attname = 'data' AND a.attnum = i.indkey[0] \
             WHERE i.indrelid = $1 AND i.indnatts = 1 AND i.indpred IS NULL \
               AND ic.relname = ANY ($2)",
            &[
                crate::utils::spi::oid(table),
                crate::utils::spi::text_array_of(&crate::catalog::indexes::recorded(table)?),
            ],
        )?;
        for index in &gin {
            crate::utils::spi::run_ddl(&format!(
                "DROP INDEX {}.{}",
                ident::quoted(schema),
                ident::quoted(index)
            ))?;
        }
        crate::catalog::indexes::forget(table, &gin)?;
    }
    Ok(())
}

/// Drop the TVIEW and create it again from `query`, carrying over what the table
/// had that the definition does not describe.
pub(super) fn rebuild(
    entity: &str,
    schema: &str,
    meta: &TviewMeta,
    query: &str,
    declared: Declared,
) -> TViewResult<()> {
    let tv_name = format!("tv_{entity}");
    let objects = [
        crate::utils::spi::oid(meta.tview_oid),
        crate::utils::spi::oid(meta.view_oid),
    ];

    let refusals = crate::utils::spi::strings(REBUILD_REFUSALS, &objects)?;
    if !refusals.is_empty() {
        return Err(invalid(
            "query",
            format!(
                "TVIEW {tv_name} must be rebuilt for this change, which would lose: {}. \
                 Remove them first, or keep the definition's columns and group_keys",
                refusals.join("; ")
            ),
        ));
    }

    // An invalid user index (a failed CREATE INDEX CONCURRENTLY) would be re-created
    // valid on the empty table, and a UNIQUE one then fail the fill.
    let invalid_indexes = invalid_user_indexes(meta.tview_oid)?;
    if !invalid_indexes.is_empty() {
        return Err(TViewError::WrongState {
            reason: format!(
                "TVIEW {tv_name} must be rebuilt for this change, and these indexes on it are \
                 invalid: {}. Drop or REINDEX them, then retry",
                invalid_indexes.join(", ")
            ),
        });
    }

    // What the rebuild must put back, as statements computed before the drop.
    let restore = crate::utils::spi::strings(RESTORE_STATEMENTS, &objects)?;
    let user_indexes = user_indexes(meta.tview_oid)?;
    let row_security = row_security_statements(meta.tview_oid)?;

    let owner = crate::owner::Owner::of_tview(meta)?;
    crate::ddl::drop::drop_tview(
        &format!("{}.{tv_name}", ident::quoted(schema)),
        false,
        false,
    )?;
    create::create_tview_in(
        &tv_name,
        query,
        schema,
        create::Options {
            group_keys: declared.group_keys.as_ref(),
            storage: declared.storage,
            declarations: Some(declared.declarations),
            typename: declared.typename.as_deref(),
            tiers: declared.tiers.as_ref(),
            rebuilt_for: Some(owner),
        },
    )?;

    let rebuilt = TviewMeta::load_by_entity(entity)?.ok_or_else(|| TViewError::TviewNotFound {
        name: entity.to_string(),
    })?;
    let (tv, view) = (
        format!("{}.{}", ident::quoted(schema), ident::quoted(&tv_name)),
        crate::utils::qualified_relname_from_oid(rebuilt.view_oid)?,
    );
    restore_privileges(&restore, &tv, &view)?;
    crate::ddl::privileges::follow(Some(rebuilt.tview_oid), true)?;
    recreate_user_indexes(&tv_name, user_indexes)?;
    recreate_row_security(&tv_name, row_security)?;
    create::apply_json_indexes(entity, schema, rebuilt.tview_oid, &declared.indexes)?;
    // Filled as its owner, now that the owner is back.
    crate::refresh::full::fill_empty_tview(entity)
}

/// Run the saved `restore` statements over the rebuilt table `tv` and view `view`:
/// owners first; then the new objects' default privileges give way to the saved
/// ones; then comments. The hook must not follow the table midway; the backing
/// view follows the table's owner and grants afterwards.
fn restore_privileges(restore: &[String], tv: &str, view: &str) -> TViewResult<()> {
    let _internal = crate::internal_ddl::InternalDdl::begin();
    let (owners, others): (Vec<&String>, Vec<&String>) =
        restore.iter().partition(|s| s.starts_with("ALTER "));
    for statement in owners {
        crate::utils::spi::run_ddl(statement)?;
    }
    for revoke in crate::utils::spi::strings(
        "SELECT pg_catalog.format('REVOKE ALL ON %s FROM %s', c.oid::pg_catalog.regclass, \
             CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                  ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END) \
         FROM pg_catalog.pg_class c, pg_catalog.aclexplode(c.relacl) a \
         WHERE c.oid IN ($1::pg_catalog.regclass, $2::pg_catalog.regclass) \
           AND a.grantee <> c.relowner \
         GROUP BY c.oid, a.grantee",
        &[crate::utils::spi::text(tv), crate::utils::spi::text(view)],
    )? {
        crate::utils::spi::run_ddl(&revoke)?;
    }
    for statement in others {
        crate::utils::spi::run_ddl(statement)?;
    }
    Ok(())
}

/// Re-create the user's indexes on the rebuilt `tv_name`, each in a block that
/// names the index when it no longer applies.
fn recreate_user_indexes(tv_name: &str, indexes: Vec<(String, String)>) -> TViewResult<()> {
    for (index, definition) in indexes {
        recreate(&format!("index {index}"), tv_name, &definition)?;
    }
    Ok(())
}

/// The table's row security, as statements that put it back on the rebuilt
/// table: `ENABLE` and `FORCE ROW LEVEL SECURITY`, then each policy, with its
/// name and what it says. Read before the drop.
fn row_security_statements(table: pg_sys::Oid) -> TViewResult<Vec<(String, String)>> {
    crate::utils::spi::connect(|client| {
        let mut statements = Vec::new();
        for row in client.select(
            "SELECT 'row level security', pg_catalog.format('ALTER TABLE %s %s', c.oid::pg_catalog.regclass, \
                 pg_catalog.concat_ws(', ', CASE WHEN c.relrowsecurity THEN 'ENABLE ROW LEVEL SECURITY' END, \
                                            CASE WHEN c.relforcerowsecurity THEN 'FORCE ROW LEVEL SECURITY' END)) \
             FROM pg_catalog.pg_class c \
             WHERE c.oid = $1 AND (c.relrowsecurity OR c.relforcerowsecurity) \
             UNION ALL \
             SELECT * FROM (SELECT pg_catalog.format('policy %I', p.polname), \
                    pg_catalog.format('CREATE POLICY %I ON %s AS %s FOR %s TO %s%s%s', p.polname, \
                        p.polrelid::pg_catalog.regclass, \
                        CASE WHEN p.polpermissive THEN 'PERMISSIVE' ELSE 'RESTRICTIVE' END, \
                        CASE p.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' \
                                      WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' ELSE 'ALL' END, \
                        (SELECT pg_catalog.string_agg(CASE WHEN r = 0 THEN 'PUBLIC' \
                                    ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(r)) END, \
                                    ', ' ORDER BY r) \
                         FROM pg_catalog.unnest(p.polroles) r), \
                        ' USING (' || pg_catalog.pg_get_expr(p.polqual, p.polrelid) || ')', \
                        ' WITH CHECK (' || pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid) || ')') \
             FROM pg_catalog.pg_policy p WHERE p.polrelid = $1 ORDER BY p.polname) policies",
            None,
            &[crate::utils::spi::oid(table)],
        )? {
            if let (Some(what), Some(statement)) = (row.get::<String>(1)?, row.get::<String>(2)?) {
                statements.push((what, statement));
            }
        }
        Ok::<_, spi::Error>(statements)
    })
    .map_err(|e| crate::utils::spi::catalog_error("Read the TVIEW's row security", &e))
}

/// Put the table's row security back on the rebuilt table
/// ([`row_security_statements`]); a policy naming a column the new definition
/// dropped fails, naming it.
fn recreate_row_security(tv_name: &str, statements: Vec<(String, String)>) -> TViewResult<()> {
    for (what, statement) in statements {
        recreate(&what, tv_name, &statement)?;
    }
    Ok(())
}

/// Run `definition`, which re-creates `what` on the rebuilt `tv_name`; its
/// error names both.
fn recreate(what: &str, tv_name: &str, definition: &str) -> TViewResult<()> {
    let wrapped = crate::utils::spi::connect(|client| {
        client
            .select(
                "SELECT pg_catalog.format('DO %L', pg_catalog.format(\
                     'BEGIN EXECUTE %L; EXCEPTION WHEN OTHERS THEN RAISE EXCEPTION \
                      USING MESSAGE = %L || SQLERRM, ERRCODE = SQLSTATE; END', $1, $2))",
                None,
                &[
                    crate::utils::spi::text(definition),
                    crate::utils::spi::text(format!(
                        "{what} on {tv_name} cannot be re-created after the rebuild: "
                    )),
                ],
            )?
            .first()
            .get_one::<String>()
    })
    .map_err(|e| crate::utils::spi::catalog_error("Prepare a re-creation", &e))?
    .unwrap_or_default();
    crate::utils::spi::run_ddl(&wrapped)
}

/// Why a TVIEW (`$1` its table, `$2` its backing view) cannot be rebuilt: objects
/// that depend on it, and table properties a rebuild would drop. The table's own
/// policies are not: the rebuild re-creates them ([`row_security_statements`]).
pub(super) const REBUILD_REFUSALS: &str = "\
    SELECT DISTINCT pg_catalog.pg_describe_object(d.classid, d.objid, d.objsubid) \
           || ' depends on it' \
    FROM pg_catalog.pg_depend d \
    WHERE d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
      AND d.refobjid IN ($1, $2) AND d.deptype = 'n' \
      AND NOT (d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass \
               AND (SELECT ev_class FROM pg_catalog.pg_rewrite WHERE oid = d.objid) = $2) \
      AND NOT (d.classid = 'pg_catalog.pg_constraint'::pg_catalog.regclass \
               AND (SELECT conrelid FROM pg_catalog.pg_constraint WHERE oid = d.objid) = $1) \
      AND NOT (d.classid = 'pg_catalog.pg_policy'::pg_catalog.regclass \
               AND (SELECT polrelid FROM pg_catalog.pg_policy WHERE oid = d.objid) = $1) \
  UNION ALL SELECT pg_catalog.format('trigger %I', tgname) FROM pg_catalog.pg_trigger \
    WHERE tgrelid = $1 AND NOT tgisinternal \
      AND tgfoid NOT IN (SELECT p.oid FROM pg_catalog.pg_proc p \
                         JOIN pg_catalog.pg_extension e ON e.extnamespace = p.pronamespace \
                         WHERE e.extname = 'pg_tviews' AND p.proname = 'pg_tview_guard_trigger') \
  UNION ALL SELECT pg_catalog.format('rule %I', rulename) FROM pg_catalog.pg_rewrite \
    WHERE ev_class = $1 \
  UNION ALL SELECT pg_catalog.format('membership in publication %I', p.pubname) \
    FROM pg_catalog.pg_publication_rel r JOIN pg_catalog.pg_publication p ON p.oid = r.prpubid \
    WHERE r.prrelid = $1 \
  UNION ALL SELECT 'a replica identity other than the default' FROM pg_catalog.pg_class \
    WHERE oid = $1 AND relreplident <> 'd' \
  UNION ALL SELECT pg_catalog.format('a statistics target on column %I', attname) \
    FROM pg_catalog.pg_attribute \
    WHERE attrelid = $1 AND attnum > 0 AND NOT attisdropped \
      AND COALESCE(attstattarget::integer, -1) >= 0 \
  UNION ALL SELECT pg_catalog.format('privileges on column %I', attname) \
    FROM pg_catalog.pg_attribute \
    WHERE attrelid = $1 AND attnum > 0 AND NOT attisdropped AND attacl IS NOT NULL \
  UNION ALL SELECT pg_catalog.format('statistics object %I', stxname) \
    FROM pg_catalog.pg_statistic_ext WHERE stxrelid = $1 \
  UNION ALL SELECT 'a security label' FROM pg_catalog.pg_seclabel \
    WHERE classoid = 'pg_catalog.pg_class'::pg_catalog.regclass AND objoid IN ($1, $2) \
  UNION ALL SELECT pg_catalog.format('constraint %I', conname) FROM pg_catalog.pg_constraint \
    WHERE conrelid = $1 AND contype NOT IN ('p', 'n') \
  UNION ALL SELECT pg_catalog.format('a comment on column %I', a.attname) \
    FROM pg_catalog.pg_description d JOIN pg_catalog.pg_attribute a \
      ON a.attrelid = d.objoid AND a.attnum = d.objsubid \
    WHERE d.classoid = 'pg_catalog.pg_class'::pg_catalog.regclass \
      AND d.objoid IN ($1, $2) AND d.objsubid > 0";

/// Statements that give the rebuilt table (`$1`) the owner and privileges it
/// has now, and it and its view (`$2`) their comments, in the order to run them.
/// The view's owner and privileges follow the table's.
pub(super) const RESTORE_STATEMENTS: &str = "\
    WITH objects(kind, relid) AS (VALUES ('TABLE', $1), ('VIEW', $2)) \
    SELECT statement FROM ( \
        SELECT 1 AS step, pg_catalog.format('ALTER %s %s OWNER TO %I', o.kind, \
               c.oid::pg_catalog.regclass, pg_catalog.pg_get_userbyid(c.relowner)) AS statement \
        FROM objects o JOIN pg_catalog.pg_class c ON c.oid = o.relid \
        WHERE o.kind = 'TABLE' \
          AND c.relowner <> (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = CURRENT_USER) \
      UNION ALL \
        SELECT 2, pg_catalog.format('GRANT %s ON %s TO %s%s', a.privilege_type, \
               c.oid::pg_catalog.regclass, \
               CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                    ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END, \
               CASE WHEN a.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END) \
        FROM objects o JOIN pg_catalog.pg_class c ON c.oid = o.relid, \
             pg_catalog.aclexplode(c.relacl) a \
        WHERE o.kind = 'TABLE' AND a.grantee <> c.relowner \
      UNION ALL \
        SELECT 3, pg_catalog.format('COMMENT ON %s %s IS %L', o.kind, \
               c.oid::pg_catalog.regclass, d.description) \
        FROM objects o JOIN pg_catalog.pg_class c ON c.oid = o.relid \
        JOIN pg_catalog.pg_description d ON d.objoid = c.oid \
         AND d.classoid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.objsubid = 0 \
    ) s ORDER BY step, statement";

/// The user's indexes on the TVIEW's table that are invalid, by name.
fn invalid_user_indexes(table: pg_sys::Oid) -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(
        &format!(
            "SELECT pg_catalog.quote_ident(ic.relname) FROM pg_catalog.pg_index i \
             JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
             WHERE {} AND NOT i.indisvalid ORDER BY 1",
            crate::catalog::indexes::user_index_filter()
        ),
        &[crate::utils::spi::oid(table)],
    )
}

/// Indexes a user added to the TVIEW's table (see
/// [`crate::catalog::indexes::user_index_filter`]), as `(name, definition)`.
pub(super) fn user_indexes(table: pg_sys::Oid) -> TViewResult<Vec<(String, String)>> {
    crate::utils::spi::connect(|client| {
        let mut indexes = Vec::new();
        for row in client.select(
            &format!(
                "SELECT ic.relname::text, pg_catalog.pg_get_indexdef(i.indexrelid) \
                 FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
                 WHERE {} ORDER BY 1",
                crate::catalog::indexes::user_index_filter()
            ),
            None,
            &[crate::utils::spi::oid(table)],
        )? {
            if let (Some(name), Some(definition)) = (row.get::<String>(1)?, row.get::<String>(2)?) {
                indexes.push((name, definition));
            }
        }
        Ok::<_, spi::Error>(indexes)
    })
    .map_err(|e| crate::utils::spi::catalog_error("List the TVIEW's indexes", &e))
}
