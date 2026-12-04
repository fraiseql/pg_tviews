//! DDL that changes what a TVIEW's definition yields without touching a row:
//! `CREATE OR REPLACE VIEW` of a view it reads, `CREATE OR REPLACE FUNCTION`
//! or `ALTER FUNCTION` of a function it calls, directly or through the views
//! and SQL-standard function bodies it reads. The TVIEWs reaching the object
//! are re-derived (plan, triggers on what they now read) and their rows
//! recomputed, in the DDL's transaction.
//!
//! Before the statement, each object it may change that a TVIEW reaches is
//! fingerprinted (the view's rewrite rule; the function's body, volatility,
//! settings and the rest of what a call depends on); after it, the objects
//! whose fingerprint changed name the TVIEWs to follow. An identical replace
//! re-derives nothing.
//!
//! A TVIEW the re-derivation refuses fails the DDL, the refusal prefixed by
//! the statement, when its issuer has the privileges of the TVIEW's owner. A
//! role that may not change the TVIEW does not get its DDL blocked by it: the
//! TVIEW is marked invalid (cause `refused`) instead, as inside an extension
//! script (D3).

use std::collections::BTreeMap;
use std::ffi::CStr;

use pgrx::pg_sys::{self, Oid};

use crate::TViewResult;

/// An object a statement may change, as named before it runs.
enum Target {
    /// A view replaced, by OID.
    View(Oid),
    /// Functions replaced or altered, by name: every overload a TVIEW
    /// reaches is fingerprinted, the one changed is found by its fingerprint.
    Function(String),
    /// Tables whose unique keys a statement may drop or make deferrable: a
    /// TVIEW whose plan says its key names one row may have relied on them.
    Tables(Vec<Oid>),
}

/// One object a TVIEW reaches, as fingerprinted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reached {
    /// What a change to it changes, hashed.
    print: String,
    /// Its qualified name.
    name: String,
    /// The entities of the TVIEWs reaching it.
    readers: Vec<String>,
}

/// Reached objects by OID.
type Prints = BTreeMap<u32, Reached>;

/// The follow-up of one statement.
pub(super) struct DefinitionChange {
    target: Target,
    /// What the statement is, for the refusal's context.
    statement: &'static str,
    /// Each reached object: its fingerprint, its name, the TVIEWs reaching it.
    before: Prints,
}

/// The definitions `pstmt` may change, fingerprinted, when some TVIEW reaches
/// them.
///
/// SAFETY: `pstmt` is null or the hook's valid statement.
pub(super) unsafe fn definition_change_of(
    pstmt: *const pg_sys::PlannedStmt,
) -> TViewResult<Option<DefinitionChange>> {
    // pg_tviews' own DDL (its backing views) is internal and never reaches
    // here; a statement inside an owner frame is pg_tviews' work too.
    if crate::owner::in_owner_frame() {
        return Ok(None);
    }
    // SAFETY: every pointer is null-checked; each cast follows the node's tag.
    let found = unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return Ok(None);
        }
        let node = (*pstmt).utilityStmt;
        #[allow(clippy::cast_ptr_alignment)] // Reason: PostgreSQL Node* → statement cast by tag
        match (*node).type_ {
            pg_sys::NodeTag::T_ViewStmt => {
                let stmt = &*node.cast::<pg_sys::ViewStmt>();
                if !stmt.replace || stmt.view.is_null() {
                    return Ok(None);
                }
                let view = super::resolve_relation_oid(stmt.view);
                (view != pg_sys::InvalidOid)
                    .then_some((Target::View(view), "CREATE OR REPLACE VIEW"))
            }
            pg_sys::NodeTag::T_CreateFunctionStmt => {
                let stmt = &*node.cast::<pg_sys::CreateFunctionStmt>();
                if !stmt.replace {
                    return Ok(None);
                }
                last_name(stmt.funcname)
                    .map(|name| (Target::Function(name), "CREATE OR REPLACE FUNCTION"))
            }
            pg_sys::NodeTag::T_DropStmt => {
                let stmt = &*node.cast::<pg_sys::DropStmt>();
                if stmt.removeType != pg_sys::ObjectType::OBJECT_INDEX {
                    return Ok(None);
                }
                let indexes = dropped_indexes(stmt);
                let tables: Vec<Oid> = indexes
                    .iter()
                    .map(|&index| pg_sys::IndexGetRelation(index, true))
                    .filter(|&t| t != pg_sys::InvalidOid)
                    .collect();
                if stmt.concurrent {
                    refuse_concurrent_drop(&indexes)?;
                    return Ok(None);
                }
                (!tables.is_empty()).then_some((Target::Tables(tables), "DROP INDEX"))
            }
            pg_sys::NodeTag::T_AlterTableStmt => {
                let stmt = &*node.cast::<pg_sys::AlterTableStmt>();
                let keyed = (0..pg_sys::list_length(stmt.cmds)).any(|i| {
                    let cmd = pg_sys::list_nth(stmt.cmds, i).cast::<pg_sys::AlterTableCmd>();
                    !cmd.is_null()
                        && matches!(
                            (*cmd).subtype,
                            pg_sys::AlterTableType::AT_DropConstraint
                                | pg_sys::AlterTableType::AT_AlterConstraint
                        )
                });
                if !keyed || stmt.relation.is_null() {
                    return Ok(None);
                }
                let table = super::resolve_relation_oid(stmt.relation);
                (table != pg_sys::InvalidOid)
                    .then_some((Target::Tables(vec![table]), "ALTER TABLE"))
            }
            pg_sys::NodeTag::T_AlterFunctionStmt => {
                let stmt = &*node.cast::<pg_sys::AlterFunctionStmt>();
                if stmt.func.is_null() {
                    return Ok(None);
                }
                last_name((*stmt.func).objname)
                    .map(|name| (Target::Function(name), "ALTER FUNCTION"))
            }
            _ => None,
        }
    };
    let Some((target, statement)) = found else {
        return Ok(None);
    };
    let before = fingerprints(&target)?;
    if before.is_empty() {
        return Ok(None);
    }
    Ok(Some(DefinitionChange {
        target,
        statement,
        before,
    }))
}

