//! What a read of another TVIEW decides, beyond the rows its key names.
//!
//! A change to row `k` of an embedded TVIEW is followed by looking up the rows
//! that hold `k` (`QueryGraph::embed_lookups`). That finds every row it
//! changes only when nothing but the equality with the TVIEW's key makes its
//! rows decide which rows exist, or which of several is chosen (theorem T14).
//! This records the reads where something else does: a condition on another of
//! its columns, an order by one, a read that a row exists without
//! (`NOT EXISTS`, `LEFT JOIN … IS NULL`).

use super::level::entry_occurrences;
use super::{
    Column, Flags, HashSet, Level, Oid, Origin, Resolved, Role, RteInfo, Side, Walker, base_reads,
    collect_sublinks, collect_vars, conjuncts, cstr, elements, is_equality, outer_aliases,
    outer_references, pg_sys, strip_relabel, tag,
};
use crate::lineage::{OuterJoin, TviewRead};
use std::ops::Range;

impl Walker<'_> {
    /// Record a read of the table of TVIEW `entity`, occurrence `occ`.
    pub(super) fn table_read(&mut self, entity: &str, relid: Oid, occ: usize, flags: &Flags) {
        let key = crate::lineage::plan::key_column(entity);
        let attnum = std::ffi::CString::new(key.as_str())
            .ok()
            // SAFETY: a catalog lookup by OID and name.
            // walk: n/a(a name with a NUL byte: no column has it)
            .map_or(0, |name| unsafe {
                pg_sys::get_attnum(relid, name.as_ptr())
            });
        let keys = if attnum > 0 {
            vec![Column {
                occ,
                attnum,
                name: key,
            }]
        } else {
            Vec::new()
        };
        self.graph.tview_reads.push(TviewRead {
            entity: entity.to_string(),
            occs: occ..occ + 1,
            keys,
            joined: false,
            decides: unnamed(flags),
            within: self.open_read,
        });
    }

    /// Enter the backing view of TVIEW `entity`; [`Walker::close_read`] ends it.
    pub(super) fn open_read(&mut self, entity: &str, flags: &Flags) -> usize {
        let first = self.graph.occurrences.len();
        self.graph.tview_reads.push(TviewRead {
            entity: entity.to_string(),
            occs: first..first,
            keys: Vec::new(),
            joined: true,
            decides: unnamed(flags),
            within: self.open_read,
        });
        let read = self.graph.tview_reads.len() - 1;
        self.open_read = Some(read);
        read
    }

    /// Leave the backing view of `read`, whose key stands for `keys`.
    pub(super) fn close_read(&mut self, read: usize, keys: Vec<Column>) {
        let end = self.graph.occurrences.len();
        let read = &mut self.graph.tview_reads[read];
        read.occs.end = end;
        read.keys = keys;
        self.open_read = read.within;
    }

    /// Every read of `reads` decides (but one of a value).
    pub(super) fn decided_by_all(&mut self, reads: Range<usize>, flags: &Flags) {
        if flags.role != Role::Value {
            for read in &mut self.graph.tview_reads[reads] {
                read.decides = true;
            }
        }
    }

    /// A condition of the innermost level's join tree. The equality with a
    /// TVIEW's key is the one thing it may read of it: where it holds for the
    /// TVIEW's row (`WHERE`, an inner join, an outer join it is optional in), or to
    /// find the optional side of an outer join beside it, which is then absent with
    /// the TVIEW's row ([`Side::condition`]).
    ///
    /// SAFETY: `qual` is a valid conjunct of the innermost level.
    pub(super) unsafe fn decided_by_condition(
        &mut self,
        qual: *mut pg_sys::Node,
        origin: Origin<'_>,
        flags: &Flags,
    ) {
        // SAFETY: read-only walks of a valid expression.
        unsafe {
            let equality = is_column_equality(qual);
            let mut vars = Vec::new();
            collect_vars(qual, &mut vars);
            for var in vars {
                let levelsup = (*var).varlevelsup as usize;
                if equality && let Some(read) = self.key_read(var) {
                    let joins = match origin {
                        Origin::Required => {
                            i64::try_from(levelsup).is_ok_and(|outer| self.levels_required(outer))
                        }
                        Origin::Outer { nullable } => {
                            levelsup == 0
                                && nullable
                                    .iter()
                                    .any(|o| self.graph.tview_reads[read].occs.contains(o))
                        }
                        Origin::None => false,
                    };
                    self.graph.tview_reads[read].joined |= joins;
                    if joins || (levelsup == 0 && matches!(origin, Origin::Outer { .. })) {
                        continue;
                    }
                }
                self.decided_by_var(var, flags);
            }
            self.decided_by_tests(qual, flags);
        }
    }

    /// The rest of what the innermost level reads to choose its rows (`nodes`:
    /// GROUP BY, DISTINCT ON, windows, …). Its join tree is read condition by
    /// condition. A HAVING may count rows, so it reads all of them.
    ///
    /// SAFETY: `query` is the valid Query of the innermost level, and `nodes` are
    /// expressions of it.
    pub(super) unsafe fn decided_by_level(
        &mut self,
        query: *mut pg_sys::Query,
        flags: &Flags,
        nodes: &[*mut pg_sys::Node],
    ) {
        // SAFETY: fields of a valid Query.
        unsafe {
            for &node in nodes {
                self.decided_by_expr(node, flags);
            }
            if !(*query).havingQual.is_null() {
                for reads in self.current().reads.clone() {
                    self.decided_by_all(reads, flags);
                }
            }
        }
    }

    /// The outputs of `subselect`, a sub-select compared by the innermost level. The
    /// key itself, in an `IN` that must hold, is an equality with it.
    ///
    /// SAFETY: `subselect` is the valid Query of a subquery expression of the
    /// innermost level.
    pub(super) unsafe fn decided_by_outputs(
        &mut self,
        subselect: *mut pg_sys::Query,
        outputs: &[Resolved],
        reads: Range<usize>,
        required: bool,
    ) {
        let at = self.levels.len() - 1;
        for output in outputs {
            let key = required
                && columns_of(output).is_some_and(|columns| {
                    self.graph.tview_reads[reads.clone()]
                        .iter()
                        .any(|r| r.keys == columns)
                });
            if key {
                continue;
            }
            self.decided_by(output, reads.clone());
            self.decided_by_joins(output);
            if !stands_for_columns(output) {
                let mut escapes = Vec::new();
                // SAFETY: as the caller promises.
                unsafe { self.escapes(subselect, at, &mut HashSet::new(), &mut escapes) };
                self.decided_by_reads(escapes);
            }
        }
    }

    /// SAFETY: `node` is null or a valid expression of the innermost level.
    unsafe fn decided_by_expr(&mut self, node: *mut pg_sys::Node, flags: &Flags) {
        let mut vars = Vec::new();
        // SAFETY: a read-only walk of a valid expression.
        unsafe {
            collect_vars(node, &mut vars);
            for var in vars {
                self.decided_by_var(var, flags);
            }
            self.decided_by_tests(node, flags);
        }
    }

    /// The left sides of the `x IN (SELECT …)` in `node`, compared at this level.
    ///
    /// SAFETY: `node` is null or a valid expression of the innermost level.
    unsafe fn decided_by_tests(&mut self, node: *mut pg_sys::Node, flags: &Flags) {
        let mut sublinks = Vec::new();
        // SAFETY: a read-only walk of a valid expression.
        unsafe {
            collect_sublinks(node, &mut sublinks);
            for sublink in sublinks {
                let mut vars = Vec::new();
                collect_vars((*sublink).testexpr, &mut vars);
                for var in vars {
                    self.decided_by_var(var, flags);
                }
            }
        }
    }

    /// `var` decides which rows exist: so does every TVIEW it is read from, and
    /// every one whose absence makes it NULL.
    ///
    /// SAFETY: `var` is a valid Var of the innermost level or one above.
    unsafe fn decided_by_var(&mut self, var: *mut pg_sys::Var, flags: &Flags) {
        if flags.role == Role::Value || self.graph.tview_reads.is_empty() {
            return;
        }
        // SAFETY: fields of a valid Var.
        let (levelsup, varno, attno) = unsafe {
            (
                (*var).varlevelsup as usize,
                super::index((*var).varno),
                (*var).varattno,
            )
        };
        // walk: n/a(a Var past the outermost level: never built)
        if let Some(level) = self.level_of(levelsup) {
            self.decided_by_reads(vec![ColumnRead {
                level,
                varno,
                attno,
            }]);
        }
    }

    /// The columns of `pending` decide, and so does what each is computed from: a
    /// `LATERAL` sub-select, or a CTE it defines, passes on what it reads of the
    /// levels around it.
    fn decided_by_reads(&mut self, mut pending: Vec<ColumnRead>) {
        let mut seen = HashSet::new();
        while let Some(read) = pending.pop() {
            if !seen.insert(read) {
                continue;
            }
            let level = self.levels[read.level].clone();
            let resolved = self.resolve_at(read.varno, read.attno, read.level);
            for (entry, attno) in base_reads(level.query, read.varno, read.attno) {
                if let Some(reads) = level.reads.get(entry.wrapping_sub(1)) {
                    self.decided_by(&resolved, reads.clone());
                }
                self.decide(absent_with(&level, entry));
                if !stands_for_columns(&resolved) {
                    // SAFETY: an entry of a valid level.
                    unsafe { self.entry_escapes(read.level, entry, attno, &mut pending) };
                }
            }
            // SAFETY: a column read of a valid level.
            for var in unsafe { outer_aliases(level.query, read.varno, read.attno) } {
                // SAFETY: fields of a valid Var.
                let (levelsup, varno, attno) = unsafe {
                    (
                        (*var).varlevelsup as usize,
                        super::index((*var).varno),
                        (*var).varattno,
                    )
                };
                // walk: n/a(a Var past the outermost level: never built)
                if let Some(level) = self.level_up(read.level, levelsup) {
                    pending.push(ColumnRead {
                        level,
                        varno,
                        attno,
                    });
                }
            }
            self.decided_by_joins(&resolved);
        }
    }

    /// The TVIEWs whose absence makes `resolved` NULL in an outer join of any level:
    /// one it is read through the outputs of, or one around a `LATERAL` that
    /// passes it on.
    fn decided_by_joins(&mut self, resolved: &Resolved) {
        // Mutant S46: the joins of the other levels go unseen.
        if crate::mutant::on("S46") {
            return;
        }
        let occs = resolved.occs();
        let below = self
            .graph
            .outer_joins
            .iter()
            .filter(|j| occs.iter().any(|o| j.nullable.contains(o)))
            .flat_map(|j| j.reads.iter().copied());
        let around = self.levels.iter().flat_map(|level| {
            (1..=level.rtes.len())
                .filter(|&entry| {
                    let read = entry_occurrences(level, entry);
                    occs.iter().any(|o| read.contains(o))
                })
                .flat_map(|entry| absent_with(level, entry))
        });
        let absent: Vec<usize> = below.chain(around).collect();
        self.decide(absent);
    }

    /// What output `attno` of entry `entry` of level `at` reads of the levels around
    /// the entry's query.
    ///
    /// SAFETY: `at` is the index of a level of the walk.
    unsafe fn entry_escapes(&self, at: usize, entry: usize, attno: i16, out: &mut Vec<ColumnRead>) {
        // SAFETY: the range table of a valid level, and the queries of its entries.
        unsafe {
            let Some(&rte) =
                elements::<pg_sys::RangeTblEntry>((*self.levels[at].query).rtable).get(entry - 1)
            else {
                // walk: n/a(a Var names an entry of its own level's range table)
                return;
            };
            let (query, parent) = match (*rte).rtekind {
                pg_sys::RTEKind::RTE_SUBQUERY => ((*rte).subquery, at),
                pg_sys::RTEKind::RTE_CTE if !(*rte).self_reference => {
                    let name = cstr((*rte).ctename);
                    let Some((cte, defined_at)) =
                        self.cte_from(at, &name, (*rte).ctelevelsup as usize)
                    else {
                        // walk: n/a(a CTE the walk has read)
                        return;
                    };
                    ((*cte).ctequery.cast(), defined_at)
                }
                // walk: n/a(a view reads nothing around it; what a function or a VALUES
                // in FROM reads decides by itself, among the nodes that choose rows)
                _ => return,
            };
            // Of the outputs, only this one: what another shows decides nothing.
            let mut one = *query;
            if attno > 0 {
                one.targetList = std::ptr::null_mut();
                for tle in elements::<pg_sys::TargetEntry>((*query).targetList) {
                    if (*tle).resno == attno {
                        one.targetList = pg_sys::lappend(one.targetList, tle.cast());
                    }
                }
            }
            self.escapes(&raw mut one, parent, &mut HashSet::new(), out);
        }
    }

    /// The columns `query`, a level below level `parent`, reads of `parent` and the
    /// levels above it, itself or through the CTEs it names that they define.
    ///
    /// SAFETY: `query` is a valid Query.
    unsafe fn escapes(
        &self,
        query: *mut pg_sys::Query,
        parent: usize,
        ctes: &mut HashSet<usize>,
        out: &mut Vec<ColumnRead>,
    ) {
        crate::utils::guard_depth();
        // SAFETY: a read-only walk of a valid Query; the Vars and entries it finds
        // belong to it.
        unsafe {
            let found = outer_references(query);
            for (levelsup, var) in found.vars {
                // walk: n/a(a Var past the outermost level: never built)
                if let Some(level) = self.level_up(parent, levelsup - 1) {
                    out.push(ColumnRead {
                        level,
                        varno: super::index((*var).varno),
                        attno: (*var).varattno,
                    });
                }
            }
            for (levelsup, rte) in found.ctes {
                let name = cstr((*rte).ctename);
                // walk: n/a(a CTE the walk has read)
                if let Some((cte, defined_at)) = self.cte_from(parent, &name, levelsup - 1)
                    && ctes.insert(cte as usize)
                {
                    self.escapes((*cte).ctequery.cast(), defined_at, ctes, out);
                }
            }
        }
    }

    fn decide(&mut self, reads: impl IntoIterator<Item = usize>) {
        for read in reads {
            self.graph.tview_reads[read].decides = true;
        }
    }

    /// Before entry `rtindex` of the innermost level is walked: what `LATERAL` reads
    /// in it of the level's other entries is NULL where one of the outer joins
    /// `sides` that it is outside of finds nothing. Returns the occurrences
    /// [`Walker::leave_entry`] makes plain again.
    pub(super) fn enter_entry(&mut self, rtindex: usize, sides: &[Side]) -> Vec<usize> {
        let around: Vec<Side> = sides
            .iter()
            .filter(|side| !side.entries.contains(&rtindex))
            .cloned()
            .collect();
        let extended: HashSet<usize> = around
            .iter()
            .flat_map(|side| &side.entries)
            .flat_map(|&entry| self.occurrences_of(entry))
            .collect();
        self.current().nullable = around;
        extended
            .into_iter()
            .filter(|&occ| self.nullable.insert(occ))
            .collect()
    }

    /// After it, its outer joins are walked where the join tree has them.
    pub(super) fn leave_entry(&mut self, extended: Vec<usize>) {
        for occ in extended {
            self.nullable.remove(&occ);
        }
        self.current().nullable.clear();
    }

    /// The reads a value comes from decide: those of its columns, or all of
    /// `reads` when it stands for none.
    fn decided_by(&mut self, resolved: &Resolved, reads: Range<usize>) {
        let known = stands_for_columns(resolved);
        let occs = resolved.occs();
        for (i, read) in self.graph.tview_reads.iter_mut().enumerate() {
            read.decides |=
                occs.iter().any(|o| read.occs.contains(o)) || (!known && reads.contains(&i));
        }
    }

    /// The read whose key `var` is, read straight from the TVIEW's table or
    /// backing view.
    ///
    /// SAFETY: `var` is a valid Var of the innermost level or one above.
    unsafe fn key_read(&self, var: *mut pg_sys::Var) -> Option<usize> {
        // SAFETY: fields of a valid Var and of the entries of valid levels.
        unsafe {
            // walk: n/a(a Var past the outermost level: never built)
            let at = self.level_of((*var).varlevelsup as usize)?;
            let level = &self.levels[at];
            let entries = base_reads(level.query, super::index((*var).varno), (*var).varattno);
            let [(entry, attnum)] = entries[..] else {
                // walk: U a merged join column: no key
                return None;
            };
            let entry = entry.wrapping_sub(1);
            // walk: n/a(an entry out of range: never built)
            let rte = *elements::<pg_sys::RangeTblEntry>((*level.query).rtable).get(entry)?;
            if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION {
                return None;
            }
            let relid = (*rte).relid;
            let entity = self
                .ctx
                .tview_tables
                .get(&relid)
                // walk: n/a(its table or its backing view; neither: no TVIEW)
                .or_else(|| self.ctx.tview_views.get(&relid))?;
            // walk: n/a(an entry nothing reads holds no read)
            let read = level.reads.get(entry).filter(|r| !r.is_empty())?.start;
            (cstr(pg_sys::get_attname(relid, attnum, true))
                == crate::lineage::plan::key_column(entity))
            .then_some(read)
        }
    }

    /// Record the outer join `join`, whose sides hold the occurrences `left` and
    /// `right`.
    ///
    /// SAFETY: `join` is a valid join of the innermost level.
    pub(super) unsafe fn note_outer_join(
        &mut self,
        join: *mut pg_sys::JoinExpr,
        left: &HashSet<usize>,
        right: &HashSet<usize>,
    ) {
        // SAFETY: fields of a valid join; its conditions belong to the level.
        unsafe {
            let sides = match (*join).jointype {
                pg_sys::JoinType::JOIN_INNER => return,
                pg_sys::JoinType::JOIN_LEFT => vec![((*join).rarg, right)],
                pg_sys::JoinType::JOIN_RIGHT => vec![((*join).larg, left)],
                // walk: n/a(a FULL JOIN NULL-extends both sides)
                _ => vec![((*join).larg, left), ((*join).rarg, right)],
            };
            let full = sides.len() > 1;
            let query = self.current().query;
            for (side, occs) in sides {
                let shape = side_of(query, side, (*join).quals);
                let entry = shape.entries.iter().next().copied();
                self.current().nullable.push(shape);
                let level = self.current().clone();
                let reads = entry.map_or_default(|entry| absent_with(&level, entry));
                let on = if full {
                    None
                } else {
                    self.only_equality((*join).quals, side, occs)
                };
                self.graph.outer_joins.push(OuterJoin {
                    nullable: occs.iter().copied().collect(),
                    on,
                    reads,
                    within: self.open_read,
                });
            }
        }
    }

    /// The columns of `side`, one table or one TVIEW, and the column of the other
    /// side, that `quals` equates and reads nothing else of.
    ///
    /// SAFETY: `quals` and `side` belong to a valid join of the innermost level.
    unsafe fn only_equality(
        &self,
        quals: *mut pg_sys::Node,
        side: *mut pg_sys::Node,
        occs: &HashSet<usize>,
    ) -> Option<(Vec<Column>, Column)> {
        // SAFETY: checked by tag before each cast.
        unsafe {
            if tag(side) != Some(pg_sys::NodeTag::T_RangeTblRef) {
                return None;
            }
            let entry = super::index((*side.cast::<pg_sys::RangeTblRef>()).rtindex);
            // walk: n/a(a join outside every level: never built)
            let level = self.levels.last()?;
            // walk: n/a(an entry out of range: never built)
            let whole = match level.rtes.get(entry.wrapping_sub(1))? {
                RteInfo::Base(_) => true,
                RteInfo::Outputs(_) => elements::<pg_sys::RangeTblEntry>((*level.query).rtable)
                    .get(entry.wrapping_sub(1))
                    .is_some_and(|rte| {
                        (**rte).rtekind == pg_sys::RTEKind::RTE_RELATION
                            && self.ctx.tview_views.contains_key(&(**rte).relid)
                    }),
                // walk: U anything else may leave rows out: no patch
                _ => false,
            };
            let [only] = conjuncts(quals)[..] else {
                // walk: U another condition beside the key: no patch
                return None;
            };
            if !whole || !is_column_equality(only) {
                return None;
            }
            let mut vars = Vec::new();
            collect_vars(only, &mut vars);
            let [x, y] = vars[..] else {
                // walk: n/a(an equality of two columns holds two Vars)
                return None;
            };
            let of = |var: *mut pg_sys::Var| {
                columns_of(&self.resolve_var(var, (*var).varlevelsup as usize))
            };
            // walk: U a side that stands for no column: no patch
            let (x, y) = (of(x)?, of(y)?);
            let inside = |columns: &[Column]| columns.iter().all(|c| occs.contains(&c.occ));
            let (own, other) = match (inside(&x), inside(&y)) {
                (true, false) => (x, y),
                (false, true) => (y, x),
                // walk: U a condition on one side alone: no patch
                _ => return None,
            };
            let [other] = &other[..] else {
                // walk: U a merged column: no patch
                return None;
            };
            Some((own, other.clone()))
        }
    }
}

