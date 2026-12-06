//! `pg_tviews_create_or_replace()`: create a TVIEW, or bring an existing one to a
//! definition and storage options with the smallest change (ADR 0136
//! Decision 5).
//!
//! The options passed are the whole declaration: an option not passed is at its
//! default (ADR 0220), whatever the TVIEW had.
//!
//! - **created**: the TVIEW did not exist.
//! - **unchanged**: the definition and the options match what exists.
//! - **altered**: only options other than `group_keys` differ; changed in place,
//!   rows kept.
//! - **replaced**: the definition differs but produces the same columns, and
//!   `group_keys` is the same; the backing view is replaced and the rows reconciled
//!   in place, touching only rows that change.
//! - **rebuilt**: the columns or `group_keys` differ; the TVIEW is dropped and
//!   created again, with its owner, privileges, comment and user indexes carried
//!   over. Refused when something depends on it or it has what a
//!   rebuild cannot carry.
//!
//! The DDL runs as the caller; replacing an existing TVIEW requires owning it.

use super::create;
use super::uncascaded::{Declarations, TimeRefresh};
use crate::catalog::TviewMeta;
use crate::catalog::resolve::{self, Name};
use crate::error::{TViewError, TViewResult};
use crate::utils::ident;
use pgrx::prelude::*;

mod options;
mod rebuild;

use options::invalid;
pub(crate) use options::{Declared, Options, parse_options};
use rebuild::{alter_storage, rebuild};

