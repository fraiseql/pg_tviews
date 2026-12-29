//! Helpers over query nodes: opaque levels, casts, set operations, quoting.

use super::{
    Column, HashSet, Oid, Resolved, Sql, TViewError, cstr, elements, list_len, pg_guard, pg_sys,
    tag,
};

/// Why a level's occurrences sit under a window function.
pub(super) const WINDOW_REASON: &str = "read under a window function";

/// Why none of a level's columns can be seen through from the level above: a
/// window function, LIMIT/OFFSET or GROUPING SETS decide which rows exist, or what
/// they hold, from rows other than their own. Window functions all partitioned
/// (`partitioned`, see [`windows_partitioned`]) don't count: the level above sees
/// their partition columns.
///
/// A set-returning function in the select list only multiplies rows: the other
/// output columns keep the values of the row they come from, so only the outputs
/// that return a set are opaque (see `Walker::output`).
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn opaque_reason(query: *mut pg_sys::Query, partitioned: bool) -> Option<String> {
    // SAFETY: fields of a valid Query.
    unsafe {
        if (*query).hasWindowFuncs && !partitioned {
            Some(WINDOW_REASON.to_string())
        } else if !(*query).limitCount.is_null() || !(*query).limitOffset.is_null() {
            Some("read under LIMIT/OFFSET".to_string())
        } else if !(*query).groupingSets.is_null() {
            Some("read under GROUPING SETS".to_string())
        } else {
            None
        }
    }
}

/// Whether a level has window functions and every one of its windows has a
/// PARTITION BY: a row's window values then come from the rows of its partition
/// only.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn windows_partitioned(query: *mut pg_sys::Query) -> bool {
    // SAFETY: fields of a valid Query and of its window clauses.
    unsafe {
        let windows = elements::<pg_sys::WindowClause>((*query).windowClause);
        (*query).hasWindowFuncs
            && !windows.is_empty()
            && windows.iter().all(|w| list_len((**w).partitionClause) > 0)
    }
}

/// [`opaque_reason`] for a level whose output is the TVIEW itself, where a
/// set-returning function is one too: the rows it makes share one key.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn top_opaque_reason(query: *mut pg_sys::Query) -> Option<String> {
    // SAFETY: fields of a valid Query.
    unsafe {
        opaque_reason(query, false)
            // walk: n/a(the second reason, looked for when the first finds none)
            .or_else(|| {
                (*query)
                    .hasTargetSRFs
                    .then(|| "read under a set-returning function".to_string())
            })
            .map(|why| format!("{why} in the top-level SELECT"))
    }
}

/// The position of the output column named `name`.
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn output_position(query: *mut pg_sys::Query, name: &str) -> Option<usize> {
    // SAFETY: the target list of a valid Query.
    unsafe {
        elements::<pg_sys::TargetEntry>((*query).targetList)
            .iter()
            .position(|tle| !(**tle).resjunk && cstr((**tle).resname) == name)
    }
}

/// Whether sort/group reference `sortref` appears in a GROUP BY / DISTINCT clause.
///
/// SAFETY: `clause` is null or a valid list of `SortGroupClause`.
pub(super) unsafe fn in_clause(sortref: pg_sys::Index, clause: *mut pg_sys::List) -> bool {
    // SAFETY: elements of a valid list.
    sortref != 0
        && unsafe { elements::<pg_sys::SortGroupClause>(clause) }
            .iter()
            // SAFETY: valid SortGroupClause pointers.
            .any(|c| unsafe { (**c).tleSortGroupRef } == sortref)
}

/// The leaf range table indexes of a set-operation tree, left to right.
///
/// # Errors
/// [`TViewError::DefinitionRefused`] on a node PostgreSQL does not build there.
///
/// SAFETY: `node` is a valid `SetOperationStmt` or `RangeTblRef`.
pub(super) unsafe fn setop_leaves(
    node: *mut pg_sys::Node,
    leaves: &mut Vec<usize>,
) -> Result<(), TViewError> {
    crate::utils::guard_depth();
    // SAFETY: checked by tag before each cast.
    unsafe {
        match tag(node) {
            Some(pg_sys::NodeTag::T_RangeTblRef) => {
                leaves.push(super::index((*node.cast::<pg_sys::RangeTblRef>()).rtindex));
            }
            Some(pg_sys::NodeTag::T_SetOperationStmt) => {
                let op = node.cast::<pg_sys::SetOperationStmt>();
                setop_leaves((*op).larg, leaves)?;
                setop_leaves((*op).rarg, leaves)?;
            }
            // walk: R a set operation branch PostgreSQL does not build: none of
            // its rows would be walked
            _ => {
                return Err(TViewError::DefinitionRefused {
                    reason: "the definition's set operation holds a branch pg_tviews does not \
                             know"
                        .to_string(),
                });
            }
        }
    }
    Ok(())
}

