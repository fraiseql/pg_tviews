//! A TVIEW's invalid state: rows `pg_tviews` can no longer vouch for, which a
//! read refuses until they are repaired, instead of serving them stale.
//!
//! A mark sits on the TVIEW directly affected, in `pg_tview_meta.invalid`: an
//! object keyed by `cause:source`, each value `{sqlstate, rule, since}` (no error
//! text: the catalog is readable by every role, and a message may quote row
//! values). The causes:
//!
//! - `refused`: a rule of this release refuses the definition (the update's
//!   re-derivation, or DDL on something it reads by a role without the owner's
//!   privileges). Not maintained; `pg_tviews_reregister` clears it, once the
//!   definition passes, and refreshes the TVIEW.
//! - `unbound`: a restore loaded the catalog row without rebinding its plan to
//!   this database's objects. Not maintained; `pg_tviews_reregister` clears it.
//! - `triggers_disabled`: `pg_tviews`' triggers were disabled on a table it
//!   reads. Still maintained (its plan is sound); `pg_tviews_refresh` clears it
//!   once every trigger fires again.
//! - `subscribed`: logical replication writes a table it reads. Still
//!   maintained; cleared by a refresh once the table left the subscription.
//!
//! A TVIEW reading an invalid TVIEW is invalid too, derived from the dependency
//! graph, never marked: repairing the TVIEW marked clears nothing elsewhere. An
//! UNLOGGED TVIEW emptied by a crash or a promotion (no `pg_tview_valid` row) is
//! invalid as well (`reset`), until the existing refill.
//!
//! A read checks every relation of its range table: a TVIEW counts as invalid
//! when it is marked under the latest snapshot **or** under the query's (a query
//! whose snapshot predates a repair still sees the stale rows). The marks are
//! read by a scan of the catalog, without SPI, cached for the backend and
//! dropped at the catalog's relcache invalidation, which every write of a mark
//! sends itself. `COPY tv_x TO` runs no executor and is not checked, so a plain
//! `pg_dump` works.

use pgrx::pg_sys::{self, Oid};
use pgrx::prelude::*;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::cache::Memo;
use crate::{TViewError, TViewResult};

/// Why a TVIEW is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cause {
    Refused,
    Unbound,
    TriggersDisabled,
    Subscribed,
}

impl Cause {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Unbound => "unbound",
            Self::TriggersDisabled => "triggers_disabled",
            Self::Subscribed => "subscribed",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "refused" => Some(Self::Refused),
            "unbound" => Some(Self::Unbound),
            "triggers_disabled" => Some(Self::TriggersDisabled),
            "subscribed" => Some(Self::Subscribed),
            _ => None,
        }
    }

    /// Writes still maintain a TVIEW marked with this cause: its plan is sound,
    /// only some writes went unseen.
    #[must_use]
    pub const fn maintained(self) -> bool {
        matches!(self, Self::TriggersDisabled | Self::Subscribed)
    }

    /// What clears a mark of this cause.
    #[must_use]
    pub const fn repair(self) -> &'static str {
        match self {
            Self::Refused => {
                "run pg_tviews_reregister; when it is refused, first change the definition \
                 (pg_tviews_create_or_replace) or what it reads so that it passes"
            }
            Self::Unbound => "run pg_tviews_reregister",
            Self::TriggersDisabled => {
                "enable the triggers again (ALTER TABLE … ENABLE TRIGGER ALL), then run \
                 pg_tviews_refresh"
            }
            Self::Subscribed => {
                "take the table out of the subscription, then run pg_tviews_refresh"
            }
        }
    }
}

/// One mark: its cause and the object it names (a table, a rule).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mark {
    pub cause: Cause,
    pub source: String,
}

impl Mark {
    /// Its key in `pg_tview_meta.invalid`.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}:{}", self.cause.as_str(), self.source)
    }

    fn parse(key: &str) -> Option<Self> {
        let (cause, source) = key.split_once(':')?;
        Some(Self {
            cause: Cause::parse(cause)?,
            source: source.to_string(),
        })
    }
}