/// Create `name` from `query`, or bring the existing TVIEW to it.
///
/// # Errors
/// Returns an error for invalid options or names, a definition that does not
/// analyze or is keyed on another entity, a caller that does not own the TVIEW, or
/// a rebuild that is refused or fails.
pub(crate) fn create_or_replace(
    name: &str,
    query: &str,
    options: &serde_json::Value,
) -> TViewResult<&'static str> {
    crate::concurrency::require_read_committed();
    let Name { schema, entity } = resolve::parse(name)?;
    let options = parse_options(options)?;
    let declares_time = matches!(options.time_refresh, Some(TimeRefresh::External { .. }));
    let tv_name = format!("tv_{entity}");
    // A role that may not replace it takes no lock; checked again under the lock.
    if let Some(meta) = TviewMeta::load_by_entity(&entity)? {
        crate::owner::require_owner(meta.tview_oid, &tv_name)?;
    }
    super::lock_entity(&entity);

    let declared = options.resolve()?;
    let registered = resolve::registered_schema(&entity)?;

    let Some(meta) = TviewMeta::load_by_entity(&entity)? else {
        let schema = match schema {
            Some(schema) => schema,
            None => create::current_schema()?,
        };
        create_new(&entity, &schema, query, &declared)?;
        return Ok("created");
    };

    // An entity names one TVIEW in the whole database: unqualified, the name is
    // that TVIEW wherever it lives; qualified, the schema must be its own.
    let schema = match (schema, registered) {
        (None, Some(registered)) => registered,
        (Some(schema), Some(registered)) if schema == registered => schema,
        (Some(schema), registered) => {
            let registered = registered.unwrap_or_default();
            return Err(invalid(
                "tview",
                format!(
                    "TVIEW {entity} is registered in schema {registered}, not {schema}: an \
                     entity names one TVIEW in the whole database"
                ),
            ));
        }
        (None, None) => create::current_schema()?,
    };
    crate::owner::require_owner(meta.tview_oid, &tv_name)?;

    let qualified_tv = crate::utils::qualified_relname_from_oid(meta.tview_oid)?;
    let qualified_view = crate::utils::qualified_relname_from_oid(meta.view_oid)?;
    crate::utils::spi::run_ddl(&format!(
        "LOCK TABLE {qualified_tv}, {qualified_view} IN ACCESS SHARE MODE"
    ))?;

    let (normalized_sql, normalized) = create::normalize_definition(&entity, query)?;
    check_key(&entity, &normalized)?;
    let comparison = compare_definition(&entity, meta.view_oid, &normalized_sql)?;
    let current = current_options(&entity, &meta, &declared.storage)?;
    // Options other than the definition's own (storage, declarations, type name,
    // indexes) change in place.
    let alter = |current: &Declared| -> TViewResult<()> {
        if declared.storage != current.storage {
            alter_storage(
                &qualified_tv,
                &tv_name,
                &schema,
                meta.tview_oid,
                current.storage,
                declared.storage,
            )?;
        }
        if declared.typename != current.typename {
            crate::catalog::row::set_typename(&entity, declared.typename.as_deref())?;
        }
        if declared.indexes != current.indexes {
            create::apply_json_indexes(&entity, &schema, meta.tview_oid, &declared.indexes)?;
        }
        Ok(())
    };

    // The user triggers on the TVIEW's table run in its refresh, as its owner,
    // as do the functions its definition calls.
    crate::catalog::function_paths::check(meta.view_oid, Some(meta.tview_oid))?;
    let rewrite = declared.rewrites(&current);
    if comparison.same_view && declared.group_keys == current.group_keys && !rewrite {
        let retyped = retype_drifted_columns(&entity, &meta, &qualified_tv)?;
        let same_declarations = declared.declarations.stored() == current.declarations;
        if declared.storage == current.storage
            && same_declarations
            && declared.typename == current.typename
            && declared.indexes == current.indexes
        {
            return Ok(if retyped { "altered" } else { "unchanged" });
        }
        alter(&current)?;
        if !same_declarations {
            // The stored policies are re-checked by a re-registration, which also
            // brings the triggers in line: `error` still refuses a TVIEW with
            // tables no cascade reaches.
            declared.declarations.store(&entity)?;
            create::reregister_tview(&entity)?;
            if declared.declarations.settings != current.declarations.settings {
                // Its rows are computed again under the settings it now pins.
                let meta = TviewMeta::load_by_entity(&entity)?.ok_or_else(|| {
                    TViewError::TviewNotFound {
                        name: entity.clone(),
                    }
                })?;
                crate::owner::AsOwner::run(crate::owner::Owner::of_tview(&meta)?, |frame| {
                    crate::refresh::full::reconcile(frame, &entity, &meta)
                })?;
            }
        }
        check_time_declared(&entity, declares_time)?;
        return Ok("altered");
    }
    declared.declarations.store(&entity)?;
    if !rewrite
        && comparison.same_columns
        && declared.group_keys == current.group_keys
        && same_table_key(meta.tview_oid, comparison.identity.as_deref())?
    {
        replace_in_place(
            &entity,
            &meta,
            &qualified_view,
            &normalized_sql,
            &comparison.base_tables,
        )?;
        crate::catalog::function_paths::check(meta.view_oid, Some(meta.tview_oid))?;
        retype_drifted_columns(&entity, &meta, &qualified_tv)?;
        alter(&current)?;
        check_time_declared(&entity, declares_time)?;
        return Ok("replaced");
    }

    rebuild(&entity, &schema, &meta, query, declared)?;
    check_time_declared(&entity, declares_time)?;
    Ok("rebuilt")
}

/// `entity`'s options as they are. A TVIEW without a `data` column stores no
/// document: its `data` settings are `declared`'s.
fn current_options(
    entity: &str,
    meta: &TviewMeta,
    declared: &create::Storage,
) -> TViewResult<Declared> {
    Ok(Declared {
        storage: rebuild::current_storage(entity, declared)?,
        group_keys: create::stored_group_keys(entity)?,
        declarations: Declarations::of(meta),
        typename: crate::catalog::row::typename(entity)?,
        indexes: create::present_json_indexes(entity, meta.tview_oid)?,
        tiers: create::current_tiers(entity, meta.tview_oid)?,
    })
}