/// The indexes a `DROP INDEX` names that exist.
///
/// SAFETY: `stmt` comes from the hook's statement: its objects are lists of
/// `String` nodes.
unsafe fn dropped_indexes(stmt: &pg_sys::DropStmt) -> Vec<Oid> {
    // SAFETY: as above.
    unsafe {
        (0..pg_sys::list_length(stmt.objects))
            .map(|i| pg_sys::list_nth(stmt.objects, i).cast::<pg_sys::List>())
            .filter(|names| !names.is_null())
            .map(|names| super::resolve_relation_oid(pg_sys::makeRangeVarFromNameList(names)))
            .filter(|&oid| oid != pg_sys::InvalidOid)
            .collect()
    }
}

/// `DROP INDEX CONCURRENTLY` commits by itself, so its readers cannot be
/// followed in its transaction: refused when it would drop a unique index of
/// a table a TVIEW reads whose key the plan says names one row.
fn refuse_concurrent_drop(indexes: &[Oid]) -> TViewResult<()> {
    let sql = format!(
        "SELECT pg_catalog.format('%I.%I', n.nspname, c.relname), m.entity \
         FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN {schema}.pg_tview_meta m \
           ON NOT COALESCE((m.plan->>'keys_may_repeat')::pg_catalog.bool, false) \
          AND i.indrelid IN (SELECT e.relid FROM {schema}.pg_tviews_plan_tables(m.plan) e) \
         WHERE i.indexrelid = ANY ($1) AND i.indisunique \
         ORDER BY 1, 2 LIMIT 1",
        schema = crate::utils::ext_schema(),
    );
    // Read-only: a read-write SPI call assigns a transaction ID, and DROP INDEX
    // CONCURRENTLY must then be the first action of its transaction.
    let found = crate::utils::spi::rows(
        &sql,
        &[crate::utils::spi::oid_array(indexes.to_vec())],
        |row| Ok((row.get::<String>(1)?, row.get::<String>(2)?)),
    )?;
    let Some((Some(index), Some(entity))) = found.into_iter().next() else {
        return Ok(());
    };
    Err(crate::TViewError::DefinitionRefused {
        reason: format!(
            "DROP INDEX CONCURRENTLY of {index}: tv_{entity} reads its table, and its key may \
             rely on that unique index; a concurrent drop commits on its own, so tv_{entity} \
             could not be re-derived with it. Drop the index without CONCURRENTLY"
        ),
    })
}

/// The last element of a qualified name list, as text.
///
/// SAFETY: `names` is null or a `List` of `String` nodes.
unsafe fn last_name(names: *mut pg_sys::List) -> Option<String> {
    // SAFETY: as above.
    unsafe {
        let n = pg_sys::list_length(names);
        if n == 0 {
            return None;
        }
        let last = pg_sys::list_nth(names, n - 1).cast::<pg_sys::String>();
        if last.is_null() || (*last).sval.is_null() {
            return None;
        }
        Some(CStr::from_ptr((*last).sval).to_string_lossy().into_owned())
    }
}

