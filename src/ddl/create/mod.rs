mod derive;
mod indexes;
mod json_indexes;
mod register;
mod relations;
mod select;
mod storage;
mod tablespace;
mod tiers;

use derive::derive_as;
pub(crate) use indexes::{ManagedIndex, index_name, key_index, managed_indexes};
pub use json_indexes::JsonIndex;
pub(crate) use json_indexes::{
    apply as apply_json_indexes, declared as declared_json_indexes, present as present_json_indexes,
};
use register::Registration;
use relations::{
    create_backing_view, create_materialized_table, key_table_on_identity, populate_initial_data,
    relation_exists, relation_oid, tview_exists,
};
pub use storage::{Compression, DataStorage, Storage, TOAST_TUPLE_TARGET};
pub use tablespace::{
    check_tablespaces, index_tablespace_of, move_relations, partitioned_clause, tablespace_clause,
    tablespace_oid,
};
pub(crate) use tiers::current as current_tiers;
pub use tiers::{TIER_COLUMN, Tiers, TiersDeclared, partition_name, partition_of};

#[cfg(test)]
mod tests;

pub use select::{ViewColumns, row_id};

use super::uncascaded::Declarations;
use crate::error::{TViewError, TViewResult};
use crate::utils::log_debug;
use pgrx::prelude::*;

/// Resolve the target schema for creating TVIEW objects.
///
/// Uses `current_schema()` under the caller's `search_path`, matching standard
/// `PostgreSQL` convention for unqualified DDL statements.
pub(crate) fn current_schema() -> TViewResult<String> {
    let _caller = crate::owner::CallerPath::enter();
    crate::utils::spi::get_string("SELECT current_schema()::text")
        .map_err(|e| TViewError::CatalogError {
            operation: "Get current schema".to_string(),
            pg_error: e.to_string(),
        })?
        .ok_or_else(|| TViewError::CatalogError {
            operation: "Get current schema".to_string(),
            pg_error: "current_schema() returned NULL (no schema in search_path?)".to_string(),
        })
}

/// Create a TVIEW in `schema_name` with the given storage, as an aggregate TVIEW
/// when `group_keys` is given, and return the number of rows it was populated
/// with.
///
/// Steps: normalize and analyze the definition; create the backing view
/// `v_<entity>` and the table `tv_<entity>`; populate it; register it; install
/// triggers on its base tables.
///
/// # Errors
/// Returns an error if the TVIEW exists, the definition is invalid, or creation fails.
///
/// `options` says what it is created with and as whom ([`Options`]); a type
/// name another TVIEW's rows have is refused.
pub(crate) fn create_tview_in(
    tview_name: &str,
    select_sql: &str,
    schema_name: &str,
    options: Options<'_>,
) -> TViewResult<u64> {
    create_tview_inner(tview_name, select_sql, schema_name, options)
}

/// What a TVIEW is created with, beside its name, definition and schema.
pub(crate) struct Options<'a> {
    pub group_keys: Option<&'a super::aggregate::GroupKeys>,
    pub storage: Storage,
    /// The uncascaded policies to store; `None` stores the defaults.
    pub declarations: Option<Declarations>,
    /// The declared GraphQL type name; `None` for `PascalCase(entity)`.
    pub typename: Option<&'a str>,
    /// The table is tiered, hot and cold (ADR 0318).
    pub tiers: Option<&'a Tiers>,
    /// The owner of the TVIEW a rebuild restores, which the caller may change but
    /// need not be: the definition is analyzed as that owner, and the table is
    /// left empty for the rebuild to fill as the owner once it is restored, so the
    /// owner's view functions never run with the caller's privileges. `None`: a
    /// new TVIEW, analyzed as and filled by the creating role.
    pub rebuilt_for: Option<crate::owner::Owner>,
}

/// The creation pipeline's normalization of a definition: `SELECT *` expanded to
/// its columns, and a raw SELECT rewritten to the `pk_<entity>, id, data` shape.
/// Its output normalizes to itself.
///
/// # Errors
/// Returns an error if the definition is not one SELECT PostgreSQL can analyze.
pub(crate) fn normalize_definition(
    entity_name: &str,
    select_sql: &str,
) -> TViewResult<(String, ViewColumns)> {
    select::normalize(entity_name, select_sql)
}