/// A column read at a level of the walk, by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ColumnRead {
    level: usize,
    varno: usize,
    attno: i16,
}

/// Whether a read there may decide rows its key does not name: under a condition
/// that may hold without it, or a window or LIMIT, which chooses among rows.
const fn unnamed(flags: &Flags) -> bool {
    !matches!(flags.role, Role::Value)
        && (matches!(flags.role, Role::Negatable) || flags.opaque_level.is_some())
}

/// The columns an output stands for: itself, or one per branch of a UNION.
/// `None` when it, or a branch of it, is no column.
pub(super) fn columns_of(output: &Resolved) -> Option<Vec<Column>> {
    match output {
        Resolved::Col(c) => Some(vec![c.clone()]),
        Resolved::Alt(terms, holes) if holes.is_empty() => terms
            .iter()
            .map(|term| match term {
                Resolved::Col(c) => Some(c.clone()),
                // walk: U a UNION branch that is no column: the output stands for none
                _ => None,
            })
            .collect(),
        // walk: U an output that is no column: it stands for none
        _ => None,
    }
}

/// Whether `resolved.occs()` are all it depends on: a constant output of a
/// TVIEW's view is still NULL where no row of it matches.
fn stands_for_columns(resolved: &Resolved) -> bool {
    match resolved {
        Resolved::Col(_) | Resolved::Inbound(_) => true,
        Resolved::Expr(_) => !resolved.occs().is_empty(),
        Resolved::Alt(terms, holes) => holes.is_empty() && terms.iter().all(stands_for_columns),
        Resolved::Opaque => false,
    }
}