/// Refuse `time_refresh` passed for a TVIEW whose definition, as registered,
/// reads no time: the declaration would never apply. A re-registration
/// keeps a stored one silently.
fn check_time_declared(entity: &str, declared: bool) -> TViewResult<()> {
    if !declared {
        return Ok(());
    }
    let dependent = crate::catalog::row::time_dependent(entity)?;
    if dependent {
        Ok(())
    } else {
        Err(invalid(
            "time_refresh",
            format!(
                "tv_{entity} declares time_refresh, but its definition reads no time: remove it"
            ),
        ))
    }
}

/// Give each column of the TVIEW the type of its backing view's column where the
/// two differ (a TVIEW created before its columns kept the view's types stored
/// enums, domains and composites as `text` and dropped typmods). The convention
/// columns, whose fixed types are by design, are left alone. Each column is
/// converted with a cast; one that fails aborts the replace, naming the column.
/// Returns whether a column changed.
fn retype_drifted_columns(entity: &str, meta: &TviewMeta, qualified_tv: &str) -> TViewResult<bool> {
    let stored: std::collections::HashMap<String, String> =
        crate::utils::column_types(meta.tview_oid)?
            .into_iter()
            .collect();
    let pk = crate::lineage::plan::key_column(entity);
    let mut retyped = false;
    for (column, view_type) in crate::utils::column_types(meta.view_oid)? {
        if column == pk
            || column == "id"
            || column == "data"
            || stored.get(&column).is_none_or(|t| *t == view_type)
        {
            continue;
        }
        let qi = ident::quoted(&column);
        crate::utils::spi::run_ddl(&format!(
            "ALTER TABLE {qualified_tv} ALTER COLUMN {qi} TYPE {view_type} USING {qi}::{view_type}"
        ))
        .map_err(|e| {
            invalid(
                "query",
                format!("cannot convert column {column} of {qualified_tv} to {view_type}: {e}"),
            )
        })?;
        retyped = true;
    }
    Ok(retyped)
}

/// What [`create_only`] found.
pub(crate) enum Created {
    /// Created, with this many rows.
    Rows(u64),
    /// The TVIEW existed and `IF NOT EXISTS` was given: nothing was done.
    Skipped,
    /// The TVIEW exists.
    Exists(String),
}

/// Create `name` from `query` with `CREATE TABLE AS` semantics: an existing TVIEW
/// is not replaced. `pg_tviews_create()` and an intercepted `CREATE TABLE tv_* AS`
/// run this code, which is the create path of [`create_or_replace`].
///
/// # Errors
/// Returns an error for an invalid name, a definition that does not analyze or is
/// keyed on another entity, or a failed creation.
pub(crate) fn create_only(
    name: &str,
    query: &str,
    options: Options,
    if_not_exists: bool,
) -> TViewResult<Created> {
    let Name { schema, entity } = resolve::parse(name)?;
    let existing = || -> TViewResult<Option<Created>> {
        Ok(TviewMeta::load_by_entity(&entity)?.map(|_| {
            if if_not_exists {
                notice!("TVIEW tv_{entity} already exists, skipping");
                Created::Skipped
            } else {
                Created::Exists(format!("tv_{entity}"))
            }
        }))
    };
    // An existing TVIEW is answered without the lock; checked again under it.
    if let Some(created) = existing()? {
        return Ok(created);
    }
    super::lock_entity(&entity);
    if let Some(created) = existing()? {
        return Ok(created);
    }
    let schema = match schema {
        Some(schema) => schema,
        None => create::current_schema()?,
    };
    create_new(&entity, &schema, query, &options.resolve()?).map(Created::Rows)
}

