//! A TVIEW's rows computed from its backing view as a whole: the rebuild
//! (`TRUNCATE` and fill), the refill of a reset TVIEW (without `TRUNCATE`), the
//! fill of an empty one, and the reconcile that touches only rows that change.
//! Each runs as the TVIEW's owner, and refuses a key its view returns twice.

use crate::catalog::TviewMeta;
use crate::error::{TViewError, TViewResult};
use crate::owner::{AsOwner, Owner, OwnerFrame};
use crate::utils::ident;

/// Rebuild one TVIEW from its backing view (`TRUNCATE` + `INSERT … SELECT`), as
/// its owner, and nothing that reads it.
///
/// The backing view runs the functions it calls as the querying role: rebuilding
/// as the caller would run the owner's view code with the caller's privileges
/// (a superuser's, after a migration).
///
/// Returns the rows inserted: every row of the view.
///
/// # Errors
/// Returns error if the entity is not registered or the truncate/insert fails.
pub fn rebuild_one(entity: &str) -> TViewResult<u64> {
    crate::replica_role::refuse_maintenance(&format!("a rebuild of tv_{entity}"))?;
    crate::concurrency::require_read_committed();
    crate::stats::add(entity, crate::stats::Counter::FullRefreshes, 1);
    if let Some(meta) = crate::catalog::TviewMeta::load_by_entity(entity)? {
        // Every row changes: refreshes of any of them wait, and are waited for,
        // and so are writers of anything they read.
        crate::concurrency::lock_relation(
            meta.tview_oid.to_u32(),
            crate::concurrency::Side::Writer,
        );
        crate::concurrency::reads::lock_whole_read_set(&meta)?;
    }
    let inserted = AsOwner::run(Owner::of_entity(entity)?, |frame| {
        let (qi_tv, insert) = rebuild_statements(frame, entity)?;
        crate::utils::spi::run_in(frame, &format!("TRUNCATE {qi_tv}"), &[])?;
        crate::utils::spi::run_counted_in(frame, &insert)
    })?;
    // Rebuilt from its view: its rows can be trusted again.
    let meta = crate::catalog::TviewMeta::load_by_entity(entity)?.ok_or_else(|| {
        TViewError::TviewNotFound {
            name: entity.to_string(),
        }
    })?;
    crate::lifecycle::validity::mark(entity, meta.tview_oid)?;
    crate::queue::log::record_rebuilt(entity)?;
    Ok(inserted)
}

/// Replace every row of `tv_<entity>` with its backing view's, without `TRUNCATE`
/// (readers are never blocked), as its owner: the fill of a TVIEW whose rows
/// can't be trusted ([`crate::lifecycle::validity`]). Rows a concurrent writer
/// committed meanwhile are kept. Returns the rows inserted.
///
/// # Errors
/// Returns error if the entity is not registered or the delete/insert fails.
pub fn refill(entity: &str) -> TViewResult<u64> {
    crate::concurrency::require_read_committed();
    crate::stats::add(entity, crate::stats::Counter::FullRefreshes, 1);
    if let Some(meta) = crate::catalog::TviewMeta::load_by_entity(entity)? {
        crate::concurrency::reads::lock_whole_read_set(&meta)?;
    }
    let inserted = AsOwner::run(Owner::of_entity(entity)?, |frame| {
        let (qi_tv, insert) = rebuild_statements(frame, entity)?;
        crate::utils::spi::run_in(frame, &format!("DELETE FROM {qi_tv}"), &[])?;
        crate::utils::spi::run_counted_in(frame, &format!("{insert} ON CONFLICT DO NOTHING"))
    })?;
    crate::queue::log::record_rebuilt(entity)?;
    Ok(inserted)
}

/// Populate an **empty** `tv_<entity>` from its backing view without `TRUNCATE`,
/// as its owner.
///
/// Used to fill a TVIEW created empty (a rebuild by another role). Unlike
/// [`rebuild_one`] it takes only a ROW EXCLUSIVE lock, so readers are never
/// blocked, even when the transaction stays prepared (2PC) for a while.
///
/// # Errors
/// Returns error if the entity is not registered or the insert fails.
pub fn fill_empty_tview(entity: &str) -> TViewResult<()> {
    crate::concurrency::require_read_committed();
    AsOwner::run(Owner::of_entity(entity)?, |frame| {
        let (_, insert) = rebuild_statements(frame, entity)?;
        crate::utils::spi::run_in(frame, &insert, &[])
    })?;
    crate::queue::log::record_rebuilt(entity)
}

