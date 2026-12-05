//! The triggers' entry points: the statement-level trigger over a `mapped` or
//! `all_keys` table's transition tables, and the `TRUNCATE` trigger, refreshing
//! each TVIEW once per statement.

use super::Event;
use super::mapping::map_statement;
use pgrx::pg_sys;
use pgrx::prelude::*;
use std::cell::RefCell;

thread_local! {
    /// Number of the current `TRUNCATE` statement, counted by the `ProcessUtility`
    /// hook; 0 when the hook is not loaded.
    static TRUNCATE_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The entities the `TRUNCATE` statement numbered `.0` already refreshed.
    static TRUNCATE_REFRESHED: RefCell<(u64, std::collections::HashSet<String>)> =
        RefCell::new((0, std::collections::HashSet::new()));
    /// The `(entity, relation)` pairs whose rows the `TRUNCATE` statement numbered
    /// `.0` mapped to keys before it ran (partitions of a tree the TVIEW reads):
    /// their truncate triggers refresh nothing in full.
    static TRUNCATE_MAPPED: RefCell<(u64, std::collections::HashSet<(String, pg_sys::Oid)>)> =
        RefCell::new((0, std::collections::HashSet::new()));
}

/// The `TRUNCATE` statement running mapped the rows of `relations` to `entity`'s
/// keys before it ran. Outside a `TRUNCATE` (a `DROP TABLE`, a `DETACH`), nothing
/// is recorded: no truncate trigger follows.
pub(super) fn truncate_mapped(entity: &str, relations: &[pg_sys::Oid]) {
    let epoch = TRUNCATE_EPOCH.get();
    if epoch == 0 {
        return;
    }
    TRUNCATE_MAPPED.with(|m| {
        let mut mapped = m.borrow_mut();
        if mapped.0 != epoch {
            *mapped = (epoch, std::collections::HashSet::new());
        }
        mapped
            .1
            .extend(relations.iter().map(|r| (entity.to_string(), *r)));
    });
}

/// Whether the running `TRUNCATE` mapped `relation`'s rows to `entity`'s keys.
fn was_truncate_mapped(entity: &str, relation: pg_sys::Oid) -> bool {
    let epoch = TRUNCATE_EPOCH.get();
    epoch != 0
        && TRUNCATE_MAPPED.with(|m| {
            let mapped = m.borrow();
            mapped.0 == epoch && mapped.1.contains(&(entity.to_string(), relation))
        })
}

/// Raise `TriggerMisused` when `trigger` carries an argument: an older release
/// installed one trigger per TVIEW, naming it. Each would serve every TVIEW of
/// the table again, beside the table's own set; `pg_tviews_reregister_all()`
/// replaces them.
pub fn require_table_trigger(trigger: &PgTrigger<'_>) {
    // SAFETY: the TriggerData of a trigger call and its Trigger.
    let nargs = unsafe { (*trigger.trigger_data().tg_trigger).tgnargs };
    if nargs != 0 {
        let name = trigger.name().unwrap_or("?");
        crate::TViewError::TriggerMisused {
            reason: format!(
                "pg_tviews: trigger {name} was installed by an older release, one per TVIEW; \
                 run SELECT * FROM tviews.pg_tviews_reregister_all() to replace it"
            ),
        }
        .raise()
    }
}

/// Raise `TriggerMisused` unless `trigger` fires per row (`row`) or per
/// statement: a handler attached by hand at the other level would see no row, or
/// no transition table, and refresh nothing.
pub fn require_level(trigger: &PgTrigger<'_>, row: bool) {
    if matches!(trigger.level(), PgTriggerLevel::Row) != row {
        let name = trigger.name().unwrap_or("?");
        let (fires, needs) = if row {
            ("STATEMENT", "ROW")
        } else {
            ("ROW", "STATEMENT")
        };
        crate::TViewError::TriggerMisused {
            reason: format!(
                "pg_tviews: trigger {name} fires FOR EACH {fires}, its function needs FOR EACH {needs}"
            ),
        }
        .raise()
    }
}