/// Create `entity`'s TVIEW in `schema` as `declared`.
fn create_new(entity: &str, schema: &str, query: &str, declared: &Declared) -> TViewResult<u64> {
    let (_, normalized) = create::normalize_definition(entity, query)?;
    check_key(entity, &normalized)?;
    let rows = create::create_tview_in(
        &format!("tv_{entity}"),
        query,
        schema,
        create::Options {
            group_keys: declared.group_keys.as_ref(),
            storage: declared.storage,
            declarations: Some(declared.declarations.clone()),
            typename: declared.typename.as_deref(),
            tiers: declared.tiers.as_ref(),
            rebuilt_for: None,
        },
    )?;
    if !declared.indexes.is_empty() {
        let table = TviewMeta::load_by_entity(entity)?
            .ok_or_else(|| crate::error::TViewError::TviewNotFound {
                name: entity.to_string(),
            })?
            .tview_oid;
        create::apply_json_indexes(entity, schema, table, &declared.indexes)?;
    }
    check_time_declared(
        entity,
        matches!(
            declared.declarations.time_refresh,
            TimeRefresh::External { declared: true }
        ),
    )?;
    Ok(rows)
}

/// The TVIEW's name must match the key its definition produces.
fn check_key(entity: &str, normalized: &create::ViewColumns) -> TViewResult<()> {
    match normalized.entity.as_deref() {
        Some(keyed) if keyed == entity => Ok(()),
        Some(keyed) => Err(invalid(
            "tview",
            format!(
                "TVIEW tv_{entity} does not match its definition, which is keyed on pk_{keyed}"
            ),
        )),
        None => Err(invalid(
            "query",
            format!("the definition of tv_{entity} has no pk_{entity} column"),
        )),
    }
}

/// Whether the new definition's identity (`key`, ADR 0169) is the column the
/// table's primary key is on now.
fn same_table_key(table: pg_sys::Oid, key: Option<&str>) -> TViewResult<bool> {
    let current = crate::utils::spi::strings(
        "SELECT a.attname::text FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid \
          AND a.attnum = ANY (i.indkey) \
         WHERE i.indrelid = $1 AND i.indisprimary \
           AND NOT ($2 AND a.attname = 'tviews_tier')",
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::boolean(crate::catalog::queries::is_tiered_table(table)?),
        ],
    )?;
    Ok(key.is_some_and(|key| current == [key]))
}

/// How a new definition compares with a TVIEW's backing view.
struct Comparison {
    /// Rendered by `pg_get_viewdef` like the backing view: layout, comments and
    /// keyword case ignored, name resolution seen.
    same_view: bool,
    /// Same column names and types, in the same order.
    same_columns: bool,
    /// Ordinary and partitioned tables the new definition reads, through views.
    base_tables: Vec<pg_sys::Oid>,
    /// The column that names the new definition's rows; `None` when it has none
    /// (creating it raises why).
    identity: Option<String>,
}

/// Compare `definition` with the backing view `view_oid` through a temporary view.
/// An invalid definition raises its error.
fn compare_definition(
    entity: &str,
    view_oid: pg_sys::Oid,
    definition: &str,
) -> TViewResult<Comparison> {
    {
        let _caller = crate::owner::CallerPath::enter();
        crate::utils::spi::run_ddl(&format!(
            "CREATE TEMP VIEW pg_tviews_candidate AS {definition}"
        ))?;
    }
    let (same_view, same_columns) = crate::utils::spi::connect(|client| {
        client
            .select(
                "WITH candidate AS (SELECT 'pg_temp.pg_tviews_candidate'::pg_catalog.regclass AS c) \
                 SELECT pg_catalog.pg_get_viewdef(c) = pg_catalog.pg_get_viewdef($1), \
                        (SELECT pg_catalog.array_agg(a.attname::text || ' ' \
                                || pg_catalog.format_type(a.atttypid, a.atttypmod) ORDER BY a.attnum) \
                         FROM pg_catalog.pg_attribute a \
                         WHERE a.attrelid = c AND a.attnum > 0 AND NOT a.attisdropped) \
                      = (SELECT pg_catalog.array_agg(a.attname::text || ' ' \
                                || pg_catalog.format_type(a.atttypid, a.atttypmod) ORDER BY a.attnum) \
                         FROM pg_catalog.pg_attribute a \
                         WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped) \
                 FROM candidate",
                None,
                &[crate::utils::spi::oid(view_oid)],
            )?
            .first()
            .get_two::<bool, bool>()
    })
    .map_err(|e| crate::utils::spi::catalog_error("Compare TVIEW definitions", &e))?;
    let base_tables = crate::utils::spi::oids(
        &format!(
            "{} SELECT DISTINCT r.relid FROM reads r WHERE r.relkind IN ('r', 'p')",
            crate::lineage::reads::view_reads_cte(
                "SELECT $1::pg_catalog.regclass::pg_catalog.oid, \
                        $1::pg_catalog.regclass::pg_catalog.oid, 0"
            )
        ),
        &[crate::utils::spi::text("pg_temp.pg_tviews_candidate")],
    )?;
    let candidate = crate::utils::spi::oids(
        "SELECT 'pg_temp.pg_tviews_candidate'::pg_catalog.regclass::pg_catalog.oid",
        &[],
    )?;
    let identity = candidate
        .first()
        .and_then(|&oid| crate::lineage::view_identity(entity, oid).ok())
        .map(|identity| identity.name);
    crate::utils::spi::run_ddl("DROP VIEW pg_temp.pg_tviews_candidate")?;
    Ok(Comparison {
        same_view: same_view == Some(true),
        same_columns: same_columns == Some(true),
        base_tables,
        identity,
    })
}