/// The schema-qualified TVIEW table and the `INSERT … SELECT` that fills it from
/// its backing view, once the view is known to return one row per key, with the
/// view's own columns listed.
fn rebuild_statements(frame: &OwnerFrame, entity: &str) -> TViewResult<(String, String)> {
    let meta = TviewMeta::load_by_entity(entity)?.ok_or_else(|| TViewError::TviewNotFound {
        name: entity.to_string(),
    })?;
    frame.require_owner_of(meta.tview_oid)?;
    // A refresh reads every row of the tables the TVIEW reads.
    crate::catalog::stopgap::check_refresh(&meta)?;
    let qi_tv = crate::utils::qualified_relname_from_oid(meta.tview_oid)?;
    let qi_view = crate::utils::qualified_relname_from_oid(meta.view_oid)?;
    let view_columns = crate::utils::spi::get_view_columns_by_oid(meta.view_oid)?;
    if view_columns.is_empty() {
        return Err(TViewError::CatalogError {
            operation: format!("Get columns for view {qi_view}"),
            pg_error: "View has no selectable columns".to_string(),
        });
    }
    let col_list = view_columns
        .iter()
        .map(|c| ident::quoted(c))
        .collect::<Vec<_>>()
        .join(", ");
    // A key names one row: a UNION view returning several for one is refused
    // before the fill, instead of failing on the table's primary key.
    crate::refresh::refuse_duplicate_keys(frame, &meta, "true", &[])?;
    let insert = format!("INSERT INTO {qi_tv} ({col_list}) SELECT {col_list} FROM {qi_view}");
    Ok((qi_tv, insert))
}

/// Bring `entity`'s rows to its view's as its owner, under the lock a write's
/// full refresh takes: rows change one by one, and no reader waits. The rows
/// then match the view and can be trusted again. Returns the `pk_<entity>` of
/// every row that changed.
///
/// # Errors
/// Returns an error if the reconcile fails.
pub fn reconcile_as_owner(entity: &str, meta: &TviewMeta) -> TViewResult<Vec<i64>> {
    crate::replica_role::refuse_maintenance(&format!("a rebuild of tv_{entity}"))?;
    let changed = AsOwner::run(Owner::of_tview(meta)?, |frame| {
        reconcile_locked(frame, entity, meta)
    })?;
    crate::lifecycle::validity::mark(entity, meta.tview_oid)?;
    Ok(changed)
}

/// How a TVIEW's table and its backing view are compared, row by row: matched on
/// the table's primary key, their value columns compared as the reconcile's
/// `UPDATE` would assign them (a stored column can have another type than the
/// view's: an unmapped user type is stored as text).
struct Comparison {
    qualified_tv: String,
    qualified_view: String,
    /// `t` and `v` matched on the key.
    same_key: String,
    /// The `pk_<entity>` column, quoted.
    pk: String,
    /// Every column of the view, quoted, comma-separated.
    all_columns: String,
    /// `column = v.column` for each value column; empty for a TVIEW of keys only.
    value_set: String,
    /// `t.column` for each value column.
    stored_values: Vec<String>,
    /// `v.column::<stored type>` for each value column.
    fresh_values: Vec<String>,
}

impl Comparison {
    fn of(meta: &TviewMeta) -> TViewResult<Self> {
        let qualified_tv = crate::utils::qualified_relname_from_oid(meta.tview_oid)?;
        let qualified_view = crate::utils::qualified_relname_from_oid(meta.view_oid)?;
        let columns = crate::utils::spi::get_view_columns_by_oid(meta.view_oid)?;
        let keys = crate::utils::spi::strings(
            "SELECT a.attname::text FROM pg_catalog.pg_index i \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid \
              AND a.attnum = ANY (i.indkey) \
             WHERE i.indrelid = $1 AND i.indisprimary ORDER BY a.attnum",
            &[crate::utils::spi::oid(meta.tview_oid)],
        )?;
        let quoted = |columns: &[&String], prefix: &str| -> Vec<String> {
            columns
                .iter()
                .map(|c| format!("{prefix}{}", ident::quoted(c)))
                .collect()
        };
        let key_columns: Vec<&String> = keys.iter().collect();
        let value_columns: Vec<&String> = columns.iter().filter(|c| !keys.contains(c)).collect();
        let all_columns: Vec<&String> = columns.iter().collect();
        let same_key = format!(
            "({}) = ({})",
            quoted(&key_columns, "t.").join(", "),
            quoted(&key_columns, "v.").join(", ")
        );
        let stored: std::collections::HashMap<String, String> =
            crate::utils::column_types(meta.tview_oid)?
                .into_iter()
                .collect();
        let stored_types: Vec<String> = value_columns
            .iter()
            .filter_map(|c| stored.get(c.as_str()).cloned())
            .collect();
        if stored_types.len() != value_columns.len() {
            return Err(TViewError::CatalogError {
                operation: format!("Compare the rows of {qualified_tv} with its view"),
                pg_error: "a view column is missing from the TVIEW's table".to_string(),
            });
        }
        let fresh_values = quoted(&value_columns, "v.")
            .into_iter()
            .zip(&stored_types)
            .map(|(v, ty)| format!("{v}::{ty}"))
            .collect();
        let value_set = value_columns
            .iter()
            .map(|c| format!("{0} = v.{0}", ident::quoted(c)))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Self {
            qualified_tv,
            qualified_view,
            same_key,
            pk: ident::quoted(meta.key_column()),
            all_columns: quoted(&all_columns, "").join(", "),
            value_set,
            stored_values: quoted(&value_columns, "t."),
            fresh_values,
        })
    }
}

