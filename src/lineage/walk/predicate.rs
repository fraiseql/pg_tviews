//! Join and filter conditions: what they equate, and where they apply.

use super::{
    Conjunct, Flags, Link, Maps, Oid, Origin, Place, Resolved, Role, Site, TViewResult, Walker,
    collect_params, collect_sublinks, collect_vars, conjuncts, elements, equality, has_sublink,
    pg_sys, positive_sublinks, strip_relabel, tag, tested_not_null, tested_sublinks,
};

impl Walker<'_> {
    /// Walk the subquery expressions in `node` (not those nested in them: their
    /// own level does).
    ///
    /// SAFETY: `node` is null or a valid expression of the innermost level.
    pub(super) unsafe fn sublinks(
        &mut self,
        node: *mut pg_sys::Node,
        flags: &Flags,
        place: Place,
    ) -> TViewResult<()> {
        let mut found: Vec<*mut pg_sys::SubLink> = Vec::new();
        let mut conditions = Vec::new();
        let mut tested = Vec::new();
        // SAFETY: a read-only walk of a valid expression.
        unsafe {
            collect_sublinks(node, &mut found);
            if place != Place::Value {
                positive_sublinks(node, &mut conditions);
            }
            tested_sublinks(node, &mut tested);
            for sublink in found {
                let place = if conditions.contains(&sublink) {
                    place
                } else if tested.contains(&sublink) {
                    Place::Condition
                } else {
                    Place::Value
                };
                self.sublink(sublink, flags, place)?;
            }
        }
        Ok(())
    }

    /// SAFETY: `sublink` is a valid `SubLink` of the innermost level.
    pub(super) unsafe fn sublink(
        &mut self,
        sublink: *mut pg_sys::SubLink,
        flags: &Flags,
        place: Place,
    ) -> TViewResult<()> {
        // SAFETY: fields of a valid SubLink.
        unsafe {
            let subselect = (*sublink).subselect.cast::<pg_sys::Query>();
            if subselect.is_null() {
                return Ok(());
            }
            let required = place == Place::Required
                && matches!(
                    (*sublink).subLinkType,
                    pg_sys::SubLinkType::EXISTS_SUBLINK | pg_sys::SubLinkType::ANY_SUBLINK
                );
            let link = self.link_sublinks.contains(&(sublink as usize));
            let inner = Flags {
                in_sublink: true,
                role: flags.role.of_sublink(link, required),
                ..flags.clone()
            };
            let first_read = self.graph.tview_reads.len();
            let first_occ = self.graph.occurrences.len();
            let outputs = self.level(subselect, &inner, Link::Sublink { required })?;
            self.sublink_links(sublink, &outputs);
            if link
                && inner.role != Role::Value
                && (*sublink).subLinkType != pg_sys::SubLinkType::EXISTS_SUBLINK
            {
                let reads = first_read..self.graph.tview_reads.len();
                self.decided_by_outputs(subselect, &outputs, reads, required);
            }
            // `x IN (SELECT y …)`: x = y holds for the matching row. A row that
            // matches none is false, or NULL when x is or a y is: a y written then
            // changes it too, unless neither can be or it makes no difference.
            if (*sublink).subLinkType == pg_sys::SubLinkType::ANY_SUBLINK {
                let test = (*sublink).testexpr;
                // Mutant S47: the NULLs go unseen.
                if place != Place::Value
                    || self.never_null_test(test, subselect, &outputs)
                    || crate::mutant::on("S47")
                {
                    for test in conjuncts(test) {
                        self.test_predicate(test, &outputs, required);
                    }
                } else {
                    let read = first_occ..self.graph.occurrences.len();
                    self.graph.null_compared.extend(read);
                }
            }
            Ok(())
        }
    }

    /// Whether `test`, the comparison of an `IN (SELECT …)` returning `outputs`, is
    /// never NULL: it compares columns that are not, or whose NULLs a `WHERE` leaves
    /// out.
    ///
    /// SAFETY: `test` is null or a valid expression of the innermost level, and
    /// `subselect` the valid Query of the `SELECT`.
    unsafe fn never_null_test(
        &self,
        test: *mut pg_sys::Node,
        subselect: *mut pg_sys::Query,
        outputs: &[Resolved],
    ) -> bool {
        // SAFETY: checked by tag before each cast.
        unsafe {
            conjuncts(test).into_iter().all(|test| {
                tag(test) == Some(pg_sys::NodeTag::T_OpExpr)
                    && elements::<pg_sys::Node>((*test.cast::<pg_sys::OpExpr>()).args)
                        .into_iter()
                        .all(|arg| {
                            let arg = strip_relabel(arg);
                            match tag(arg) {
                                Some(pg_sys::NodeTag::T_Var) => {
                                    let var = arg.cast::<pg_sys::Var>();
                                    let levelsup = (*var).varlevelsup as usize;
                                    !self.grouping_sets(levelsup)
                                        && (self.never_null(&self.resolve_var(var, levelsup))
                                            || self.kept_not_null(var))
                                }
                                Some(pg_sys::NodeTag::T_Param) => {
                                    let output =
                                        super::index((*arg.cast::<pg_sys::Param>()).paramid)
                                            .wrapping_sub(1);
                                    outputs.get(output).is_some_and(|o| self.never_null(o))
                                        || returned_not_null(subselect, output)
                                }
                                Some(pg_sys::NodeTag::T_Const) => {
                                    !(*arg.cast::<pg_sys::Const>()).constisnull
                                }
                                // walk: U an expression that may be NULL: the test maps nothing
                                _ => false,
                            }
                        })
            })
        }
    }

    /// Whether the `WHERE` of `var`'s level leaves out the rows where it is NULL.
    ///
    /// SAFETY: `var` is a valid Var of the innermost level or one above.
    unsafe fn kept_not_null(&self, var: *mut pg_sys::Var) -> bool {
        // SAFETY: a valid Var, copied to be read as one of its own level.
        unsafe {
            let Some(at) = self.level_of((*var).varlevelsup as usize) else {
                // walk: n/a(a Var past the outermost level: never built)
                return false;
            };
            let mut own = *var;
            own.varlevelsup = 0;
            tested_not_null(self.levels[at].query, (&raw mut own).cast())
        }
    }

    /// Whether the level `levelsup` above has grouping sets, which leave the
    /// columns they don't group by NULL.
    fn grouping_sets(&self, levelsup: usize) -> bool {
        let Some(at) = self.level_of(levelsup) else {
            // walk: n/a(a Var past the outermost level: never built)
            return true;
        };
        let query = self.levels[at].query;
        // SAFETY: a field of a level's valid Query.
        unsafe { !(*query).groupingSets.is_null() }
    }

    /// Whether `resolved` is a column NOT NULL, or tested by the `WHERE` of a level
    /// below, that no outer join walked so far NULL-extends, in every branch of a UNION.
    fn never_null(&self, resolved: &Resolved) -> bool {
        match resolved {
            Resolved::Col(c) => {
                let relid = Oid::from(self.graph.occurrences[c.occ].relid);
                !self.null_extended(c.occ)
                    && (self.tested.contains(&(c.occ, c.attnum))
                        // SAFETY: a catalog lookup by OID and attribute number.
                        || unsafe { super::nodes::never_null(relid, c.attnum) })
            }
            Resolved::Alt(terms, holes) => {
                holes.is_empty() && terms.iter().all(|term| self.never_null(term))
            }
            // walk: U a value that may be NULL
            Resolved::Expr(_) | Resolved::Inbound(_) | Resolved::Opaque => false,
        }
    }

    // ── predicates ──────────────────────────────────────────────────────────

    /// Record a predicate of the innermost level if it links two occurrences and
    /// can be used: immutable, written with supported nodes, and never true on a
    /// NULL-extended row ([`Walker::null_safe`]).
    ///
    /// SAFETY: `qual` is a valid expression of the innermost level.
    pub(super) unsafe fn predicate(&mut self, qual: *mut pg_sys::Node, origin: Origin<'_>) {
        // SAFETY: read-only checks of a valid expression.
        unsafe {
            if matches!(origin, Origin::None)
                || pg_sys::contain_mutable_functions(qual)
                || has_sublink(qual)
            {
                return;
            }
            let mut sites = Vec::new();
            if !self.sites(qual, &mut sites) || !self.null_safe(qual, &sites) {
                return;
            }
            self.add_conjuncts(qual, &sites, &|_| None, origin, true);
        }
    }

    /// Whether a NULL-extended row cannot make `expr` true: `expr` is strict, or no
    /// occurrence it reads is on the nullable side of an outer join walked so far
    /// (one below the predicate). `x = ANY (string_to_array(n.path, '.'))` is not
    /// strict, and is used over inner joins.
    ///
    /// SAFETY: `expr` is a valid expression and `sites` its Vars and Params.
    pub(super) unsafe fn null_safe(&self, expr: *mut pg_sys::Node, sites: &[Site]) -> bool {
        let terms = || sites.iter().flat_map(|s| &s.candidates);
        // SAFETY: a read-only check of a valid expression.
        let strict = unsafe { !pg_sys::contain_nonstrict_functions(expr) }
            && terms().all(|t| !matches!(t, Resolved::Expr(e) if !e.strict));
        strict
            || terms()
                .flat_map(Resolved::occs)
                .all(|occ| !self.null_extended(occ))
    }

    /// Whether an outer join walked so far (one below the condition being
    /// walked) may NULL-extend the rows of occurrence `occ`: a condition that a
    /// NULL-extended row meets is then met by rows no table holds.
    pub(super) fn null_extended(&self, occ: usize) -> bool {
        self.nullable.contains(&occ)
    }

    /// `lhs op Param` of an `IN (SELECT …)`: the Param stands for the subquery's
    /// output column.
    ///
    /// SAFETY: `test` is a valid expression of the innermost level.
    pub(super) unsafe fn test_predicate(
        &mut self,
        test: *mut pg_sys::Node,
        outputs: &[Resolved],
        required: bool,
    ) {
        // SAFETY: read-only checks of a valid expression.
        unsafe {
            if pg_sys::contain_mutable_functions(test) {
                return;
            }
            let mut sites = Vec::new();
            if !self.sites(test, &mut sites) {
                return;
            }
            // The subquery's columns sit one level below the innermost one.
            let param_column = |param: *mut pg_sys::Param| -> Option<Vec<Resolved>> {
                let p = &*param;
                if p.paramkind != pg_sys::ParamKind::PARAM_SUBLINK {
                    return None;
                }
                // walk: n/a(a Var, level or entry out of range: never built)
                match outputs.get(usize::try_from(p.paramid).ok()?.checked_sub(1)?)? {
                    Resolved::Alt(terms, _) => Some(terms.clone()),
                    Resolved::Opaque => None,
                    term => Some(vec![term.clone()]),
                }
            };
            let mut param_sites = Vec::new();
            collect_params(test, &mut param_sites);
            for param in &param_sites {
                let Some(candidates) = param_column(*param) else {
                    // walk: U the condition maps nothing: what it would map is found otherwise
                    // or recomputed
                    return;
                };
                sites.push(Site {
                    // Below the innermost level: always "inner".
                    levelsup: usize::MAX,
                    candidates,
                });
            }
            if !self.null_safe(test, &sites) {
                return;
            }
            let lookup = |node: *mut pg_sys::Node| -> Option<usize> {
                param_sites
                    .iter()
                    .position(|p| p.cast::<pg_sys::Node>() == node)
            };
            self.add_conjuncts(test, &sites, &lookup, Origin::Required, required);
        }
    }

    /// Resolve every Var of `expr`; false if one is opaque.
    ///
    /// SAFETY: `expr` is a valid expression of the innermost level.
    pub(super) unsafe fn sites(&self, expr: *mut pg_sys::Node, sites: &mut Vec<Site>) -> bool {
        crate::utils::guard_depth();
        let mut vars = Vec::new();
        // SAFETY: a read-only walk of a valid expression.
        unsafe {
            collect_vars(expr, &mut vars);
            for var in vars {
                let v = &*var;
                let levelsup = v.varlevelsup as usize;
                let candidates = match self.resolve_var(var, levelsup) {
                    Resolved::Alt(terms, _) => terms,
                    Resolved::Opaque => return false,
                    term => vec![term],
                };
                sites.push(Site {
                    levelsup,
                    candidates,
                });
            }
        }
        true
    }

    /// Add one conjunct per choice of column for each site, when it links exactly
    /// two occurrences. `param_site(node)` maps a Param node to its site index past
    /// the Vars.
    ///
    /// SAFETY: `expr` is a valid expression of the innermost level and `sites` are
    /// its Vars (in walk order), then its Params.
    pub(super) unsafe fn add_conjuncts(
        &mut self,
        expr: *mut pg_sys::Node,
        sites: &[Site],
        param_site: &dyn Fn(*mut pg_sys::Node) -> Option<usize>,
        origin: Origin<'_>,
        outer_to_inner: bool,
    ) {
        crate::utils::guard_depth();
        if sites.is_empty() {
            return;
        }
        let combinations: usize = sites.iter().map(|s| s.candidates.len()).product();
        if combinations == 0 || combinations > 16 {
            return;
        }
        let var_count = sites.iter().filter(|s| s.levelsup != usize::MAX).count();
        for n in 0..combinations {
            let mut rest = n;
            let chosen: Vec<&Resolved> = sites
                .iter()
                .map(|s| {
                    let c = &s.candidates[rest % s.candidates.len()];
                    rest /= s.candidates.len();
                    c
                })
                .collect();
            let mut occs: Vec<usize> = chosen.iter().flat_map(|c| c.occs()).collect();
            occs.sort_unstable();
            occs.dedup();
            // walk: U the condition maps nothing: what it would map is found otherwise or
            // recomputed
            let [a, b] = occs[..] else { continue };
            let Some((a_to_b, b_to_a)) =
                self.directions(sites, &chosen, a, b, origin, outer_to_inner)
            else {
                // walk: U the condition maps nothing: what it would map is found otherwise or
                // recomputed
                continue;
            };
            let var_index = std::cell::Cell::new(0_usize);
            let term_of = |node: *mut pg_sys::Node| -> Option<Resolved> {
                // SAFETY: `node` is a Var or Param of `expr`.
                match unsafe { tag(node) } {
                    Some(pg_sys::NodeTag::T_Var) => {
                        chosen.get(var_index.get()).map(|c| (*c).clone())
                    }
                    Some(pg_sys::NodeTag::T_Param) => param_site(node)
                        .and_then(|i| chosen.get(var_count + i).map(|c| (*c).clone())),
                    // walk: n/a(only a Var or a Param stands for a term)
                    _ => None,
                }
            };
            let mut next_var = || var_index.set(var_index.get() + 1);
            // SAFETY: deparse reads the same valid expression.
            let Some((sql, lookups)) =
                (unsafe { self.conjunct_sql(expr, &term_of, &mut next_var) })
            else {
                // walk: U the condition maps nothing: what it would map is found otherwise or
                // recomputed
                return;
            };
            // SAFETY: the same expression.
            let equality = unsafe { equality(expr, &chosen) };
            // Only an equality is known to fail on the NULLs of an unmatched row.
            let checked = |m: Maps| {
                if m == Maps::IfMatched && equality.is_none() {
                    Maps::No
                } else {
                    m
                }
            };
            let (a_to_b, b_to_a) = (checked(a_to_b), checked(b_to_a));
            if a_to_b == Maps::No && b_to_a == Maps::No {
                continue;
            }
            self.graph.conjuncts.push(Conjunct {
                sql,
                a,
                b,
                a_to_b,
                b_to_a,
                equality,
                lookups,
            });
        }
    }

    /// In which directions a predicate between occurrences `a` and `b` must hold.
    pub(super) fn directions(
        &self,
        sites: &[Site],
        chosen: &[&Resolved],
        a: usize,
        b: usize,
        origin: Origin<'_>,
        outer_to_inner: bool,
    ) -> Option<(Maps, Maps)> {
        // The level of each occurrence relative to the predicate's: 0 here, n above,
        // usize::MAX below (a subquery's output).
        let level_of = |occ: usize| {
            sites
                .iter()
                .zip(chosen)
                .filter(|(_, c)| c.occs().contains(&occ))
                .map(|(s, _)| s.levelsup)
                .min()
        };
        // walk: U maps nothing: found otherwise or recomputed
        let (la, lb) = (level_of(a)?, level_of(b)?);
        let depth = |l: usize| {
            if l == usize::MAX {
                -1_i64
            } else {
                // walk: n/a(a level index fits in i64)
                i64::try_from(l).unwrap_or(i64::MAX)
            }
        };
        let (da, db) = (depth(la), depth(lb));
        // A predicate always holds for rows of the deeper occurrence; for rows of
        // the outer one only if every level in between must find a row.
        let outer_ok = |outer_levelsup: i64| outer_to_inner && self.levels_required(outer_levelsup);
        let (a_to_b, b_to_a) = match da.cmp(&db) {
            std::cmp::Ordering::Equal => (true, true),
            std::cmp::Ordering::Less => (true, outer_ok(db)),
            std::cmp::Ordering::Greater => (outer_ok(da), true),
        };
        // An outer join's condition holds only for rows of its nullable side. Toward
        // that side it still maps a row that has a match.
        let maps = |holds: bool, from: usize, to: usize| match origin {
            Origin::Outer { nullable } if holds && !nullable.contains(&from) => {
                if nullable.contains(&to) {
                    Maps::IfMatched
                } else {
                    Maps::No
                }
            }
            // walk: n/a(an inner condition that holds maps both ways)
            _ if holds => Maps::Yes,
            // walk: U the condition maps nothing: what it would map is found otherwise or
            // recomputed
            _ => Maps::No,
        };
        let (a_to_b, b_to_a) = (maps(a_to_b, a, b), maps(b_to_a, b, a));
        // Never away from an inbound column's occurrence.
        let inbound = |occ: usize| {
            chosen
                .iter()
                .any(|c| matches!(c, Resolved::Inbound(col) if col.occ == occ))
        };
        let a_to_b = if inbound(a) { Maps::No } else { a_to_b };
        let b_to_a = if inbound(b) { Maps::No } else { b_to_a };
        (a_to_b != Maps::No || b_to_a != Maps::No).then_some((a_to_b, b_to_a))
    }

    /// Whether a row of the level `outer` levels above the innermost one exists
    /// only if every level below it, down to the innermost, returns a row: each is
    /// a required subquery expression of the level above. Levels are counted along
    /// CTE parents ([`Walker::level_up`]); a CTE body is never required.
    pub(super) fn levels_required(&self, outer: i64) -> bool {
        let mut index = self.levels.len().checked_sub(1);
        for _ in 0..outer {
            let Some(at) = index else {
                // walk: n/a(the walk's own level arithmetic: above the top, nothing is required)
                return false;
            };
            if !matches!(self.levels[at].link, Link::Sublink { required: true }) {
                return false;
            }
            index = self.levels[at].cte_parent;
        }
        true
    }

    // ── Var resolution ──────────────────────────────────────────────────────
}

/// Whether the `WHERE` of `subselect` leaves out the rows where its output number
/// `output` is NULL.
///
/// SAFETY: `subselect` is a valid Query.
unsafe fn returned_not_null(subselect: *mut pg_sys::Query, output: usize) -> bool {
    // SAFETY: the target list of a valid Query.
    unsafe {
        (*subselect).setOperations.is_null()
            && (*subselect).groupingSets.is_null()
            && elements::<pg_sys::TargetEntry>((*subselect).targetList)
                .get(output)
                .is_some_and(|tle| tested_not_null(subselect, (**tle).expr.cast()))
    }
}
