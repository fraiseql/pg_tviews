//! One acquisition of value and relation locks, in a fixed order (ADR 0207,
//! #277): two transactions that each take their locks in one pass can't wait
//! for each other in a cycle.

use super::registry::{Held, Registry};
use super::{LockTarget, Side, Space, value_hash};
use pgrx::pg_sys;
use std::collections::{BTreeMap, BTreeSet};

/// The locks one acquisition takes: values of relations, and relations whole.
#[derive(Debug, Default)]
pub struct Pass {
    values: Vec<(Space, LockTarget, Side, Vec<String>)>,
    relations: Vec<(u32, Space, Side)>,
    intents: Vec<(u32, Space, Side)>,
}

impl Pass {
    /// Lock `values` of `target` for `side`.
    pub fn values(&mut self, target: &LockTarget, side: Side, values: &[String]) {
        self.values_in(Space::Values, target, side, values);
    }

    pub(super) fn values_in(
        &mut self,
        space: Space,
        target: &LockTarget,
        side: Side,
        values: &[String],
    ) {
        if !values.is_empty() {
            self.values
                .push((space, target.clone(), side, values.to_vec()));
        }
    }

    /// Lock relation `relid` as a whole for `side`.
    pub fn relation(&mut self, relid: u32, side: Side) {
        self.relations.push((relid, Space::Values, side));
    }

    /// Take relation `relid`'s intent lock for `side`, with or without values.
    pub fn intent(&mut self, relid: u32, side: Side) {
        self.intents.push((relid, Space::Values, side));
    }

    /// Whether the pass locks nothing.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.values.is_empty() && self.relations.is_empty() && self.intents.is_empty()
    }
}

/// One lock of a planned pass, in acquisition order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Op {
    /// A relation's lock in `space`, in `mode`, recorded as `held`.
    Relation {
        relid: u32,
        space: Space,
        mode: RelationMode,
    },
    /// A value's lock.
    Value {
        relid: u32,
        space: Space,
        hash: u32,
        side: Side,
    },
}

impl Op {
    /// Where the lock comes in the pass: by relation, every relation lock of it
    /// (by space) before any of its values, then the values by hash. A value's
    /// tag does not name its space: two passes take one relation's values in
    /// one order, whatever column sets they come from.
    const fn order(&self) -> (u32, u8, Space, u32) {
        match *self {
            Self::Relation { relid, space, mode } => (relid, 0, space, mode as u32),
            Self::Value {
                relid, space, hash, ..
            } => (relid, 1, space.value_order(), hash),
        }
    }
}

/// The relation locks a pass may take, each covering what it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RelationMode {
    /// A writer's intent (`RowExclusiveLock`).
    WriterIntent,
    /// A refresh's intent (`RowShareLock`).
    RefreshIntent,
    /// A refresh's escalated lock (`ShareLock`).
    RefreshEscalated,
    /// A writer's intent and a refresh's escalated lock, taken as one
    /// (`ShareRowExclusiveLock`): two transactions each holding the intent
    /// and then asking for the shared lock would wait for each other.
    WriterIntentRefreshEscalated,
    /// A writer's escalated lock (`ExclusiveLock`), which covers every other.
    WriterEscalated,
}

impl RelationMode {
    pub(super) const fn lockmode(self) -> pg_sys::LOCKMODE {
        match self {
            Self::WriterIntent => pg_sys::RowExclusiveLock.cast_signed(),
            Self::RefreshIntent => pg_sys::RowShareLock.cast_signed(),
            Self::RefreshEscalated => pg_sys::ShareLock.cast_signed(),
            Self::WriterIntentRefreshEscalated => pg_sys::ShareRowExclusiveLock.cast_signed(),
            Self::WriterEscalated => pg_sys::ExclusiveLock.cast_signed(),
        }
    }

    /// What it is recorded as.
    pub(super) fn held(self, relid: u32, space: Space) -> Vec<Held> {
        let intent = |side| Held::Intent { relid, space, side };
        let escalated = |side| Held::Escalated { relid, space, side };
        match self {
            Self::WriterIntent => vec![intent(Side::Writer)],
            Self::RefreshIntent => vec![intent(Side::Refresh)],
            Self::RefreshEscalated => vec![escalated(Side::Refresh)],
            Self::WriterIntentRefreshEscalated => {
                vec![intent(Side::Writer), escalated(Side::Refresh)]
            }
            Self::WriterEscalated => vec![escalated(Side::Writer), escalated(Side::Refresh)],
        }
    }
}