/// Replace the backing view with `definition`, which has its columns, and bring
/// the TVIEW and the TVIEWs that read its view to it in place: each is
/// re-registered and its rows reconciled, as its owner, writing only rows that
/// change. The tables, their indexes, privileges and dependents stay.
fn replace_in_place(
    entity: &str,
    meta: &TviewMeta,
    qualified_view: &str,
    definition: &str,
    new_base_tables: &[pg_sys::Oid],
) -> TViewResult<()> {
    let dependents = crate::catalog::queries::readers_of(entity, meta.view_oid, meta.tview_oid)?;

    // Writers lock a base table, then the TVIEW tables their flush writes: take
    // the same order. SHARE on a table read, before or after, holds its writers
    // off until the transaction ends; EXCLUSIVE on the TVIEW tables lets readers
    // go on, and holds off the flush of every write to a table left unlocked.
    // Each as the table's owner: SHARE needs more than SELECT. Only tables the
    // caller may attach triggers to are locked: another role's table, read by a
    // dependent, is not the caller's to hold.
    let mut entities = vec![entity.to_string()];
    entities.extend(dependents.iter().map(|(dependent, _)| dependent.clone()));
    let tv_tables: Vec<pg_sys::Oid> = std::iter::once(meta.tview_oid)
        .chain(dependents.iter().map(|&(_, table)| table))
        .collect();
    let read = crate::utils::spi::oids(
        &format!(
            "SELECT DISTINCT r.relid FROM {}.reads r \
             JOIN pg_catalog.pg_class c ON c.oid = r.relid AND c.relkind IN ('r', 'p') \
             WHERE r.entity = ANY ($1)",
            crate::utils::ext_schema()
        ),
        &[crate::utils::spi::text_array_of(&entities)],
    )?;
    // A table the new definition reads that the caller may not attach work to
    // is refused below if it needs triggers.
    let mut read_tables = Vec::new();
    for &table in read.iter().chain(new_base_tables) {
        if !tv_tables.contains(&table) && crate::visibility::caller_may_trigger(table) {
            read_tables.push(table);
        }
    }
    read_tables.sort_unstable_by_key(|table| table.to_u32());
    read_tables.dedup();
    for &table in &read_tables {
        super::lock_as_owner(table, "SHARE")?;
    }
    for &table in &tv_tables {
        super::lock_as_owner(table, "EXCLUSIVE")?;
    }

    super::in_extension_schema(|| {
        let _caller = crate::owner::CallerPath::enter();
        crate::utils::spi::run_ddl(&format!(
            "CREATE OR REPLACE VIEW {qualified_view} AS {definition}"
        ))
    })?;
    let read_before = crate::catalog::readers::tables_of(entity)?;
    let reads = create::reregister_metadata(entity, definition)?;
    crate::dependency::sync_read_tables(&reads, &read_before, entity)?;
    // The rows are recomputed as the TVIEW's owner, as every refresh is, in its
    // frame as now registered (the settings option it now declares).
    crate::owner::AsOwner::run(crate::owner::Owner::of_entity(entity)?, |frame| {
        crate::refresh::full::reconcile(frame, entity, meta)
    })?;

    // A TVIEW reading this one is re-derived and recomputed as its own owner,
    // whose triggers on the tables it reads they are.
    for (dependent, _) in &dependents {
        // Its own owner, with its own text search configuration.
        let owner = crate::owner::Owner::of_entity(dependent)?;
        crate::owner::AsOwner::run(owner, |frame| {
            create::rederive(dependent)?;
            let meta =
                TviewMeta::load_by_entity(dependent)?.ok_or_else(|| TViewError::TviewNotFound {
                    name: dependent.clone(),
                })?;
            crate::refresh::full::reconcile(frame, dependent, &meta)
        })?;
    }
    // The rows recomputed above queued refreshes of the TVIEWs embedding them:
    // they are applied now, as after any write, not left to a commit that may
    // run no flush.
    crate::flush::flush_refresh_queue()
}

