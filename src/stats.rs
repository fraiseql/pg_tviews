//! Per-TVIEW refresh statistics, readable from any session (ADR 0221).
//!
//! A backend adds to a local map while its transaction refreshes TVIEWs, and
//! merges it into shared memory when the transaction ends, committed or not: no
//! SPI. The counters are atomic, so a merge into slots that exist takes the lock
//! shared, and concurrent transactions do not wait on each other; only taking a
//! slot, freeing one or zeroing counters takes it exclusively. A reader may see one
//! transaction's additions to some counters before the others. The shared table holds a fixed number
//! of TVIEWs for the whole cluster, keyed by database and table; a TVIEW that
//! finds it full is untracked, and the view says so. Counters start over at a
//! restart, a reset, and a rebuild (a new table).
//!
//! The same table counts, for the whole cluster, the transactions committed
//! without publishing their changes ([`feed_gaps`]): only a restart starts it over.

use pgrx::pg_guard;
use pgrx::pg_sys::{self, Oid};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// TVIEWs the cluster tracks (a power of two).
const CAPACITY: usize = 4096;

/// What a refresh counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counter {
    /// Rows recomputed from the backing view.
    ViewRecomputes,
    /// Refreshes skipped because the row already held the result.
    NoopSkipped,
    /// Direct patches captured by a row trigger.
    PatchCaptured,
    /// Rows patched in place.
    PatchApplied,
    /// Patched rows recomputed instead.
    PatchFallbacks,
    /// Parent lookups skipped because the child's row did not change.
    PropagationPruned,
    /// Rows inserted or updated.
    RowsWritten,
    /// Rows deleted.
    RowsDeleted,
    /// Whole-TVIEW refreshes.
    FullRefreshes,
    /// Microseconds spent refreshing.
    RefreshMicros,
    /// Rows of a tiered TVIEW moved from cold to hot by a write (ADR 0318).
    Promotions,
    /// Rows of a tiered TVIEW moved from hot to cold by `pg_tviews_move_settled`.
    Demotions,
}

const COUNTERS: usize = 12;

/// Counters of rows moved between tiers: a transaction that does not commit
/// moved none, so its additions are dropped where the others are kept.
const COMMITTED_ONLY: [Counter; 2] = [Counter::Promotions, Counter::Demotions];

/// One TVIEW's counters. `db` 0 marks a free slot (no database has OID 0): the
/// all-zero slot is free, so zeroed memory is an empty table. `db`, `table` and
/// `since` change only under the exclusive lock; `counts` are added to under the
/// shared one.
#[derive(Debug)]
#[repr(C)]
struct Slot {
    db: u32,
    table: u32,
    since: pg_sys::TimestampTz,
    counts: [AtomicU64; COUNTERS],
}

impl Slot {
    const fn new(db: u32, table: u32, since: pg_sys::TimestampTz) -> Self {
        Self {
            db,
            table,
            since,
            counts: [const { AtomicU64::new(0) }; COUNTERS],
        }
    }

    /// The counters, each read once.
    fn counts(&self) -> [u64; COUNTERS] {
        std::array::from_fn(|i| self.counts[i].load(Ordering::Relaxed))
    }

    /// Add `counts` (wrapping: a u64 of events or microseconds does not wrap).
    fn add(&self, counts: &[u64; COUNTERS]) {
        for (total, &n) in self.counts.iter().zip(counts) {
            if n > 0 {
                total.fetch_add(n, Ordering::Relaxed);
            }
        }
    }
}

/// The cluster's table, in shared memory; all zeros is empty.
#[repr(C)]
pub struct Table {
    slots: [Slot; CAPACITY],
    /// A TVIEW found the table full since the last reset.
    overflowed: bool,
    /// Transactions committed unpublished since the server started (#247),
    /// atomic: bumped and read without the lock.
    feed_gaps: AtomicU64,
}

impl Table {
    fn home(db: u32, table: u32) -> usize {
        // Fibonacci hashing of the pair.
        let key = (u64::from(db) << 32) | u64::from(table);
        let mixed = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        usize::try_from(mixed >> (64 - CAPACITY.trailing_zeros())).unwrap_or(0)
    }