/// `<column> = <column>`, maybe behind relabels.
///
/// SAFETY: `qual` is null or a valid expression.
unsafe fn is_column_equality(qual: *mut pg_sys::Node) -> bool {
    // SAFETY: checked by tag before each cast.
    unsafe {
        tag(qual) == Some(pg_sys::NodeTag::T_OpExpr)
            && is_equality((*qual.cast::<pg_sys::OpExpr>()).opno)
            && elements::<pg_sys::Node>((*qual.cast::<pg_sys::OpExpr>()).args)
                .into_iter()
                .all(|arg| tag(strip_relabel(arg)) == Some(pg_sys::NodeTag::T_Var))
    }
}

/// The TVIEW reads whose absence leaves entry `entry` of `level` NULL-extended:
/// those of each nullable side it is in, and of the entries that side's condition
/// reads, which may be on a nullable side themselves.
fn absent_with(level: &Level, entry: usize) -> std::collections::BTreeSet<usize> {
    let mut seen = HashSet::new();
    let mut reads = std::collections::BTreeSet::new();
    let mut pending = vec![entry];
    while let Some(entry) = pending.pop() {
        for side in level.nullable.iter().filter(|s| s.entries.contains(&entry)) {
            for &with in side.entries.iter().chain(&side.condition) {
                if seen.insert(with) {
                    // walk: n/a(an entry that reads no TVIEW)
                    reads.extend(
                        level
                            .reads
                            .get(with.wrapping_sub(1))
                            .into_iter()
                            .flat_map(Clone::clone),
                    );
                    pending.push(with);
                }
            }
        }
    }
    reads
}