/// A TVIEW's catalog row, as far as validity goes.
#[derive(Debug, Clone)]
struct Row {
    entity: String,
    marks: BTreeSet<Mark>,
    /// The row version's inserting transaction, `None` when frozen (visible to
    /// every snapshot).
    xmin: Option<pg_sys::TransactionId>,
}

/// The catalog's validity, read at one snapshot.
#[derive(Debug, Default)]
struct State {
    /// The catalog table, `None` before the extension exists.
    meta: Option<Oid>,
    /// The newest unfrozen row version's inserting transaction.
    newest_xmin: Option<pg_sys::TransactionId>,
    rows: Vec<Row>,
    by_table: HashMap<Oid, usize>,
    /// Whether a TVIEW's table is partitioned (tiered, ADR 0318): a query naming
    /// one of its partitions reads it.
    partitioned: bool,
    /// UNLOGGED TVIEWs with no `pg_tview_valid` row.
    reset: HashSet<String>,
}

impl State {
    fn quiet(&self) -> bool {
        self.reset.is_empty() && self.rows.iter().all(|r| r.marks.is_empty())
    }
}

thread_local! {
    static STATE: Memo<(), Rc<State>> = Memo::new();
    /// A check is running: its own reads (the graph's SPI) are not checked.
    static CHECKING: Cell<bool> = const { Cell::new(false) };
}

/// Why the TVIEWs a query reads are invalid: entity → its marks, `reset`, or
/// the upstream TVIEW it derives its invalidity from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Marked(BTreeSet<Mark>),
    Reset,
    Upstream(String),
}

/// Refuse a query about to start that reads an invalid TVIEW's table.
///
/// SAFETY: `query_desc` is null or a query about to start.
pub unsafe fn check_read(query_desc: *const pg_sys::QueryDesc, eflags: i32) {
    if query_desc.is_null()
        || eflags & pg_sys::EXEC_FLAG_EXPLAIN_ONLY.cast_signed() != 0
        || CHECKING.get()
        || crate::owner::in_extension_work()
        || crate::flush::is_flushing()
        || crate::revision::in_own_script()
    {
        return;
    }
    CHECKING.set(true);
    let guard = scopeguard(|| CHECKING.set(false));
    // SAFETY: the caller's query.
    let snapshot = unsafe { (*query_desc).snapshot };
    let found = all_valid(snapshot).and_then(|valid| {
        if valid {
            return Ok(None);
        }
        // SAFETY: the caller's query.
        let relations = unsafe { range_relations(query_desc) };
        if relations.is_empty() {
            return Ok(None);
        }
        invalid_reads(&relations, snapshot)
    });
    drop(guard);
    match found {
        Ok(None) => {}
        Ok(Some((entity, why))) => refusal(&entity, &why).raise(),
        Err(e) => e.raise_in("pg_tviews: could not read which TVIEWs are invalid"),
    }
}

/// Restores a flag on drop, also while unwinding from an error.
struct ScopeGuard<F: FnMut()>(F);

impl<F: FnMut()> Drop for ScopeGuard<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

const fn scopeguard<F: FnMut()>(f: F) -> ScopeGuard<F> {
    ScopeGuard(f)
}

/// No TVIEW is invalid, under the latest snapshot or under `snapshot`: the
/// common case, settled before the query's range table is read. Under
/// `snapshot` it is only sure when no catalog row is newer than the snapshot's
/// horizon; otherwise [`invalid_reads`] compares the two states. Parallel mode
/// reads the catalog afresh on every call, so it goes straight there.
fn all_valid(snapshot: pg_sys::Snapshot) -> TViewResult<bool> {
    // SAFETY: a plain backend-global flag.
    if unsafe { pg_sys::IsInParallelMode() } {
        return Ok(false);
    }
    let state = latest()?;
    if state.meta.is_none() {
        return Ok(true);
    }
    // SAFETY: a valid snapshot; transaction ids compared as PostgreSQL does.
    let before_snapshot = snapshot.is_null()
        || state.newest_xmin.is_none_or(|newest| unsafe {
            pg_sys::TransactionIdPrecedes(newest, (*snapshot).xmin)
        });
    Ok(state.quiet() && before_snapshot)
}