/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn strip_relabel(mut node: *mut pg_sys::Node) -> *mut pg_sys::Node {
    // SAFETY: checked by tag before each cast.
    unsafe {
        while tag(node) == Some(pg_sys::NodeTag::T_RelabelType) {
            node = (*node.cast::<pg_sys::RelabelType>()).arg.cast();
        }
    }
    node
}

/// `node` seen through the binary casts around it that keep its JSON form: those
/// giving its own type (a domain is its base type) or another string type. Any
/// other binary cast is left: `n::oid` has the bytes of the integer `n`, and
/// `to_jsonb()` renders it as a string.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn strip_json_relabel(node: *mut pg_sys::Node) -> *mut pg_sys::Node {
    // SAFETY: valid expressions, and syscache lookups of their types.
    unsafe {
        let inner = strip_relabel(node);
        if inner == node {
            return node;
        }
        let from = pg_sys::getBaseType(pg_sys::exprType(inner));
        let to = pg_sys::getBaseType(pg_sys::exprType(node));
        let string = |t| matches!(t, pg_sys::TEXTOID | pg_sys::VARCHAROID | pg_sys::BPCHAROID);
        if from == to || (string(from) && string(to)) {
            inner
        } else {
            node
        }
    }
}

/// A cast of one value: the type it gives, and whether NULL stays NULL.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cast {
    pub(super) type_oid: Oid,
    /// The type's modifier (`char(2)`: 6), -1 when it has none.
    pub(super) type_mod: i32,
    pub(super) strict: bool,
}

/// `node` seen through the casts around it (binary, I/O, or a one-argument cast
/// function), and those casts, innermost first.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn strip_casts(mut node: *mut pg_sys::Node) -> (*mut pg_sys::Node, Vec<Cast>) {
    let mut casts = Vec::new();
    // SAFETY: checked by tag before each cast.
    unsafe {
        loop {
            let (arg, cast) = match tag(node) {
                Some(pg_sys::NodeTag::T_RelabelType) => {
                    let r = node.cast::<pg_sys::RelabelType>();
                    (
                        (*r).arg.cast(),
                        Cast {
                            type_oid: (*r).resulttype,
                            type_mod: pg_sys::exprTypmod(node),
                            strict: true,
                        },
                    )
                }
                Some(pg_sys::NodeTag::T_CoerceViaIO) => {
                    let r = node.cast::<pg_sys::CoerceViaIO>();
                    (
                        (*r).arg.cast(),
                        Cast {
                            type_oid: (*r).resulttype,
                            type_mod: pg_sys::exprTypmod(node),
                            strict: true,
                        },
                    )
                }
                Some(pg_sys::NodeTag::T_FuncExpr) => {
                    let f = node.cast::<pg_sys::FuncExpr>();
                    let is_cast = matches!(
                        (*f).funcformat,
                        pg_sys::CoercionForm::COERCE_EXPLICIT_CAST
                            | pg_sys::CoercionForm::COERCE_IMPLICIT_CAST
                    );
                    let [arg] = elements::<pg_sys::Node>((*f).args)[..] else {
                        // walk: n/a(a function of several arguments is no cast: stripping
                        // stops)
                        break;
                    };
                    if !is_cast {
                        break;
                    }
                    let strict = pg_sys::func_strict((*f).funcid);
                    (
                        arg,
                        Cast {
                            type_oid: (*f).funcresulttype,
                            type_mod: pg_sys::exprTypmod(node),
                            strict,
                        },
                    )
                }
                // walk: n/a(anything else is no cast: stripping stops)
                _ => break,
            };
            casts.push(cast);
            node = arg;
        }
    }
    casts.reverse();
    (node, casts)
}