#[cfg(test)]
mod tests {
    use super::parse_options;

    #[test]
    fn test_parse_options_rejects_unknown_and_mistyped() {
        let unknown = parse_options(&serde_json::json!({"colour": "red"})).unwrap_err();
        assert!(unknown.to_string().contains("unknown option \"colour\""));
        assert!(parse_options(&serde_json::json!({"fillfactor": "85"})).is_err());
        assert!(parse_options(&serde_json::json!({"fillfactor": 5})).is_err());
        assert!(parse_options(&serde_json::json!({"logged": 1})).is_err());
        assert!(parse_options(&serde_json::json!({"group_keys": {}})).is_err());
        assert!(parse_options(&serde_json::json!([])).is_err());
    }

    #[test]
    fn test_parse_options_group_keys_null_is_plain() {
        let options = parse_options(&serde_json::json!({"group_keys": null})).unwrap();
        assert_eq!(options.group_keys, None);
    }

    #[test]
    fn test_parse_options_tablespaces() {
        let options =
            parse_options(&serde_json::json!({"tablespace": "hdd", "index_tablespace": null}))
                .unwrap();
        assert_eq!(options.tablespace.as_deref(), Some("hdd"));
        assert_eq!(options.index_tablespace, None);
        assert!(parse_options(&serde_json::json!({"tablespace": ""})).is_err());
        assert!(parse_options(&serde_json::json!({"index_tablespace": 1})).is_err());
    }

    #[test]
    fn test_parse_options_typename() {
        let options = parse_options(&serde_json::json!({"typename": "BlogPost"})).unwrap();
        assert_eq!(options.typename.as_deref(), Some("BlogPost"));
        assert_eq!(
            parse_options(&serde_json::json!({"typename": null}))
                .unwrap()
                .typename,
            None
        );
        assert!(parse_options(&serde_json::json!({"typename": "blog-post"})).is_err());
        assert!(parse_options(&serde_json::json!({"typename": "9Lives"})).is_err());
    }

    #[test]
    fn test_parse_options_settings() {
        let options =
            parse_options(&serde_json::json!({"settings": {"app.locale": "fr-FR"}})).unwrap();
        assert_eq!(
            options.settings,
            Some(vec![("app.locale".to_string(), "fr-FR".to_string())])
        );
        for refused in [
            serde_json::json!({"settings": {"work_mem": "1MB"}}),
            serde_json::json!({"settings": {"pg_tviews.direct_patch_enabled": "off"}}),
            serde_json::json!({"settings": {"app.": "x"}}),
            serde_json::json!({"settings": {"app.9x": "x"}}),
            serde_json::json!({"settings": {"app.locale": 1}}),
            serde_json::json!({"settings": ["app.locale"]}),
        ] {
            assert!(parse_options(&refused).is_err(), "{refused}");
        }
    }
}