/// The objects of `target` some TVIEW reaches: OID → (fingerprint, name,
/// readers).
fn fingerprints(target: &Target) -> TViewResult<Prints> {
    let schema = crate::utils::ext_schema();
    // The views each TVIEW reads, its backing view first, and the functions
    // they call (with those an SQL-standard body calls).
    let reach = format!(
        "WITH RECURSIVE views(entity, relid) AS ( \
             SELECT m.entity, m.view_oid::pg_catalog.oid FROM {schema}.pg_tview_meta m \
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
         )"
    );
    let (sql, arg) = match target {
        Target::Tables(tables) => (
            format!(
                "SELECT c.oid, pg_catalog.md5(COALESCE(( \
                        SELECT pg_catalog.string_agg(i.indexrelid::pg_catalog.text || ':' || \
                                   i.indkey::pg_catalog.text || ':' || i.indimmediate::pg_catalog.text || ':' || \
                                   COALESCE(pg_catalog.pg_get_expr(i.indpred, i.indrelid), '') || ':' || \
                                   COALESCE(pg_catalog.pg_get_expr(i.indexprs, i.indrelid), ''), \
                                   ',' ORDER BY i.indexrelid) \
                        FROM pg_catalog.pg_index i \
                        WHERE i.indrelid = c.oid AND i.indisunique AND i.indisvalid), '')), \
                        pg_catalog.format('%I.%I', n.nspname, c.relname), \
                        pg_catalog.array_agg(DISTINCT m.entity ORDER BY m.entity) \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 JOIN {schema}.pg_tview_meta m \
                   ON NOT COALESCE((m.plan->>'keys_may_repeat')::pg_catalog.bool, false) \
                  AND c.oid IN (SELECT e.relid FROM {schema}.pg_tviews_plan_tables(m.plan) e) \
                 WHERE c.oid = ANY ($1) \
                 GROUP BY c.oid, n.nspname, c.relname"
            ),
            crate::utils::spi::oid_array(tables.clone()),
        ),
        Target::View(view) => (
            format!(
                "{reach} \
                 SELECT v.relid, pg_catalog.md5(r.ev_action::pg_catalog.text), \
                        pg_catalog.format('%I.%I', n.nspname, c.relname), \
                        pg_catalog.array_agg(DISTINCT v.entity ORDER BY v.entity) \
                 FROM views v \
                 JOIN pg_catalog.pg_class c ON c.oid = v.relid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_catalog.pg_rewrite r ON r.ev_class = v.relid AND r.rulename = '_RETURN' \
                 WHERE v.relid = $1::pg_catalog.oid \
                 GROUP BY v.relid, r.ev_action::pg_catalog.text, n.nspname, c.relname"
            ),
            crate::utils::spi::oid(*view),
        ),
        Target::Function(name) => (
            format!(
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
                 GROUP BY p.oid, n.nspname"
            ),
            name.as_str().into(),
        ),
    };
    let rows = crate::utils::spi::rows(&sql, &[arg], |row| {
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
            Some((
                oid?.to_u32(),
                Reached {
                    print: print.unwrap_or_default(),
                    name: name?,
                    readers: readers?,
                },
            ))
        })
        .collect())
}