/// The entity a new TVIEW `tview_name` names and its definition, normalized:
/// refused when the TVIEW exists, the definition has no `pk_<entity>` column, or
/// an aggregate's definition is no `GROUP BY` of its keys.
fn checked_definition(
    tview_name: &str,
    select_sql: &str,
    aggregate: bool,
) -> TViewResult<(String, String, ViewColumns)> {
    if tview_exists(tview_name)? {
        return Err(TViewError::RelationExists {
            name: tview_name.to_string(),
        });
    }
    // `tv_entity` or just `entity`.
    let named = tview_name.strip_prefix("tv_").unwrap_or(tview_name);
    // Read the definition's columns with PostgreSQL's parser, expand `SELECT *`
    // and rewrite a raw SELECT to the `pk_*, id, data` shape.
    let (final_select_sql, final_schema) = normalize_definition(named, select_sql)?;
    let entity = final_schema
        .entity
        .clone()
        .ok_or_else(|| TViewError::RequiredColumnMissing {
            column_name: crate::lineage::plan::key_column(named),
            context: format!(
                "the definition of tv_{named}: a TVIEW's definition outputs a pk_<entity> \
                 column, the first of which names the entity"
            ),
        })?;
    // The entity comes from a column alias of the definition: it names objects.
    crate::validation::validate_sql_identifier(&entity, "entity_name")?;
    if aggregate {
        select::check_aggregate(&final_select_sql, &entity)?;
    }
    Ok((entity, final_select_sql, final_schema))
}

/// Create the backing view `view_schema.view_name` of the TVIEW `tview`, taking
/// over a view a dropped TVIEW left behind; its OID.
fn create_backing_view_in(
    view_schema: &str,
    view_name: &str,
    tview: &str,
    definition: &str,
) -> TViewResult<pg_sys::Oid> {
    if relation_exists(view_schema, view_name)?
        && !super::drop::reclaim_leftover_view(view_schema, view_name)?
    {
        return Err(TViewError::DefinitionRefused {
            reason: format!(
                "the backing view of {tview}, {view_schema}.{view_name}, is already taken by \
                 another relation"
            ),
        });
    }
    super::in_extension_schema(|| create_backing_view(view_name, definition, view_schema))?;
    relation_oid(view_schema, view_name)
}

