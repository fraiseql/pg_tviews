//! What the hooks following DDL read of the catalog: the tables a TVIEW whose key
//! names one row reads, the views and functions each TVIEW reaches, each TVIEW's
//! table, and the state of the trigger that re-binds a loaded catalog. Every read
//! here is read-only SPI ([`crate::utils::spi::rows`]): a `DROP INDEX
//! CONCURRENTLY` reads through it and must then be its transaction's first
//! action.

use crate::error::TViewResult;
use crate::lineage::plan::TviewPlan;
use pgrx::pg_sys::Oid;

/// An object some TVIEW reaches: its OID, the fingerprint of its definition, its
/// qualified name and the entities of the TVIEWs reaching it.
pub type ReachedRow = (u32, String, String, Vec<String>);

/// Each TVIEW whose plan says its key names one row (not
/// [`TviewPlan::keys_may_repeat`]), with the tables its plan maps, in entity
/// order. A plan that does not decode counts as naming one row, as a plan
/// without the flag does.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn keyed_tables() -> TViewResult<Vec<(String, Vec<Oid>)>> {
    Ok(plan_tables()?
        .into_iter()
        .filter(|(_, repeats, _)| !repeats)
        .map(|(entity, _, tables)| (entity, tables))
        .collect())
}

/// Each TVIEW, whether its plan says its key may name several rows, and the tables
/// its plan maps, in entity order.
fn plan_tables() -> TViewResult<Vec<(String, bool, Vec<Oid>)>> {
    let sql = format!(
        "SELECT m.entity, m.plan, \
                ARRAY(SELECT e.relid FROM {schema}.pg_tviews_plan_tables(m.plan) e) \
         FROM {meta} m ORDER BY m.entity",
        schema = crate::utils::ext_schema(),
        meta = super::meta_table(),
    );
    let rows = crate::utils::spi::rows(&sql, &[], |row| {
        Ok((
            row.get::<String>(1)?,
            row.get::<pgrx::JsonB>(2)?,
            row.get::<Vec<Option<Oid>>>(3)?,
        ))
    })?;
    Ok(rows
        .into_iter()
        .filter_map(|(entity, plan, tables)| {
            let entity = entity?;
            let plan = plan.map_or(serde_json::Value::Null, |j| j.0);
            let repeats = TviewPlan::decode(&entity, plan).is_ok_and(|p| p.keys_may_repeat);
            let tables = tables.unwrap_or_default().into_iter().flatten().collect();
            Some((entity, repeats, tables))
        })
        .collect())
}

/// [`keyed_tables`] as two parallel arrays, one `(entity, table)` pair per
/// element: what a query reading only `pg_catalog` joins as
/// `ROWS FROM (unnest($n::text[]), unnest($m::oid[]))`.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn keyed_table_pairs() -> TViewResult<(Vec<String>, Vec<Oid>)> {
    let mut entities = Vec::new();
    let mut tables = Vec::new();
    for (entity, read) in keyed_tables()? {
        for table in read {
            entities.push(entity.clone());
            tables.push(table);
        }
    }
    Ok((entities, tables))
}

/// The views each TVIEW reads, its backing view first, and the functions they
/// call (with those an SQL-standard body calls): the `views(entity, relid)` and
/// `functions(entity, fn)` of a `WITH RECURSIVE`.
fn reach() -> String {
    format!(
        "WITH RECURSIVE views(entity, relid) AS ( \
             SELECT m.entity, m.view_oid::pg_catalog.oid FROM {meta} m \
             UNION \
             SELECT v.entity, d.refobjid FROM views v \
             JOIN pg_catalog.pg_rewrite r ON r.ev_class = v.relid \
             JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass \
              AND d.objid = r.oid AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
             JOIN pg_catalog.pg_class c ON c.oid = d.refobjid AND c.relkind IN ('v', 'm') \
         ), functions(entity, fn) AS ( \
             SELECT v.entity, d.refobjid FROM views v \
             JOIN pg_catalog.pg_rewrite r ON r.ev_class = v.relid \
             JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass \
              AND d.objid = r.oid AND d.refclassid = 'pg_catalog.pg_proc'::pg_catalog.regclass \
             UNION \
             SELECT f.entity, d.refobjid FROM functions f \
             JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_proc'::pg_catalog.regclass \
              AND d.objid = f.fn AND d.refclassid = 'pg_catalog.pg_proc'::pg_catalog.regclass \
         )",
        meta = super::meta_table(),
    )
}