/// The first invalid TVIEW among `relations`, and why.
fn invalid_reads(
    relations: &[Oid],
    snapshot: pg_sys::Snapshot,
) -> TViewResult<Option<(String, Why)>> {
    let state = latest()?;
    let Some(meta) = state.meta else {
        return Ok(None);
    };
    let read: Vec<usize> = relations
        .iter()
        .filter_map(|&relid| {
            state.by_table.get(&relid).copied().or_else(|| {
                state
                    .partitioned
                    .then(|| partition_root(relid))
                    .flatten()
                    .and_then(|root| state.by_table.get(&root).copied())
            })
        })
        .collect();
    if read.is_empty() {
        return Ok(None);
    }
    // A row version the query's snapshot does not see: the query reads the
    // catalog (and the TVIEWs) as they were before it, so its marks count too.
    // SAFETY: a valid snapshot; transaction ids compared as PostgreSQL does.
    let older = !snapshot.is_null()
        && state.newest_xmin.is_some_and(|newest| unsafe {
            !pg_sys::TransactionIdPrecedes(newest, (*snapshot).xmin)
        })
        && state.rows.iter().any(|r| {
            // SAFETY: a valid snapshot and transaction id.
            r.xmin.is_some_and(|xmin| unsafe {
                !pg_sys::TransactionIdIsCurrentTransactionId(xmin)
                    && pg_sys::XidInMVCCSnapshot(xmin, snapshot)
            })
        });
    let then = if older {
        Some(load(meta, Some(snapshot))?)
    } else {
        None
    };
    if state.quiet() && then.as_ref().is_none_or(State::quiet) {
        return Ok(None);
    }
    let mut marks: BTreeMap<String, BTreeSet<Mark>> = BTreeMap::new();
    for row in state
        .rows
        .iter()
        .chain(then.iter().flat_map(|s| s.rows.iter()))
    {
        if !row.marks.is_empty() {
            marks
                .entry(row.entity.clone())
                .or_default()
                .extend(row.marks.iter().cloned());
        }
    }
    let reset: BTreeSet<&String> = state
        .reset
        .iter()
        .chain(then.iter().flat_map(|s| s.reset.iter()))
        .collect();
    let why_of = |entity: &str| -> Option<Why> {
        marks
            .get(entity)
            .map(|m| Why::Marked(m.clone()))
            .or_else(|| reset.contains(&entity.to_string()).then_some(Why::Reset))
    };
    for &i in &read {
        let entity = &state.rows[i].entity;
        if let Some(why) = why_of(entity) {
            return Ok(Some((entity.clone(), why)));
        }
    }
    // Derived: a TVIEW reading an invalid one. In parallel mode the graph cannot
    // be read (SPI): every TVIEW counts as reading the invalid ones.
    // SAFETY: a plain backend-global flag.
    if unsafe { pg_sys::IsInParallelMode() } {
        let upstream = marks
            .keys()
            .next()
            .cloned()
            .or_else(|| reset.iter().next().map(|e| (*e).clone()));
        return Ok(upstream.map(|u| (state.rows[read[0]].entity.clone(), Why::Upstream(u))));
    }
    let graph = crate::catalog::graph()?;
    let mut upstream: HashMap<String, String> = HashMap::new();
    for entity in &graph.topo_order {
        let found = graph
            .children
            .get(entity)
            .into_iter()
            .flatten()
            .find_map(|child| {
                why_of(child)
                    .map(|_| child.clone())
                    .or_else(|| upstream.get(child).cloned())
            });
        if let Some(found) = found {
            upstream.insert(entity.clone(), found);
        }
    }
    Ok(read.iter().find_map(|&i| {
        let entity = &state.rows[i].entity;
        upstream
            .get(entity)
            .map(|u| (entity.clone(), Why::Upstream(u.clone())))
    }))
}