/// The subquery expressions a condition keeps rows by when true: itself, or under
/// its `AND`s and `OR`s. For the others (under NOT, in a function), NULL and
/// false differ.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn positive_sublinks(
    node: *mut pg_sys::Node,
    out: &mut Vec<*mut pg_sys::SubLink>,
) {
    crate::utils::guard_depth();
    // SAFETY: checked by tag before each cast.
    unsafe {
        match tag(node) {
            Some(pg_sys::NodeTag::T_SubLink) => out.push(node.cast()),
            Some(pg_sys::NodeTag::T_List) => {
                for item in elements::<pg_sys::Node>(node.cast()) {
                    positive_sublinks(item, out);
                }
            }
            Some(pg_sys::NodeTag::T_BoolExpr)
                if (*node.cast::<pg_sys::BoolExpr>()).boolop != pg_sys::BoolExprType::NOT_EXPR =>
            {
                for arg in elements::<pg_sys::Node>((*node.cast::<pg_sys::BoolExpr>()).args) {
                    positive_sublinks(arg, out);
                }
            }
            // walk: n/a(a subquery expression under anything else is read as a value)
            _ => {}
        }
    }
}

/// The subquery expressions in `node` read by a test that takes NULL for false: an
/// aggregate's or a window's `FILTER`, a `CASE WHEN`, `IS TRUE`, `IS NOT TRUE`,
/// `coalesce(…, false)`; not those of the subqueries inside it.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn tested_sublinks(node: *mut pg_sys::Node, out: &mut Vec<*mut pg_sys::SubLink>) {
    #[pg_guard]
    unsafe extern "C-unwind" fn walker(
        node: *mut pg_sys::Node,
        ctx: *mut std::ffi::c_void,
    ) -> bool {
        // SAFETY: `ctx` is the Vec passed below; `node` is valid and checked by tag
        // before each cast.
        unsafe {
            let out = &mut *ctx.cast::<Vec<*mut pg_sys::SubLink>>();
            match tag(node) {
                None | Some(pg_sys::NodeTag::T_SubLink | pg_sys::NodeTag::T_Query) => {
                    return false;
                }
                Some(pg_sys::NodeTag::T_Aggref) => {
                    positive_sublinks((*node.cast::<pg_sys::Aggref>()).aggfilter.cast(), out);
                }
                Some(pg_sys::NodeTag::T_WindowFunc) => {
                    positive_sublinks((*node.cast::<pg_sys::WindowFunc>()).aggfilter.cast(), out);
                }
                Some(pg_sys::NodeTag::T_CaseExpr) => {
                    let case = node.cast::<pg_sys::CaseExpr>();
                    if (*case).arg.is_null() {
                        for when in elements::<pg_sys::CaseWhen>((*case).args) {
                            positive_sublinks((*when).expr.cast(), out);
                        }
                    }
                }
                Some(pg_sys::NodeTag::T_BooleanTest) => {
                    let test = node.cast::<pg_sys::BooleanTest>();
                    if matches!(
                        (*test).booltesttype,
                        pg_sys::BoolTestType::IS_TRUE | pg_sys::BoolTestType::IS_NOT_TRUE
                    ) {
                        positive_sublinks((*test).arg.cast(), out);
                    }
                }
                Some(pg_sys::NodeTag::T_CoalesceExpr) => {
                    let args =
                        elements::<pg_sys::Node>((*node.cast::<pg_sys::CoalesceExpr>()).args);
                    if let [value, default] = args[..]
                        && tag(default) == Some(pg_sys::NodeTag::T_Const)
                        && (*default.cast::<pg_sys::Const>()).consttype == pg_sys::BOOLOID
                        && !(*default.cast::<pg_sys::Const>()).constisnull
                        && (*default.cast::<pg_sys::Const>()).constvalue.value() == 0
                    {
                        positive_sublinks(value, out);
                    }
                }
                // walk: leaf(descend) nothing of its own: its children are walked
                Some(_) => {}
            }
            pg_sys::expression_tree_walker(node, Some(walker), ctx)
        }
    }
    // SAFETY: `out` outlives the walk.
    unsafe { walker(node, std::ptr::from_mut(out).cast()) };
}

