//! Expressions written back as SQL for the mapping queries, and the functions a level calls.

use super::{
    Oid, Resolved, Sql, Walker, collect_functions, cstr, elements, pg_sys, quote_if_needed,
    quote_literal, tag, term_sql,
};

impl Walker<'_> {
    /// Write `expr` as SQL that resolves no name through `search_path`: relations,
    /// operators, functions and types are schema-qualified. `None` for a node it
    /// does not write, or an `unnest` element outside a comparison. `term_of` gives
    /// what each Var / Param stands for (Vars in walk order); `next_var` is called
    /// after each Var.
    ///
    /// SAFETY: `expr` is a valid expression.
    pub(super) unsafe fn deparse(
        &mut self,
        expr: *mut pg_sys::Node,
        term_of: &dyn Fn(*mut pg_sys::Node) -> Option<Resolved>,
        next_var: &mut dyn FnMut(),
    ) -> Option<Sql> {
        crate::utils::guard_depth();
        // SAFETY: each node is checked by tag before it is cast.
        unsafe {
            // walk: U not written: opaque, or the guard dropped (refresh more)
            match tag(expr)? {
                pg_sys::NodeTag::T_Var => {
                    // walk: U a Var with no term: not written, as above
                    let term = term_of(expr)?;
                    next_var();
                    term_sql(&term)
                }
                // walk: U as above
                pg_sys::NodeTag::T_Param => term_sql(&term_of(expr)?),
                pg_sys::NodeTag::T_Const => self.deparse_const(expr.cast()),
                pg_sys::NodeTag::T_OpExpr => {
                    let op = expr.cast::<pg_sys::OpExpr>();
                    let args = elements::<pg_sys::Node>((*op).args);
                    self.deparse_operator((*op).opno, &args, term_of, next_var)
                }
                pg_sys::NodeTag::T_ScalarArrayOpExpr => {
                    self.deparse_array_operator(expr.cast(), term_of, next_var)
                }
                pg_sys::NodeTag::T_FuncExpr => {
                    self.deparse_function(expr.cast(), term_of, next_var)
                }
                pg_sys::NodeTag::T_RelabelType => {
                    let r = expr.cast::<pg_sys::RelabelType>();
                    let ty = ((*r).resulttype, pg_sys::exprTypmod(expr));
                    self.deparse_cast((*r).arg.cast(), ty, term_of, next_var)
                }
                pg_sys::NodeTag::T_ArrayCoerceExpr => {
                    let r = expr.cast::<pg_sys::ArrayCoerceExpr>();
                    let ty = ((*r).resulttype, pg_sys::exprTypmod(expr));
                    self.deparse_cast((*r).arg.cast(), ty, term_of, next_var)
                }
                pg_sys::NodeTag::T_CoerceViaIO => {
                    let r = expr.cast::<pg_sys::CoerceViaIO>();
                    let ty = ((*r).resulttype, pg_sys::exprTypmod(expr));
                    self.deparse_cast((*r).arg.cast(), ty, term_of, next_var)
                }
                pg_sys::NodeTag::T_BoolExpr => self.deparse_bool(expr.cast(), term_of, next_var),
                // walk: U a node it does not write: the expression is opaque, or the guard is
                // dropped (refresh more)
                _ => None,
            }
        }
    }

    /// A constant, as a literal cast to its type.
    ///
    /// SAFETY: `c` is a valid Const.
    unsafe fn deparse_const(&mut self, c: *mut pg_sys::Const) -> Option<Sql> {
        // SAFETY: fields of a valid Const; the output function is its type's.
        unsafe {
            let ty = self.type_name((*c).consttype, (*c).consttypmod);
            if (*c).constisnull {
                return Some(Sql::text(format!("NULL::{ty}")));
            }
            let mut output: Oid = Oid::INVALID;
            let mut varlena = false;
            pg_sys::getTypeOutputInfo((*c).consttype, &raw mut output, &raw mut varlena);
            let text = cstr(pg_sys::OidOutputFunctionCall(output, (*c).constvalue));
            // walk: U a constant whose text holds a NUL: not written, as above
            Some(Sql::text(format!("{}::{ty}", quote_literal(&text)?)))
        }
    }

    /// A prefix or infix operator `opno` over `args`, schema-qualified.
    ///
    /// SAFETY: `args` are valid expressions.
    unsafe fn deparse_operator(
        &mut self,
        opno: Oid,
        args: &[*mut pg_sys::Node],
        term_of: &dyn Fn(*mut pg_sys::Node) -> Option<Resolved>,
        next_var: &mut dyn FnMut(),
    ) -> Option<Sql> {
        let name = self.operator_name(opno);
        let mut sql = Sql::text("(");
        // SAFETY: the caller's valid expressions.
        unsafe {
            match *args {
                [arg] => {
                    sql.push_text(&format!("OPERATOR({name}) "));
                    // walk: U not written: opaque, or the guard dropped (refresh more)
                    sql.push_sql(self.deparse(arg, term_of, next_var)?);
                }
                [l, r] => {
                    // walk: U not written: opaque, or the guard dropped (refresh more)
                    sql.push_sql(self.deparse(l, term_of, next_var)?);
                    sql.push_text(&format!(" OPERATOR({name}) "));
                    // walk: U not written: opaque, or the guard dropped (refresh more)
                    sql.push_sql(self.deparse(r, term_of, next_var)?);
                }
                // walk: U an operator of no or three arguments: not written, as above
                _ => return None,
            }
        }
        sql.push_text(")");
        Some(sql)
    }

    /// `l OPERATOR(op) ANY|ALL (r)`.
    ///
    /// SAFETY: `op` is a valid `ScalarArrayOpExpr`.
    unsafe fn deparse_array_operator(
        &mut self,
        op: *mut pg_sys::ScalarArrayOpExpr,
        term_of: &dyn Fn(*mut pg_sys::Node) -> Option<Resolved>,
        next_var: &mut dyn FnMut(),
    ) -> Option<Sql> {
        // SAFETY: fields and arguments of a valid ScalarArrayOpExpr.
        unsafe {
            let name = self.operator_name((*op).opno);
            let [l, r] = elements::<pg_sys::Node>((*op).args)[..] else {
                // walk: U as above
                return None;
            };
            let mut sql = Sql::text("(");
            // walk: U not written: opaque, or the guard dropped (refresh more)
            sql.push_sql(self.deparse(l, term_of, next_var)?);
            sql.push_text(&format!(
                " OPERATOR({name}) {} (",
                if (*op).useOr { "ANY" } else { "ALL" }
            ));
            // walk: U not written: opaque, or the guard dropped (refresh more)
            sql.push_sql(self.deparse(r, term_of, next_var)?);
            sql.push_text("))");
            Some(sql)
        }
    }

    /// A function call, schema-qualified, or the cast an implicit call stands for.
    ///
    /// SAFETY: `f` is a valid `FuncExpr`.
    unsafe fn deparse_function(
        &mut self,
        f: *mut pg_sys::FuncExpr,
        term_of: &dyn Fn(*mut pg_sys::Node) -> Option<Resolved>,
        next_var: &mut dyn FnMut(),
    ) -> Option<Sql> {
        // SAFETY: fields and arguments of a valid FuncExpr.
        unsafe {
            let args = elements::<pg_sys::Node>((*f).args);
            if (*f).funcformat != pg_sys::CoercionForm::COERCE_EXPLICIT_CALL
                && (*f).funcformat != pg_sys::CoercionForm::COERCE_SQL_SYNTAX
            {
                // walk: U an implicit cast of no argument: not written, as above
                let [arg, ..] = args[..] else { return None };
                let ty = ((*f).funcresulttype, pg_sys::exprTypmod(f.cast()));
                return self.deparse_cast(arg, ty, term_of, next_var);
            }
            let (name, _) = self.function((*f).funcid);
            let mut sql = Sql::text(format!("{name}("));
            let last = args.len().saturating_sub(1);
            for (i, arg) in args.into_iter().enumerate() {
                if i > 0 {
                    sql.push_text(", ");
                }
                // The variadic array passed whole: without the keyword it would be
                // one element of a new array.
                if (*f).funcvariadic && i == last {
                    sql.push_text("VARIADIC ");
                }
                // walk: U not written: opaque, or the guard dropped (refresh more)
                sql.push_sql(self.deparse(arg, term_of, next_var)?);
            }
            sql.push_text(")");
            Some(sql)
        }
    }

    /// `(arg)::type`, `ty` the type and its modifier.
    ///
    /// SAFETY: `arg` is a valid expression.
    unsafe fn deparse_cast(
        &mut self,
        arg: *mut pg_sys::Node,
        ty: (Oid, i32),
        term_of: &dyn Fn(*mut pg_sys::Node) -> Option<Resolved>,
        next_var: &mut dyn FnMut(),
    ) -> Option<Sql> {
        let mut sql = Sql::text("(");
        // SAFETY: the caller's valid expression.
        // walk: U not written: opaque, or the guard dropped (refresh more)
        sql.push_sql(unsafe { self.deparse(arg, term_of, next_var)? });
        sql.push_text(&format!(")::{}", self.type_name(ty.0, ty.1)));
        Some(sql)
    }

    /// `NOT a`, `a AND b …`, `a OR b …`.
    ///
    /// SAFETY: `b` is a valid `BoolExpr`.
    unsafe fn deparse_bool(
        &mut self,
        b: *mut pg_sys::BoolExpr,
        term_of: &dyn Fn(*mut pg_sys::Node) -> Option<Resolved>,
        next_var: &mut dyn FnMut(),
    ) -> Option<Sql> {
        // SAFETY: fields and arguments of a valid BoolExpr.
        unsafe {
            let args = elements::<pg_sys::Node>((*b).args);
            let mut sql = Sql::text("(");
            if (*b).boolop == pg_sys::BoolExprType::NOT_EXPR {
                sql.push_text("NOT ");
                // walk: n/a(a NOT of no argument: a tree PostgreSQL never builds)
                sql.push_sql(self.deparse(*args.first()?, term_of, next_var)?);
            } else {
                let joiner = if (*b).boolop == pg_sys::BoolExprType::AND_EXPR {
                    " AND "
                } else {
                    " OR "
                };
                for (i, arg) in args.into_iter().enumerate() {
                    if i > 0 {
                        sql.push_text(joiner);
                    }
                    // walk: U not written: opaque, or the guard dropped (refresh more)
                    sql.push_sql(self.deparse(arg, term_of, next_var)?);
                }
            }
            sql.push_text(")");
            Some(sql)
        }
    }

    /// Type `ty` with modifier `typmod`, for SQL ([`crate::utils::qualified_type_name`]):
    /// a constant or a cast keeps its length (`char(2)`, `bit(3)`), and a type
    /// without one is unconstrained (`bpchar`, not `character`, which is `char(1)`).
    pub(super) fn type_name(&mut self, ty: Oid, typmod: i32) -> String {
        self.catalog
            .types
            .entry((ty.to_u32(), typmod))
            .or_insert_with(|| crate::utils::qualified_type_name(ty, typmod))
            .clone()
    }

    pub(super) fn operator_name(&mut self, opno: Oid) -> String {
        self.catalog
            .operators
            .entry(opno.to_u32())
            .or_insert_with(|| {
                crate::utils::spi::one::<String>(
                    "SELECT pg_catalog.quote_ident(n.nspname) || '.' || o.oprname \
                     FROM pg_catalog.pg_operator o \
                     JOIN pg_catalog.pg_namespace n ON n.oid = o.oprnamespace \
                     WHERE o.oid = $1",
                    &[crate::utils::spi::oid(opno)],
                )
                .ok()
                .flatten()
                // walk: n/a(a catalog lookup; an empty name fails the deparsed SQL loudly)
                .unwrap_or_default()
            })
            .clone()
    }

    /// The qualified name of a function, and whether it is immutable.
    pub(super) fn function(&mut self, funcid: Oid) -> (String, bool) {
        self.catalog
            .functions
            .entry(funcid.to_u32())
            .or_insert_with(|| {
                // SAFETY: catalog lookups by OID.
                unsafe {
                    let name = cstr(pg_sys::get_func_name(funcid));
                    let nsp = cstr(pg_sys::get_namespace_name(pg_sys::get_func_namespace(
                        funcid,
                    )));
                    let immutable = pg_sys::func_volatile(funcid)
                        == pg_sys::PROVOLATILE_IMMUTABLE.cast_signed();
                    (
                        format!("{}.{}", quote_if_needed(&nsp), quote_if_needed(&name)),
                        immutable,
                    )
                }
            })
            .clone()
    }

    // ── functions that may read tables ──────────────────────────────────────

    /// Record the non-immutable functions outside `pg_catalog` that this level
    /// calls: tables they read are invisible to `pg_tviews`.
    ///
    /// SAFETY: `query` is the valid Query of the innermost level.
    pub(super) unsafe fn note_functions(&mut self, query: *mut pg_sys::Node) {
        let mut funcids = Vec::new();
        // SAFETY: a read-only walk of a valid Query.
        unsafe { collect_functions(query, &mut funcids) };
        // An aggregate calls its parts: the transition, final and other
        // functions of its `pg_aggregate` row. One whose parts cannot be read
        // counts as untracked itself.
        let mut parts: Vec<Oid> = Vec::new();
        for &f in &funcids {
            match aggregate_parts(f) {
                Some(found) => parts.extend(found),
                // walk: U an aggregate with unreadable parts counts as an untracked function
                None if !self.graph.untracked_functions.contains(&f.to_u32()) => {
                    self.graph.untracked_functions.push(f.to_u32());
                }
                // walk: n/a(an untracked function listed once)
                None => {}
            }
        }
        funcids.extend(parts);
        for funcid in funcids {
            let (name, immutable) = self.function(funcid);
            if !immutable
                && !name.starts_with("pg_catalog.")
                && !self.graph.untracked_functions.contains(&funcid.to_u32())
            {
                self.graph.untracked_functions.push(funcid.to_u32());
            }
        }
    }
}

/// The functions aggregate `funcid` calls (none when it is not an aggregate):
/// those of its `pg_aggregate` row; `None` when they cannot be read.
fn aggregate_parts(funcid: Oid) -> Option<Vec<Oid>> {
    // SAFETY: a syscache lookup by OID.
    if unsafe { pg_sys::get_func_prokind(funcid) } != pg_sys::PROKIND_AGGREGATE.cast_signed() {
        return Some(Vec::new());
    }
    crate::utils::spi::one::<Vec<Oid>>(
        "SELECT pg_catalog.array_agg(f) FILTER (WHERE f OPERATOR(pg_catalog.<>) 0) FROM \
             pg_catalog.pg_aggregate a, \
             LATERAL pg_catalog.unnest(ARRAY[a.aggtransfn, a.aggfinalfn, a.aggcombinefn, \
                 a.aggserialfn, a.aggdeserialfn, a.aggmtransfn, a.aggminvtransfn, \
                 a.aggmfinalfn]::pg_catalog.oid[]) AS f \
         WHERE a.aggfnoid OPERATOR(pg_catalog.=) $1",
        &[crate::utils::spi::oid(funcid)],
    )
    .ok()
    .map(Option::unwrap_or_default)
}