fn create_tview_inner(
    tview_name: &str,
    select_sql: &str,
    schema_name: &str,
    options: Options<'_>,
) -> TViewResult<u64> {
    crate::revision::check();
    // Its fill reads under the statement's snapshot, after the tables are locked.
    crate::concurrency::require_read_committed();
    log_debug!(
        "create_tview start for '{}' in schema '{}'",
        tview_name,
        schema_name
    );
    // The role the TVIEW is analyzed as: its owner-to-be, the creating role, or
    // the owner a rebuild restores.
    let Options {
        group_keys,
        storage,
        declarations,
        typename,
        tiers,
        rebuilt_for,
    } = options;
    let declarations = declarations.unwrap_or_else(Declarations::defaults);
    // It keeps the text search configuration of the session creating it.
    let owner = match rebuilt_for {
        Some(owner) => owner,
        None => crate::owner::Owner::current_user()?,
    }
    .with_text_search(crate::owner::session_text_search().as_deref());
    // Calls that register, change or drop one entity run one after the other.
    super::lock_entity(tview_name.strip_prefix("tv_").unwrap_or(tview_name));

    let (entity_name, final_select_sql, final_schema) =
        checked_definition(tview_name, select_sql, group_keys.is_some())?;
    let entity_name = entity_name.as_str();
    // Refused before anything is created or filled.
    crate::catalog::row::require_typename_free(
        entity_name,
        &crate::catalog::typename(entity_name, typename.map(str::to_string)),
    )?;

    // Derive the canonical materialized-table name: always tv_<entity>.
    // This normalises both calling conventions:
    //   pg_tviews_create('post', ...)   → tv_post
    //   pg_tviews_create('tv_post', ...) → tv_post
    let tv_table_name = format!("tv_{entity_name}");

    let schema_name = schema_name.to_string();

    // Create the backing view
    let (view_schema, view_name) = super::backing_view_name(&schema_name, &tv_table_name);
    let view_oid = create_backing_view_in(
        &view_schema,
        &view_name,
        &format!("{schema_name}.{tv_table_name}"),
        &final_select_sql,
    )?;
    // Every function the refresh runs as the owner resolves names in its own
    // schemas, never first in a writer's temporary one.
    crate::catalog::function_paths::check(view_oid, None)?;

    // Find base table dependencies, and how a write to each maps to keys,
    // from the view's query tree (ADR 0157), with the column that names the
    // TVIEW's rows (ADR 0169); and the local paths of its local tables (for an
    // aggregate TVIEW, one per declared group key).
    // Pass schema_name so the view OID lookup searches in the correct schema even when
    // current_schema() resolves to a different schema due to the database search_path.
    let base_table_oids = crate::dependency::find_base_tables(&view_name, &view_schema)?;
    let derivation = derive_as(
        owner,
        entity_name,
        group_keys,
        &base_table_oids,
        view_oid,
        &declarations,
    )?;
    let lineage = &derivation.lineage;
    check_tier_column(&tv_table_name, view_oid, tiers, lineage)?;
    // Refused before any lock: a table it may not attach refreshes to.
    let plan = crate::dependency::trigger_plan(lineage);
    crate::dependency::check_installable(&plan, &[], entity_name)?;
    // The fill reads committed rows: writes in flight to the tables whose
    // writes refresh it commit first, and none starts before the TVIEW's
    // triggers and plan are in place.
    super::lock_tables_read(&plan)?;

    // Create materialized table tv_<entity>, keyed on the identity, and its indexes.
    let indexes = create_materialized_table(
        &tv_table_name,
        &final_schema,
        &schema_name,
        &lineage.identity.name,
        storage,
        view_oid,
        tiers,
    )?;

    // A refresh reads every row of the tables the TVIEW reads: refused before
    // the fill reads them.
    crate::catalog::stopgap::check_reads(
        entity_name,
        relation_oid(&schema_name, &tv_table_name)?,
        view_oid,
        &plan
            .iter()
            .map(|&(table, _)| table.to_u32())
            .collect::<Vec<_>>(),
        &declarations.function_reads,
    )?;

    // Populate initial data, unless the caller fills the table itself as its
    // owner (a rebuild by another role).
    let rows = if rebuilt_for.is_some() {
        0
    } else {
        fill_new(
            &schema_name,
            &tv_table_name,
            view_oid,
            lineage,
            &declarations.settings,
            tiers,
        )?
    };

    // Reject a TVIEW no write can ever refresh: its definition reads no
    // table. Any table it reads, whatever it is called, maps its writes
    // to the TVIEW's keys or goes through the uncascaded policy below. The objects
    // created above roll back with the ERROR.
    if group_keys.is_none() && lineage.tables.is_empty() {
        return Err(TViewError::DefinitionRefused {
            reason: format!(
                "TVIEW '{tv_table_name}' can never be refreshed: its definition reads no table"
            ),
        });
    }

    // Report the base tables no cascade reaches under
    // the policy (`error` aborts, and the objects created above roll back with it),
    // and register the TVIEW with its plan.
    let table_oid = relation_oid(&schema_name, &tv_table_name)?;
    Registration {
        entity: entity_name,
        table_oid,
        view_oid,
        definition: &final_select_sql,
        columns: &final_schema,
        group_keys,
        derivation: &derivation,
        typename,
    }
    .write(declarations, false)?;
    crate::catalog::row::set_tiers(entity_name, tiers.map(Tiers::settled_json))?;

    finish(
        entity_name,
        table_oid,
        &indexes,
        &derivation,
        &final_select_sql,
    )?;
    Ok(rows)
}

