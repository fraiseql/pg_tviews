//! The levels of the walk: a query's range table, joins, CTEs and the roots its key comes from.

use super::decides::nullable_sides;
use super::{
    Column, Flags, HashSet, IdentityKind, Level, Link, MAX_DEPTH, Occurrence, Oid, Origin, Piece,
    Place, Resolved, Role, Root, RteInfo, Scope, TViewError, TViewResult, WINDOW_REASON,
    WalkedIdentity, Walker, conjuncts, cstr, elements, in_clause, is_required_sublink, list_len,
    opaque_reason, output_position, pg_sys, quote_if_needed, referenced_columns, setop_leaves,
    sql_occs, tag, tested_columns, top_opaque_reason, unnest_array, view_query,
    windows_partitioned,
};

impl Walker<'_> {
    /// Record the virtual generated columns among the keys and equalities.
    pub(super) fn note_virtual_columns(&mut self) {
        let graph = &self.graph;
        let found: Vec<(usize, i16)> = graph
            .roots
            .iter()
            .map(|r| &r.key)
            .chain(
                graph
                    .conjuncts
                    .iter()
                    // walk: n/a(only an equality holds key columns)
                    .filter_map(|c| c.equality.as_ref())
                    .flat_map(|(x, y)| [x, y]),
            )
            .filter(|c| {
                let relid = Oid::from(graph.occurrences[c.occ].relid);
                // SAFETY: a catalog lookup by OID and attribute number.
                unsafe { pg_sys::get_attgenerated(relid, c.attnum).cast_unsigned() == b'v' }
            })
            .map(|c| (c.occ, c.attnum))
            .collect();
        self.graph.virtual_columns.extend(found);
    }

    // ── query levels ────────────────────────────────────────────────────────

    /// The top level: the backing view itself, or each branch of its UNION.
    ///
    /// SAFETY: `query` is a valid Query.
    pub(super) unsafe fn top(
        &mut self,
        query: *mut pg_sys::Query,
        flags: &Flags,
    ) -> TViewResult<()> {
        // SAFETY: fields of a valid Query.
        unsafe {
            let key_position = elements::<pg_sys::TargetEntry>((*query).targetList)
                .iter()
                .position(|tle| cstr((**tle).resname) == self.ctx.key_column);
            if (*query).setOperations.is_null() {
                // A window function, LIMIT/OFFSET, a set-returning function or
                // GROUPING SETS here change rows other than the written one: no
                // row maps to its own key, so nothing gets a key root.
                let opaque = top_opaque_reason(query);
                let flags = Flags {
                    // walk: n/a(the reason of an enclosing level carries down)
                    opaque_level: opaque.clone().or_else(|| flags.opaque_level.clone()),
                    ..flags.clone()
                };
                self.identity_level = true;
                let outputs = self.level(query, &flags, Link::Top)?;
                self.graph.outputs = elements::<pg_sys::TargetEntry>((*query).targetList)
                    .iter()
                    .zip(&outputs)
                    .filter(|(tle, _)| !(***tle).resjunk)
                    .map(|(tle, out)| {
                        let column = match out {
                            Resolved::Col(c) => Some(c.clone()),
                            // walk: U an output that is no column: it carries no key
                            _ => None,
                        };
                        (cstr((**tle).resname), column)
                    })
                    .collect();
                // The key root is the identity's column (ADR 0169).
                let root_position = match &self.graph.identity {
                    Some(Ok(identity)) => Some(identity.position),
                    // walk: n/a(no identity: the key column found by name stands in, as for
                    // registration)
                    _ => key_position,
                };
                if opaque.is_none()
                    && let Some(key) = root_position.and_then(|p| outputs.get(p))
                {
                    self.add_roots(key, &flags.unions);
                }
                return Ok(());
            }
            self.graph.set_operation = true;
            self.set_operation_links((*query).setOperations);
            // LIMIT/OFFSET over the whole set operation applies to every branch.
            let whole = top_opaque_reason(query);
            // UNION: each leaf is a branch with its own root. The leaves sit in
            // the rtable as subqueries, referenced from the set-operation tree.
            self.push_level(
                query,
                vec![RteInfo::Other; list_len((*query).rtable)],
                Link::Top,
            );
            let mut leaves = Vec::new();
            setop_leaves((*query).setOperations, &mut leaves)?;
            let union = self.next_union();
            let result: TViewResult<()> = (|| {
                for (branch, rtindex) in leaves.into_iter().enumerate() {
                    let Some(&rte) = elements::<pg_sys::RangeTblEntry>((*query).rtable)
                        .get(rtindex.wrapping_sub(1))
                    else {
                        // walk: n/a(a set operation's leaf names an entry of its range table)
                        continue;
                    };
                    // walk: n/a(the reason of an enclosing level carries down)
                    let opaque = whole.clone().or_else(|| top_opaque_reason((*rte).subquery));
                    let mut unions = flags.unions.clone();
                    unions.push((union, branch));
                    let leaf_flags = Flags {
                        unions: unions.clone(),
                        // walk: n/a(the reason of an enclosing level carries down)
                        opaque_level: opaque.clone().or_else(|| flags.opaque_level.clone()),
                        ..flags.clone()
                    };
                    let outputs = self.level((*rte).subquery, &leaf_flags, Link::Top)?;
                    match key_position.and_then(|p| outputs.get(p)) {
                        Some(key) if opaque.is_none() => self.add_roots(key, &unions),
                        // walk: U the rows it stands for map to no key: a hole, refreshed by
                        // full recompute
                        _ => self.graph.holes.push(unions),
                    }
                }
                self.unread_ctes(flags)
            })();
            self.levels.pop();
            // A UNION's rows are named by pk_<entity> in every branch.
            let identity = key_position
                .and_then(|p| {
                    elements::<pg_sys::TargetEntry>((*query).targetList)
                        .get(p)
                        .copied()
                })
                .zip(key_position)
                .map(|(tle, position)| WalkedIdentity {
                    name: self.ctx.key_column.to_string(),
                    position,
                    type_oid: pg_sys::exprType((*tle).expr.cast()).to_u32(),
                    kind: IdentityKind::Pk,
                    columns: self.graph.roots.iter().map(|r| r.key.clone()).collect(),
                })
                .ok_or(crate::lineage::IdentityError::Missing);
            self.graph.identity = Some(identity);
            result
        }
    }

    /// Walk one query level and return what each of its output columns stands for.
    ///
    /// SAFETY: `query` is a valid Query.
    pub(super) unsafe fn level(
        &mut self,
        query: *mut pg_sys::Query,
        flags: &Flags,
        link: Link,
    ) -> TViewResult<Vec<Resolved>> {
        crate::utils::guard_depth();
        let wanted = self.wanted.take();
        if self.levels.len() >= MAX_DEPTH {
            return Err(TViewError::DefinitionRefused {
                reason: format!(
                    "the backing view nests views, subqueries and CTEs more than {MAX_DEPTH} levels deep"
                ),
            });
        }
        // SAFETY: fields of a valid Query.
        unsafe {
            if !(*query).setOperations.is_null() {
                return self.union_outputs(query, flags);
            }
            // Window functions all partitioned leave the partition columns visible;
            // their occurrences keep the window as the reason they are not
            // linked otherwise.
            let partitioned = link != Link::Top && windows_partitioned(query);
            let opaque = (link != Link::Top)
                .then(|| opaque_reason(query, partitioned))
                .flatten();
            let flags = Flags {
                opaque_level: opaque
                    .clone()
                    // walk: n/a(the reason of an enclosing level carries down)
                    .or_else(|| partitioned.then(|| WINDOW_REASON.to_string()))
                    // walk: n/a(the reason of an enclosing level carries down)
                    .or_else(|| flags.opaque_level.clone()),
                ..flags.clone()
            };
            self.push_level(query, Vec::new(), link);
            let result = self
                .level_body(query, &flags, link, opaque.is_some(), wanted.as_ref())
                .and_then(|outputs| self.unread_ctes(&flags).map(|()| outputs));
            self.levels.pop();
            result
        }
    }

    /// SAFETY: `query` is the valid Query of the innermost level.
    pub(super) unsafe fn level_body(
        &mut self,
        query: *mut pg_sys::Query,
        flags: &Flags,
        link: Link,
        opaque: bool,
        wanted: Option<&HashSet<i16>>,
    ) -> TViewResult<Vec<Resolved>> {
        crate::utils::guard_depth();
        // Taken before the levels below are walked.
        let identity_level = std::mem::take(&mut self.identity_level);
        // SAFETY: fields of a valid Query; RTEs and expressions belong to it.
        unsafe {
            self.note_link_sublinks(query, flags);
            // A view, subquery or CTE in FROM is walked only for the columns this
            // level reads of it.
            let read = referenced_columns(query);
            let mut sides = Vec::new();
            nullable_sides(query, (*query).jointree.cast(), &mut sides);
            for (i, rte) in elements::<pg_sys::RangeTblEntry>((*query).rtable)
                .into_iter()
                .enumerate()
            {
                self.wanted = match read.get(&(i + 1)) {
                    Some(Some(columns)) => Some(columns.clone()),
                    Some(None) => None,
                    // walk: n/a(an entry this level reads no column of: nothing wanted of it)
                    None => Some(HashSet::new()),
                };
                let first_read = self.graph.tview_reads.len();
                let extended = self.enter_entry(i + 1, &sides);
                let info = self.rte(rte, flags);
                self.leave_entry(extended);
                self.wanted = None;
                let reads = first_read..self.graph.tview_reads.len();
                self.current().rtes.push(info?);
                self.current().reads.push(reads);
            }
            let jointree = (*query).jointree;
            if !jointree.is_null() {
                self.join_item(jointree.cast(), flags)?;
            }
            // Subquery expressions anywhere else in this level. Those of an output
            // column nothing above reads cannot change the TVIEW: their tables are
            // only recorded.
            let unread = Flags {
                unread: true,
                ..flags.clone()
            };
            let output = Flags {
                role: if identity_level {
                    Role::Outputs
                } else {
                    flags.role
                },
                ..flags.clone()
            };
            let skipped: Vec<bool> = elements::<pg_sys::TargetEntry>((*query).targetList)
                .iter()
                .map(|&tle| {
                    let read = wanted.is_none_or(|w| w.contains(&(*tle).resno));
                    !super::output_read(query, tle, read)
                })
                .collect();
            for (tle, skip) in elements::<pg_sys::TargetEntry>((*query).targetList)
                .into_iter()
                .zip(&skipped)
            {
                let tle_flags = if *skip { &unread } else { &output };
                self.sublinks((*tle).expr.cast(), tle_flags, Place::Value)?;
            }
            self.sublinks((*query).havingQual, flags, Place::Condition)?;
            // And in LIMIT and OFFSET, and in the expressions of entries of the
            // range table: VALUES lists, the arguments of functions in FROM,
            // table functions. Their rows feed this level's.
            self.sublinks((*query).limitCount, flags, Place::Value)?;
            self.sublinks((*query).limitOffset, flags, Place::Value)?;
            for rte in elements::<pg_sys::RangeTblEntry>((*query).rtable) {
                match (*rte).rtekind {
                    pg_sys::RTEKind::RTE_VALUES => {
                        self.sublinks((*rte).values_lists.cast(), flags, Place::Value)?;
                    }
                    pg_sys::RTEKind::RTE_FUNCTION => {
                        for function in elements::<pg_sys::RangeTblFunction>((*rte).functions) {
                            self.sublinks((*function).funcexpr, flags, Place::Value)?;
                        }
                    }
                    pg_sys::RTEKind::RTE_TABLEFUNC => {
                        self.sublinks((*rte).tablefunc.cast(), flags, Place::Value)?;
                    }
                    // walk: n/a(no expression of this level: relations, joins,
                    // subqueries and CTEs are walked as levels or resolved)
                    _ => {}
                }
            }
            self.note_functions(query.cast());
            self.note_time(query.cast())?;
            if identity_level {
                let tles = elements::<pg_sys::TargetEntry>((*query).targetList);
                self.graph.identity = Some(self.identity(query, &tles));
                self.graph.data = self.data_shape(query, &tles);
            }
            self.note_links(query, flags, identity_level);

            Ok(self.outputs(query, link, opaque, &skipped))
        }
    }

    /// What each output column of `query` stands for to the level above: itself
    /// when it passes through (a column of the GROUP BY, DISTINCT ON and every
    /// PARTITION BY key, or equal to one), an inbound-only link for the other
    /// columns of a first-row level, opaque otherwise. `skipped` marks the columns
    /// nothing above reads.
    ///
    /// SAFETY: `query` is the valid Query of the innermost level.
    unsafe fn outputs(
        &mut self,
        query: *mut pg_sys::Query,
        link: Link,
        opaque: bool,
        skipped: &[bool],
    ) -> Vec<Resolved> {
        // SAFETY: fields of a valid Query; its target entries belong to it.
        unsafe {
            let at = self.levels.len() - 1;
            for (entry, attno) in tested_columns(query) {
                if let Resolved::Col(c) = self.resolve_at(entry, attno, at) {
                    self.tested.insert((c.occ, c.attnum));
                }
            }
            let grouped = (*query).hasAggs || !(*query).groupClause.is_null();
            let tles = elements::<pg_sys::TargetEntry>((*query).targetList);
            // A grouping set leaves the columns it doesn't group by NULL.
            if !(*query).groupingSets.is_null() {
                for tle in &tles {
                    let occs = self.resolve_expr((**tle).expr.cast()).occs();
                    self.nullable.extend(occs);
                }
            }
            // The columns of a GROUP BY or DISTINCT ON key, and whether an output
            // column is one of them or equal to one on every row it can match:
            // `DISTINCT ON (l.fk_order) o.pk_order` with
            // `l.fk_order = o.pk_order`.
            let key_columns = |clause: *mut pg_sys::List| -> Vec<Column> {
                tles.iter()
                    .filter(|tle| in_clause((***tle).ressortgroupref, clause))
                    // walk: U a DISTINCT ON entry that is no column: no key column is read off it
                    .filter_map(|tle| match self.resolve_expr((**tle).expr.cast()) {
                        Resolved::Col(c) => Some(c),
                        // walk: U a DISTINCT ON entry that is no column: no key column is read
                        // off it
                        _ => None,
                    })
                    .collect()
            };
            let group_keys = key_columns((*query).groupClause);
            let distinct_keys = key_columns((*query).distinctClause);
            // A row's window values come from the rows of its partition: only a
            // column of every window's PARTITION BY passes through.
            let partitions: Vec<(*mut pg_sys::List, Vec<Column>)> =
                elements::<pg_sys::WindowClause>((*query).windowClause)
                    .iter()
                    .map(|w| ((**w).partitionClause, key_columns((**w).partitionClause)))
                    .collect();
            let keyed =
                |tle: *mut pg_sys::TargetEntry, clause: *mut pg_sys::List, keys: &[Column]| {
                    in_clause((*tle).ressortgroupref, clause)
                        || matches!(self.resolve_expr((*tle).expr.cast()),
                                Resolved::Col(c) if self.equal_to_key(&c, keys))
                };
            // The other columns of a first-row level link inbound only.
            let first_row = link != Link::Top
                && !opaque
                && !grouped
                && ((*query).hasDistinctOn || !partitions.is_empty());
            let pass_through: Vec<bool> = tles
                .iter()
                .zip(skipped.iter().copied())
                .map(|(&tle, skip)| {
                    !skip
                        && (link == Link::Top
                            || (!opaque
                                && (!grouped || keyed(tle, (*query).groupClause, &group_keys))
                                && (!(*query).hasDistinctOn
                                    || keyed(tle, (*query).distinctClause, &distinct_keys))
                                && partitions
                                    .iter()
                                    .all(|(clause, keys)| keyed(tle, *clause, keys))))
                })
                .collect();
            tles.iter()
                .zip(pass_through)
                .zip(skipped.iter().copied())
                .map(|((&tle, pass), skip)| {
                    if pass {
                        return self.output((*tle).expr.cast());
                    }
                    match self.resolve_expr((*tle).expr.cast()) {
                        Resolved::Col(c) | Resolved::Inbound(c) if first_row && !skip => {
                            Resolved::Inbound(c)
                        }
                        // walk: U an output not passed up as a column: opaque
                        _ => Resolved::Opaque,
                    }
                })
                .collect()
        }
    }

    // ── the shape of `data` ──────────────────────────────────────────────────

    pub(super) fn current(&mut self) -> &mut Level {
        self.levels.last_mut().expect("inside a query level")
    }

    pub(super) const fn next_union(&mut self) -> usize {
        self.unions += 1;
        self.unions
    }

    /// The key roots an output of the TVIEW's key stands for, in rows of `scope`:
    /// a column, or an expression of one occurrence's row (a sign, an offset),
    /// once per UNION branch it comes from. A branch whose key is anything
    /// else is a hole: its rows cannot be mapped.
    pub(super) fn add_roots(&mut self, key: &Resolved, scope: &Scope) {
        match key {
            Resolved::Col(c) => self.graph.roots.push(Root {
                key: c.clone(),
                expr: None,
                scope: self.graph.occurrences[c.occ].unions.clone(),
            }),
            Resolved::Expr(e) if !e.element && sql_occs(&e.sql).len() == 1 => {
                let Some(Piece::Column { occ, attnum }) = e
                    .sql
                    .0
                    .iter()
                    .find(|p| matches!(p, Piece::Column { .. }))
                    .cloned()
                else {
                    // walk: U the rows it stands for map to no key: a hole, refreshed by full
                    // recompute
                    self.graph.holes.push(scope.clone());
                    return;
                };
                let relid = Oid::from(self.graph.occurrences[occ].relid);
                // SAFETY: a catalog lookup by OID and attribute number.
                let name = cstr(unsafe { pg_sys::get_attname(relid, attnum, true) });
                self.graph.roots.push(Root {
                    key: Column { occ, attnum, name },
                    expr: Some(e.sql.clone()),
                    scope: self.graph.occurrences[occ].unions.clone(),
                });
            }
            Resolved::Alt(terms, holes) => {
                for term in terms {
                    // walk: n/a(a term reading no table keeps the scope of its rows)
                    let term_scope = term.occs().first().map_or_else(
                        || scope.clone(),
                        |&o| self.graph.occurrences[o].unions.clone(),
                    );
                    self.add_roots(term, &term_scope);
                }
                self.graph.holes.extend(holes.iter().cloned());
            }
            // walk: U the rows it stands for map to no key: a hole, refreshed by full recompute
            _ => self.graph.holes.push(scope.clone()),
        }
    }

    /// Enter a query level. Its CTE parent is the level a pending CTE lookup
    /// found the CTE in, else the enclosing level.
    pub(super) fn push_level(&mut self, query: *mut pg_sys::Query, rtes: Vec<RteInfo>, link: Link) {
        let cte_parent = self
            .cte_parent
            .take()
            // walk: n/a(the enclosing level when no CTE lookup is pending)
            .or_else(|| self.levels.len().checked_sub(1));
        self.levels.push(Level {
            query,
            rtes,
            link,
            cte_parent,
            reads: Vec::new(),
            nullable: Vec::new(),
        });
    }

    /// Walk the CTEs the innermost level defines and nothing used, so that the
    /// tables they read are known (they are not tracked: they cannot change the
    /// output).
    ///
    /// SAFETY: the innermost level's query is valid.
    pub(super) unsafe fn unread_ctes(&mut self, flags: &Flags) -> TViewResult<()> {
        let index = self.levels.len() - 1;
        let query = self.levels[index].query;
        // SAFETY: the CTE list of a valid Query.
        let ctes = unsafe { elements::<pg_sys::CommonTableExpr>((*query).cteList) };
        for cte in ctes {
            // SAFETY: a valid CommonTableExpr of that list.
            let (name, body) = unsafe { (cstr((*cte).ctename), (*cte).ctequery) };
            if self.read_ctes.contains(&(query as usize, name.clone())) {
                continue;
            }
            self.read_ctes.insert((query as usize, name));
            let unread = Flags {
                unread: true,
                ..flags.clone()
            };
            self.cte_parent = Some(index);
            // SAFETY: a copy of the CTE's query.
            unsafe {
                let copy = pg_sys::copyObjectImpl(body.cast()).cast::<pg_sys::Query>();
                self.level(copy, &unread, Link::From)?;
            }
        }
        Ok(())
    }

    // ── range table ─────────────────────────────────────────────────────────

    /// SAFETY: `rte` is a valid RTE of the innermost level.
    pub(super) unsafe fn rte(
        &mut self,
        rte: *mut pg_sys::RangeTblEntry,
        flags: &Flags,
    ) -> TViewResult<RteInfo> {
        // SAFETY: fields of a valid RTE.
        unsafe {
            match (*rte).rtekind {
                pg_sys::RTEKind::RTE_RELATION => {
                    // Which rows a sample returns depends on where they lie on
                    // disk, which every UPDATE changes.
                    if !(*rte).tablesample.is_null() {
                        return Err(TViewError::DefinitionRefused {
                            reason: format!(
                                "the definition reads {} with TABLESAMPLE: which rows it \
                                 returns changes with any write to the table",
                                cstr(pg_sys::get_rel_name((*rte).relid))
                            ),
                        });
                    }
                    if !flags.unread
                        && (*rte).inh
                        && pg_sys::get_rel_relkind((*rte).relid).cast_unsigned() == b'r'
                    {
                        self.graph.inherited_reads.insert((*rte).relid.to_u32());
                    }
                    self.relation((*rte).relid, flags)
                }
                pg_sys::RTEKind::RTE_SUBQUERY => Ok(RteInfo::Outputs(self.level(
                    (*rte).subquery,
                    flags,
                    Link::From,
                )?)),
                // The recursive term's reference to its own CTE: the CTE is being
                // walked.
                pg_sys::RTEKind::RTE_CTE if (*rte).self_reference => Ok(RteInfo::Other),
                pg_sys::RTEKind::RTE_CTE => {
                    let name = cstr((*rte).ctename);
                    let Some((cte, defined_at)) = self.cte(&name, (*rte).ctelevelsup as usize)
                    else {
                        // walk: U a CTE the walk cannot find: its outputs are opaque
                        return Ok(RteInfo::Other);
                    };
                    self.read_ctes
                        .insert((self.levels[defined_at].query as usize, name));
                    let copy =
                        pg_sys::copyObjectImpl((*cte).ctequery.cast()).cast::<pg_sys::Query>();
                    self.cte_parent = Some(defined_at);
                    if !(*cte).cterecursive {
                        return Ok(RteInfo::Outputs(self.level(copy, flags, Link::From)?));
                    }
                    // A row of a recursive CTE comes from rows of the step before:
                    // nothing links it to the rows of the tables it reads.
                    let recursive = Flags {
                        opaque_level: Some(format!(
                            "read in a recursive CTE ({})",
                            // walk: n/a(the name in a message)
                            flags.via_view.as_deref().unwrap_or("the definition")
                        )),
                        ..flags.clone()
                    };
                    let width = self.level(copy, &recursive, Link::From)?.len();
                    Ok(RteInfo::Outputs(vec![Resolved::Opaque; width]))
                }
                pg_sys::RTEKind::RTE_JOIN => Ok(RteInfo::Join((*rte).joinaliasvars)),
                pg_sys::RTEKind::RTE_FUNCTION => Ok(self.function_rte(rte)),
                // Grouped Vars point at the GROUP entry, whose
                // expressions are those of the level.
                pg_sys::RTEKind::RTE_GROUP => Ok(RteInfo::Join((*rte).groupexprs)),
                // walk: U VALUES, a table function, a tuplestore, an empty FROM: their outputs
                // are opaque; the sub-selects in their expressions are walked by level()
                _ => Ok(RteInfo::Other),
            }
        }
    }

    /// A relation in FROM: a base table occurrence, or a view to expand.
    pub(super) fn relation(&mut self, relid: Oid, flags: &Flags) -> TViewResult<RteInfo> {
        // SAFETY: catalog lookups by OID.
        let (relkind, relname, qualified) = unsafe {
            let relkind = pg_sys::get_rel_relkind(relid).cast_unsigned();
            let relname = cstr(pg_sys::get_rel_name(relid));
            let nsp = cstr(pg_sys::get_namespace_name(pg_sys::get_rel_namespace(relid)));
            let qualified = format!("{}.{}", quote_if_needed(&nsp), quote_if_needed(&relname));
            (relkind, relname, qualified)
        };
        match relkind {
            b'r' | b'p' | b'm' | b'f' | b'S' if flags.unread => {
                self.graph.unread_tables.insert(relid.to_u32());
                Ok(RteInfo::Other)
            }
            b'r' | b'p' if self.ctx.tview_tables.contains_key(&relid) => {
                let entity = self.ctx.tview_tables[&relid].clone();
                self.graph.occurrences.push(Occurrence {
                    relid: relid.to_u32(),
                    relname,
                    qualified,
                    unions: flags.unions.clone(),
                    via_view: flags.via_view.clone(),
                    via_tview: flags.via_tview.clone(),
                    in_sublink: flags.in_sublink,
                    opaque_level: flags.opaque_level.clone(),
                    unwatched: None,
                    tview_table: Some(entity.clone()),
                });
                let occ = self.graph.occurrences.len() - 1;
                self.table_read(&entity, relid, occ, flags);
                Ok(RteInfo::Base(occ))
            }
            b'r' | b'p' | b'm' | b'f' | b'S' => {
                self.graph.occurrences.push(Occurrence {
                    relid: relid.to_u32(),
                    relname,
                    qualified,
                    unions: flags.unions.clone(),
                    via_view: flags.via_view.clone(),
                    via_tview: flags.via_tview.clone(),
                    in_sublink: flags.in_sublink,
                    opaque_level: flags.opaque_level.clone(),
                    unwatched: crate::lineage::Unwatched::of_relkind(relkind),
                    tview_table: None,
                });
                Ok(RteInfo::Base(self.graph.occurrences.len() - 1))
            }
            b'v' => {
                // The owner's privilege, not a caller's: registration analyzes
                // the view in the owner's frame, as every refresh reads it.
                // SAFETY: an ACL check by OID for the current user.
                let readable = unsafe {
                    pg_sys::pg_class_aclcheck(
                        relid,
                        pg_sys::GetUserId(),
                        pg_sys::AclMode::from(pg_sys::ACL_SELECT),
                    ) == pg_sys::AclResult::ACLCHECK_OK
                };
                if !readable {
                    return Err(TViewError::PermissionDenied {
                        reason: format!("permission denied to read view {qualified}"),
                    });
                }
                let inner = match self.ctx.tview_views.get(&relid) {
                    Some(entity) => Flags {
                        // walk: n/a(the outermost TVIEW's view keeps its name)
                        via_tview: flags.via_tview.clone().or_else(|| Some(entity.clone())),
                        ..flags.clone()
                    },
                    // walk: n/a(a view that is no TVIEW's)
                    None => Flags {
                        via_view: flags.via_view.clone().or(Some(qualified)),
                        ..flags.clone()
                    },
                };
                // SAFETY: the view query is a fresh copy.
                let query = unsafe { view_query(relid)? };
                let read = self
                    .ctx
                    .tview_views
                    .get(&relid)
                    .map(|entity| (entity, self.open_read(entity, flags)));
                // SAFETY: a valid, copied Query.
                let outputs = unsafe { self.level(query, &inner, Link::From)? };
                if let Some((entity, read)) = read {
                    // SAFETY: the target list of a valid Query.
                    let key = unsafe {
                        output_position(query, &crate::lineage::plan::key_column(entity))
                    };
                    let keys = key
                        .and_then(|i| outputs.get(i))
                        .and_then(super::decides::columns_of)
                        // walk: U no output holding the embedded TVIEW's key: no
                        // lookup, the embedding rows are found otherwise
                        .unwrap_or_default();
                    self.close_read(read, keys);
                }
                Ok(RteInfo::Outputs(outputs))
            }
            // walk: R a relation of another kind (an index, a composite type),
            // which no query reads in FROM
            _ => Err(TViewError::DefinitionRefused {
                reason: format!(
                    "the definition reads {} (relkind '{}'), which pg_tviews cannot track",
                    qualified,
                    char::from(relkind)
                ),
            }),
        }
    }

    /// A function in FROM: `unnest(<array>)` alone, without ordinality, stands for
    /// the elements of the array; anything else is opaque.
    ///
    /// SAFETY: `rte` is a valid `RTE_FUNCTION` entry of the innermost level, whose
    /// earlier entries are known.
    pub(super) unsafe fn function_rte(&mut self, rte: *mut pg_sys::RangeTblEntry) -> RteInfo {
        // SAFETY: fields of a valid RTE and of its function list.
        unsafe {
            let functions = elements::<pg_sys::RangeTblFunction>((*rte).functions);
            let [function] = functions[..] else {
                // walk: U a function in FROM other than unnest of one array: opaque
                return RteInfo::Other;
            };
            if (*rte).funcordinality {
                return RteInfo::Other;
            }
            match unnest_array((*function).funcexpr) {
                Some(array) => RteInfo::Outputs(vec![self.computed(array, true)]),
                // walk: U a function in FROM other than unnest of one array: opaque
                None => RteInfo::Other,
            }
        }
    }

    /// The index of the level `levelsup` levels above the innermost one. Every
    /// `varlevelsup`, `ctelevelsup` and `agglevelsup` the walker resolves goes
    /// through here: see [`Walker::level_up`].
    pub(super) fn level_of(&self, levelsup: usize) -> Option<usize> {
        // walk: n/a(a Var, level or entry out of range: never built)
        self.level_up(self.levels.len().checked_sub(1)?, levelsup)
    }

    /// The index of the level `levelsup` levels above level `from`. Levels are
    /// counted along CTE parents: a CTE body is walked on top of the level that
    /// references it, but its outer references count from the level that
    /// defines it, as PostgreSQL numbers them.
    pub(super) fn level_up(&self, from: usize, levelsup: usize) -> Option<usize> {
        // walk: n/a(a Var, level or entry out of range: never built)
        climb(from, levelsup, |level| self.levels.get(level)?.cte_parent)
    }

    /// CTE `name`, defined `levelsup` levels above the innermost one, and the index
    /// of the level that defines it. Levels are counted along CTE parents: the
    /// references inside a CTE body count from where it is defined.
    pub(super) fn cte(
        &self,
        name: &str,
        levelsup: usize,
    ) -> Option<(*mut pg_sys::CommonTableExpr, usize)> {
        // walk: n/a(a Var, level or entry out of range: never built)
        self.cte_from(self.level_of(0)?, name, levelsup)
    }

    /// The same, counted from level `from`.
    pub(super) fn cte_from(
        &self,
        from: usize,
        name: &str,
        levelsup: usize,
    ) -> Option<(*mut pg_sys::CommonTableExpr, usize)> {
        // walk: n/a(a Var, level or entry out of range: never built)
        let level = self.level_up(from, levelsup)?;
        let query = self.levels[level].query;
        // SAFETY: the CTE list of a valid Query.
        unsafe {
            elements::<pg_sys::CommonTableExpr>((*query).cteList)
                .into_iter()
                .find(|cte| cstr((**cte).ctename) == *name)
                .map(|cte| (cte, level))
        }
    }

    // ── join tree ───────────────────────────────────────────────────────────

    /// Walk a FROM item, adding its conditions; return the occurrences under it.
    ///
    /// SAFETY: `node` is a valid jointree node of the innermost level.
    pub(super) unsafe fn join_item(
        &mut self,
        node: *mut pg_sys::Node,
        flags: &Flags,
    ) -> TViewResult<HashSet<usize>> {
        // SAFETY: each node is checked by tag before it is cast.
        unsafe {
            match tag(node) {
                // walk: n/a(a null node: nothing to visit)
                None => Ok(HashSet::new()),
                Some(pg_sys::NodeTag::T_RangeTblRef) => {
                    let rtindex = super::index((*node.cast::<pg_sys::RangeTblRef>()).rtindex);
                    Ok(self.occurrences_of(rtindex))
                }
                Some(pg_sys::NodeTag::T_FromExpr) => {
                    let from = node.cast::<pg_sys::FromExpr>();
                    let mut under = HashSet::new();
                    for item in elements::<pg_sys::Node>((*from).fromlist) {
                        under.extend(self.join_item(item, flags)?);
                    }
                    for qual in conjuncts((*from).quals) {
                        self.predicate(qual, Origin::Required);
                        self.decided_by_condition(qual, Origin::Required, flags);
                        self.guard(qual, None);
                    }
                    // A positive EXISTS / IN conjunct of WHERE must hold for every row.
                    for qual in conjuncts((*from).quals) {
                        let place = if is_required_sublink(qual) {
                            Place::Required
                        } else {
                            Place::Condition
                        };
                        self.sublinks(qual, flags, place)?;
                    }
                    Ok(under)
                }
                Some(pg_sys::NodeTag::T_JoinExpr) => {
                    let join = node.cast::<pg_sys::JoinExpr>();
                    let left = self.join_item((*join).larg, flags)?;
                    let right = self.join_item((*join).rarg, flags)?;
                    for qual in conjuncts((*join).quals) {
                        let origin = match (*join).jointype {
                            pg_sys::JoinType::JOIN_INNER => Origin::Required,
                            pg_sys::JoinType::JOIN_LEFT => Origin::Outer { nullable: &right },
                            pg_sys::JoinType::JOIN_RIGHT => Origin::Outer { nullable: &left },
                            // walk: U a FULL JOIN condition requires nothing of either side: it
                            // maps no key
                            _ => Origin::None,
                        };
                        self.predicate(qual, origin);
                        self.decided_by_condition(qual, origin, flags);
                        match (*join).jointype {
                            pg_sys::JoinType::JOIN_INNER => self.guard(qual, None),
                            pg_sys::JoinType::JOIN_LEFT => self.guard(qual, Some(&right)),
                            pg_sys::JoinType::JOIN_RIGHT => self.guard(qual, Some(&left)),
                            // walk: U a FULL JOIN condition guards neither side: refreshed more
                            _ => {}
                        }
                    }
                    self.sublinks((*join).quals, flags, Place::Condition)?;
                    self.note_outer_join(join, &left, &right);
                    // Above this join, its nullable side may be NULL-extended.
                    match (*join).jointype {
                        pg_sys::JoinType::JOIN_INNER => {}
                        pg_sys::JoinType::JOIN_LEFT => self.nullable.extend(&right),
                        pg_sys::JoinType::JOIN_RIGHT => self.nullable.extend(&left),
                        // walk: n/a(a FULL JOIN NULL-extends both sides; semi and anti joins
                        // are the planner's)
                        _ => self.nullable.extend(left.iter().chain(&right)),
                    }
                    Ok(left.union(&right).copied().collect())
                }
                // walk: R a join tree node PostgreSQL does not build
                _ => Err(TViewError::DefinitionRefused {
                    reason: "the definition's FROM clause holds a node pg_tviews does not know"
                        .to_string(),
                }),
            }
        }
    }

    /// The occurrences a range table entry of the innermost level stands for.
    pub(super) fn occurrences_of(&self, rtindex: usize) -> HashSet<usize> {
        entry_occurrences(self.levels.last().expect("inside a query level"), rtindex)
    }

    // ── subquery expressions ────────────────────────────────────────────────
}

