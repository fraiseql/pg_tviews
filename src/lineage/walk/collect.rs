//! Read-only collectors over expression trees.

use super::{
    FromDatum, HashMap, HashSet, Oid, cstr, elements, in_clause, pg_guard, pg_sys, strip_relabel,
    tag,
};

/// The columns `query` reads from each of its range table entries, by rtindex:
/// `Some(columns)`, or `None` when it reads the whole row. An entry it doesn't
/// read is absent. Vars of nested subqueries that point at this level count; a
/// reference through a join alias counts as one to the columns behind it.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn referenced_columns(
    query: *mut pg_sys::Query,
) -> HashMap<usize, Option<HashSet<i16>>> {
    struct Refs {
        depth: u32,
        vars: Vec<(usize, i16)>,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Refs passed below; `node` is valid.
        unsafe {
            let refs = &mut *ctx.cast::<Refs>();
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_Var) => {
                    let var = node.cast::<pg_sys::Var>();
                    if (*var).varlevelsup == refs.depth {
                        refs.vars
                            .push((super::index((*var).varno), (*var).varattno));
                    }
                    false
                }
                Some(pg_sys::NodeTag::T_Query) => {
                    refs.depth += 1;
                    let done = pg_sys::query_tree_walker(node.cast(), Some(walker), ctx, 0);
                    refs.depth -= 1;
                    done
                }
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    let mut refs = Refs {
        depth: 0,
        vars: Vec::new(),
    };
    // Join aliases (and GROUP entries) are resolved below, not
    // walked: they name every column of the join.
    let flags = pg_sys::QTW_IGNORE_JOINALIASES | pg_sys::QTW_IGNORE_GROUPEXPRS;
    // SAFETY: a read-only walk of a valid Query.
    unsafe {
        pg_sys::query_tree_walker(
            query,
            Some(walker),
            std::ptr::from_mut(&mut refs).cast(),
            flags.cast_signed(),
        );
    }
    // SAFETY: the range table of a valid Query.
    let rtable = unsafe { elements::<pg_sys::RangeTblEntry>((*query).rtable) };
    let mut read: HashMap<usize, Option<HashSet<i16>>> = HashMap::new();
    let mut pending = refs.vars;
    let mut seen: HashSet<(usize, i16)> = HashSet::new();
    while let Some((varno, attno)) = pending.pop() {
        if !seen.insert((varno, attno)) {
            continue;
        }
        let Some(&rte) = rtable.get(varno.wrapping_sub(1)) else {
            // walk: n/a(a Var names an entry of its own level's range table)
            continue;
        };
        // SAFETY: fields of a valid RTE of this level.
        let behind = unsafe {
            match (*rte).rtekind {
                pg_sys::RTEKind::RTE_JOIN => Some((*rte).joinaliasvars),
                pg_sys::RTEKind::RTE_GROUP => Some((*rte).groupexprs),
                // walk: n/a(another entry is read as itself)
                _ => None,
            }
        };
        if let Some(list) = behind {
            // SAFETY: the alias expressions of the entry; Vars there point at
            // this level.
            let exprs = unsafe { elements::<pg_sys::Node>(list) };
            let chosen: Vec<*mut pg_sys::Node> = if attno == 0 {
                exprs
            } else {
                exprs
                    // walk: n/a(attno is positive here)
                    .get(usize::try_from(attno - 1).unwrap_or(usize::MAX))
                    .copied()
                    .into_iter()
                    .collect()
            };
            for expr in chosen {
                let mut vars = Vec::new();
                // SAFETY: a valid expression.
                unsafe { collect_vars(expr, &mut vars) };
                for var in vars {
                    // SAFETY: a Var collected above.
                    unsafe {
                        if (*var).varlevelsup == 0 {
                            pending.push((super::index((*var).varno), (*var).varattno));
                        }
                    }
                }
            }
            continue;
        }
        let entry = read.entry(varno).or_insert_with(|| Some(HashSet::new()));
        if attno == 0 {
            *entry = None;
        } else if let Some(columns) = entry {
            columns.insert(attno);
        }
    }
    read
}

/// A text constant (a `jsonb_build_object` key): its value.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn const_text(node: *mut pg_sys::Node) -> Option<String> {
    // SAFETY: checked by tag before the cast; a non-null text datum.
    unsafe {
        let node = strip_relabel(node);
        if tag(node) != Some(pg_sys::NodeTag::T_Const) {
            return None;
        }
        let c = node.cast::<pg_sys::Const>();
        if (*c).constisnull {
            return None;
        }
        match (*c).consttype {
            pg_sys::TEXTOID | pg_sys::VARCHAROID => String::from_datum((*c).constvalue, false),
            pg_sys::UNKNOWNOID => Some(cstr((*c).constvalue.cast_mut_ptr())),
            // walk: U a key that is no text constant: the caller marks the shape opaque
            _ => None,
        }
    }
}

