//! What a definition reads of each table, from the Vars of its view and of
//! every view it reads: the columns it names (through join aliases and group
//! entries), and whether it reads the table beyond them, through a whole-row
//! reference (`to_jsonb(t)`, `f(t)`, `jsonb_agg(t)`, `t::text`, a join alias) or
//! a system column (`xmin`, `ctid`; `tableoid` of a partitioned table, which
//! changes with the partition key). A table read beyond its columns has no
//! column read set: no write to it is skipped or patched (D1).
//!
//! Two walks. The full one visits every Var of every level: `pg_depend` records
//! the named columns too, and is checked against it when a TVIEW is registered.
//! The read set comes from the demand-driven one (#344): from the top level
//! down, a subquery, CTE or view in `FROM` is walked for the outputs its level
//! reads, and an output nothing reads that keeps no row ([`super::output_read`])
//! is not walked, so the columns only it reads are not in the read set. The
//! demand-driven walk reads a subset of what the full one does.

use super::{HashSet, Oid, elements, index, pg_guard, pg_sys, tag, view_query};
use crate::error::TViewResult;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;

/// How a definition reads a table beyond the columns it names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WholeRead {
    /// A whole-row reference, or one through a join alias over it.
    pub whole_row: bool,
    /// A system column.
    pub system_column: bool,
}

/// The outputs of a subquery, CTE or view read by the level above: `None`, all
/// of them.
type Wanted = Option<BTreeSet<i16>>;

/// Output `attno` of an entry is read (0: the whole row, all of them).
fn want(wanted: &mut Option<Wanted>, attno: i16) {
    match wanted {
        Some(None) => {}
        Some(Some(outputs)) if attno > 0 => {
            outputs.insert(attno);
        }
        // walk: n/a(the first output read of the entry)
        _ if attno > 0 => *wanted = Some(Some(BTreeSet::from([attno]))),
        // walk: n/a(a whole-row read, or a system column of a subquery: every output)
        _ => *wanted = Some(None),
    }
}

/// A query level the walk is in.
struct Level {
    query: *mut pg_sys::Query,
    /// The demand-driven walk: the outputs read of each subquery and view entry,
    /// by range-table index.
    entries: BTreeMap<usize, Wanted>,
    /// The demand-driven walk: the outputs read of each of the level's CTEs.
    ctes: BTreeMap<Vec<u8>, Wanted>,
}

/// The walk's state: the query levels it is in, innermost last, what it found,
/// and the views to walk next.
struct Walk {
    /// Whether this is the demand-driven walk.
    demand: bool,
    levels: Vec<Level>,
    found: BTreeMap<u32, WholeRead>,
    columns: BTreeMap<u32, BTreeSet<i16>>,
    views: Vec<Oid>,
    /// The demand-driven walk's views to walk, with the outputs read of each.
    wanted_views: Vec<(Oid, Wanted)>,
    relations: BTreeSet<u32>,
}

impl Walk {
    /// Var `var` read at the innermost level.
    ///
    /// SAFETY: `var` is a valid Var of the innermost level's query tree.
    unsafe fn note(&mut self, var: *const pg_sys::Var) {
        // SAFETY: a valid Var, and the range table of the level it names.
        unsafe {
            let up = index((*var).varlevelsup);
            let Some(query) = self
                .levels
                .len()
                .checked_sub(up + 1)
                .and_then(|i| self.levels.get(i))
                .map(|level| level.query)
            else {
                // walk: n/a(a Var of a level the walk is in)
                return;
            };
            self.entry(query, index((*var).varno), (*var).varattno);
        }
    }