/// Every TVIEW that reads an invalid one (marked or reset), directly or through
/// other TVIEWs, with the first invalid one found: their reads fail too.
///
/// # Errors
/// A failed catalog read.
pub fn derived() -> TViewResult<BTreeMap<String, String>> {
    let state = latest()?;
    if state.quiet() {
        return Ok(BTreeMap::new());
    }
    let invalid: HashSet<&String> = state
        .rows
        .iter()
        .filter(|r| !r.marks.is_empty())
        .map(|r| &r.entity)
        .chain(state.reset.iter())
        .collect();
    let graph = crate::catalog::graph()?;
    let mut upstream: BTreeMap<String, String> = BTreeMap::new();
    for entity in &graph.topo_order {
        let found = graph
            .children
            .get(entity)
            .into_iter()
            .flatten()
            .find_map(|child| {
                invalid
                    .contains(child)
                    .then(|| child.clone())
                    .or_else(|| upstream.get(child).cloned())
            });
        if let Some(found) = found {
            upstream.insert(entity.clone(), found);
        }
    }
    Ok(upstream)
}

/// The TVIEWs marked with a cause that stops their maintenance (`refused`,
/// `unbound`), as committed now: pending invalidations are accepted first.
///
/// # Errors
/// A failed catalog read.
pub fn unmaintained() -> TViewResult<HashSet<String>> {
    // SAFETY: inside a transaction, outside any catalog access.
    unsafe { pg_sys::AcceptInvalidationMessages() };
    let state = latest()?;
    Ok(state
        .rows
        .iter()
        .filter(|r| r.marks.iter().any(|m| !m.cause.maintained()))
        .map(|r| r.entity.clone())
        .collect())
}

/// Whether `entity`, skipped by this transaction's flush, still is once the
/// flush holds the refresh intent lock on its TVIEW, which a repair's rebuild
/// waits for (and waits on). A repair that committed meanwhile is seen: the
/// entity is maintained again. One not committed yet waits for this transaction
/// before it reads the tables, so it sees the write.
///
/// # Errors
/// A failed catalog read.
pub fn still_unmaintained(entity: &str) -> TViewResult<bool> {
    let table = {
        let state = latest()?;
        state
            .by_table
            .iter()
            .find(|&(_, &row)| state.rows[row].entity == entity)
            .map(|(&table, _)| table)
    };
    if let Some(table) = table {
        let mut pass = crate::concurrency::Pass::default();
        pass.intent(table.to_u32(), crate::concurrency::Side::Refresh);
        crate::concurrency::take(&pass);
    }
    Ok(unmaintained()?.contains(entity))
}

/// The catalog's validity under the latest snapshot, cached until the catalog
/// changes.
fn latest() -> TViewResult<Rc<State>> {
    // A parallel operation may take no new snapshot: read on the active one, and
    // keep it out of the cache. The leader checked the query before it started.
    // SAFETY: plain backend-global state.
    if unsafe { pg_sys::IsInParallelMode() } {
        // SAFETY: as above.
        let active = unsafe { pg_sys::GetActiveSnapshot() };
        return match crate::catalog::queries::meta_table_oid() {
            Some(meta) if !active.is_null() => load(meta, Some(active)).map(Rc::new),
            _ => Ok(Rc::new(State::default())),
        };
    }
    STATE.with(|m| {
        m.get_or_load((), || {
            crate::catalog::queries::meta_table_oid()
                .map_or_else(|| Ok(State::default()), |meta| load(meta, None))
                .map(Rc::new)
        })
    })
}

/// The error a read of `entity`'s invalid TVIEW raises.
fn refusal(entity: &str, why: &Why) -> TViewError {
    let (reasons, repair) = match why {
        Why::Marked(marks) => (
            marks
                .iter()
                .map(|m| format!("{} ({})", m.cause.as_str(), m.source))
                .collect::<Vec<_>>()
                .join(", "),
            marks
                .iter()
                .map(|m| m.cause.repair())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join("; "),
        ),
        Why::Reset => (
            "reset (an UNLOGGED TVIEW emptied by a crash or a promotion)".to_string(),
            "run pg_tviews_refresh, or write to a table it reads".to_string(),
        ),
        Why::Upstream(upstream) => (
            format!("it reads tv_{upstream}, which is invalid"),
            format!("repair tv_{upstream}"),
        ),
    };
    TViewError::TviewInvalid {
        tview: format!("tv_{entity}"),
        reasons,
        repair,
    }
}