/// How many times `query` reads each base column of its own level, `(rtindex,
/// attno)`, through join aliases (and PostgreSQL 18 group entries), in every
/// clause and subquery.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn column_read_counts(
    query: *mut pg_sys::Query,
    skip_group_entries: bool,
) -> HashMap<(usize, i16), usize> {
    struct Refs {
        depth: u32,
        vars: Vec<*mut pg_sys::Var>,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Refs passed below; `node` is valid.
        unsafe {
            let refs = &mut *ctx.cast::<Refs>();
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_Var) => {
                    let var = node.cast::<pg_sys::Var>();
                    if (*var).varlevelsup == refs.depth {
                        refs.vars.push(var);
                    }
                    false
                }
                Some(pg_sys::NodeTag::T_Query) => {
                    refs.depth += 1;
                    let done = pg_sys::query_tree_walker(node.cast(), Some(walker), ctx, 0);
                    refs.depth -= 1;
                    done
                }
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    let mut refs = Refs {
        depth: 0,
        vars: Vec::new(),
    };
    let flags = pg_sys::QTW_IGNORE_JOINALIASES | pg_sys::QTW_IGNORE_GROUPEXPRS;
    // SAFETY: a read-only walk of a valid Query.
    unsafe {
        pg_sys::query_tree_walker(
            query,
            Some(walker),
            std::ptr::from_mut(&mut refs).cast(),
            flags.cast_signed(),
        );
    }
    // The hidden target entries a GROUP BY adds only name the groups.
    let mut skipped: Vec<*mut pg_sys::Var> = Vec::new();
    if skip_group_entries {
        // SAFETY: the target list of a valid Query.
        unsafe {
            for tle in elements::<pg_sys::TargetEntry>((*query).targetList) {
                if (*tle).resjunk && in_clause((*tle).ressortgroupref, (*query).groupClause) {
                    collect_vars((*tle).expr.cast(), &mut skipped);
                }
            }
        }
    }
    let mut counts: HashMap<(usize, i16), usize> = HashMap::new();
    for var in refs.vars.into_iter().filter(|v| !skipped.contains(v)) {
        // SAFETY: a Var collected above, of `query`'s level as seen from its own.
        let (varno, attno) = unsafe { (super::index((*var).varno), (*var).varattno) };
        for read in base_reads(query, varno, attno) {
            *counts.entry(read).or_default() += 1;
        }
    }
    // A whole-row read of an entry reads every column of it: a column also
    // copied by name is read beyond its copy (E1-02b).
    let whole: Vec<(usize, usize)> = counts
        .iter()
        .filter(|((_, attno), _)| *attno == 0)
        .map(|((rt, _), n)| (*rt, *n))
        .collect();
    for (rt, n) in whole {
        for ((_, _), count) in counts.iter_mut().filter(|((r, a), _)| *r == rt && *a > 0) {
            *count += n;
        }
    }
    counts
}

/// Whether entry `rtindex` of `query`'s range table is a table (not a view, whose
/// other clauses may read the column too).
pub(super) fn relation_entry(query: *mut pg_sys::Query, rtindex: usize) -> bool {
    // SAFETY: the range table of a valid Query.
    unsafe {
        elements::<pg_sys::RangeTblEntry>((*query).rtable)
            .get(rtindex.wrapping_sub(1))
            .is_some_and(|rte| {
                (**rte).rtekind == pg_sys::RTEKind::RTE_RELATION
                    && matches!(
                        (**rte).relkind.cast_unsigned(),
                        pg_sys::RELKIND_RELATION | pg_sys::RELKIND_PARTITIONED_TABLE
                    )
            })
    }
}

/// The base column a Var of `query`'s own level reads, seen through join
/// aliases; `None` when it stands for several (or for none).
///
/// SAFETY: `var` is a valid Var.
pub(super) unsafe fn base_read(
    query: *mut pg_sys::Query,
    var: *mut pg_sys::Var,
) -> Option<(usize, i16)> {
    // SAFETY: fields of a valid Var.
    let (varno, attno) = unsafe { (super::index((*var).varno), (*var).varattno) };
    match base_reads(query, varno, attno)[..] {
        [read] => Some(read),
        // walk: U no single base column (a merged join column): the caller copies nothing of it
        _ => None,
    }
}

/// The base columns `(rtindex, attno)` of `query`'s level that `(varno, attno)`
/// stands for: itself, or what a join alias or group entry expands to.
pub(super) fn base_reads(query: *mut pg_sys::Query, varno: usize, attno: i16) -> Vec<(usize, i16)> {
    let Some(vars) = alias_vars(query, varno, attno) else {
        // walk: n/a(another entry is read as itself)
        return vec![(varno, attno)];
    };
    let mut out = Vec::new();
    for var in vars {
        // SAFETY: a Var of the alias expressions.
        unsafe {
            if (*var).varlevelsup == 0 {
                out.extend(base_reads(
                    query,
                    super::index((*var).varno),
                    (*var).varattno,
                ));
            }
        }
    }
    out
}

/// The Vars behind a join alias or group entry; `None` for another entry.
fn alias_vars(
    query: *mut pg_sys::Query,
    varno: usize,
    attno: i16,
) -> Option<Vec<*mut pg_sys::Var>> {
    // SAFETY: the range table of a valid Query.
    let rtable = unsafe { elements::<pg_sys::RangeTblEntry>((*query).rtable) };
    let Some(&rte) = rtable.get(varno.wrapping_sub(1)) else {
        // walk: n/a(a Var names an entry of its own level's range table)
        return Some(Vec::new());
    };
    // SAFETY: fields of a valid RTE of this level.
    let list = unsafe {
        match (*rte).rtekind {
            pg_sys::RTEKind::RTE_JOIN => (*rte).joinaliasvars,
            pg_sys::RTEKind::RTE_GROUP => (*rte).groupexprs,
            // walk: n/a(another entry is read as itself)
            _ => return None,
        }
    };
    // SAFETY: the alias expressions of the entry; Vars there point at this level.
    let exprs = unsafe { elements::<pg_sys::Node>(list) };
    let chosen: Vec<*mut pg_sys::Node> = if attno <= 0 {
        exprs
    } else {
        exprs
            // walk: n/a(attno is positive here)
            .get(usize::try_from(attno - 1).unwrap_or(usize::MAX))
            .copied()
            .into_iter()
            .collect()
    };
    let mut vars = Vec::new();
    for expr in chosen {
        // SAFETY: a valid expression.
        unsafe { collect_vars(expr, &mut vars) };
    }
    Some(vars)
}

/// The columns of the levels above that `(varno, attno)` of `query`'s level stands
/// for: a `LATERAL` may group by one.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn outer_aliases(
    query: *mut pg_sys::Query,
    varno: usize,
    attno: i16,
) -> Vec<*mut pg_sys::Var> {
    // walk: n/a(another entry stands for itself)
    let mut vars = alias_vars(query, varno, attno).unwrap_or_default();
    // SAFETY: fields of valid Vars.
    vars.retain(|&var| unsafe { (*var).varlevelsup > 0 });
    vars
}

