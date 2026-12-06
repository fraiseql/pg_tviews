//! DDL Operations: TVIEW Creation and Management
//!
//! This module handles Data Definition Language operations for TVIEWs:
//! - **CREATE TABLE tv_ AS SELECT**: Parses SQL, creates metadata, sets up triggers
//! - **DROP TABLE tv_***: Cleans up metadata, removes triggers and views
//! - **Validation**: Ensures TVIEW names and SQL are valid
//!
//! ## Architecture
//!
//! DDL operations follow this sequence:
//! 1. Parse and validate TVIEW name (`tv_*` format)
//! 2. Analyze SELECT statement for column types and dependencies
//! 3. Create metadata entries in `pg_tview_meta`
//! 4. Set up triggers on base tables for change tracking
//! 5. Create the actual view with refresh triggers

pub mod aggregate;
pub mod create;
pub mod drop;
pub(crate) mod privileges;
pub mod rename;
pub mod replace;
pub(crate) mod uncascaded;

pub use drop::drop_tview;

use crate::error::{TViewError, TViewResult};
use pgrx::prelude::*;

/// Schema and name of the backing view of the TVIEW whose table is
/// `schema.table`: `tviews.<schema>__<table>`, fitted to 63 bytes. The
/// application's schema holds only its own objects, among them its `v_<entity>`
/// query view. This is the only place a backing view's name is built; everything
/// else finds it by OID (`pg_tview_meta.view_oid`).
pub(crate) fn backing_view_name(schema: &str, table: &str) -> (String, String) {
    (
        crate::utils::ext_schema().to_string(),
        crate::utils::fit_identifier(format!("{schema}__{table}")),
    )
}