/// The occurrences entry `rtindex` of `level`'s range table stands for.
pub(super) fn entry_occurrences(level: &Level, rtindex: usize) -> HashSet<usize> {
    match level.rtes.get(rtindex.wrapping_sub(1)) {
        Some(RteInfo::Base(occ)) => HashSet::from([*occ]),
        Some(RteInfo::Outputs(outputs)) => outputs.iter().flat_map(Resolved::occs).collect(),
        // walk: n/a(an entry over no table, VALUES, a function, a CTE's self reference,
        // stands for no occurrence)
        _ => HashSet::new(),
    }
}

/// The level `levelsup` steps above `from`, where `parent` gives each level's
/// step up (its CTE parent).
pub(super) fn climb(
    from: usize,
    levelsup: usize,
    parent: impl Fn(usize) -> Option<usize>,
) -> Option<usize> {
    let mut level = from;
    for _ in 0..levelsup {
        // walk: n/a(a Var, level or entry out of range: never built)
        level = parent(level)?;
    }
    Some(level)
}

#[cfg(test)]
mod tests {
    use super::climb;

    /// `parents[i]` is level `i`'s step up.
    fn up(parents: &[Option<usize>], from: usize, levelsup: usize) -> Option<usize> {
        climb(from, levelsup, |level| {
            parents.get(level).copied().flatten()
        })
    }