/// The Vars of an expression, in walk order, not descending into subqueries.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn collect_vars(node: *mut pg_sys::Node, out: &mut Vec<*mut pg_sys::Var>) {
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Vec passed below; `node` is valid.
        unsafe {
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_Var) => {
                    (*ctx.cast::<Vec<*mut pg_sys::Var>>()).push(node.cast());
                    false
                }
                Some(pg_sys::NodeTag::T_SubLink | pg_sys::NodeTag::T_Query) => false,
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    // SAFETY: `out` outlives the walk.
    unsafe { walker(node, std::ptr::from_mut(out).cast()) };
}

/// What a query reads of the levels around it, each with how many levels up.
#[derive(Default)]
pub(super) struct OuterReferences {
    pub(super) vars: Vec<(usize, *mut pg_sys::Var)>,
    /// The range table entries naming a CTE defined around it.
    pub(super) ctes: Vec<(usize, *mut pg_sys::RangeTblEntry)>,
    depth: u32,
}

/// What `query` and the queries inside it read of the levels around `query`.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn outer_references(query: *mut pg_sys::Query) -> OuterReferences {
    /// An entry before its content; join aliases only name columns read elsewhere.
    const FLAGS: i32 =
        (pg_sys::QTW_EXAMINE_RTES_BEFORE | pg_sys::QTW_IGNORE_JOINALIASES).cast_signed();
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the OuterReferences passed below; `node` is valid and
        // checked by tag before each cast.
        unsafe {
            let refs = &mut *ctx.cast::<OuterReferences>();
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_Var) => {
                    let var = node.cast::<pg_sys::Var>();
                    if (*var).varlevelsup > refs.depth {
                        refs.vars
                            .push((((*var).varlevelsup - refs.depth) as usize, var));
                    }
                    false
                }
                Some(pg_sys::NodeTag::T_RangeTblEntry) => {
                    let rte = node.cast::<pg_sys::RangeTblEntry>();
                    if (*rte).rtekind == pg_sys::RTEKind::RTE_CTE && (*rte).ctelevelsup > refs.depth
                    {
                        refs.ctes
                            .push((((*rte).ctelevelsup - refs.depth) as usize, rte));
                    }
                    false
                }
                Some(pg_sys::NodeTag::T_Query) => {
                    refs.depth += 1;
                    let done = pg_sys::query_tree_walker(node.cast(), Some(walker), ctx, FLAGS);
                    refs.depth -= 1;
                    done
                }
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    let mut refs = OuterReferences::default();
    // SAFETY: a read-only walk of a valid Query; `refs` outlives it.
    unsafe {
        pg_sys::query_tree_walker(
            query,
            Some(walker),
            std::ptr::from_mut(&mut refs).cast(),
            FLAGS,
        );
    }
    refs
}