/// The relations of the query's range table.
///
/// SAFETY: `query_desc` is a query about to start.
unsafe fn range_relations(query_desc: *const pg_sys::QueryDesc) -> Vec<Oid> {
    // SAFETY: the caller's query; pointers are null-checked, and the range table
    // holds `RangeTblEntry` nodes.
    unsafe {
        if (*query_desc).plannedstmt.is_null() {
            return Vec::new();
        }
        let rtable = (*(*query_desc).plannedstmt).rtable;
        (0..pg_sys::list_length(rtable))
            .filter_map(|i| {
                let rte = pg_sys::list_nth(rtable, i).cast::<pg_sys::RangeTblEntry>();
                (!rte.is_null() && (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION)
                    .then(|| (*rte).relid)
            })
            .collect()
    }
}

/// The root of partition `relid`'s tree; `None` for a relation that is not a
/// partition. Syscache lookups, no SPI.
fn partition_root(relid: Oid) -> Option<Oid> {
    // SAFETY: syscache lookups by OID; pg_partition_root returns a partition's
    // root, never NULL for one.
    unsafe {
        if !pg_sys::get_rel_relispartition(relid) {
            return None;
        }
        let root = pg_sys::OidFunctionCall1Coll(
            Oid::from(pg_sys::F_PG_PARTITION_ROOT),
            pg_sys::InvalidOid,
            pg_sys::Datum::from(relid),
        );
        Oid::from_datum(root, false)
    }
}

/// Read the catalog's validity by a scan, at `snapshot`, or at the latest one.
fn load(meta: Oid, snapshot: Option<pg_sys::Snapshot>) -> TViewResult<State> {
    // SAFETY: a scan of the catalog table under AccessShareLock, opened and closed
    // here, inside a transaction; attribute numbers come from the table's own
    // descriptor.
    unsafe {
        let attnum = |name: &std::ffi::CStr| pg_sys::get_attnum(meta, name.as_ptr());
        let (entity_at, table_at, invalid_at) =
            (attnum(c"entity"), attnum(c"table_oid"), attnum(c"invalid"));
        if entity_at <= 0 || table_at <= 0 {
            return Err(TViewError::CatalogError {
                operation: "Read which TVIEWs are invalid".to_string(),
                pg_error: "the catalog table has no entity or table_oid column".to_string(),
            });
        }
        let rel = pg_sys::table_open(meta, pg_sys::AccessShareLock.cast_signed());
        let snapshot = match snapshot {
            Some(s) => s,
            None => pg_sys::GetLatestSnapshot(),
        };
        let registered = pg_sys::RegisterSnapshot(snapshot);
        let flags = pg_sys::ScanOptions::SO_TYPE_SEQSCAN
            | pg_sys::ScanOptions::SO_ALLOW_STRAT
            | pg_sys::ScanOptions::SO_ALLOW_SYNC
            | pg_sys::ScanOptions::SO_ALLOW_PAGEMODE;
        let scan = pg_sys::heap_beginscan(
            rel,
            registered,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            flags,
        );
        let desc = (*rel).rd_att;
        let natts = usize::try_from((*desc).natts).unwrap_or(0);
        let mut values = vec![pg_sys::Datum::from(0); natts];
        let mut nulls = vec![true; natts];
        let mut state = State {
            meta: Some(meta),
            ..State::default()
        };
        let mut unlogged = Vec::new();
        loop {
            let tuple = pg_sys::heap_getnext(scan, pg_sys::ScanDirection::ForwardScanDirection);
            if tuple.is_null() {
                break;
            }
            pg_sys::heap_deform_tuple(tuple, desc, values.as_mut_ptr(), nulls.as_mut_ptr());
            let at = |n: pg_sys::AttrNumber| usize::try_from(n - 1).unwrap_or(usize::MAX);
            if nulls[at(entity_at)] || nulls[at(table_at)] {
                continue;
            }
            let entity = String::from_datum(values[at(entity_at)], false).unwrap_or_default();
            let table = Oid::from_datum(values[at(table_at)], false).unwrap_or(pg_sys::InvalidOid);
            let marks = if invalid_at > 0 && !nulls[at(invalid_at)] {
                parse_marks(values[at(invalid_at)])
            } else {
                BTreeSet::new()
            };
            let header = (*tuple).t_data;
            let frozen = u32::from((*header).t_infomask) & pg_sys::HEAP_XMIN_FROZEN
                == pg_sys::HEAP_XMIN_FROZEN;
            let xmin = (!frozen).then(|| (*header).t_choice.t_heap.t_xmin);
            if let Some(x) = xmin
                && state
                    .newest_xmin
                    .is_none_or(|newest| pg_sys::TransactionIdPrecedes(newest, x))
            {
                state.newest_xmin = Some(x);
            }
            // A registration may outlive its table: get_rel_persistence raises
            // for a relation that is gone, get_rel_relkind does not.
            if pg_sys::get_rel_relkind(table) != 0
                && pg_sys::get_rel_persistence(table)
                    == pg_sys::RELPERSISTENCE_UNLOGGED.cast_signed()
            {
                unlogged.push(entity.clone());
            }
            if pg_sys::get_rel_relkind(table) == pg_sys::RELKIND_PARTITIONED_TABLE.cast_signed() {
                state.partitioned = true;
            }
            state.by_table.insert(table, state.rows.len());
            state.rows.push(Row {
                entity,
                marks,
                xmin,
            });
        }
        pg_sys::heap_endscan(scan);
        pg_sys::table_close(rel, pg_sys::AccessShareLock.cast_signed());
        // A standby reads no UNLOGGED table, TVIEWs included.
        if !unlogged.is_empty() && !pg_sys::RecoveryInProgress() {
            let valid = valid_unlogged(registered);
            state.reset = unlogged
                .into_iter()
                .filter(|e| !valid.contains(e))
                .collect();
        }
        pg_sys::UnregisterSnapshot(registered);
        Ok(state)
    }
}

/// The entities of `pg_tview_valid`, at `snapshot`.
///
/// SAFETY: inside a transaction, with `snapshot` registered.
unsafe fn valid_unlogged(snapshot: pg_sys::Snapshot) -> HashSet<String> {
    let mut found = HashSet::new();
    let Ok(schema) = std::ffi::CString::new(crate::utils::ext_schema()) else {
        return found;
    };
    // SAFETY: as the caller's; the table is scanned under AccessShareLock.
    unsafe {
        let namespace = pg_sys::get_namespace_oid(schema.as_ptr(), true);
        let table = pg_sys::get_relname_relid(c"pg_tview_valid".as_ptr(), namespace);
        if table == pg_sys::InvalidOid {
            return found;
        }
        let rel = pg_sys::table_open(table, pg_sys::AccessShareLock.cast_signed());
        let scan = pg_sys::heap_beginscan(
            rel,
            snapshot,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            pg_sys::ScanOptions::SO_TYPE_SEQSCAN | pg_sys::ScanOptions::SO_ALLOW_PAGEMODE,
        );
        let desc = (*rel).rd_att;
        let mut values = [pg_sys::Datum::from(0); 1];
        let mut nulls = [true; 1];
        loop {
            let tuple = pg_sys::heap_getnext(scan, pg_sys::ScanDirection::ForwardScanDirection);
            if tuple.is_null() {
                break;
            }
            if (*desc).natts != 1 {
                break;
            }
            pg_sys::heap_deform_tuple(tuple, desc, values.as_mut_ptr(), nulls.as_mut_ptr());
            if !nulls[0]
                && let Some(entity) = String::from_datum(values[0], false)
            {
                found.insert(entity);
            }
        }
        pg_sys::heap_endscan(scan);
        pg_sys::table_close(rel, pg_sys::AccessShareLock.cast_signed());
    }
    found
}

/// The marks of an `invalid` jsonb datum.
fn parse_marks(datum: pg_sys::Datum) -> BTreeSet<Mark> {
    // SAFETY: a non-null jsonb datum of the catalog row.
    let Some(json) = (unsafe { pgrx::JsonB::from_datum(datum, false) }) else {
        return BTreeSet::new();
    };
    json.0
        .as_object()
        .map_or_default(|o| o.keys().filter_map(|k| Mark::parse(k)).collect())
}

// ── marking and clearing ────────────────────────────────────────────────────

/// Mark `entity` with each of `marks`, in this transaction. The catalog rows are
/// locked in entity order first, and written as the extension owner: the DDL
/// that marks may be run by a plain table owner.
///
/// # Errors
/// A failed catalog write.
pub fn mark(marks: &[(String, Mark, Option<String>)]) -> TViewResult<()> {
    if marks.is_empty() {
        return Ok(());
    }
    let entities: BTreeSet<&str> = marks.iter().map(|(e, _, _)| e.as_str()).collect();
    crate::owner::as_extension_owner(|| {
        lock_rows(&entities)?;
        for (entity, mark, sqlstate) in marks {
            crate::catalog::invalid::add_mark(entity, &mark.key(), sqlstate.as_deref())?;
        }
        Ok(())
    })?;
    invalidate();
    Ok(())
}

/// Clear `entity`'s marks named by `keys`.
///
/// # Errors
/// A failed catalog write.
pub fn clear(entity: &str, marks: &[Mark]) -> TViewResult<()> {
    if marks.is_empty() {
        return Ok(());
    }
    let keys: Vec<String> = marks.iter().map(Mark::key).collect();
    crate::owner::as_extension_owner(|| {
        lock_rows(&BTreeSet::from([entity]))?;
        crate::catalog::invalid::remove_marks(entity, &keys)
    })?;
    invalidate();
    Ok(())
}

/// `entity`'s marks, read in this transaction.
///
/// # Errors
/// A failed catalog read.
pub fn marks_of(entity: &str) -> TViewResult<BTreeSet<Mark>> {
    let keys =
        crate::catalog::invalid::mark_keys(entity).map_err(|e| TViewError::CatalogError {
            operation: format!("Read the marks of tv_{entity}"),
            pg_error: e.to_string(),
        })?;
    Ok(keys.iter().filter_map(|k| Mark::parse(k)).collect())
}

/// What runs a repair: what it may clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repairing {
    /// `pg_tviews_refresh`: the marks of a sound plan.
    Refresh,
    /// `pg_tviews_reregister`, after the re-derivation passed: every mark whose
    /// cause is gone.
    Reregister,
}