    #[test]
    fn a_plain_stack_steps_to_the_enclosing_level() {
        let parents = [None, Some(0), Some(1)];
        assert_eq!(up(&parents, 2, 0), Some(2));
        assert_eq!(up(&parents, 2, 1), Some(1));
        assert_eq!(up(&parents, 2, 2), Some(0));
        assert_eq!(up(&parents, 2, 3), None);
    }

    #[test]
    fn a_cte_body_counts_from_its_defining_level() {
        // 0: top; 1: subquery defining c; 2: sublink of 1 referencing c; 3: c's body,
        // walked on top of 2 but defined by 1.
        let parents = [None, Some(0), Some(1), Some(1)];
        assert_eq!(up(&parents, 3, 1), Some(1));
        assert_eq!(up(&parents, 3, 2), Some(0));
    }

    #[test]
    fn a_cte_referenced_two_levels_down() {
        // 0 defines c; 1 and 2 nest below it; 3 is c's body, referenced from 2.
        let parents = [None, Some(0), Some(1), Some(0)];
        assert_eq!(up(&parents, 3, 1), Some(0));
        assert_eq!(up(&parents, 3, 2), None);
    }

    #[test]
    fn nested_ctes_chain_through_their_definers() {
        // 0 defines a; 1 is a's body, which defines b; 2 references b from a
        // sublink of 1; 3 is b's body.
        let parents = [None, Some(0), Some(1), Some(1)];
        assert_eq!(up(&parents, 3, 1), Some(1));
        assert_eq!(up(&parents, 3, 2), Some(0));
        // A sublink inside b's body steps to the body first.
        let parents = [None, Some(0), Some(1), Some(1), Some(3)];
        assert_eq!(up(&parents, 4, 1), Some(3));
        assert_eq!(up(&parents, 4, 3), Some(0));
    }

    #[test]
    fn a_cte_referenced_from_a_subquery_in_from() {
        // 0 defines c; 1 is a subquery in FROM of 0 referencing c; 2 is c's body.
        let parents = [None, Some(0), Some(0)];
        assert_eq!(up(&parents, 2, 1), Some(0));
        assert_eq!(up(&parents, 1, 1), Some(0));
    }
}