/// The `PARAM_SUBLINK` Params of an expression, in walk order.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn collect_params(node: *mut pg_sys::Node, out: &mut Vec<*mut pg_sys::Param>) {
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Vec passed below; `node` is valid.
        unsafe {
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_Param) => {
                    (*ctx.cast::<Vec<*mut pg_sys::Param>>()).push(node.cast());
                    false
                }
                Some(pg_sys::NodeTag::T_SubLink | pg_sys::NodeTag::T_Query) => false,
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    // SAFETY: `out` outlives the walk.
    unsafe { walker(node, std::ptr::from_mut(out).cast()) };
}

/// The `SubLink`s of an expression, not those nested inside them.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn collect_sublinks(
    node: *mut pg_sys::Node,
    out: &mut Vec<*mut pg_sys::SubLink>,
) {
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Vec passed below; `node` is valid.
        unsafe {
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => false,
                Some(pg_sys::NodeTag::T_SubLink) => {
                    (*ctx.cast::<Vec<*mut pg_sys::SubLink>>()).push(node.cast());
                    false
                }
                Some(pg_sys::NodeTag::T_Query) => false,
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => pg_sys::expression_tree_walker(node, Some(walker), ctx),
            }
        }
    }
    // SAFETY: `out` outlives the walk.
    unsafe { walker(node, std::ptr::from_mut(out).cast()) };
}

/// Whether an expression holds a `SubLink`.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn has_sublink(node: *mut pg_sys::Node) -> bool {
    let mut found = Vec::new();
    // SAFETY: forwarded.
    unsafe { collect_sublinks(node, &mut found) };
    !found.is_empty()
}

/// The function an operator node calls: its `opfuncid`, or the operator's
/// function when the node does not carry it yet (a stored rule's does not).
///
/// SAFETY: catalog lookups by OID.
unsafe fn operator_function(opfuncid: Oid, opno: Oid) -> Oid {
    if opfuncid == pg_sys::InvalidOid {
        // SAFETY: a syscache lookup by OID.
        unsafe { pg_sys::get_opcode(opno) }
    } else {
        opfuncid
    }
}