/// What one side of a pass wants of a relation, the stronger covering the weaker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Want {
    #[default]
    Nothing,
    Intent,
    Escalated,
}

/// What one relation and space of a pass wants, per side.
#[derive(Debug, Default)]
struct Wants {
    writer: Want,
    refresh: Want,
}

impl Wants {
    /// Raise what `side` wants to at least `want`.
    fn raise(&mut self, side: Side, want: Want) {
        let w = match side {
            Side::Writer => &mut self.writer,
            Side::Refresh => &mut self.refresh,
        };
        *w = (*w).max(want);
    }
}

/// How many times `threshold` values of one relation a refresh locks one by one
/// when it may not lock the relation.
pub(super) const LINK_CAP_FACTOR: usize = 16;

/// A refresh would lock more than `max` values of a relation it may not lock
/// whole.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TooManyLinks {
    pub max: usize,
}

/// The locks `pass` takes that `registry` doesn't hold, in acquisition order,
/// and the relations it escalates. A writer's lock on a value or a relation
/// covers a refresh's. Past `threshold` values per relation, space and side
/// (counting those held), the relation is locked instead; 0 always does. A
/// refresh locks a relation whole only when `may_lock_whole(relid)`: it blocks
/// every writer of it. Otherwise it keeps locking values, up to
/// [`LINK_CAP_FACTOR`] times `threshold`.
///
/// # Errors
/// [`TooManyLinks`] past that cap.
pub(super) fn plan(
    pass: &Pass,
    registry: &Registry,
    threshold: usize,
    may_lock_whole: &dyn Fn(u32) -> bool,
    key: &super::key::Key,
) -> Result<(Vec<Op>, usize), TooManyLinks> {
    // The values asked for, per relation, space and side, writers first. Values
    // live in their columns' space: an escalation covers those columns only.
    let mut asked: BTreeMap<(u32, Space, Side), BTreeSet<u32>> = BTreeMap::new();
    for (space, target, side, values) in &pass.values {
        let space = match space {
            Space::Values => super::columns_space(key, &target.attnums),
            other => *other,
        };
        asked
            .entry((target.relid, space, *side))
            .or_default()
            .extend(values.iter().map(|v| value_hash(key, &target.attnums, v)));
    }
    let covers = |relid, space, side, hash| {
        let held = |side| {
            registry.holds(&Held::Value {
                relid,
                space,
                side,
                hash,
            })
        };
        held(side)
            || (side == Side::Refresh
                && (held(Side::Writer)
                    || asked
                        .get(&(relid, space, Side::Writer))
                        .is_some_and(|w| w.contains(&hash))))
    };
    let escalated = |relid, space: Space, side| held_escalated(registry, relid, space, side);
    let mut wants: BTreeMap<(u32, Space), Wants> = BTreeMap::new();
    let mut ops = Vec::new();
    for &(relid, space, side) in &pass.relations {
        wants
            .entry((relid, space))
            .or_default()
            .raise(side, Want::Escalated);
    }
    for &(relid, space, side) in &pass.intents {
        wants
            .entry((relid, space))
            .or_default()
            .raise(side, Want::Intent);
    }
    let mut escalations = 0;
    // `Side` orders writers first, so a refresh's values are checked against
    // the writer's asked in the same pass.
    for (&(relid, space, side), hashes) in &asked {
        if escalated(relid, space, side) {
            continue;
        }
        let new: Vec<u32> = hashes
            .iter()
            .copied()
            .filter(|&hash| !covers(relid, space, side, hash))
            .collect();
        if new.is_empty() {
            continue;
        }
        if registry.should_escalate(relid, space, side, new.len(), threshold) {
            if side == Side::Writer || may_lock_whole(relid) {
                escalations += 1;
                wants
                    .entry((relid, space))
                    .or_default()
                    .raise(side, Want::Escalated);
                continue;
            }
            let max = threshold.max(1).saturating_mul(LINK_CAP_FACTOR);
            if registry.values(relid, space, side) + new.len() > max {
                return Err(TooManyLinks { max });
            }
        }
        wants
            .entry((relid, space))
            .or_default()
            .raise(side, Want::Intent);
        ops.extend(new.into_iter().map(|hash| Op::Value {
            relid,
            space,
            hash,
            side,
        }));
    }
    // A lock in a column set takes the whole relation's intent too, so that a
    // lock on all of it waits for it.
    // A refresh covered by the writer's escalation of the set needs none; a
    // writer's intent on the relation covers a refresh's.
    let wholes: Vec<(u32, Space, bool, bool)> = wants
        .iter()
        .filter_map(|(&(relid, space), w)| {
            space.whole().map(|whole| {
                let writer = w.writer > Want::Nothing;
                let refresh = w.refresh > Want::Nothing && w.writer < Want::Escalated;
                (relid, whole, writer, refresh)
            })
        })
        .collect();
    for (relid, whole, writer, refresh) in wholes {
        let entry = wants.entry((relid, whole)).or_default();
        if writer {
            entry.raise(Side::Writer, Want::Intent);
        }
        if refresh {
            entry.raise(Side::Refresh, Want::Intent);
        }
        if entry.writer >= Want::Intent && entry.refresh == Want::Intent {
            entry.refresh = Want::Nothing;
        }
    }
    // A space escalated for a side, or its relation as a whole, takes none of
    // that side's values.
    let covered = |w: &Wants, side| match side {
        Side::Writer => w.writer == Want::Escalated,
        Side::Refresh => w.refresh == Want::Escalated || w.writer == Want::Escalated,
    };
    ops.retain(|op| match *op {
        Op::Value {
            relid, space, side, ..
        } => {
            let escalated_in = |space| wants.get(&(relid, space)).is_some_and(|w| covered(w, side));
            !escalated_in(space) && !space.whole().is_some_and(escalated_in)
        }
        Op::Relation { .. } => true,
    });
    ops.extend(relation_ops(&wants, registry));
    ops.sort_by_key(Op::order);
    Ok((ops, escalations))
}