    /// Attribute `attno` of range-table entry `varno` of `query` is read (0: the
    /// whole row): a table's column, or what a join alias or a group entry
    /// stands for, at that level.
    ///
    /// SAFETY: `query` is a valid Query.
    unsafe fn entry(&mut self, query: *mut pg_sys::Query, varno: usize, attno: i16) {
        crate::utils::guard_depth();
        // SAFETY: the range table of a valid Query, and its entries' fields.
        unsafe {
            let rtable = elements::<pg_sys::RangeTblEntry>((*query).rtable);
            let Some(&rte) = varno.checked_sub(1).and_then(|i| rtable.get(i)) else {
                // walk: n/a(a Var names an entry of its own level's range table)
                return;
            };
            match (*rte).rtekind {
                // A view's outputs are read inside it: its own walk finds what
                // it reads.
                pg_sys::RTEKind::RTE_RELATION => {
                    let relkind = pg_sys::get_rel_relkind((*rte).relid).cast_unsigned();
                    if relkind == pg_sys::RELKIND_VIEW {
                        self.want_entry(query, varno, attno);
                        return;
                    }
                    let relid = (*rte).relid.to_u32();
                    if attno > 0 {
                        self.columns.entry(relid).or_default().insert(attno);
                        return;
                    }
                    // `tableoid` is constant but in a partitioned table, where
                    // it is the partition the key chooses.
                    let constant_oid = i32::from(attno) == pg_sys::TableOidAttributeNumber
                        && relkind != pg_sys::RELKIND_PARTITIONED_TABLE;
                    if constant_oid {
                        self.columns.entry(relid).or_default();
                        return;
                    }
                    let read = self.found.entry(relid).or_default();
                    read.whole_row |= attno == 0;
                    read.system_column |= attno < 0;
                }
                // A join alias or a group entry stands for expressions over
                // this level's entries: each Var of them is read (all of them,
                // for the whole row).
                pg_sys::RTEKind::RTE_JOIN | pg_sys::RTEKind::RTE_GROUP => {
                    let list = if (*rte).rtekind == pg_sys::RTEKind::RTE_JOIN {
                        (*rte).joinaliasvars
                    } else {
                        (*rte).groupexprs
                    };
                    let exprs = elements::<pg_sys::Node>(list);
                    let chosen: Vec<*mut pg_sys::Node> = if attno == 0 {
                        exprs
                    } else {
                        usize::try_from(attno)
                            .ok()
                            .and_then(|a| a.checked_sub(1))
                            .and_then(|i| exprs.get(i).copied())
                            .into_iter()
                            .collect()
                    };
                    for expr in chosen {
                        for (under, column) in alias_reads(expr) {
                            // Read whole, it reads whole every entry under it.
                            self.entry(query, under, if attno == 0 { 0 } else { column });
                        }
                    }
                }
                pg_sys::RTEKind::RTE_SUBQUERY => self.want_entry(query, varno, attno),
                pg_sys::RTEKind::RTE_CTE => {
                    let up = index((*rte).ctelevelsup);
                    let name = CStr::from_ptr((*rte).ctename).to_bytes().to_vec();
                    if self.demand
                        && let Some(owner) = self
                            .level_of(query)
                            .and_then(|at| at.checked_sub(up))
                            .and_then(|at| self.levels.get_mut(at))
                    {
                        let mut wanted = owner.ctes.remove(&name);
                        want(&mut wanted, attno);
                        owner.ctes.extend(wanted.map(|w| (name, w)));
                    }
                }
                // walk: leaf(walked-inside) a function, VALUES or table function entry:
                // the walk visits every Var of its expressions
                _ => {}
            }
        }
    }

    /// The position of `query` among the levels the walk is in.
    fn level_of(&self, query: *mut pg_sys::Query) -> Option<usize> {
        self.levels.iter().rposition(|level| level.query == query)
    }

    /// The demand-driven walk: output `attno` of subquery or view entry `varno`
    /// of `query` is read. The full walk walks every level whole.
    fn want_entry(&mut self, query: *mut pg_sys::Query, varno: usize, attno: i16) {
        if !self.demand {
            return;
        }
        let Some(level) = self.level_of(query).and_then(|at| self.levels.get_mut(at)) else {
            // walk: n/a(a Var of a level the walk is in)
            return;
        };
        let mut wanted = level.entries.remove(&varno);
        want(&mut wanted, attno);
        level.entries.extend(wanted.map(|w| (varno, w)));
    }