pub(super) fn suspended() -> bool {
    crate::suspend::is_suspended()
}

/// Whether `rel`, a partition a row was written to, carries `pg_tviews`' delta
/// triggers: its tree maps statements from transition tables (#341), not rows.
///
/// SAFETY: `rel` is the relation of a firing trigger, valid for the call.
pub unsafe fn maps_statements(rel: pg_sys::Relation) -> bool {
    // SAFETY: per the contract; `numtriggers` bounds the `triggers` array.
    unsafe {
        let desc = (*rel).trigdesc;
        if desc.is_null() || !(*desc).trig_insert_new_table {
            return false;
        }
        let count = usize::try_from((*desc).numtriggers).unwrap_or(0);
        (0..count).any(|i| is_delta_function((*(*desc).triggers.add(i)).tgfoid))
    }
}

thread_local! {
    static DELTA_FUNCTION: std::cell::Cell<pg_sys::Oid> =
        const { std::cell::Cell::new(pg_sys::InvalidOid) };
}

/// Whether `function` is `pg_tviews`' delta trigger function, in the extension's
/// schema: a function of that name elsewhere is not.
fn is_delta_function(function: pg_sys::Oid) -> bool {
    if DELTA_FUNCTION.get() == function {
        return true;
    }
    // SAFETY: syscache lookups by OID; null when the function or schema is gone.
    let found = unsafe {
        let name = pg_sys::get_func_name(function);
        if name.is_null() {
            return false;
        }
        let same = std::ffi::CStr::from_ptr(name) == c"pg_tview_delta_trigger";
        pg_sys::pfree(name.cast());
        same && {
            let schema = pg_sys::get_namespace_name(pg_sys::get_func_namespace(function));
            !schema.is_null() && {
                let ours =
                    std::ffi::CStr::from_ptr(schema).to_str() == Ok(crate::utils::ext_schema());
                pg_sys::pfree(schema.cast());
                ours
            }
        }
    };
    if found {
        DELTA_FUNCTION.set(function);
    }
    found
}

/// Statement-level trigger over the transition tables of a `mapped` or
/// `all_keys` table, or of a member of its partition tree: one per event and
/// table, mapping the statement's rows for every TVIEW the table's delta
/// triggers serve.
#[pg_trigger]
#[allow(clippy::unnecessary_wraps)] // Reason: pgrx #[pg_trigger] requires a Result return type
fn pg_tview_delta_trigger<'a>(
    trigger: &'a PgTrigger<'a>,
) -> Result<Option<PgHeapTuple<'a, AllocatedByPostgres>>, spi::Error> {
    let _path = crate::owner::CatalogPath::pin();
    #[cfg(feature = "test-hooks")]
    if crate::config::test_skip_capture() {
        return Ok(None);
    }
    crate::revision::check();
    crate::concurrency::require_read_committed();
    require_level(trigger, false);
    require_table_trigger(trigger);
    let named = match trigger.relation() {
        Ok(rel) => rel.oid(),
        Err(e) => crate::TViewError::TriggerMisused {
            reason: format!("pg_tviews: delta trigger without a relation: {e}"),
        }
        .raise(),
    };
    // A statement naming a member of a partition tree: what the plans read is the
    // tree's root, its columns numbered as the root numbers them.
    let table_oid = crate::catalog::partition_root(named)
        .unwrap_or_else(|e| e.raise_in("pg_tviews: could not resolve the partition root"));
    let readers = crate::catalog::table_readers(table_oid)
        .unwrap_or_else(|e| e.raise_in("pg_tviews: could not read the propagation plans"));
    let entities: Vec<&str> = readers.delta().collect();
    if suspended() {
        crate::concurrency::note_link_change();
        for entity in &entities {
            crate::suspend::record_change(entity);
        }
        return Ok(None);
    }
    let event = match trigger.op() {
        Ok(PgTriggerOperation::Insert) => Event::Insert,
        Ok(PgTriggerOperation::Update) => Event::Update,
        Ok(PgTriggerOperation::Delete) => Event::Delete,
        _ => return Ok(None),
    };
    // A statement that changed no row changes no TVIEW row and no link (#263):
    // the recompute's upsert of a TVIEW's rows fires the INSERT trigger of the
    // TVIEW's table with no row inserted.
    // SAFETY: an AFTER statement trigger's TriggerData.
    if unsafe { super::transition::changed_no_row(trigger.trigger_data(), event) } {
        return Ok(None);
    }
    if let Err((entity, e)) = map_statement(trigger, &entities, table_oid, event) {
        e.raise_in(&format!(
            "pg_tviews: could not map the changed rows to tv_{entity} keys"
        ));
    }
    Ok(None)
}