/// Begin the repair of `entity`'s marks, before its rows are rebuilt: lock
/// every table it reads (and each partition of one) and its own table in
/// `SHARE UPDATE EXCLUSIVE` mode, in OID order (it conflicts with `DISABLE` and
/// `ENABLE TRIGGER`, not with writers), then its catalog row; check that each
/// mark's cause is gone. Returns the marks to clear once the rows are rebuilt,
/// in this transaction ([`clear`]).
///
/// # Errors
/// [`TViewError::TviewInvalid`] when a mark this repair cannot clear remains
/// (a refresh of a `refused` or `unbound` TVIEW, a trigger still disabled, a
/// table still subscribed); a failed catalog read.
pub fn prepare_repair(entity: &str, how: Repairing) -> TViewResult<Vec<Mark>> {
    let sources = crate::catalog::invalid::sources_of(entity)?;
    for &relid in &sources {
        // SAFETY: an existing relation's OID, locked until the transaction ends.
        unsafe {
            pg_sys::LockRelationOid(relid, pg_sys::ShareUpdateExclusiveLock.cast_signed());
        }
    }
    let marks = crate::owner::as_extension_owner(|| {
        lock_rows(&BTreeSet::from([entity]))?;
        marks_of(entity)
    })?;
    if marks.is_empty() {
        return Ok(Vec::new());
    }
    let stuck: BTreeSet<Mark> = marks
        .iter()
        .filter(|m| how == Repairing::Refresh && !m.cause.maintained())
        .cloned()
        .collect();
    if !stuck.is_empty() {
        return Err(refusal(entity, &Why::Marked(stuck)));
    }
    let disabled = disabled_triggers(&sources)?;
    let subscribed = subscribed_tables(&sources)?;
    let still: Vec<String> = disabled.iter().chain(&subscribed).cloned().collect();
    let blocked = |m: &Mark| match m.cause {
        Cause::TriggersDisabled => !disabled.is_empty(),
        Cause::Subscribed => !subscribed.is_empty(),
        Cause::Refused | Cause::Unbound => false,
    };
    if how == Repairing::Refresh && marks.iter().any(blocked) {
        return Err(TViewError::TviewInvalid {
            tview: format!("tv_{entity}"),
            reasons: format!(
                "pg_tviews still misses writes to what it reads: {}",
                still.join(", ")
            ),
            repair: marks
                .iter()
                .filter(|m| blocked(m))
                .map(|m| m.cause.repair())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join("; "),
        });
    }
    Ok(marks.into_iter().filter(|m| !blocked(m)).collect())
}