/// The TVIEWs refused now because row security applies to a role one reads a
/// table as ([`crate::catalog::stopgap::check_row_security`]), with the refusal.
/// A catalog that cannot be read lists none: the refresh entry points refuse.
pub(crate) fn row_security_refusals() -> Vec<(String, TViewError)> {
    crate::catalog::plans()
        .map(|plans| {
            plans
                .iter()
                .filter_map(|entry| {
                    create::check_row_security(&entry.entity)
                        .err()
                        .map(|e| (entry.entity.clone(), e))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// After a statement that may make row security apply to a role a TVIEW reads a
/// table as: refuse it when it does, for a TVIEW not refused before it
/// (`before`, from [`row_security_refusals`]).
///
/// # Errors
/// That refusal.
pub(crate) fn check_every_row_security(before: &[String]) -> TViewResult<()> {
    // SAFETY: makes the changes of the statement just run visible to the checks.
    unsafe { pg_sys::CommandCounterIncrement() };
    crate::cache::invalidate_all();
    match row_security_refusals()
        .into_iter()
        .find(|(entity, _)| !before.contains(entity))
    {
        Some((_, refusal)) => Err(refusal),
        None => Ok(()),
    }
}

/// After `ALTER TABLE … RENAME` or `SET SCHEMA` of relation `table`: if it is a
/// TVIEW's table, give its backing view the name the table now derives.
///
/// # Errors
/// Returns an error if the catalog cannot be read, the name is taken, or the
/// rename fails.
pub(crate) fn follow_table_move(table: pg_sys::Oid) -> TViewResult<()> {
    let Some(view) = crate::catalog::row::view_of_table(table)? else {
        return Ok(());
    };
    let (schema, name) = relation_name(table)?;
    follow_tier_partitions(table, &schema, &name)?;
    let (view_schema, wanted) = backing_view_name(&schema, &name);
    let (_, current) = relation_name(view)?;
    if current == wanted {
        return Ok(());
    }
    let qualified = format!(
        "{}.{}",
        crate::utils::ident::quoted(&view_schema),
        crate::utils::ident::quoted(&wanted)
    );
    let taken = crate::utils::spi::one::<bool>(
        "SELECT pg_catalog.to_regclass($1) IS NOT NULL",
        &[crate::utils::spi::text(qualified.as_str())],
    )
    .map_err(|e| TViewError::CatalogError {
        operation: format!("Check {view_schema}.{wanted}"),
        pg_error: e.to_string(),
    })?
    .unwrap_or(false);
    if taken {
        return Err(TViewError::InvalidInput {
            parameter: "table name".to_string(),
            reason: format!(
                "the backing view of {schema}.{name} would be {view_schema}.{wanted}, which is \
                 already taken by another relation"
            ),
        });
    }
    let sql = format!(
        "ALTER VIEW {} RENAME TO {}",
        crate::utils::qualified_relname_from_oid(view)?,
        crate::utils::ident::quoted(&wanted)
    );
    // Renaming in the extension's schema needs CREATE there, which the view's
    // owner is granted for the statement, as when it created the view.
    let owner = crate::owner::relation_owner(view)?;
    in_extension_schema_for(owner, || {
        // DDL as the owner, not TVIEW SQL.
        crate::owner::AsOwner::run(crate::owner::Owner::of_role(owner), |_frame| {
            crate::utils::spi::run_ddl(&sql)
        })
    })?;
    // Names are cached by OID: here at once, in other backends at commit.
    crate::cache::invalidate_all();
    // SAFETY: `table` is the TVIEW's existing table.
    unsafe { pg_sys::CacheInvalidateRelcacheByRelid(table) };
    Ok(())
}

/// Give a tiered TVIEW table's partitions the schema and names its own now
/// derive: `ALTER TABLE … SET SCHEMA` and `RENAME` move the parent alone.
fn follow_tier_partitions(table: pg_sys::Oid, schema: &str, name: &str) -> TViewResult<()> {
    for (tier, label) in [('h', "hot"), ('c', "cold")] {
        let Some(partition) = crate::catalog::queries::partition_of(table, tier)? else {
            continue;
        };
        let (current_schema, current_name) = relation_name(partition)?;
        let wanted = crate::ddl::create::partition_name(name, label);
        let owner = crate::owner::relation_owner(partition)?;
        let mut statements = Vec::new();
        if current_schema != schema {
            statements.push(format!(
                "ALTER TABLE {}.{} SET SCHEMA {}",
                crate::utils::ident::quoted(&current_schema),
                crate::utils::ident::quoted(&current_name),
                crate::utils::ident::quoted(schema)
            ));
        }
        if current_name != wanted {
            statements.push(format!(
                "ALTER TABLE {}.{} RENAME TO {}",
                crate::utils::ident::quoted(schema),
                crate::utils::ident::quoted(&current_name),
                crate::utils::ident::quoted(&wanted)
            ));
        }
        crate::owner::AsOwner::run(crate::owner::Owner::of_role(owner), |_frame| {
            statements
                .iter()
                .try_for_each(|sql| crate::utils::spi::run_ddl(sql))
        })?;
    }
    Ok(())
}

/// Run `ddl`, which creates or replaces a backing view in the extension's
/// schema, as the current role: the TVIEW's owner owns its backing view, reads
/// the base tables with its own privileges, and may drop it. The role is granted
/// CREATE on the extension's schema for the statement when it lacks it, by the
/// extension's owner, and loses it right after; both are part of the current
/// transaction.
///
/// # Errors
/// Returns an error if the privilege cannot be checked, granted or revoked, or
/// if `ddl` fails.
pub(crate) fn in_extension_schema<T>(ddl: impl FnOnce() -> TViewResult<T>) -> TViewResult<T> {
    // SAFETY: reads the backend's current user id.
    in_extension_schema_for(unsafe { pg_sys::GetUserId() }, ddl)
}

/// Run `ddl` with `role` allowed to create in the extension's schema: granted
/// CREATE for the statement when it lacks it, as in [`in_extension_schema`].
/// `ALTER VIEW … OWNER TO` needs it of the new owner.
///
/// # Errors
/// Returns an error if the privilege cannot be checked, granted or revoked, or
/// if `ddl` fails.
pub(crate) fn in_extension_schema_for<T>(
    role: pg_sys::Oid,
    ddl: impl FnOnce() -> TViewResult<T>,
) -> TViewResult<T> {
    let schema = crate::utils::ext_schema();
    let args = [
        crate::utils::spi::oid(role),
        crate::utils::spi::text(schema),
    ];
    let (can_create, name) = crate::utils::spi::two::<bool, String>(
        "SELECT pg_catalog.has_schema_privilege($1, $2, 'CREATE'), \
                pg_catalog.quote_ident(pg_catalog.pg_get_userbyid($1))",
        &args,
    )
    .map_err(|e| TViewError::CatalogError {
        operation: format!("Check CREATE on schema {schema}"),
        pg_error: e.to_string(),
    })?;
    if can_create.unwrap_or(false) {
        return ddl();
    }
    let role = name.unwrap_or_default();
    // Grants on one schema's row, one at a time (#329).
    let schema_oid = crate::utils::spi::one::<pg_sys::Oid>(
        "SELECT n.oid FROM pg_catalog.pg_namespace n WHERE n.nspname = $1",
        &[crate::utils::spi::text(schema)],
    )?
    .unwrap_or(pg_sys::InvalidOid);
    crate::concurrency::lock_schema_grant(schema_oid.to_u32());
    let privilege = |verb: &str| -> TViewResult<()> {
        let sql = if verb == "GRANT" {
            format!("GRANT CREATE ON SCHEMA {schema} TO {role}")
        } else {
            format!("REVOKE CREATE ON SCHEMA {schema} FROM {role}")
        };
        // DDL as the owner, not TVIEW SQL.
        crate::owner::AsOwner::run(crate::owner::Owner::of_extension()?, |_frame| {
            crate::utils::spi::run_ddl(&sql)
        })
    };
    privilege("GRANT")?;
    let result = ddl()?;
    privilege("REVOKE")?;
    Ok(result)
}

/// Schema and name of relation `oid`.
///
/// # Errors
/// Returns an error if the relation does not exist.
pub(crate) fn relation_name(oid: pg_sys::Oid) -> TViewResult<(String, String)> {
    let args = [crate::utils::spi::oid(oid)];
    let (name, schema) = crate::utils::spi::two::<String, String>(
        "SELECT c.relname::text, n.nspname::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = $1",
        &args,
    )
    .map_err(|e| TViewError::CatalogError {
        operation: format!("Name relation {oid:?}"),
        pg_error: e.to_string(),
    })?;
    match (schema, name) {
        (Some(schema), Some(name)) => Ok((schema, name)),
        _ => Err(TViewError::CatalogError {
            operation: format!("Name relation {oid:?}"),
            pg_error: "relation not found".to_string(),
        }),
    }
}

/// Hold the registration lock of `entity` until the transaction ends, so that
/// calls registering, changing or dropping one entity run one after the other.
pub(crate) fn lock_entity(entity: &str) {
    crate::concurrency::lock_registration(entity);
}

/// `LOCK TABLE` in `mode`, as the table's owner.
pub(crate) fn lock_as_owner(table: pg_sys::Oid, mode: &str) -> TViewResult<()> {
    let qualified = crate::utils::qualified_relname_from_oid(table)?;
    // DDL as the owner, not TVIEW SQL.
    crate::owner::AsOwner::run(crate::owner::Owner::of_table(table)?, |_frame| {
        crate::utils::spi::run_ddl(&format!("LOCK TABLE {qualified} IN {mode} MODE"))
    })
}

/// Hold SHARE on every table of `plan` whose writes refresh the TVIEW (one
/// that gets triggers, or another TVIEW's table), each as its owner, until the
/// transaction ends: a write in flight to one of them commits before the caller
/// reads the view, and none starts until the caller commits. The caller holds
/// `TRIGGER` on each ([`crate::dependency::check_installable`]). Writers lock a
/// base table, then the TVIEW tables their flush writes: the tables that are no
/// TVIEW's come first, each group in OID order.
pub(crate) fn lock_tables_read(plan: &crate::dependency::TriggerPlan) -> TViewResult<()> {
    let tview_tables = crate::catalog::row::table_oids()?;
    let mut tables: Vec<pg_sys::Oid> = plan
        .iter()
        .filter(|&&(table, set)| {
            set != crate::catalog::readers::TriggerSet::None || tview_tables.contains(&table)
        })
        .map(|&(table, _)| table)
        .collect();
    tables.sort_unstable_by_key(|table| (tview_tables.contains(table), table.to_u32()));
    tables.dedup();
    tables
        .into_iter()
        .try_for_each(|table| lock_as_owner(table, "SHARE"))
}