/// Refuse a definition outputting the tier column, which is `pg_tviews`' to
/// write, and for a tiered TVIEW one reading the current time or settled paths
/// its `data` does not produce.
fn check_tier_column(
    tv_table_name: &str,
    view_oid: pg_sys::Oid,
    tiers: Option<&Tiers>,
    lineage: &crate::lineage::Lineage,
) -> TViewResult<()> {
    if crate::utils::column_types(view_oid)?
        .iter()
        .any(|(name, _)| name == TIER_COLUMN)
    {
        return Err(TViewError::DefinitionRefused {
            reason: format!(
                "the definition of {tv_table_name} outputs a column named {TIER_COLUMN}, which \
                 pg_tviews writes the tier of a tiered TVIEW's rows to: rename it"
            ),
        });
    }
    let Some(tiers) = tiers else {
        return Ok(());
    };
    // A time refresh rewrites rows outside the write path that places them.
    if !lineage.time_reads.is_empty() {
        return Err(TViewError::DefinitionRefused {
            reason: format!(
                "{tv_table_name} reads the current time, and a tiered TVIEW may not: its \
                 time refresh does not place rows in their tier. Drop option \"tiers\", or \
                 read the time from a column"
            ),
        });
    }
    tiers.check_paths(lineage.data.as_ref())
}

/// Fill a new TVIEW's table from its backing view `view_oid`: a view that may
/// return one key twice is refused first if it does, instead of failing on the primary
/// key (ADR 0216). Returns the rows written.
fn fill_new(
    schema: &str,
    table: &str,
    view_oid: pg_sys::Oid,
    lineage: &crate::lineage::Lineage,
    settings: &[(String, String)],
    tiers: Option<&Tiers>,
) -> TViewResult<u64> {
    if lineage.keys_may_repeat {
        // The current user, the creator or a replace's owner frame, owns the new
        // TVIEW: its SQL runs in that role's frame.
        // SAFETY: reads backend-global state.
        let owner = crate::owner::Owner::of_role(unsafe { pg_sys::GetUserId() });
        crate::owner::AsOwner::run(owner, |frame| {
            crate::refresh::refuse_duplicate_keys_in(
                frame,
                &format!(
                    "{}.{}",
                    crate::utils::ident::quoted(schema),
                    crate::utils::ident::quoted(table)
                ),
                &lineage.identity.name,
                &crate::utils::qualified_relname_from_oid(view_oid)?,
                "true",
                &[],
            )
        })?;
    }
    populate_initial_data(table, schema, view_oid, settings, tiers)
}

/// What follows a new TVIEW's registration: its indexes recorded, its backing
/// view given the table's readers, its rows marked trusted, the triggers on the
/// tables it reads, the caches dropped, the audit entry.
fn finish(
    entity: &str,
    table_oid: pg_sys::Oid,
    indexes: &[String],
    derivation: &derive::Derivation,
    definition: &str,
) -> TViewResult<()> {
    crate::catalog::indexes::record(table_oid, indexes)?;
    // Filled: from now on, only pg_tviews writes it (D14).
    crate::guard::install(table_oid)?;
    // Whoever reads the TVIEW's table reads its backing view.
    super::privileges::follow(Some(table_oid), false)?;
    // Filled in this transaction (or by the caller, before it commits): an
    // UNLOGGED table's rows can be trusted until a reset.
    crate::lifecycle::validity::mark(entity, table_oid)?;
    // Triggers on the tables it reads, as their lineage needs them: base tables,
    // and other TVIEWs' tables it maps like them.
    let plan = crate::dependency::trigger_plan(&derivation.lineage);
    crate::dependency::sync_tables(&plan.iter().map(|&(table, _)| table).collect::<Vec<_>>())?;
    crate::cache::invalidate_all();
    check_row_security(entity)?;
    refuse_unlogged_reads(Some(entity))?;
    crate::audit::log_create(entity, definition)
}

/// Refuse `entity`'s TVIEW, as registered now, while row security applies on a
/// table it reads to a role it reads that table as
/// ([`crate::catalog::stopgap::check_row_security`]).
///
/// # Errors
/// That refusal, or a failed catalog read.
pub(crate) fn check_row_security(entity: &str) -> TViewResult<()> {
    match crate::catalog::TviewMeta::load_by_entity(entity)? {
        Some(meta) => crate::catalog::stopgap::check_row_security(&meta),
        None => Ok(()),
    }
}