/// The functions called by a query level's own expressions, not those of
/// nested subqueries: every function `check_functions_in_node` reports (calls,
/// operators, aggregates, window functions, I/O and row comparisons), plus those
/// it does not: a domain's CHECK constraints, a container's subscripting
/// handler, the comparison of `GREATEST`/`LEAST`, and the operators of the
/// level's and its aggregates' `ORDER BY`, `GROUP BY`, `DISTINCT` and window
/// clauses. The caller adds an aggregate's parts.
///
/// SAFETY: `node` is a valid Query.
pub(super) unsafe fn collect_functions(node: *mut pg_sys::Node, out: &mut Vec<Oid>) {
    #[pg_guard]
    unsafe extern "C-unwind" fn found(funcid: Oid, ctx: *mut std::ffi::c_void) -> bool {
        // SAFETY: `ctx` is the Vec passed below.
        unsafe { (*ctx.cast::<Vec<Oid>>()).push(funcid) };
        false
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Vec passed below; `node` is valid, cast by tag.
        unsafe {
            let out = &mut *ctx.cast::<Vec<Oid>>();
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => return false,
                Some(pg_sys::NodeTag::T_SubLink | pg_sys::NodeTag::T_Query) => return false,
                Some(pg_sys::NodeTag::T_SortGroupClause) => {
                    let clause = node.cast::<pg_sys::SortGroupClause>();
                    for op in [(*clause).eqop, (*clause).sortop] {
                        if op != pg_sys::InvalidOid {
                            out.push(operator_function(pg_sys::InvalidOid, op));
                        }
                    }
                }
                Some(pg_sys::NodeTag::T_CoerceToDomain) => {
                    domain_checks((*node.cast::<pg_sys::CoerceToDomain>()).resulttype, ctx);
                }
                Some(pg_sys::NodeTag::T_SubscriptingRef) => {
                    let container = (*node.cast::<pg_sys::SubscriptingRef>()).refcontainertype;
                    let handler = pg_sys::get_typsubscript(container, std::ptr::null_mut());
                    if handler != pg_sys::InvalidOid {
                        out.push(handler);
                    }
                }
                Some(pg_sys::NodeTag::T_MinMaxExpr) => {
                    let ty = (*node.cast::<pg_sys::MinMaxExpr>()).minmaxtype;
                    let entry =
                        pg_sys::lookup_type_cache(ty, pg_sys::TYPECACHE_CMP_PROC.cast_signed());
                    if !entry.is_null() && (*entry).cmp_proc != pg_sys::InvalidOid {
                        out.push((*entry).cmp_proc);
                    }
                }
                // walk: leaf(descend) its functions are reported below, then its children walked
                Some(_) => {}
            }
            pg_sys::check_functions_in_node(node, Some(found), ctx);
            pg_sys::expression_tree_walker(node, Some(walker), ctx)
        }
    }
    /// The functions of the CHECK constraints of domain `ty` and of the domains
    /// it is over.
    ///
    /// SAFETY: `ctx` is the Vec the walk collects into.
    unsafe fn domain_checks(ty: Oid, ctx: *mut std::ffi::c_void) {
        // SAFETY: the reference lives in a context of its own, deleted (its
        // callback first) once its constraints are walked.
        unsafe {
            let context = pg_sys::AllocSetContextCreateExtended(
                pg_sys::CurrentMemoryContext,
                c"pg_tviews domain checks".as_ptr(),
                pg_sys::ALLOCSET_SMALL_MINSIZE as usize,
                pg_sys::ALLOCSET_SMALL_INITSIZE as usize,
                pg_sys::ALLOCSET_SMALL_MAXSIZE as usize,
            );
            let reference = pg_sys::MemoryContextAllocZero(
                context,
                std::mem::size_of::<pg_sys::DomainConstraintRef>(),
            )
            .cast::<pg_sys::DomainConstraintRef>();
            pg_sys::InitDomainConstraintRef(ty, reference, context, false);
            for check in elements::<pg_sys::DomainConstraintState>((*reference).constraints) {
                if !(*check).check_expr.is_null() {
                    walker((*check).check_expr.cast(), ctx);
                }
            }
            pg_sys::MemoryContextDelete(context);
        }
    }
    // SAFETY: walk the level's expressions and sort/group clauses; QTW flags
    // skip subqueries and range table subqueries (their own level records theirs).
    unsafe {
        pg_sys::query_tree_walker(
            node.cast(),
            Some(walker),
            std::ptr::from_mut(out).cast(),
            (pg_sys::QTW_IGNORE_RT_SUBQUERIES
                | pg_sys::QTW_IGNORE_CTE_SUBQUERIES
                | pg_sys::QTW_EXAMINE_SORTGROUP)
                .cast_signed(),
        );
    }
}