/// A `TRUNCATE` statement starts: its truncate triggers refresh each TVIEW once.
/// Called by the `ProcessUtility` hook. No SPI.
pub fn begin_truncate() {
    TRUNCATE_EPOCH.set(TRUNCATE_EPOCH.get().wrapping_add(1).max(1));
}

/// Whether this `TRUNCATE` statement has yet to refresh `entity`, recording that it
/// does now. Always true without the hook (no statement numbers).
fn first_truncate_refresh(entity: &str) -> bool {
    let epoch = TRUNCATE_EPOCH.get();
    epoch == 0
        || TRUNCATE_REFRESHED.with(|r| {
            let mut refreshed = r.borrow_mut();
            if refreshed.0 != epoch {
                *refreshed = (epoch, std::collections::HashSet::new());
            }
            refreshed.1.insert(entity.to_string())
        })
}

/// `TRUNCATE` of a base table: refresh every TVIEW over it in whole now (no
/// flush trigger follows a `TRUNCATE`). `TRUNCATE` of a partitioned table fires
/// this on each truncated partition too, after all of them are empty: the first
/// one refreshes each TVIEW.
#[pg_trigger]
#[allow(clippy::unnecessary_wraps)] // Reason: pgrx #[pg_trigger] requires a Result return type
fn pg_tview_truncate_trigger<'a>(
    trigger: &'a PgTrigger<'a>,
) -> Result<Option<PgHeapTuple<'a, AllocatedByPostgres>>, spi::Error> {
    let _path = crate::owner::CatalogPath::pin();
    #[cfg(feature = "test-hooks")]
    if crate::config::test_skip_capture() {
        return Ok(None);
    }
    crate::revision::check();
    crate::concurrency::require_read_committed();
    require_table_trigger(trigger);
    crate::concurrency::note_link_change();
    let relation = match trigger.relation() {
        Ok(rel) => rel.oid(),
        Err(e) => crate::TViewError::TriggerMisused {
            reason: format!("pg_tviews: truncate trigger without a relation: {e}"),
        }
        .raise(),
    };
    let readers = crate::catalog::partition_root(relation)
        .and_then(crate::catalog::table_readers)
        .unwrap_or_else(|e| e.raise_in("pg_tviews: could not read the propagation plans"));
    if suspended() {
        for entity in readers.truncate() {
            crate::suspend::record_change(entity);
        }
        return Ok(None);
    }
    let mut refreshed = Vec::new();
    for entity in readers.truncate() {
        // A truncated partition whose rows were mapped to keys before the
        // statement: those keys are refreshed after it, not the whole TVIEW.
        if was_truncate_mapped(entity, relation) || !first_truncate_refresh(entity) {
            continue;
        }
        crate::concurrency::enqueue_refresh_all(entity);
        refreshed.push(format!("tv_{entity}"));
    }
    // A TRUNCATE run inside a statement (by a function it calls, or by one of its
    // triggers) leaves the flush to that statement, as other nested statements do.
    if refreshed.is_empty() || crate::executor::defers_flush() {
        return Ok(None);
    }
    if let Err(e) = crate::flush::flush_refresh_queue() {
        e.raise_in(&format!(
            "pg_tviews: could not refresh {} after TRUNCATE",
            refreshed.join(", ")
        ));
    }
    Ok(None)
}
