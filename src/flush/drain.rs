//! The flush loop: one entity per pass, in dependency order, until neither the
//! flush nor the triggers its writes fire left any work.

use super::apply::Flush;
use crate::TViewResult;
use crate::queue::RefreshKey;
use crate::queue::patch::{self, PatchState};
use crate::queue::state;

/// Entity batches one flush applies before it fails: only a loop (a user trigger
/// on a TVIEW writing back what its refresh reads) reaches it.
const MAX_FLUSH_STEPS: usize = 1_000;

pub(super) fn flush_pending() -> TViewResult<()> {
    // Take what the triggers queued. The direct patches come with their queue
    // entries: keys carrying a usable chain are patched straight into
    // tv_<entity>; everything else recomputes.
    let state::Pending {
        queue,
        patches,
        fanout,
    } = state::drain();
    if queue.is_empty() && fanout.is_empty() {
        return Ok(());
    }
    crate::revision::check();
    crate::concurrency::require_read_committed();
    crate::queue::log::begin_flush();
    let timer = crate::metrics::metrics_api::record_refresh_start();

    // TVIEWs whose plan cannot be trusted (`crate::invalid`): their keys are
    // dropped, once the lock a repair waits for is held and the mark read again.
    let mut unmaintained = crate::invalid::unmaintained()?;
    let mut flush = Flush::new(crate::catalog::graph()?, queue, patches);
    // Write each parent change into all its children at once; the
    // parents of every changed child join the queue.
    flush.apply_fanouts(fanout)?;

    while let Some((entity, keys)) = flush.next_entity() {
        if unmaintained.contains(&entity) {
            if crate::invalid::still_unmaintained(&entity)? {
                continue;
            }
            unmaintained.remove(&entity);
        }
        let started = std::time::Instant::now();
        flush.apply_entity(&entity, keys)?;
        crate::stats::add(
            &entity,
            crate::stats::Counter::RefreshMicros,
            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        );
        flush.take_late()?;
        flush.iteration += 1;
        if flush.iteration > MAX_FLUSH_STEPS {
            return Err(crate::TViewError::DepthExceeded {
                what: "propagation",
                depth: flush.iteration,
                max_depth: MAX_FLUSH_STEPS,
            });
        }
    }

    crate::audit::log_refreshes(flush.processed.iter().map(|k| k.entity.as_str()))?;
    crate::metrics::metrics_api::record_refresh_complete(
        flush.processed.len(),
        flush.iteration - 1,
        &timer,
    );
    Ok(())
}

impl Flush {
    /// Take the work queued by triggers the last pass's writes fired (a TVIEW's
    /// table read by another, a user trigger writing a base table), with the
    /// patches they captured, into this flush's pending keys: each entity is then
    /// refreshed once, in dependency order, its rows locked in key order, as two
    /// concurrent flushes must (#263). A key refreshed earlier in this flush is
    /// refreshed again: its source changed after that refresh read it. The
    /// propagation depth bounds a trigger that keeps writing.
    fn take_late(&mut self) -> TViewResult<()> {
        let late = state::drain();
        if late.queue.is_empty() && late.fanout.is_empty() {
            return Ok(());
        }
        let mut late_patches = late.patches;
        for key in late.queue {
            // A key refreshed earlier in this flush starts over with what the late
            // write captured; one still pending keeps what it had and adds that:
            // a patch merged into its chain, or a recompute when the late write
            // captured none.
            let refreshed = self.processed.remove(&key);
            let state = late_patches.remove(&key);
            if refreshed || !self.pending.contains(&key) {
                match state {
                    Some(state) => self.patches.insert(key.clone(), state),
                    None => self.patches.remove(&key),
                };
            } else {
                match state {
                    Some(PatchState::Direct(chain)) => {
                        patch::merge_chain_into(&mut self.patches, key.clone(), chain);
                    }
                    Some(PatchState::Poisoned) | None => {
                        patch::poison_into(&mut self.patches, key.clone());
                    }
                }
            }
            self.pending.insert(key);
        }
        self.apply_fanouts(late.fanout)
    }

    /// The keys of the first pending entity in dependency order not refreshed in
    /// this flush yet; the other entities' keys stay pending. The parents a
    /// refresh discovers come later in this order, so every key is refreshed
    /// after everything it reads, and once unless something it reads is written
    /// again during the flush.
    fn next_entity(&mut self) -> Option<(String, Vec<RefreshKey>)> {
        let (entity, keys) = self.pending.pop_first()?;
        let keys = keys
            .into_iter()
            .filter(|key| self.processed.insert(key.clone()))
            .collect();
        Some((entity, keys))
    }
}