/// `pg_tviews`' triggers among `tables` that do not fire in a session of origin
/// role, by name.
fn disabled_triggers(tables: &[Oid]) -> TViewResult<Vec<String>> {
    let sql = format!(
        "SELECT pg_catalog.format('%I on %s', t.tgname, t.tgrelid::pg_catalog.regclass) \
         FROM pg_catalog.pg_trigger t \
         JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
         WHERE t.tgrelid = ANY ($1) \
           AND p.pronamespace = '{schema}'::pg_catalog.regnamespace \
           AND p.proname IN ({handlers}) \
           AND t.tgenabled NOT IN ('O', 'A') \
         ORDER BY 1",
        schema = crate::utils::ext_schema(),
        handlers = crate::dependency::triggers::all_handlers_sql(),
    );
    crate::utils::spi::strings(&sql, &[crate::utils::spi::oid_array(tables.to_vec())])
}

/// The tables among `tables` a logical replication subscription writes.
fn subscribed_tables(tables: &[Oid]) -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(
        "SELECT DISTINCT s.srrelid::pg_catalog.regclass::pg_catalog.text \
         FROM pg_catalog.pg_subscription_rel s WHERE s.srrelid = ANY ($1) ORDER BY 1",
        &[crate::utils::spi::oid_array(tables.to_vec())],
    )
}