    /// The demand-driven walk of `query`, of which the level above reads the
    /// outputs `wanted`: the outputs read ([`super::output_read`]) and the rest
    /// of the level but its subqueries and CTEs; then each subquery from the last
    /// (a LATERAL one reads those before it), and each CTE from the last (one reads
    /// those before it), for the outputs read of it. Views are walked after, for
    /// the outputs read of them (`wanted_views`).
    ///
    /// SAFETY: `query` is a valid Query.
    unsafe fn level(&mut self, query: *mut pg_sys::Query, wanted: &Wanted) {
        crate::utils::guard_depth();
        self.levels.push(Level {
            query,
            entries: BTreeMap::new(),
            ctes: BTreeMap::new(),
        });
        let ctx = std::ptr::from_mut(self).cast::<std::ffi::c_void>();
        // SAFETY: the fields of a valid Query, walked read-only.
        unsafe {
            for tle in elements::<pg_sys::TargetEntry>((*query).targetList) {
                let read = wanted.as_ref().is_none_or(|w| w.contains(&(*tle).resno));
                if super::output_read(query, tle, read) {
                    demand_walker((*tle).expr.cast(), ctx);
                }
            }
            // The rest of the level, as query_tree_walker visits it.
            for node in [
                (*query).withCheckOptions.cast::<pg_sys::Node>(),
                (*query).onConflict.cast(),
                (*query).mergeActionList.cast(),
                (*query).mergeJoinCondition,
                (*query).returningList.cast(),
                (*query).jointree.cast(),
                (*query).setOperations,
                (*query).havingQual,
                (*query).limitOffset,
                (*query).limitCount,
            ] {
                demand_walker(node, ctx);
            }
            for window in elements::<pg_sys::WindowClause>((*query).windowClause) {
                demand_walker((*window).startOffset, ctx);
                demand_walker((*window).endOffset, ctx);
            }
            // The expressions of entries: functions, VALUES, table functions.
            let flags = pg_sys::QTW_IGNORE_RT_SUBQUERIES
                | pg_sys::QTW_IGNORE_JOINALIASES
                | pg_sys::QTW_IGNORE_GROUPEXPRS;
            pg_sys::range_table_walker(
                (*query).rtable,
                Some(demand_walker),
                ctx,
                flags.cast_signed(),
            );
            // A set operation reads every output of each branch.
            let set_operation = !(*query).setOperations.is_null();
            let rtable = elements::<pg_sys::RangeTblEntry>((*query).rtable);
            for (i, &rte) in rtable.iter().enumerate().rev() {
                let entry_wanted = |walk: &Self| -> Wanted {
                    if set_operation {
                        return None;
                    }
                    walk.levels
                        .last()
                        .and_then(|level| level.entries.get(&(i + 1)).cloned())
                        // walk: n/a(an entry no output of which is read: its rows still count)
                        .unwrap_or_else(|| Some(BTreeSet::new()))
                };
                match (*rte).rtekind {
                    pg_sys::RTEKind::RTE_SUBQUERY => {
                        let w = entry_wanted(self);
                        self.level((*rte).subquery, &w);
                    }
                    pg_sys::RTEKind::RTE_RELATION
                        if pg_sys::get_rel_relkind((*rte).relid).cast_unsigned()
                            == pg_sys::RELKIND_VIEW =>
                    {
                        let w = entry_wanted(self);
                        self.wanted_views.push(((*rte).relid, w));
                    }
                    // walk: n/a(a table, join, function or CTE entry: tables are read by
                    // their Vars, the others' expressions are walked above or below)
                    _ => {}
                }
            }
            for cte in elements::<pg_sys::CommonTableExpr>((*query).cteList)
                .into_iter()
                .rev()
            {
                // A CTE the planner computes once (materialized: by request,
                // referenced twice, recursive or volatile) computes every output.
                let materialize = (*cte).ctematerialized;
                let inlined = !(*cte).cterecursive
                    && (materialize == pg_sys::CTEMaterialize::CTEMaterializeNever
                        || (materialize == pg_sys::CTEMaterialize::CTEMaterializeDefault
                            && (*cte).cterefcount == 1))
                    && !pg_sys::contain_volatile_functions((*cte).ctequery);
                let w = if inlined {
                    let name = CStr::from_ptr((*cte).ctename).to_bytes();
                    self.levels
                        .last()
                        .and_then(|level| level.ctes.get(name).cloned())
                        // walk: n/a(a CTE nothing reads: it may still run, its rows unused)
                        .unwrap_or_else(|| Some(BTreeSet::new()))
                } else {
                    None
                };
                self.level((*cte).ctequery.cast(), &w);
            }
        }
        self.levels.pop();
    }
}