/// The columns `(rtindex, attno)` of `query`'s level that its `WHERE` leaves no NULL
/// of: it tests them with `IS NOT NULL`, or with a condition a NULL does not meet
/// (`n > 0`).
///
/// SAFETY: `query` is a valid Query.
pub(super) unsafe fn tested_columns(query: *mut pg_sys::Query) -> HashSet<(usize, i16)> {
    let mut columns = HashSet::new();
    // SAFETY: the WHERE of a valid Query, copied before its operators are completed;
    // the sets are indexed by range table entry, their members by attribute.
    unsafe {
        if (*query).jointree.is_null() || (*(*query).jointree).quals.is_null() {
            return columns;
        }
        let quals =
            pg_sys::copyObjectImpl((*(*query).jointree).quals.cast()).cast::<pg_sys::Node>();
        pg_sys::fix_opfuncids(quals);
        let found = pg_sys::find_nonnullable_vars(quals);
        for (varno, attributes) in elements::<pg_sys::Bitmapset>(found).into_iter().enumerate() {
            let mut member = -1;
            loop {
                member = pg_sys::bms_next_member(attributes, member);
                if member < 0 {
                    break;
                }
                let Ok(attno) = i16::try_from(member + pg_sys::FirstLowInvalidHeapAttributeNumber)
                else {
                    // walk: n/a(an attribute number fits in i16)
                    continue;
                };
                // A merged join column stands for several: none is tested.
                if attno > 0
                    && let [read] = super::base_reads(query, varno, attno)[..]
                {
                    columns.insert(read);
                }
            }
        }
    }
    columns
}

/// Whether the `WHERE` of `query` keeps no row where `expr` is NULL: a column of
/// [`tested_columns`], or an expression it tests with `IS NOT NULL`, as written.
///
/// SAFETY: `expr` is a valid expression of `query`'s level.
pub(super) unsafe fn tested_not_null(query: *mut pg_sys::Query, expr: *mut pg_sys::Node) -> bool {
    // SAFETY: the WHERE of a valid Query; checked by tag before each cast.
    unsafe {
        let expr = strip_relabel(expr);
        if tag(expr) == Some(pg_sys::NodeTag::T_Var) {
            let var = expr.cast::<pg_sys::Var>();
            return (*var).varlevelsup == 0
                && super::base_read(query, var)
                    .is_some_and(|read| tested_columns(query).contains(&read));
        }
        if (*query).jointree.is_null() || pg_sys::contain_volatile_functions(expr) {
            return false;
        }
        super::conjuncts((*(*query).jointree).quals)
            .into_iter()
            .any(|qual| {
                if tag(qual) != Some(pg_sys::NodeTag::T_NullTest) {
                    return false;
                }
                let test = qual.cast::<pg_sys::NullTest>();
                (*test).nulltesttype == pg_sys::NullTestType::IS_NOT_NULL
                    && !(*test).argisrow
                    && pg_sys::equal(strip_relabel((*test).arg.cast()).cast(), expr.cast())
            })
    }
}

/// Whether column `attnum` of `relid` is NOT NULL on every row: a constraint not
/// validated says nothing of the rows before it.
///
/// SAFETY: catalog lookups by OID and attribute number.
pub(super) unsafe fn never_null(relid: Oid, attnum: i16) -> bool {
    // SAFETY: each tuple is null-checked, read, then released or freed.
    unsafe {
        let att = pg_sys::SearchSysCache2(
            crate::pg_compat::syscache(pg_sys::SysCacheIdentifier::ATTNUM),
            pg_sys::Datum::from(relid),
            pg_sys::Datum::from(attnum),
        );
        if att.is_null() {
            return false;
        }
        let not_null = (*pg_sys::GETSTRUCT(att).cast::<pg_sys::FormData_pg_attribute>()).attnotnull;
        pg_sys::ReleaseSysCache(att);
        if !not_null {
            return false;
        }
        let constraint = pg_sys::findNotNullConstraintAttnum(relid, attnum);
        // walk: n/a(a system catalog's NOT NULL has no constraint)
        if constraint.is_null() {
            return true;
        }
        let validated =
            (*pg_sys::GETSTRUCT(constraint).cast::<pg_sys::FormData_pg_constraint>()).convalidated;
        pg_sys::heap_freetuple(constraint);
        validated
    }
}

/// A positive `EXISTS (…)` or `x IN (…)`.
///
/// SAFETY: `node` is a valid expression.
pub(super) unsafe fn is_required_sublink(node: *mut pg_sys::Node) -> bool {
    // SAFETY: checked by tag before the cast.
    unsafe {
        tag(node) == Some(pg_sys::NodeTag::T_SubLink)
            && matches!(
                (*node.cast::<pg_sys::SubLink>()).subLinkType,
                pg_sys::SubLinkType::EXISTS_SUBLINK | pg_sys::SubLinkType::ANY_SUBLINK
            )
    }
}