/// The rows of `sql`, each `(oid, fingerprint, name, readers)`; a row missing
/// its OID, name or readers is left out, a missing fingerprint read as empty.
fn reached(sql: &str, args: &[pgrx::datum::DatumWithOid<'_>]) -> TViewResult<Vec<ReachedRow>> {
    let rows = crate::utils::spi::rows(sql, args, |row| {
        Ok((
            row.get::<Oid>(1)?,
            row.get::<String>(2)?,
            row.get::<String>(3)?,
            row.get::<Vec<String>>(4)?,
        ))
    })?;
    Ok(rows
        .into_iter()
        .filter_map(|(oid, print, name, readers)| {
            Some((oid?.to_u32(), print.unwrap_or_default(), name?, readers?))
        })
        .collect())
}

/// Among `tables`, those a TVIEW reads: each with a fingerprint of what a plan may
/// rely on (its valid unique indexes, its NOT NULL columns that a validated
/// constraint proves), its name and those TVIEWs.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn table_prints(tables: &[Oid]) -> TViewResult<Vec<ReachedRow>> {
    let mut entities = Vec::new();
    let mut relids = Vec::new();
    for (entity, _, read) in plan_tables()? {
        for table in read {
            entities.push(entity.clone());
            relids.push(table);
        }
    }
    reached(
        "SELECT c.oid, pg_catalog.md5(COALESCE(( \
                SELECT pg_catalog.string_agg(i.indexrelid::pg_catalog.text || ':' || \
                           i.indkey::pg_catalog.text || ':' || i.indimmediate::pg_catalog.text || ':' || \
                           COALESCE(pg_catalog.pg_get_expr(i.indpred, i.indrelid), '') || ':' || \
                           COALESCE(pg_catalog.pg_get_expr(i.indexprs, i.indrelid), ''), \
                           ',' ORDER BY i.indexrelid) \
                FROM pg_catalog.pg_index i \
                WHERE i.indrelid = c.oid AND i.indisunique AND i.indisvalid), '') || ';' || \
                COALESCE((SELECT pg_catalog.string_agg(a.attnum::pg_catalog.text, ',' ORDER BY a.attnum) \
                FROM pg_catalog.pg_attribute a \
                WHERE a.attrelid = c.oid AND a.attnotnull AND NOT EXISTS ( \
                    SELECT 1 FROM pg_catalog.pg_constraint k \
                    WHERE k.conrelid = c.oid AND k.contype = 'n' AND NOT k.convalidated \
                      AND k.conkey[1] = a.attnum)), '')), \
                pg_catalog.format('%I.%I', n.nspname, c.relname), \
                pg_catalog.array_agg(DISTINCT m.entity ORDER BY m.entity) \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN ROWS FROM (pg_catalog.unnest($2::pg_catalog.text[]), pg_catalog.unnest($3::pg_catalog.oid[])) AS m(entity, relid) \
           ON m.relid = c.oid \
         WHERE c.oid = ANY ($1) \
         GROUP BY c.oid, n.nspname, c.relname",
        &[
            crate::utils::spi::oid_array(tables.to_vec()),
            crate::utils::spi::text_array_of(&entities),
            crate::utils::spi::oid_array(relids),
        ],
    )
}

/// View `view` when a TVIEW reaches it: a fingerprint of its query, its name and
/// those TVIEWs.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn view_prints(view: Oid) -> TViewResult<Vec<ReachedRow>> {
    reached(
        &format!(
            "{reach} \
             SELECT v.relid, pg_catalog.md5(r.ev_action::pg_catalog.text), \
                    pg_catalog.format('%I.%I', n.nspname, c.relname), \
                    pg_catalog.array_agg(DISTINCT v.entity ORDER BY v.entity) \
             FROM views v \
             JOIN pg_catalog.pg_class c ON c.oid = v.relid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_rewrite r ON r.ev_class = v.relid AND r.rulename = '_RETURN' \
             WHERE v.relid = $1::pg_catalog.oid \
             GROUP BY v.relid, r.ev_action::pg_catalog.text, n.nspname, c.relname",
            reach = reach(),
        ),
        &[crate::utils::spi::oid(view)],
    )
}

/// The functions named `name` a TVIEW reaches: each with a fingerprint of its
/// definition, its name and those TVIEWs.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn function_prints(name: &str) -> TViewResult<Vec<ReachedRow>> {
    reached(
        &format!(
            "{reach} \
             SELECT p.oid, pg_catalog.md5(pg_catalog.concat_ws('|', p.prosrc, p.probin, \
                        p.prosqlbody::pg_catalog.text, p.provolatile, p.proisstrict, \
                        p.prosecdef, p.proleakproof, p.proparallel, p.proretset, \
                        p.prorettype, p.prolang, p.proconfig::pg_catalog.text, p.prosupport)), \
                    pg_catalog.format('%I.%I', n.nspname, p.proname), \
                    pg_catalog.array_agg(DISTINCT f.entity ORDER BY f.entity) \
             FROM functions f \
             JOIN pg_catalog.pg_proc p ON p.oid = f.fn \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE p.proname OPERATOR(pg_catalog.=) $1::pg_catalog.name \
             GROUP BY p.oid, n.nspname",
            reach = reach(),
        ),
        &[name.into()],
    )
}

/// Every registered TVIEW: its entity, its table and that table's name.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn registered_tables() -> TViewResult<Vec<(String, Oid, String)>> {
    let sql = format!(
        "SELECT entity, table_oid::pg_catalog.oid, \
                table_oid::pg_catalog.oid::pg_catalog.regclass::pg_catalog.text FROM {}",
        super::meta_table(),
    );
    Ok(crate::utils::spi::rows(&sql, &[], |row| {
        Ok((
            row.get::<String>(1)?,
            row.get::<Oid>(2)?,
            row.get::<String>(3)?,
        ))
    })?
    .into_iter()
    .filter_map(|(entity, table, name)| Some((entity?, table?, name?)))
    .collect())
}

/// The `tgenabled` of the trigger re-binding rows loaded into the catalog table
/// `meta` (`pg_tview_meta_rebind`): none when it is gone.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn rebind_trigger_enabled(meta: Oid) -> TViewResult<Vec<String>> {
    Ok(crate::utils::spi::rows(
        "SELECT tgenabled::pg_catalog.text FROM pg_catalog.pg_trigger \
         WHERE tgrelid = $1 AND tgname = 'pg_tview_meta_rebind'",
        &[meta.into()],
        |row| Ok(row.get::<String>(1)?),
    )?
    .into_iter()
    .flatten()
    .collect())
}