/// The keys of `meta`'s rows that differ from its view's at this instant: a row
/// the view has and the table lacks, one the table has and the view lacks, and
/// one whose values differ. Read as its owner, with no lock: the time refresh
/// then refreshes these keys as writes do, under their value locks, and leaves
/// every writer of what the TVIEW reads free to go on meanwhile.
///
/// # Errors
/// Returns an error if the comparison cannot run.
pub fn differing_keys(meta: &TviewMeta) -> TViewResult<Vec<crate::queue::key::KeyValue>> {
    AsOwner::run(Owner::of_tview(meta)?, |frame| {
        frame.require_owner_of(meta.tview_oid)?;
        let Comparison {
            qualified_tv,
            qualified_view,
            same_key,
            pk,
            stored_values,
            fresh_values,
            ..
        } = Comparison::of(meta)?;
        let differs = if stored_values.is_empty() {
            "false".to_string()
        } else {
            crate::refresh::rows_differ(&stored_values, &fresh_values)
        };
        let _joins = crate::owner::WholeTableJoins::pin();
        let keys = crate::utils::spi::strings(
            &format!(
                "SELECT COALESCE(t.{pk}, v.{pk})::pg_catalog.text \
                 FROM {qualified_tv} t FULL JOIN {qualified_view} v ON {same_key} \
                 WHERE t.{pk} IS NULL OR v.{pk} IS NULL OR {differs} \
                 ORDER BY 1"
            ),
            &[],
        )?;
        let int = matches!(
            meta.plan.key.type_name.as_str(),
            "smallint" | "integer" | "bigint" | "int2" | "int4" | "int8"
        );
        Ok(keys
            .into_iter()
            .map(|key| match key.parse() {
                Ok(n) if int => crate::queue::key::KeyValue::Int(n),
                _ => crate::queue::key::KeyValue::Text(key),
            })
            .collect())
    })
}

/// [`reconcile`], once every refresh of the TVIEW's rows waits for it, and it
/// for them: every row may change.
pub(crate) fn reconcile_locked(
    frame: &OwnerFrame,
    entity: &str,
    meta: &TviewMeta,
) -> TViewResult<Vec<i64>> {
    crate::concurrency::lock_relation(meta.tview_oid.to_u32(), crate::concurrency::Side::Writer);
    reconcile(frame, entity, meta)
}

/// Bring the rows of a TVIEW's table to those of its backing view with three
/// statements that touch only rows that change, journaling each change. Rows
/// that leave go first, so a unique index holds throughout. The statements join
/// the whole table with the whole view under [`crate::owner::WholeTableJoins`]:
/// their cost does not depend on the table's statistics. Returns the
/// `pk_<entity>` of every row deleted, updated or inserted.
pub(crate) fn reconcile(
    frame: &OwnerFrame,
    entity: &str,
    meta: &TviewMeta,
) -> TViewResult<Vec<i64>> {
    use crate::queue::log::Change;
    frame.require_owner_of(meta.tview_oid)?;
    crate::catalog::stopgap::check_refresh(meta)?;
    crate::concurrency::require_read_committed();
    crate::stats::add(entity, crate::stats::Counter::FullRefreshes, 1);
    // Every row is computed: writers of anything they read wait, and are waited for.
    crate::concurrency::reads::lock_whole_read_set(meta)?;

    // A key names one row: a UNION view returning several for one is refused.
    crate::refresh::refuse_duplicate_keys(frame, meta, "true", &[])?;
    let Comparison {
        qualified_tv,
        qualified_view,
        same_key,
        pk,
        all_columns,
        value_set,
        stored_values,
        fresh_values,
    } = Comparison::of(meta)?;
    let returned = meta.returned("t", false);
    let _joins = crate::owner::WholeTableJoins::pin();
    let mut changed = crate::refresh::run_journaled(
        frame,
        meta,
        &format!(
            "DELETE FROM {qualified_tv} t \
             WHERE NOT EXISTS (SELECT 1 FROM {qualified_view} v WHERE {same_key}) \
             RETURNING t.{pk}::pg_catalog.int8, {returned}"
        ),
        &[],
        Change::Deleted,
    )?;
    if !value_set.is_empty() {
        changed.extend(crate::refresh::run_journaled(
            frame,
            meta,
            &format!(
                "UPDATE {qualified_tv} t SET {value_set} \
                 FROM {qualified_view} v \
                 WHERE {same_key} AND {} \
                 RETURNING t.{pk}::pg_catalog.int8, {}",
                crate::refresh::rows_differ(&stored_values, &fresh_values),
                meta.returned("t", true)
            ),
            &[],
            Change::Updated,
        )?);
    }
    changed.extend(crate::refresh::run_journaled(
        frame,
        meta,
        &format!(
            "INSERT INTO {qualified_tv} AS t ({all_columns}) \
             SELECT {all_columns} FROM {qualified_view} v \
             WHERE NOT EXISTS (SELECT 1 FROM {qualified_tv} t WHERE {same_key}) \
             RETURNING t.{pk}::pg_catalog.int8, {returned}"
        ),
        &[],
        Change::Inserted,
    )?);
    Ok(changed)
}