/// The nullable sides of the outer joins under a join tree node.
///
/// SAFETY: `node` is null or a valid join tree node of `query`.
pub(super) unsafe fn nullable_sides(
    query: *mut pg_sys::Query,
    node: *mut pg_sys::Node,
    out: &mut Vec<Side>,
) {
    crate::utils::guard_depth();
    // SAFETY: checked by tag before each cast.
    unsafe {
        match tag(node) {
            Some(pg_sys::NodeTag::T_JoinExpr) => {
                let join = node.cast::<pg_sys::JoinExpr>();
                nullable_sides(query, (*join).larg, out);
                nullable_sides(query, (*join).rarg, out);
                let (left, right) = match (*join).jointype {
                    pg_sys::JoinType::JOIN_INNER => (false, false),
                    pg_sys::JoinType::JOIN_LEFT => (false, true),
                    pg_sys::JoinType::JOIN_RIGHT => (true, false),
                    // walk: n/a(a FULL JOIN NULL-extends both sides)
                    _ => (true, true),
                };
                if left {
                    out.push(side_of(query, (*join).larg, (*join).quals));
                }
                if right {
                    out.push(side_of(query, (*join).rarg, (*join).quals));
                }
            }
            Some(pg_sys::NodeTag::T_FromExpr) => {
                for item in elements::<pg_sys::Node>((*node.cast::<pg_sys::FromExpr>()).fromlist) {
                    nullable_sides(query, item, out);
                }
            }
            // walk: n/a(a range table reference, or a null node: no join)
            _ => {}
        }
    }
}