/// Lock the catalog rows of `entities`, in entity order: two markers never wait
/// on each other in opposite orders.
fn lock_rows(entities: &BTreeSet<&str>) -> TViewResult<()> {
    let list: Vec<String> = entities.iter().map(|e| (*e).to_string()).collect();
    crate::catalog::invalid::lock_rows(&list)
}

/// Every backend drops its cached validity once this transaction commits; this
/// one at once.
pub fn invalidate() {
    if let Some(meta) = crate::catalog::queries::meta_table_oid() {
        // SAFETY: an existing relation, inside a transaction.
        unsafe { pg_sys::CacheInvalidateRelcacheByRelid(meta) };
    }
}

#[cfg(test)]
mod tests {
    use super::{Cause, Mark};

    #[test]
    fn a_mark_key_round_trips() {
        let mark = Mark {
            cause: Cause::TriggersDisabled,
            source: "public.tb_x".into(),
        };
        assert_eq!(mark.key(), "triggers_disabled:public.tb_x");
        assert_eq!(Mark::parse(&mark.key()), Some(mark));
    }

    #[test]
    fn a_source_may_hold_a_colon() {
        let mark = Mark::parse("refused:rule: partition read").unwrap();
        assert_eq!(mark.cause, Cause::Refused);
        assert_eq!(mark.source, "rule: partition read");
    }

    #[test]
    fn an_unknown_cause_is_no_mark() {
        assert_eq!(Mark::parse("other:x"), None);
        assert_eq!(Mark::parse("refused"), None);
    }

    #[test]
    fn only_sound_plans_are_maintained() {
        assert!(Cause::TriggersDisabled.maintained());
        assert!(Cause::Subscribed.maintained());
        assert!(!Cause::Refused.maintained());
        assert!(!Cause::Unbound.maintained());
    }
}