/// Re-derive and replace the metadata of an existing TVIEW from `definition`,
/// with the same analysis as `create_tview_in`, and return the base tables its
/// backing view reads. Used when a column rename has changed the text that
/// defines the backing view, and by `pg_tviews_reregister()`; the relations
/// themselves are unchanged.
///
/// # Errors
/// Returns an error if the definition cannot be analyzed or the catalog update fails.
pub fn reregister_metadata(
    entity_name: &str,
    definition: &str,
) -> TViewResult<crate::dependency::TriggerPlan> {
    // What is derived here runs as the owner later: nothing in it depends on
    // the search_path of the role whose DDL re-derives it.
    let _path = crate::owner::CatalogPath::pin();
    let meta = crate::catalog::TviewMeta::load_to_rederive(entity_name)
        .map_err(|e| TViewError::CatalogError {
            operation: format!("Read the metadata of tv_{entity_name}"),
            pg_error: e.to_string(),
        })?
        .ok_or_else(|| TViewError::TviewNotFound {
            name: entity_name.to_string(),
        })?;
    let view_oid = meta.view_oid;
    select::check_one_select(definition)?;
    // The backing view has the definition's columns: read them there, not from
    // the text, which the current search_path may resolve differently.
    let schema = ViewColumns::classify(crate::utils::column_types(view_oid)?);
    let (view_schema, view_name) = super::relation_name(view_oid)?;
    let base_table_oids = crate::dependency::find_base_tables(&view_name, &view_schema)?;
    let group_keys = stored_group_keys(entity_name)?;
    // The stored policies hold; an `error` table no cascade reaches aborts the
    // re-registration (and the ALTER that caused it).
    let declarations = Declarations::of(&meta);
    // Analyzed as the TVIEW's owner, whoever re-derives it: planning its mapping
    // queries runs the owner's functions.
    // It keeps its text search configuration; one registered without takes the
    // session's.
    let owner = crate::owner::Owner::of_tview(&meta)?;
    let owner = match owner.text_search() {
        Some(_) => owner,
        None => owner.with_text_search(crate::owner::session_text_search().as_deref()),
    };
    let derivation = derive_as(
        owner,
        entity_name,
        group_keys.as_ref(),
        &base_table_oids,
        view_oid,
        &declarations,
    )?;
    // The registered table, by OID: whatever its name now, and whatever
    // relation now has the name it was created with.
    key_table_on_identity(meta.tview_oid, &derivation.lineage.identity.name)?;
    Registration {
        entity: entity_name,
        table_oid: meta.tview_oid,
        view_oid,
        definition,
        columns: &schema,
        group_keys: group_keys.as_ref(),
        derivation: &derivation,
        typename: crate::catalog::row::typename(entity_name)?.as_deref(),
    }
    .write(declarations, true)?;
    crate::cache::invalidate_all();
    check_row_security(entity_name)?;
    refuse_unlogged_reads(Some(entity_name))?;
    Ok(crate::dependency::trigger_plan(&derivation.lineage))
}

/// Re-derive `entity`'s metadata from its stored definition and make its
/// base-table triggers match what that definition reads.
///
/// # Errors
/// Returns an error if the TVIEW is not registered, the caller does not own it,
/// or the definition cannot be analyzed.
pub fn reregister_tview(entity: &str) -> TViewResult<()> {
    // Ownership first: a role that may not re-register the TVIEW takes no lock.
    let meta = crate::catalog::TviewMeta::load_to_rederive(entity)?.ok_or_else(|| {
        TViewError::TviewNotFound {
            name: entity.to_string(),
        }
    })?;
    crate::owner::require_owner(meta.tview_oid, &format!("tv_{entity}"))?;
    // Re-deriving plans the definition and reads no row, so a read its owner may
    // no longer make would fail only at the next refresh: refused here instead.
    let lacking = crate::catalog::owner_reads::lacking(&meta)?;
    if !lacking.is_empty() {
        return Err(TViewError::PermissionDenied {
            reason: format!(
                "the roles reading for it may no longer read what they read: tv_{entity} ({}); \
                 grant each privilege named, or drop the TVIEW",
                lacking.join("; ")
            ),
        });
    }
    rederive(entity)
}