/// The `(varno, attno)` of its own level that a join alias or group expression
/// reads (a Var, or COALESCE of two for a merged FULL JOIN column).
///
/// SAFETY: `node` is null or a valid expression.
unsafe fn alias_reads(node: *mut pg_sys::Node) -> HashSet<(usize, i16)> {
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the set passed below; `node` is valid.
        unsafe {
            let out = &mut *ctx.cast::<HashSet<(usize, i16)>>();
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_Var) => {
                    let var = node.cast::<pg_sys::Var>();
                    if (*var).varlevelsup == 0 {
                        out.insert((index((*var).varno), (*var).varattno));
                    }
                    false
                }
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    let mut out = HashSet::new();
    // SAFETY: a read-only walk of a valid expression.
    unsafe {
        walker(node, std::ptr::from_mut(&mut out).cast());
    }
    out
}

#[pg_guard]
unsafe extern "C-unwind" fn walker(node: *mut pg_sys::Node, ctx: *mut std::ffi::c_void) -> bool {
    crate::utils::guard_depth();
    // SAFETY: `ctx` is the Walk passed by `whole_reads`; `node` is valid.
    unsafe {
        let walk = &mut *ctx.cast::<Walk>();
        match tag(node) {
            // walk: n/a(a null node: nothing to visit)
            None => false,
            Some(pg_sys::NodeTag::T_Var) => {
                walk.note(node.cast::<pg_sys::Var>());
                false
            }
            Some(pg_sys::NodeTag::T_Query) => {
                let query = node.cast::<pg_sys::Query>();
                for rte in elements::<pg_sys::RangeTblEntry>((*query).rtable) {
                    if (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION {
                        if pg_sys::get_rel_relkind((*rte).relid).cast_unsigned()
                            == pg_sys::RELKIND_VIEW
                        {
                            walk.views.push((*rte).relid);
                        } else {
                            walk.relations.insert((*rte).relid.to_u32());
                        }
                    }
                }
                walk.levels.push(Level {
                    query,
                    entries: BTreeMap::new(),
                    ctes: BTreeMap::new(),
                });
                // Join aliases and GROUP entries hold every column under them,
                // read or not: a Var naming one is resolved through them by
                // `entry` instead.
                let flags = pg_sys::QTW_IGNORE_JOINALIASES | pg_sys::QTW_IGNORE_GROUPEXPRS;
                let done = pg_sys::query_tree_walker(query, Some(walker), ctx, flags.cast_signed());
                walk.levels.pop();
                done
            }
            // walk: leaf(descend) nothing of its own: its children are walked
            Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
        }
    }
}

/// The demand-driven walk's expression walker: a Var is noted, a sub-select is
/// a level of which every output is read.
#[pg_guard]
unsafe extern "C-unwind" fn demand_walker(
    node: *mut pg_sys::Node,
    ctx: *mut std::ffi::c_void,
) -> bool {
    crate::utils::guard_depth();
    // SAFETY: `ctx` is the Walk passed by `Walk::level`; `node` is valid.
    unsafe {
        let walk = &mut *ctx.cast::<Walk>();
        match tag(node) {
            // walk: n/a(a null node: nothing to visit)
            None => false,
            Some(pg_sys::NodeTag::T_Var) => {
                walk.note(node.cast::<pg_sys::Var>());
                false
            }
            Some(pg_sys::NodeTag::T_Query) => {
                walk.level(node.cast::<pg_sys::Query>(), &None);
                false
            }
            // walk: leaf(descend) nothing of its own: its children are walked
            Some(_) => pg_sys::expression_tree_walker(node, Some(demand_walker), ctx),
        }
    }
}

/// What a backing view reads of its tables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WholeReads {
    /// The tables it reads whole or through a system column, by OID.
    pub tables: BTreeMap<u32, WholeRead>,
    /// The columns it reads of each table, by OID: those the outputs it returns
    /// and the rows it keeps depend on. A table it reads only whole, by its
    /// `tableoid`, or only in outputs nothing reads, has an empty set.
    pub columns: BTreeMap<u32, BTreeSet<i16>>,
    /// The columns it names of each table, by OID, read or not: what
    /// `pg_depend` records. A superset of `columns`.
    pub named: BTreeMap<u32, BTreeSet<i16>>,
    /// The views walked: itself and every view it reads.
    pub views: Vec<Oid>,
    /// Every other relation it or a view it reads names, by OID.
    pub relations: BTreeSet<u32>,
}