/// The nullable side `side` of an outer join of `query` on `quals`.
///
/// SAFETY: `side` is a valid join tree node and `quals` null or a valid
/// expression, both of `query`.
unsafe fn side_of(
    query: *mut pg_sys::Query,
    side: *mut pg_sys::Node,
    quals: *mut pg_sys::Node,
) -> Side {
    let mut shape = Side::default();
    let mut vars = Vec::new();
    // SAFETY: read-only walks of valid nodes.
    unsafe {
        join_entries(side, &mut shape.entries);
        collect_vars(quals, &mut vars);
        for var in vars {
            if (*var).varlevelsup == 0 {
                shape.condition.extend(
                    base_reads(query, super::index((*var).varno), (*var).varattno)
                        .into_iter()
                        .map(|(entry, _)| entry),
                );
            }
        }
    }
    shape
}

/// The range table entries under a join tree node.
///
/// SAFETY: `node` is null or a valid join tree node.
unsafe fn join_entries(node: *mut pg_sys::Node, out: &mut HashSet<usize>) {
    crate::utils::guard_depth();
    // SAFETY: checked by tag before each cast.
    unsafe {
        match tag(node) {
            Some(pg_sys::NodeTag::T_RangeTblRef) => {
                out.insert(super::index((*node.cast::<pg_sys::RangeTblRef>()).rtindex));
            }
            Some(pg_sys::NodeTag::T_JoinExpr) => {
                join_entries((*node.cast::<pg_sys::JoinExpr>()).larg, out);
                join_entries((*node.cast::<pg_sys::JoinExpr>()).rarg, out);
            }
            Some(pg_sys::NodeTag::T_FromExpr) => {
                for item in elements::<pg_sys::Node>((*node.cast::<pg_sys::FromExpr>()).fromlist) {
                    join_entries(item, out);
                }
            }
            // walk: n/a(a join tree holds no other node)
            _ => {}
        }
    }
}
