//! The session's replication role, as `pg_tviews` reads it: in replica mode the
//! triggers that keep TVIEWs fresh do not fire. The refusals of the writes they
//! would miss are [`crate::replica_role`]'s.

use pgrx::pg_sys;

use crate::{TViewError, TViewResult};

/// Whether the session runs with `session_replication_role = replica`.
#[must_use]
pub fn is_replica() -> bool {
    // SAFETY: a plain backend-global setting.
    let role = unsafe { pg_sys::SessionReplicationRole };
    role == pg_sys::SESSION_REPLICATION_ROLE_REPLICA.cast_signed()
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