/// What backing view `view_oid` reads of its tables, at any level of its query
/// and of every view it reads.
///
/// # Errors
/// Returns an error if a view it reads cannot be opened.
pub fn whole_reads(view_oid: Oid) -> TViewResult<WholeReads> {
    let full = full_walk(view_oid)?;
    let demand = demand_walk(view_oid)?;
    Ok(WholeReads {
        tables: demand.found,
        columns: demand.columns,
        named: full.columns,
        views: full.views,
        relations: full.relations,
    })
}

fn new_walk(demand: bool, view_oid: Oid) -> Walk {
    Walk {
        demand,
        levels: Vec::new(),
        found: BTreeMap::new(),
        columns: BTreeMap::new(),
        views: vec![view_oid],
        wanted_views: Vec::new(),
        relations: BTreeSet::new(),
    }
}

/// Every Var of every level of `view_oid` and of the views it reads; `views`
/// ends as the views walked.
fn full_walk(view_oid: Oid) -> TViewResult<Walk> {
    let mut walk = new_walk(false, view_oid);
    let mut seen: Vec<Oid> = Vec::new();
    while let Some(view) = walk.views.pop() {
        if seen.contains(&view) {
            continue;
        }
        seen.push(view);
        // SAFETY: `view_query` returns a copy in the current memory context; the
        // walk only reads it.
        unsafe {
            let query = view_query(view)?;
            walker(query.cast(), std::ptr::from_mut(&mut walk).cast());
        }
    }
    walk.views = seen;
    Ok(walk)
}

/// The demand-driven walk of `view_oid`, all of whose outputs are read, and of
/// each view it reads, once for each set of outputs read of it.
fn demand_walk(view_oid: Oid) -> TViewResult<Walk> {
    let mut walk = new_walk(true, view_oid);
    walk.wanted_views.push((view_oid, None));
    let mut seen: Vec<(Oid, Wanted)> = Vec::new();
    while let Some((view, wanted)) = walk.wanted_views.pop() {
        if seen.iter().any(|(v, w)| *v == view && *w == wanted) {
            continue;
        }
        // SAFETY: as in `full_walk`.
        unsafe {
            let query = view_query(view)?;
            walk.level(query, &wanted);
        }
        seen.push((view, wanted));
    }
    Ok(walk)
}