impl DefinitionChange {
    /// After the statement: re-derive and recompute the TVIEWs reaching an
    /// object it changed.
    ///
    /// # Errors
    /// A failed catalog read; a TVIEW's refusal when its issuer may change it
    /// (raised with the statement as context by the caller).
    pub(super) fn follow(&self) -> TViewResult<()> {
        let after = fingerprints(&self.target)?;
        let mut changed: BTreeMap<String, String> = BTreeMap::new();
        for (oid, reached) in &self.before {
            if after.get(oid).is_some_and(|now| now.print == reached.print) {
                continue;
            }
            for reader in &reached.readers {
                changed
                    .entry(reader.clone())
                    .or_insert_with(|| reached.name.clone());
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        // The TVIEWs reading those, directly or through others, are followed
        // too: the rows rewritten here queue no refresh of theirs.
        let graph = crate::catalog::graph()?;
        let mut pending: Vec<(String, String)> = changed.clone().into_iter().collect();
        while let Some((entity, object)) = pending.pop() {
            for (reader, read) in &graph.children {
                if read.contains(&entity) && !changed.contains_key(reader) {
                    changed.insert(reader.clone(), object.clone());
                    pending.push((reader.clone(), object.clone()));
                }
            }
        }
        let order = graph.topo_order.clone();
        let mut entities: Vec<(&String, &String)> = changed.iter().collect();
        entities.sort_by_key(|(entity, _)| {
            order
                .iter()
                .position(|t| t == *entity)
                .unwrap_or(usize::MAX)
        });
        let caller = crate::owner::Owner::of_role(crate::owner::caller());
        let strict_scope = !crate::revision::in_own_script() && !in_extension_script();
        for (entity, object) in entities {
            let owner = crate::owner::Owner::of_entity(entity)?;
            if strict_scope && caller.has_privileges_of(owner) {
                follow_one(entity).map_err(|e| crate::TViewError::DefinitionRefused {
                    reason: format!(
                        "{statement} of {object} would leave tv_{entity} unmaintained: {e}",
                        statement = self.statement,
                    ),
                })?;
                continue;
            }
            if let Err((sqlstate, message)) = attempt(|| follow_one(entity)) {
                pgrx::warning!(
                    "pg_tviews: tv_{entity} is marked invalid: {} of {object}: {message}",
                    self.statement
                );
                crate::invalid::mark(&[(
                    entity.clone(),
                    crate::invalid::Mark {
                        cause: crate::invalid::Cause::Refused,
                        source: object.clone(),
                    },
                    Some(sqlstate),
                )])?;
            }
        }
        crate::flush::flush_refresh_queue()
    }
}

/// Re-derive `entity`'s TVIEW and recompute its rows, as its owner.
fn follow_one(entity: &str) -> TViewResult<()> {
    let owner = crate::owner::Owner::of_entity(entity)?;
    crate::owner::AsOwner::run(owner, |frame| {
        crate::ddl::create::rederive(entity)?;
        let meta = crate::catalog::TviewMeta::load_by_entity(entity)?.ok_or_else(|| {
            crate::TViewError::TviewNotFound {
                name: entity.to_string(),
            }
        })?;
        crate::refresh::full::reconcile(frame, entity, &meta)
    })
    .map(|_| ())
}

/// Whether the statement runs inside a `CREATE EXTENSION` or `ALTER EXTENSION
/// … UPDATE` script.
fn in_extension_script() -> bool {
    // SAFETY: a backend-global flag.
    unsafe { pg_sys::creating_extension }
}

/// Run `work` in a subtransaction: its error, as (SQLSTATE, message), rolls
/// back what it did and is returned instead of raised.
fn attempt(work: impl FnOnce() -> TViewResult<()>) -> Result<(), (String, String)> {
    use pgrx::{PgTryBuilder, pg_sys::panic::CaughtError};
    // SAFETY: backend globals read and restored on the backend's own thread; the
    // subtransaction is released or rolled back on every path below.
    let (context, owner) = unsafe {
        let saved = (pg_sys::CurrentMemoryContext, pg_sys::CurrentResourceOwner);
        pg_sys::BeginInternalSubTransaction(std::ptr::null());
        pg_sys::MemoryContextSwitchTo(saved.0);
        saved
    };
    let work = std::panic::AssertUnwindSafe(work);
    PgTryBuilder::new(move || {
        let wrapped = work;
        let out = (wrapped.0)();
        if let Err(e) = out {
            // Raised, so the catch below rolls the subtransaction back.
            e.raise();
        }
        // SAFETY: closes the subtransaction opened above.
        unsafe {
            pg_sys::ReleaseCurrentSubTransaction();
            pg_sys::MemoryContextSwitchTo(context);
            pg_sys::CurrentResourceOwner = owner;
        }
        Ok(())
    })
    .catch_others(|error| {
        // SAFETY: rolls back the subtransaction opened above.
        unsafe {
            pg_sys::MemoryContextSwitchTo(context);
            pg_sys::RollbackAndReleaseCurrentSubTransaction();
            pg_sys::MemoryContextSwitchTo(context);
            pg_sys::CurrentResourceOwner = owner;
        }
        match error {
            CaughtError::PostgresError(report) | CaughtError::ErrorReport(report) => Err((
                crate::error::sqlstate_of(report.sql_error_code()),
                report.message().to_string(),
            )),
            CaughtError::RustPanic { .. } => error.rethrow(),
        }
    })
    .execute()
}

/// The objects named in `before` that no TVIEW reaches any more are not
/// followed: a set used by tests of the follow-up's scope.
#[cfg(test)]
fn changed_names(before: &Prints, after: &Prints) -> std::collections::BTreeSet<String> {
    before
        .iter()
        .filter(|(oid, r)| after.get(*oid).is_none_or(|now| now.print != r.print))
        .map(|(_, r)| r.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn an_identical_fingerprint_changes_nothing() {
        let entry = |p: &str| Reached {
            print: p.to_string(),
            name: "public.f".to_string(),
            readers: vec!["x".to_string()],
        };
        let before = BTreeMap::from([(1, entry("a"))]);
        assert!(changed_names(&before, &BTreeMap::from([(1, entry("a"))])).is_empty());
        assert_eq!(
            changed_names(&before, &BTreeMap::from([(1, entry("b"))])),
            BTreeSet::from(["public.f".to_string()])
        );
        assert_eq!(
            changed_names(&before, &BTreeMap::new()),
            BTreeSet::from(["public.f".to_string()])
        );
    }
}