/// Whether `registry` holds `space` of `relid` escalated for `side`, or the
/// relation as a whole: a writer's escalation covers a refresh's.
fn held_escalated(registry: &Registry, relid: u32, space: Space, side: Side) -> bool {
    let in_space = |space| {
        registry.escalated(relid, space, side)
            || (side == Side::Refresh && registry.escalated(relid, space, Side::Writer))
    };
    in_space(space) || space.whole().is_some_and(in_space)
}

/// The relation locks `wants` asks for that `registry` doesn't hold.
fn relation_ops(wants: &BTreeMap<(u32, Space), Wants>, registry: &Registry) -> Vec<Op> {
    let escalated = |relid, space: Space, side| held_escalated(registry, relid, space, side);
    let mut ops = Vec::new();
    for (&(relid, space), w) in wants {
        let holds = |lock| registry.holds(&lock);
        let intent_held = |side| holds(Held::Intent { relid, space, side });
        let mut modes = Vec::new();
        if w.writer == Want::Escalated {
            if !escalated(relid, space, Side::Writer) {
                modes.push(RelationMode::WriterEscalated);
            }
        } else {
            let writer_intent = w.writer == Want::Intent
                && !intent_held(Side::Writer)
                && !escalated(relid, space, Side::Writer);
            let refresh_escalated =
                w.refresh == Want::Escalated && !escalated(relid, space, Side::Refresh);
            match (writer_intent, refresh_escalated) {
                (true, true) => modes.push(RelationMode::WriterIntentRefreshEscalated),
                (true, false) => modes.push(RelationMode::WriterIntent),
                (false, true) => modes.push(RelationMode::RefreshEscalated),
                (false, false) => {}
            }
            if w.refresh == Want::Intent
                && !intent_held(Side::Refresh)
                && !escalated(relid, space, Side::Refresh)
            {
                modes.push(RelationMode::RefreshIntent);
            }
        }
        ops.extend(
            modes
                .into_iter()
                .map(|mode| Op::Relation { relid, space, mode }),
        );
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: crate::concurrency::key::Key = [7; 16];

    fn target(relid: u32) -> LockTarget {
        LockTarget {
            relid,
            attnums: vec![1],
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn a_pass_is_sorted_by_relation_then_relation_lock_then_value() {
        let mut pass = Pass::default();
        pass.values(&target(20), Side::Refresh, &strings(&["b", "a"]));
        pass.values(&target(10), Side::Writer, &strings(&["c"]));
        let (ops, _) = plan(&pass, &Registry::default(), 64, &|_| true, &TEST_KEY).unwrap();
        let order: Vec<_> = ops.iter().map(Op::order).collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(order, sorted);
        // Per relation: the whole relation's intent, the column set's, the values.
        let columns = crate::concurrency::columns_space(&TEST_KEY, &[1]);
        let relation = |relid, space, mode| Op::Relation { relid, space, mode };
        assert_eq!(
            ops[0],
            relation(10, Space::Values, RelationMode::WriterIntent)
        );
        assert_eq!(ops[1], relation(10, columns, RelationMode::WriterIntent));
        assert_eq!(
            ops[3],
            relation(20, Space::Values, RelationMode::RefreshIntent)
        );
        assert_eq!(ops[4], relation(20, columns, RelationMode::RefreshIntent));
        assert_eq!(ops.len(), 7);
    }

    #[test]
    fn a_refresh_locks_values_of_a_relation_it_may_not_lock_whole() {
        let mut pass = Pass::default();
        pass.values(&target(20), Side::Refresh, &strings(&["a", "b", "c"]));
        let (ops, escalations) =
            plan(&pass, &Registry::default(), 1, &|_| false, &TEST_KEY).unwrap();
        assert_eq!(escalations, 0);
        let values = ops
            .iter()
            .filter(|op| matches!(op, Op::Value { .. }))
            .count();
        assert_eq!(values, 3);
        assert!(!ops.iter().any(|op| matches!(
            op,
            Op::Relation {
                mode: RelationMode::RefreshEscalated,
                ..
            }
        )));
    }

    #[test]
    fn a_refresh_past_the_cap_on_such_a_relation_is_refused() {
        let mut pass = Pass::default();
        let values: Vec<String> = (0..=LINK_CAP_FACTOR).map(|i| i.to_string()).collect();
        pass.values(&target(20), Side::Refresh, &values);
        assert_eq!(
            plan(&pass, &Registry::default(), 1, &|_| false, &TEST_KEY),
            Err(TooManyLinks {
                max: LINK_CAP_FACTOR
            })
        );
        let mut within = Pass::default();
        within.values(&target(20), Side::Refresh, &values[1..]);
        assert!(plan(&within, &Registry::default(), 1, &|_| false, &TEST_KEY).is_ok());
    }

    #[test]
    fn a_writer_escalates_whatever_it_may_lock_whole() {
        let mut pass = Pass::default();
        pass.values(&target(10), Side::Writer, &strings(&["a", "b"]));
        let (_, escalations) = plan(&pass, &Registry::default(), 1, &|_| false, &TEST_KEY).unwrap();
        assert_eq!(escalations, 1);
    }

    #[test]
    fn a_writer_value_covers_the_same_refresh_value() {
        let mut pass = Pass::default();
        pass.values(&target(10), Side::Refresh, &strings(&["a", "b"]));
        pass.values(&target(10), Side::Writer, &strings(&["a"]));
        let (ops, _) = plan(&pass, &Registry::default(), 64, &|_| true, &TEST_KEY).unwrap();
        let values: Vec<_> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Value { side, hash, .. } => Some((*side, *hash)),
                Op::Relation { .. } => None,
            })
            .collect();
        assert_eq!(values.iter().filter(|(s, _)| *s == Side::Writer).count(), 1);
        assert_eq!(
            values.iter().filter(|(s, _)| *s == Side::Refresh).count(),
            1
        );
        assert!(!values.contains(&(Side::Refresh, value_hash(&TEST_KEY, &[1], "a"))));
    }

    #[test]
    fn a_writer_intent_and_a_refresh_escalation_are_one_lock() {
        let mut pass = Pass::default();
        pass.values(&target(10), Side::Writer, &strings(&["a"]));
        pass.values(&target(10), Side::Refresh, &strings(&["b", "c"]));
        let (ops, escalations) =
            plan(&pass, &Registry::default(), 1, &|_| true, &TEST_KEY).unwrap();
        assert_eq!(escalations, 1);
        assert_eq!(
            ops[..2],
            [
                Op::Relation {
                    relid: 10,
                    space: Space::Values,
                    mode: RelationMode::WriterIntent,
                },
                Op::Relation {
                    relid: 10,
                    space: crate::concurrency::columns_space(&TEST_KEY, &[1]),
                    mode: RelationMode::WriterIntentRefreshEscalated,
                },
            ]
        );
        assert!(ops.iter().all(|op| !matches!(
            op,
            Op::Value {
                side: Side::Refresh,
                ..
            }
        )));
    }

    #[test]
    fn a_writer_escalation_takes_no_values() {
        let mut pass = Pass::default();
        pass.values(&target(10), Side::Writer, &strings(&["a", "b"]));
        pass.values(&target(10), Side::Refresh, &strings(&["c"]));
        let (ops, _) = plan(&pass, &Registry::default(), 1, &|_| true, &TEST_KEY).unwrap();
        assert_eq!(
            ops,
            vec![
                Op::Relation {
                    relid: 10,
                    space: Space::Values,
                    mode: RelationMode::WriterIntent,
                },
                Op::Relation {
                    relid: 10,
                    space: crate::concurrency::columns_space(&TEST_KEY, &[1]),
                    mode: RelationMode::WriterEscalated,
                },
            ]
        );
    }

    #[test]
    fn an_escalation_covers_its_columns_only() {
        let by = |attnum| LockTarget {
            relid: 10,
            attnums: vec![attnum],
        };
        let mut registry = Registry::default();
        let mut first = Pass::default();
        first.values(&by(1), Side::Writer, &strings(&["a", "b"]));
        let (ops, escalations) = plan(&first, &registry, 1, &|_| true, &TEST_KEY).unwrap();
        assert_eq!(escalations, 1);
        for op in ops {
            if let Op::Relation { relid, space, mode } = op {
                for held in mode.held(relid, space) {
                    registry.record(held);
                }
            }
        }
        // A refresh by another column locks its value; by the same one, nothing.
        let mut other = Pass::default();
        other.values(&by(2), Side::Refresh, &strings(&["x"]));
        let (ops, _) = plan(&other, &registry, 64, &|_| true, &TEST_KEY).unwrap();
        assert!(ops.iter().any(|op| matches!(op, Op::Value { .. })));
        let mut same = Pass::default();
        same.values(&by(1), Side::Refresh, &strings(&["c"]));
        assert!(
            plan(&same, &registry, 64, &|_| true, &TEST_KEY)
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn a_whole_relation_lock_covers_every_column() {
        let mut registry = Registry::default();
        for held in RelationMode::WriterEscalated.held(10, Space::Values) {
            registry.record(held);
        }
        let mut pass = Pass::default();
        pass.values(&target(10), Side::Writer, &strings(&["a"]));
        pass.values(&target(10), Side::Refresh, &strings(&["b"]));
        let (ops, _) = plan(&pass, &registry, 64, &|_| true, &TEST_KEY).unwrap();
        assert!(
            ops.iter().all(|op| !matches!(op, Op::Value { .. })),
            "{ops:?}"
        );
    }

    #[test]
    fn held_locks_are_not_taken_again() {
        let columns = crate::concurrency::columns_space(&TEST_KEY, &[1]);
        let mut registry = Registry::default();
        for space in [Space::Values, columns] {
            registry.record(Held::Intent {
                relid: 10,
                space,
                side: Side::Writer,
            });
        }
        registry.record(Held::Value {
            relid: 10,
            space: columns,
            side: Side::Writer,
            hash: value_hash(&TEST_KEY, &[1], "a"),
        });
        let mut pass = Pass::default();
        pass.values(&target(10), Side::Writer, &strings(&["a"]));
        pass.values(&target(10), Side::Refresh, &strings(&["a"]));
        assert!(
            plan(&pass, &registry, 64, &|_| true, &TEST_KEY)
                .unwrap()
                .0
                .is_empty()
        );
    }
}