    /// The slot of `(db, table)`, if it has one.
    fn find(&self, db: u32, table: u32) -> Option<usize> {
        let mut i = Self::home(db, table);
        for _ in 0..CAPACITY {
            let slot = &self.slots[i];
            if slot.db == 0 {
                return None;
            }
            if slot.db == db && slot.table == table {
                return Some(i);
            }
            i = (i + 1) % CAPACITY;
        }
        None
    }

    /// Add `counts` to the slot of `(db, table)`: false when it has none. Needs
    /// only shared access (the lock taken shared).
    fn add_existing(&self, db: u32, table: u32, counts: &[u64; COUNTERS]) -> bool {
        self.find(db, table)
            .map(|i| self.slots[i].add(counts))
            .is_some()
    }

    /// The slot of `(db, table)`, taken now if it had none; `None` when full.
    fn find_or_take(&mut self, db: u32, table: u32, now: pg_sys::TimestampTz) -> Option<usize> {
        let mut i = Self::home(db, table);
        for _ in 0..CAPACITY {
            let slot = &mut self.slots[i];
            if slot.db == db && slot.table == table {
                return Some(i);
            }
            if slot.db == 0 {
                *slot = Slot::new(db, table, now);
                return Some(i);
            }
            i = (i + 1) % CAPACITY;
        }
        None
    }

    /// Free the slots of database `db` (the table has room again if it held any).
    fn free_database(&mut self, db: u32) {
        while let Some(i) = self.slots.iter().position(|slot| slot.db == db) {
            self.free(i);
        }
    }

    /// Free slot `i`, moving back the slots after it that probed past it.
    fn free(&mut self, mut i: usize) {
        let mut j = i;
        loop {
            self.slots[i] = Slot::new(0, 0, 0);
            loop {
                j = (j + 1) % CAPACITY;
                let slot = &self.slots[j];
                if slot.db == 0 {
                    self.overflowed = false;
                    return;
                }
                let home = Self::home(slot.db, slot.table);
                // Slot j stays unless its home lies cyclically in (i, j].
                let stays = if i <= j {
                    i < home && home <= j
                } else {
                    i < home || home <= j
                };
                if !stays {
                    // Slot i is free: the swap moves j into it and frees j.
                    self.slots.swap(i, j);
                    i = j;
                    break;
                }
            }
        }
    }
}

const NAME: &CStr = c"pg_tviews_stats";

/// The shared table and its lock, once the startup hook found them; null when
/// the library was not preloaded.
static TABLE: AtomicPtr<Table> = AtomicPtr::new(std::ptr::null_mut());
static LOCK: AtomicPtr<pg_sys::LWLock> = AtomicPtr::new(std::ptr::null_mut());

static mut PREV_SHMEM_REQUEST: pg_sys::shmem_request_hook_type = None;
static mut PREV_SHMEM_STARTUP: pg_sys::shmem_startup_hook_type = None;

/// The shared table under its lock, shared or exclusive; released on drop.
struct Locked {
    table: *mut Table,
    lock: *mut pg_sys::LWLock,
}

impl Locked {
    fn acquire(mode: pg_sys::LWLockMode::Type) -> Option<Self> {
        let (table, lock) = (TABLE.load(Ordering::Acquire), LOCK.load(Ordering::Acquire));
        if table.is_null() || lock.is_null() {
            return None;
        }
        // SAFETY: the tranche's lock, set up by the startup hook.
        unsafe { pg_sys::LWLockAcquire(lock, mode) };
        Some(Self { table, lock })
    }
}

impl std::ops::Deref for Locked {
    type Target = Table;
    fn deref(&self) -> &Table {
        // SAFETY: the shared table, held under its lock while `self` lives.
        unsafe { &*self.table }
    }
}

impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut Table {
        // SAFETY: as in `deref`; exclusive callers took the lock exclusively.
        unsafe { &mut *self.table }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: the lock `acquire` took.
        unsafe { pg_sys::LWLockRelease(self.lock) };
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn request_shmem() {
    // SAFETY: called by the postmaster's shmem_request_hook, once.
    unsafe {
        if let Some(prev) = PREV_SHMEM_REQUEST {
            pg_sys::ffi::pg_guard_ffi_boundary(|| prev());
        }
        pg_sys::RequestAddinShmemSpace(std::mem::size_of::<Table>());
        pg_sys::RequestNamedLWLockTranche(NAME.as_ptr(), 1);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn startup_shmem() {
    // SAFETY: called by shmem_startup_hook, after request_shmem asked for the
    // table's space; a table found already is not touched.
    unsafe {
        if let Some(prev) = PREV_SHMEM_STARTUP {
            pg_sys::ffi::pg_guard_ffi_boundary(|| prev());
        }
        let table = crate::utils::shmem::init_struct::<Table>(NAME, |table| {
            std::ptr::write_bytes(table, 0, 1);
        });
        TABLE.store(table, Ordering::Release);
        LOCK.store(
            &raw mut (*pg_sys::GetNamedLWLockTranche(NAME.as_ptr())).lock,
            Ordering::Release,
        );
    }
}

thread_local! {
    /// This transaction's additions: entity -> (table, counts).
    static LOCAL: RefCell<HashMap<String, (Oid, [u64; COUNTERS])>> = RefCell::new(HashMap::new());
}

/// Request the shared table. Only while the library is preloaded: a session
/// loading it later has no shared memory to ask for, and `tviews.stats` says so.
pub fn init() {
    // SAFETY: _PG_init during shared_preload_libraries: the hooks are installed
    // once, before any backend starts, chaining the previous ones.
    unsafe {
        if !pg_sys::process_shared_preload_libraries_in_progress {
            return;
        }
        PREV_SHMEM_REQUEST = pg_sys::shmem_request_hook;
        pg_sys::shmem_request_hook = Some(request_shmem);
        PREV_SHMEM_STARTUP = pg_sys::shmem_startup_hook;
        pg_sys::shmem_startup_hook = Some(startup_shmem);
    }
}

/// Whether the shared table exists in this server.
#[must_use]
pub fn available() -> bool {
    !TABLE.load(Ordering::Acquire).is_null()
}

/// Add `n` to `counter` of `entity`'s TVIEW, for this transaction. A TVIEW whose
/// catalog row cannot be read is not counted.
pub fn add(entity: &str, counter: Counter, n: u64) {
    if n == 0 || !available() {
        return;
    }
    let known = LOCAL.with_borrow_mut(|local| {
        local.get_mut(entity).map(|(_, counts)| {
            counts[counter as usize] = counts[counter as usize].saturating_add(n);
        })
    });
    if known.is_some() {
        return;
    }
    let Ok(Some(meta)) = crate::catalog::TviewMeta::load_by_entity(entity) else {
        return;
    };
    LOCAL.with_borrow_mut(|local| {
        let (_, counts) = local
            .entry(entity.to_string())
            .or_insert((meta.tview_oid, [0; COUNTERS]));
        counts[counter as usize] = counts[counter as usize].saturating_add(n);
    });
}

/// Merge this transaction's additions into the shared table as it commits
/// (`PRE_COMMIT`, when the catalog is still readable): a TVIEW whose table is
/// in what commits gets a slot if it has none. Runs in a transaction callback:
/// no SPI, nothing that can fail.
pub fn merge_committing() {
    merge_into(true);
}

/// Merge what is left at the end of a transaction however it ends (an aborted
/// or prepared one's additions) into the slots its TVIEWs already have: a TVIEW
/// created in a transaction that did not commit takes no slot. Runs in a
/// transaction callback: no SPI, nothing that can fail.
pub fn merge() {
    merge_into(false);
}

fn merge_into(committing: bool) {
    let mut local = LOCAL.with_borrow_mut(std::mem::take);
    if !committing {
        for (_, counts) in local.values_mut() {
            for counter in COMMITTED_ONLY {
                counts[counter as usize] = 0;
            }
        }
    }
    if local.is_empty() || !available() {
        return;
    }
    // Whether each table may take a slot, decided before the lock is held: its
    // relation is in the committing transaction's catalog (one created in a
    // subtransaction that rolled back is not).
    #[allow(clippy::needless_collect)] // Reason: the catalog lookups run before the lock is taken
    let local: Vec<(Oid, [u64; COUNTERS], bool)> = local
        .into_values()
        .map(|(oid, counts)| (oid, counts, committing && relation_exists(oid)))
        .collect();
    // SAFETY: reads backend globals.
    let (db, now) = unsafe { (pg_sys::MyDatabaseId.to_u32(), pg_sys::GetCurrentTimestamp()) };
    // Into the slots that exist, under the shared lock: concurrent transactions
    // merge side by side.
    let missing: Vec<(Oid, [u64; COUNTERS])> = {
        let Some(table) = Locked::acquire(pg_sys::LWLockMode::LW_SHARED) else {
            return;
        };
        local
            .into_iter()
            .filter(|(oid, counts, may_take)| {
                !table.add_existing(db, oid.to_u32(), counts) && *may_take
            })
            .map(|(oid, counts, _)| (oid, counts))
            .collect()
    };
    if missing.is_empty() {
        return;
    }
    // A TVIEW counting for the first time takes its slot, exclusively.
    let Some(mut table) = Locked::acquire(pg_sys::LWLockMode::LW_EXCLUSIVE) else {
        return;
    };
    for (oid, counts) in missing {
        match table.find_or_take(db, oid.to_u32(), now) {
            Some(i) => table.slots[i].add(&counts),
            None => table.overflowed = true,
        }
    }
}

/// Whether relation `oid` is in the current transaction's catalog.
fn relation_exists(oid: Oid) -> bool {
    // SAFETY: a syscache lookup by OID, in a transaction (PRE_COMMIT).
    unsafe {
        pg_sys::SearchSysCacheExists(
            crate::pg_compat::syscache(pg_sys::SysCacheIdentifier::RELOID),
            pg_sys::Datum::from(oid),
            pg_sys::Datum::from(0),
            pg_sys::Datum::from(0),
            pg_sys::Datum::from(0),
        )
    }
}

/// One TVIEW's counters as `tviews.stats` shows them, and when they started.
pub struct Counts {
    pub counts: [u64; COUNTERS],
    pub since: pg_sys::TimestampTz,
}

impl Counts {
    #[must_use]
    pub const fn get(&self, counter: Counter) -> u64 {
        self.counts[counter as usize]
    }
}

/// The counters of the current database's TVIEWs, by table, and whether the
/// table overflowed (a TVIEW missing from it is then untracked, not idle).
///
/// # Errors
/// [`crate::TViewError::WrongState`] when the library was not preloaded.
pub fn read() -> crate::TViewResult<(HashMap<Oid, Counts>, bool)> {
    // SAFETY: reads a backend global.
    let db = unsafe { pg_sys::MyDatabaseId.to_u32() };
    let table = Locked::acquire(pg_sys::LWLockMode::LW_SHARED).ok_or_else(unavailable)?;
    let counts = table
        .slots
        .iter()
        .filter(|slot| slot.db == db)
        .map(|slot| {
            (
                Oid::from(slot.table),
                Counts {
                    counts: slot.counts(),
                    since: slot.since,
                },
            )
        })
        .collect();
    Ok((counts, table.overflowed))
}

/// Zero the counters of `tables` (TVIEWs of the current database), from now on:
/// each gets a slot, so it shows when its counters started even before it
/// counts anything. With `whole_database`, the slots of the database's other
/// tables (TVIEWs since dropped) are freed first.
///
/// # Errors
/// [`crate::TViewError::WrongState`] when the library was not preloaded.
pub fn reset(tables: &[Oid], whole_database: bool) -> crate::TViewResult<()> {
    // SAFETY: reads backend globals.
    let (db, now) = unsafe { (pg_sys::MyDatabaseId.to_u32(), pg_sys::GetCurrentTimestamp()) };
    let mut shared = Locked::acquire(pg_sys::LWLockMode::LW_EXCLUSIVE).ok_or_else(unavailable)?;
    if whole_database {
        shared.free_database(db);
        shared.overflowed = false;
    }
    for table in tables {
        match shared.find_or_take(db, table.to_u32(), now) {
            Some(i) => {
                for count in &mut shared.slots[i].counts {
                    *count.get_mut() = 0;
                }
                shared.slots[i].since = now;
            }
            None => shared.overflowed = true,
        }
    }
    Ok(())
}

/// The shared gap counter, once the startup hook found the table.
fn gaps() -> Option<&'static AtomicU64> {
    let table = TABLE.load(Ordering::Acquire);
    // SAFETY: the shared table, set up by the startup hook and never freed; the
    // counter is atomic, so no lock is needed to read or bump it.
    (!table.is_null()).then(|| unsafe { &(*table).feed_gaps })
}

/// Count a transaction committed without publishing its changes (#247). Runs in
/// the transaction callback at `COMMIT`, once the transaction is visible: a
/// listener that evicts when the counter moves never reads its rows stale
/// afterwards. No SPI, no lock, nothing that can fail.
pub fn add_feed_gap() {
    if let Some(gaps) = gaps() {
        gaps.fetch_add(1, Ordering::AcqRel);
    }
}

/// The transactions the cluster committed without publishing their changes since
/// the server started: a listener that sees it move missed some.
///
/// # Errors
/// [`crate::TViewError::WrongState`] when the library was not preloaded: a
/// listener must not read "none" where nothing is counted.
pub fn feed_gaps() -> crate::TViewResult<u64> {
    gaps()
        .map(|gaps| gaps.load(Ordering::Acquire))
        .ok_or_else(|| crate::TViewError::WrongState {
            reason: "pg_tviews_count_feed_gaps() needs the library preloaded: \
                     shared_preload_libraries = 'pg_tviews', then restart"
                .to_string(),
        })
}

/// When counters without a slot started: at the server's start, since a reset
/// gives every TVIEW it zeroes a slot.
#[must_use]
pub fn started() -> pg_sys::TimestampTz {
    // SAFETY: reads a backend global, set once by the postmaster.
    unsafe { pg_sys::PgStartTime }
}

/// Forget the TVIEWs of database `db`, dropped: `DROP DATABASE` drops no table
/// one by one, and the slots of a cluster that creates and drops databases (test
/// runs) would fill the table for good.
pub fn forget_database(db: Oid) {
    if let Some(mut shared) = Locked::acquire(pg_sys::LWLockMode::LW_EXCLUSIVE) {
        shared.free_database(db.to_u32());
    }
}

/// The slots each database holds, by database OID (test builds: #290).
#[cfg(feature = "test-hooks")]
pub fn slots_by_database() -> std::collections::BTreeMap<u32, usize> {
    let mut out = std::collections::BTreeMap::new();
    if let Some(shared) = Locked::acquire(pg_sys::LWLockMode::LW_SHARED) {
        for slot in shared.slots.iter().filter(|slot| slot.db != 0) {
            *out.entry(slot.db).or_insert(0) += 1;
        }
    }
    out
}

#[cfg(feature = "test-hooks")]
thread_local! {
    /// The refreshes and recomputes the fail-closed rule forced in this session, by reason
    /// (`stopgap:<reason>`), as `pg_tviews_show_queue()` reports them.
    static PATCH_STATS: std::cell::RefCell<std::collections::BTreeMap<String, u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

/// Test builds: a write to table `relid` refreshed `entity`'s TVIEW, which its
/// plan's column list alone would have skipped or patched, for `reasons`. Counted for the
/// session, and logged, so a run over many sessions can count them in the
/// server log.
#[cfg(feature = "test-hooks")]
pub fn record_stopgap(reasons: &[&str], entity: &str, relid: u32) {
    for reason in reasons {
        let code = format!("stopgap:{reason}");
        pgrx::log!("pg_tviews {code} tv_{entity} table {relid}");
        PATCH_STATS.with_borrow_mut(|m| *m.entry(code).or_insert(0) += 1);
    }
}

/// Whether a patch of `meta`'s TVIEW may stand on what its plan says it reads
/// of table `relid`: its read set is complete and holds under
/// [`crate::catalog::facts::patch_env`]. Test builds count a refusal
/// ([`count_refusal`]).
#[must_use]
pub fn patch_reads_known(meta: &crate::catalog::TviewMeta, relid: u32) -> bool {
    use crate::catalog::facts;
    let known = crate::decide::trusted_read_set(
        &facts::read_set(meta, relid),
        facts::patch_env(meta, relid),
    )
    .is_some();
    #[cfg(feature = "test-hooks")]
    if !known {
        count_refusal(meta, relid);
    }
    known
}

/// Test builds: a decision refused to skip or patch `meta`'s TVIEW for a write
/// to table `relid` that the columns its definition names would have allowed:
/// count why, as [`record_stopgap`] does
/// ([`crate::catalog::stopgap::reasons`]).
#[cfg(feature = "test-hooks")]
pub fn count_refusal(meta: &crate::catalog::TviewMeta, relid: u32) {
    record_stopgap(
        &crate::catalog::stopgap::reasons(meta, relid),
        &meta.entity_name,
        relid,
    );
}

/// Test builds: the refreshes [`record_stopgap`] counted in this session.
#[cfg(feature = "test-hooks")]
pub fn patch_stats() -> std::collections::BTreeMap<String, u64> {
    PATCH_STATS.with_borrow(Clone::clone)
}

/// Forget `table`, dropped or replaced by a rebuild: its slot, and what this
/// transaction counted for it, which would take the slot again at its end.
pub fn forget(table: Oid) {
    LOCAL.with_borrow_mut(|local| local.retain(|_, (oid, _)| *oid != table));
    // SAFETY: reads a backend global.
    let db = unsafe { pg_sys::MyDatabaseId.to_u32() };
    if let Some(mut shared) = Locked::acquire(pg_sys::LWLockMode::LW_EXCLUSIVE)
        && let Some(i) = shared.find(db, table.to_u32())
    {
        shared.free(i);
    }
}

fn unavailable() -> crate::TViewError {
    crate::TViewError::WrongState {
        reason: "tviews.stats needs the library preloaded: \
                 shared_preload_libraries = 'pg_tviews', then restart"
            .to_string(),
    }
}

/// An eligible direct-patch capture of `entity`'s TVIEW: in the session's
/// metrics and `tviews.stats`.
pub fn record_direct_patch_captured(entity: &str) {
    crate::metrics::metrics_api::record_direct_patch_captured();
    add(entity, Counter::PatchCaptured, 1);
}

/// `n` rows of `entity`'s TVIEW updated directly by a patch.
pub fn record_direct_patches_applied(entity: &str, n: u64) {
    crate::metrics::metrics_api::record_direct_patches_applied(n);
    add(entity, Counter::PatchApplied, n);
}

/// `n` patched keys of `entity`'s TVIEW that fell back to recompute.
pub fn record_direct_patch_fallbacks(entity: &str, n: u64) {
    crate::metrics::metrics_api::record_direct_patch_fallbacks(n);
    add(entity, Counter::PatchFallbacks, n);
}

/// `n` rows of `entity`'s TVIEW recomputed from the backing view.
pub fn record_view_recomputes(entity: &str, n: u64) {
    crate::metrics::metrics_api::record_view_recomputes(n);
    add(entity, Counter::ViewRecomputes, n);
}

/// `n` refresh writes to `entity`'s TVIEW skipped because nothing changed.
pub fn record_noop_skipped(entity: &str, n: u64) {
    if n > 0 {
        crate::metrics::metrics_api::record_noop_skipped(n);
        add(entity, Counter::NoopSkipped, n);
    }
}

/// One propagation edge into `parent`'s TVIEW skipped at an unchanged child row.
pub fn record_propagation_pruned(parent: &str) {
    crate::metrics::metrics_api::record_propagation_pruned();
    add(parent, Counter::PropagationPruned, 1);
}

#[cfg(test)]
mod tests {
    use super::{CAPACITY, COUNTERS, Slot, Table};

    /// A zeroed table on the heap, as shared memory starts.
    fn table() -> Box<Table> {
        let layout = std::alloc::Layout::new::<Table>();
        #[allow(clippy::cast_ptr_alignment)] // Reason: alloc_zeroed honors the layout's alignment
        // SAFETY: allocated with Table's own layout (so aligned for it), and an
        // all-zero Table is valid (free slots, not overflowed).
        unsafe {
            Box::from_raw(std::alloc::alloc_zeroed(layout).cast::<Table>())
        }
    }

    #[test]
    fn slots_are_found_taken_and_freed() {
        let mut t = table();
        let a = t.find_or_take(1, 100, 0).unwrap();
        let b = t.find_or_take(1, 200, 0).unwrap();
        assert_ne!(a, b);
        assert_eq!(t.find(1, 100), Some(a));
        assert_eq!(t.find(2, 100), None);
        t.free(a);
        assert_eq!(t.find(1, 100), None);
        assert_eq!(t.find(1, 200).map(|i| t.slots[i].table), Some(200));
    }

    #[test]
    fn freeing_keeps_every_probe_chain_reachable() {
        let mut t = table();
        // Fill a quarter of the table, free every other entry, and check the rest.
        let keys: Vec<u32> = (1..=u32::try_from(CAPACITY / 4).unwrap()).collect();
        for &k in &keys {
            t.find_or_take(7, k, 0).unwrap();
        }
        for &k in keys.iter().step_by(2) {
            let i = t.find(7, k).unwrap();
            t.free(i);
        }
        for (n, &k) in keys.iter().enumerate() {
            assert_eq!(t.find(7, k).is_some(), n % 2 == 1, "key {k}");
        }
    }

    #[test]
    fn a_dropped_database_frees_its_slots() {
        let mut t = table();
        for k in 0..u32::try_from(CAPACITY).unwrap() {
            t.find_or_take(1 + k % 2, k + 1, 0).unwrap();
        }
        assert!(t.find_or_take(3, 1, 0).is_none(), "full");
        t.free_database(1);
        assert!(t.slots.iter().all(|s: &Slot| s.db != 1));
        assert_eq!(t.slots.iter().filter(|s| s.db == 2).count(), CAPACITY / 2);
        assert!(t.find(2, 2).is_some(), "the other database keeps its slots");
        assert!(t.find_or_take(3, 1, 0).is_some(), "room again");
    }

    #[test]
    fn counts_add_to_an_existing_slot_through_a_shared_reference() {
        let mut t = table();
        let i = t.find_or_take(1, 100, 0).unwrap();
        let shared: &Table = &t;
        assert!(shared.add_existing(1, 100, &[2; COUNTERS]));
        assert!(
            !shared.add_existing(1, 200, &[2; COUNTERS]),
            "no slot: not added"
        );
        assert_eq!(t.slots[i].counts(), [2; COUNTERS]);
    }

    #[test]
    fn concurrent_additions_are_all_counted() {
        let mut t = table();
        let i = t.find_or_take(1, 100, 0).unwrap();
        let shared: &Table = &t;
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..1000 {
                        assert!(shared.add_existing(1, 100, &[1; COUNTERS]));
                    }
                });
            }
        });
        assert_eq!(t.slots[i].counts(), [8000; COUNTERS]);
    }

    #[test]
    fn a_full_table_takes_no_more() {
        let mut t = table();
        for k in 0..u32::try_from(CAPACITY).unwrap() {
            assert!(t.find_or_take(1, k + 1, 0).is_some());
        }
        assert!(t.find_or_take(2, 1, 0).is_none());
        assert!(t.slots.iter().all(|s: &Slot| s.db != 0));
    }
}