/// Re-derive `entity`'s metadata from its stored definition and make its
/// base-table triggers match, for a caller whose right to it was checked.
///
/// # Errors
/// Returns an error if the TVIEW is not registered or the definition cannot be
/// analyzed.
pub(crate) fn rederive(entity: &str) -> TViewResult<()> {
    super::lock_entity(entity);
    let (definition, _) = crate::catalog::row::definition_and_schema(entity)?;
    let Some(definition) = definition else {
        return Err(TViewError::TviewNotFound {
            name: entity.to_string(),
        });
    };
    let read_before = crate::catalog::readers::tables_of(entity)?;
    let plan = reregister_metadata(entity, &definition)?;
    crate::dependency::sync_read_tables(&plan, &read_before, entity)?;
    if let Some(meta) = crate::catalog::TviewMeta::load_to_rederive(entity)? {
        // Its backing view is its owner's alone, whatever was granted on it before.
        super::privileges::follow(Some(meta.tview_oid), false)?;
        crate::guard::install(meta.tview_oid)?;
        warn_function_paths(entity, &meta)?;
    }
    crate::catalog::row::clear_needs_reregister(entity)
}

/// Warn about the functions `entity`'s refresh runs whose `search_path` does not
/// end in `pg_temp`: a TVIEW registered before they were refused keeps working,
/// and the health check's `function_paths` component reports it.
fn warn_function_paths(entity: &str, meta: &crate::catalog::TviewMeta) -> TViewResult<()> {
    for issue in crate::catalog::function_paths::issues(meta.view_oid, Some(meta.tview_oid))? {
        pgrx::warning!(
            "pg_tviews: tv_{entity} runs {}, whose search_path ({}) does not end in pg_temp; \
             set it with ALTER FUNCTION … SET search_path = {}",
            issue.function,
            issue.path,
            issue.fix
        );
    }
    Ok(())
}

/// The `group_keys` of an aggregate TVIEW, `None` for any other.
///
/// # Errors
/// A [`TViewError::CatalogError`] naming the entity when the catalog cannot be
/// read or the stored keys do not decode: never read as "not an aggregate".
pub(crate) fn stored_group_keys(
    entity_name: &str,
) -> TViewResult<Option<super::aggregate::GroupKeys>> {
    crate::catalog::row::group_keys(entity_name)?
        .map(|keys| {
            serde_json::from_value(keys).map_err(|e| TViewError::CatalogError {
                operation: format!("Read the group keys of tv_{entity_name}"),
                pg_error: e.to_string(),
            })
        })
        .transpose()
}

/// The plan registering `view_oid` as the TVIEW of `entity` would store, with the
/// default options, without creating anything (the plan-snapshot tests).
///
/// # Errors
/// What registration would refuse the view with.
pub(crate) fn plan_of(entity: &str, view_oid: pgrx::pg_sys::Oid) -> TViewResult<serde_json::Value> {
    let base_tables = crate::dependency::base_tables_of(view_oid)?;
    let derivation = derive_as(
        crate::owner::Owner::current_user()?,
        entity,
        None,
        &base_tables,
        view_oid,
        &Declarations::defaults(),
    )?;
    serde_json::to_value(&derivation.plan).map_err(|e| crate::TViewError::CatalogError {
        operation: format!("Encode the plan of tv_{entity}"),
        pg_error: e.to_string(),
    })
}

/// Refuse a LOGGED TVIEW reading an UNLOGGED relation: a table, a partition
/// of a root it reads, or another TVIEW's table. A crash or a promotion
/// empties that relation without firing a trigger, and the TVIEW would keep
/// rows whose sources are gone. An UNLOGGED TVIEW is emptied with it, and the
/// next write refills it. Checks `entity`'s TVIEW, or every TVIEW when `None`
/// (after DDL that may have made a relation UNLOGGED: the statement fails).
///
/// # Errors
/// [`crate::TViewError::DefinitionRefused`] naming the TVIEW and the relation;
/// a failed catalog read.
pub(crate) fn refuse_unlogged_reads(entity: Option<&str>) -> TViewResult<()> {
    let (Some(tview), Some(relation)) = crate::catalog::queries::unlogged_read(entity)? else {
        return Ok(());
    };
    Err(crate::TViewError::DefinitionRefused {
        reason: format!(
            "{tview} is LOGGED and reads {relation}, which is UNLOGGED: a crash or a promotion \
             empties {relation} without firing a trigger, and {tview} would keep rows whose \
             sources are gone. Make {relation} LOGGED, or create {tview} with \
             options => '{{\"logged\": false}}'"
        ),
    })
}