/// The SQL a Var or Param stands for: a column, or a computed output in
/// parentheses; `None` for an `unnest` element.
pub(super) fn term_sql(term: &Resolved) -> Option<Sql> {
    match term {
        Resolved::Col(c) | Resolved::Inbound(c) => Some(c.sql()),
        Resolved::Expr(e) if !e.element => {
            let mut sql = Sql::text("(");
            sql.push_sql(e.sql.clone());
            sql.push_text(")");
            Some(sql)
        }
        // walk: U a term SQL cannot name: the caller treats the expression as opaque
        _ => None,
    }
}

/// The array of a one-argument `unnest(<array>)` call.
///
/// SAFETY: `node` is null or a valid expression.
pub(super) unsafe fn unnest_array(node: *mut pg_sys::Node) -> Option<*mut pg_sys::Node> {
    // SAFETY: checked by tag before the cast.
    unsafe {
        let node = strip_relabel(node);
        if tag(node) != Some(pg_sys::NodeTag::T_FuncExpr) {
            return None;
        }
        let f = node.cast::<pg_sys::FuncExpr>();
        if (*f).funcid != Oid::from(pg_sys::F_UNNEST_ANYARRAY) {
            return None;
        }
        let [array] = elements::<pg_sys::Node>((*f).args)[..] else {
            // walk: U not unnest of one array: the caller treats the function as opaque
            return None;
        };
        Some(array)
    }
}

/// Whether `opno` is equality: the equality member of the default btree or hash
/// operator family of its left operand's type. An operator merely named `=` is
/// not (#330): a condition of it is opaque, as any other comparison.
pub(super) fn is_equality(opno: Oid) -> bool {
    // SAFETY: catalog lookups by OID.
    unsafe {
        let mut left = Oid::INVALID;
        let mut right = Oid::INVALID;
        pg_sys::op_input_types(opno, &raw mut left, &raw mut right);
        if left == Oid::INVALID {
            // walk: n/a(a prefix operator compares nothing)
            return false;
        }
        [
            (pg_sys::BTREE_AM_OID, pg_sys::BTEqualStrategyNumber),
            (pg_sys::HASH_AM_OID, pg_sys::HTEqualStrategyNumber),
        ]
        .into_iter()
        .any(|(am, strategy)| {
            let opclass = pg_sys::GetDefaultOpClass(left, am);
            opclass != Oid::INVALID
                && u32::try_from(pg_sys::get_op_opfamily_strategy(
                    opno,
                    pg_sys::get_opclass_family(opclass),
                ))
                .is_ok_and(|s| s == strategy)
        })
    }
}

/// `a.col = b.col` with an equality ([`is_equality`]), as written.
///
/// SAFETY: `expr` is a valid expression.
pub(super) unsafe fn equality(
    expr: *mut pg_sys::Node,
    chosen: &[&Resolved],
) -> Option<(Column, Column)> {
    // SAFETY: checked by tag before each cast.
    unsafe {
        let [Resolved::Col(x), Resolved::Col(y)] = chosen[..] else {
            // walk: U not an equality of two columns: no equivalence, nothing maps through it
            return None;
        };
        if tag(expr) != Some(pg_sys::NodeTag::T_OpExpr) {
            return None;
        }
        let op = expr.cast::<pg_sys::OpExpr>();
        let args = elements::<pg_sys::Node>((*op).args);
        let plain = args.len() == 2
            && args.iter().all(|a| {
                matches!(
                    tag(strip_relabel(*a)),
                    Some(pg_sys::NodeTag::T_Var | pg_sys::NodeTag::T_Param)
                )
            });
        (plain && is_equality((*op).opno)).then(|| (x.clone(), y.clone()))
    }
}

/// SQL string literal of `text`, quoted by PostgreSQL (`quote_literal()`).
pub(super) fn quote_literal(text: &str) -> Option<String> {
    // walk: U a text holding a NUL: not quoted, the constant is not written
    let c = std::ffi::CString::new(text).ok()?;
    // SAFETY: a NUL-terminated string; the palloc'd result is copied.
    Some(cstr(unsafe { pg_sys::quote_literal_cstr(c.as_ptr()) }))
}
