//! Writes `pg_tviews`' triggers would not see, refused.
//!
//! With `session_replication_role = replica`, triggers of the default kind do not
//! fire, `pg_tviews`' among them: a write to a table a TVIEW reads, or to a
//! TVIEW's own table, would commit and leave the TVIEW stale with nothing
//! recording it. Such a write fails instead (55000): DML when its query starts
//! and again when it finishes (a statement may switch the role inside), `COPY
//! FROM` and `TRUNCATE` in the `ProcessUtility` hook. Writes to other tables, and
//! reads, are unaffected; `local` fires triggers as `origin` does. The logical
//! replication apply worker writes without the executor's entry points and
//! never meets this check: a subscribed table a TVIEW reads is handled where the
//! subscription is created ([`crate::invalid`], cause `subscribed`).

use pgrx::pg_sys::{self, Oid};

use crate::{TViewError, TViewResult};

/// Whether the session runs with `session_replication_role = replica`.
#[must_use]
pub fn is_replica() -> bool {
    // SAFETY: a plain backend-global setting.
    let role = unsafe { pg_sys::SessionReplicationRole };
    role == pg_sys::SESSION_REPLICATION_ROLE_REPLICA.cast_signed()
}

/// The TVIEW a write to `relid` would leave stale with `pg_tviews`' triggers off:
/// one reading the root of its partition tree, or the TVIEW whose table it is.
///
/// # Errors
/// A failed catalog read.
pub fn watcher_of(relid: Oid) -> TViewResult<Option<String>> {
    // A tiered TVIEW's partition is that TVIEW's.
    let root = crate::catalog::partition_root(relid)?;
    if crate::catalog::tview_tables()?.contains(&root) {
        return crate::catalog::TviewMeta::entity_of_table(root);
    }
    Ok(crate::catalog::table_readers(root)?
        .readers
        .first()
        .map(|r| r.entity.clone()))
}

/// Refuse `what` (a statement's verb) writing `relid` in replica mode when a
/// TVIEW watches the table. Nothing outside replica mode, and nothing for
/// `pg_tviews`' own writes (a flush).
///
/// # Errors
/// [`TViewError::WrongState`] naming the table, the TVIEW and the mode; a failed
/// catalog read.
pub fn refuse_write(relid: Oid, what: &str) -> TViewResult<()> {
    if !is_replica()
        || crate::flush::is_flushing()
        || crate::owner::in_owner_frame()
        || crate::revision::in_own_script()
        // A database without the extension: nothing to watch.
        || crate::catalog::queries::meta_table_oid().is_none()
    {
        return Ok(());
    }
    let Some(entity) = watcher_of(relid)? else {
        return Ok(());
    };
    Err(TViewError::WrongState {
        reason: format!(
            "{what} on {table} with session_replication_role = replica: pg_tviews' triggers \
             do not fire in replica mode, and tv_{entity} would go stale. Write with \
             session_replication_role = origin; for a bulk change, call \
             pg_tviews_suspend_triggers() first and pg_tviews_resume_triggers() after",
            table = crate::utils::qualified_relname_from_oid(relid).unwrap_or_default(),
        ),
    })
}

/// Refuse a query about to run, or finishing, that writes a watched table in
/// replica mode: its result relations, as the plan lists them (a partition named
/// by the statement included; rows routed to partitions go through the table
/// named).
///
/// SAFETY: `query_desc` is null or a query whose plan is valid.
pub unsafe fn refuse_query(query_desc: *const pg_sys::QueryDesc) {
    if !is_replica() || query_desc.is_null() {
        return;
    }
    // SAFETY: the caller's query; the plan's range table holds RangeTblEntry
    // nodes and resultRelations its 1-based indexes.
    let written: Vec<(Oid, &str)> = unsafe {
        let plan = (*query_desc).plannedstmt;
        if plan.is_null()
            || ((*plan).commandType == pg_sys::CmdType::CMD_SELECT && !(*plan).hasModifyingCTE)
        {
            return;
        }
        let rtable = (*plan).rtable;
        let results = (*plan).resultRelations;
        (0..pg_sys::list_length(results))
            .filter_map(|i| {
                let index = pg_sys::list_nth_int(results, i);
                let rte = pg_sys::list_nth(rtable, index - 1).cast::<pg_sys::RangeTblEntry>();
                (!rte.is_null() && (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION)
                    .then(|| ((*rte).relid, verb((*plan).commandType)))
            })
            .collect()
    };
    for (relid, what) in written {
        if let Err(e) = refuse_write(relid, what) {
            e.raise();
        }
    }
}

const fn verb(command: pg_sys::CmdType::Type) -> &'static str {
    match command {
        pg_sys::CmdType::CMD_INSERT => "INSERT",
        pg_sys::CmdType::CMD_UPDATE => "UPDATE",
        pg_sys::CmdType::CMD_DELETE => "DELETE",
        pg_sys::CmdType::CMD_MERGE => "MERGE",
        _ => "a write",
    }
}

/// Refuse `what`, a maintenance operation writing TVIEWs (a refresh, a
/// rebuild, a create's fill), in replica mode: the triggers on the TVIEWs it
/// writes, which keep their readers fresh, would not fire. No exemption for
/// `pg_tviews`' own work: none of it runs in replica mode.
///
/// # Errors
/// [`TViewError::WrongState`] naming the operation and the mode.
pub fn refuse_maintenance(what: &str) -> TViewResult<()> {
    if !is_replica() {
        return Ok(());
    }
    Err(TViewError::WrongState {
        reason: format!(
            "{what} with session_replication_role = replica: the triggers on the TVIEWs it \
             writes do not fire in replica mode, and the TVIEWs reading them would go stale. \
             Run it with session_replication_role = origin"
        ),
    })
}
