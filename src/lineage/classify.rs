//! How each table a backing view reads maps to the TVIEW's keys, classified over
//! the [`QueryGraph`] the walk read: the kind of each occurrence, the paths of
//! predicates to the key, and the SQL of mapping queries and read sets.

use super::{
    Column, Conjunct, CopiedPaths, DELTA, IndexHint, Kind, Maps, Piece, QueryGraph, ReadSet, Root,
    Sql, TableKind, TableLineage, TviewRead, compatible, escape_template,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The columns a hop from a changed table to a column of the root joins on.
struct HopColumns<'a> {
    /// The changed table's column.
    own: &'a Column,
    /// The root's column, which the TVIEW projects for a fan-out.
    root: &'a Column,
    /// Through a table in between: its column joined to `own`, and its column
    /// joined to `root`.
    between: Option<(&'a Column, &'a Column)>,
}

impl QueryGraph {
    /// Every TVIEW the view reads, with the output columns that name the rows a
    /// change of it reaches, one per read of it (theorem T14): a change to its
    /// row `k` changes only rows where one of them holds `k`, before the change
    /// or after it. Empty when one of its reads has no such column: its changes
    /// are then mapped from the definition, for every read.
    ///
    /// A read inside the view of another TVIEW does not count when that one has
    /// its columns: the change reaches the rows through it.
    #[must_use]
    pub fn embed_lookups(&self) -> BTreeMap<String, Vec<String>> {
        let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
        loop {
            let next = self.lookups_given(&found);
            if next == found {
                return found;
            }
            found = next;
        }
    }

    /// [`Self::embed_lookups`], knowing those of some TVIEWs.
    fn lookups_given(
        &self,
        known: &BTreeMap<String, Vec<String>>,
    ) -> BTreeMap<String, Vec<String>> {
        let covered = |read: &TviewRead| {
            std::iter::successors(read.within, |&i| self.tview_reads[i].within).any(|i| {
                known
                    .get(&self.tview_reads[i].entity)
                    .is_some_and(|lookups| !lookups.is_empty())
            })
        };
        let mut lookups: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
        for read in &self.tview_reads {
            let of = lookups
                .entry(read.entity.clone())
                .or_insert_with(|| Some(Vec::new()));
            if covered(read) {
                continue;
            }
            match (self.read_lookup(read), of.as_mut()) {
                (Some((name, _)), Some(names)) => {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
                // Mutant S43: a read without its column leaves the others theirs.
                _ if crate::mutant::on("S43") => {}
                _ => *of = None,
            }
        }
        lookups
            .into_iter()
            .map(|(entity, names)| (entity, names.unwrap_or_default()))
            .collect()
    }

    /// The first output column equal to the key of `read` on every row it
    /// contributes to, when nothing else of it decides which rows exist.
    fn read_lookup(&self, read: &TviewRead) -> Option<(&String, &Column)> {
        // Mutant S42: what else the read decides goes unseen.
        if (read.decides && !crate::mutant::on("S42")) || !read.joined || read.keys.is_empty() {
            return None;
        }
        let equal: Vec<Vec<Column>> = read.keys.iter().map(|k| self.held_equal(k)).collect();
        self.outputs.iter().find_map(|(name, column)| {
            let column = column.as_ref()?;
            equal
                .iter()
                .all(|columns| columns.contains(column))
                .then_some((name, column))
        })
    }

    /// `column`, and the columns equal to it on every row its occurrence
    /// contributes to: by equalities that must hold there, not by one that holds
    /// only when an outer join finds a match.
    fn held_equal(&self, column: &Column) -> Vec<Column> {
        let mut equal = vec![column.clone()];
        let mut next = 0;
        while let Some(at) = equal.get(next).cloned() {
            next += 1;
            for c in &self.conjuncts {
                let Some((x, y)) = &c.equality else { continue };
                for (from, to) in [(x, y), (y, x)] {
                    let holds = if c.a == from.occ { c.a_to_b } else { c.b_to_a };
                    // A column of a UNION branch stands for the branch's rows only.
                    let everywhere = self.occurrences[to.occ]
                        .unions
                        .iter()
                        .all(|leaf| self.occurrences[from.occ].unions.contains(leaf));
                    // Mutant S44: an outer join's equality counts where it finds nothing.
                    let holds = holds == Maps::Yes
                        || (holds == Maps::IfMatched && crate::mutant::on("S44"));
                    if *from == at && holds && everywhere && !equal.contains(to) {
                        equal.push(to.clone());
                    }
                }
            }
        }
        equal
    }

    /// The TVIEWs whose changed document can be written into the rows holding
    /// their key (theorem T15): read once, and a row holding the key always shows
    /// the document.
    #[must_use]
    pub fn patchable_embeds(&self) -> BTreeSet<String> {
        self.tview_reads
            .iter()
            .filter(|read| {
                self.tview_reads
                    .iter()
                    .filter(|r| r.entity == read.entity)
                    .count()
                    == 1
            })
            .filter(|read| {
                self.read_lookup(read)
                    .is_some_and(|(_, held)| self.shown(&read.occs, &read.keys, held))
            })
            .map(|read| read.entity.clone())
            .collect()
    }

    /// Whether a row of the TVIEW holding a value in `held` always shows the row
    /// of `occs` whose `keys` hold it: no outer join leaves it out, but by a
    /// condition that is that equality alone. A row of the TVIEW exists only when
    /// its inner joins and filters are met.
    fn shown(&self, occs: &std::ops::Range<usize>, keys: &[Column], held: &Column) -> bool {
        self.outer_joins
            .iter()
            // walk: n/a(a join inside the TVIEW's own view shapes its row, not this one)
            .filter(|j| j.within.is_none_or(|i| self.tview_reads[i].occs != *occs))
            .filter(|j| j.nullable.iter().any(|o| occs.contains(o)))
            // A row whose key it leaves out is no row.
            .filter(|j| {
                self.roots.is_empty() || !self.roots.iter().all(|r| j.nullable.contains(&r.key.occ))
            })
            .all(|j| {
                j.nullable.contains(&held.occ)
                    || j.on
                        .as_ref()
                        .is_some_and(|(on, other)| on == keys && other == held)
            })
    }

    /// The first output column that is `column` itself, or equal to it on every
    /// row of either: a row of the TVIEW holds a value there exactly when `column`
    /// does.
    fn output_holding(&self, column: &Column) -> Option<(&String, &Column)> {
        let equal = self.held_equal(column);
        self.outputs.iter().find_map(|(name, output)| {
            let output = output.as_ref()?;
            (equal.contains(output) && self.held_equal(output).contains(column))
                .then_some((name, output))
        })
    }

    /// The roots whose rows a read of `occ` can reach: those of the UNION leaves
    /// it can meet.
    fn roots_of(&self, occ: usize) -> Vec<&Root> {
        let scope = &self.occurrences[occ].unions;
        self.roots
            .iter()
            .filter(|r| compatible(scope, &r.scope))
            .collect()
    }

    /// Whether a read of `occ` reaches rows of a UNION leaf whose key no table
    /// carries.
    fn reaches_hole(&self, occ: usize) -> bool {
        let scope = &self.occurrences[occ].unions;
        self.holes.iter().any(|h| compatible(scope, h))
    }

    /// The root a chain from `occ` ends at.
    fn root_at(&self, occ: usize, path: &[usize]) -> Option<&Root> {
        let mut at = occ;
        for &i in path {
            let c = &self.conjuncts[i];
            at = if c.a == at { c.b } else { c.a };
        }
        self.roots_of(occ).into_iter().find(|r| r.key.occ == at)
    }

    /// Classify one occurrence. `propagates(entity, relid)` tells whether entity
    /// propagation from that TVIEW covers a write to `relid` read through its view:
    /// this TVIEW embeds it, and it maps the table itself.
    #[must_use]
    pub fn classify(&self, occ: usize, propagates: &dyn Fn(&str, u32) -> bool) -> Kind {
        let kind = self.classify_read(occ, propagates);
        match &self.occurrences[occ].tview_table {
            Some(inner) => self.tview_kind(occ, inner, kind, propagates),
            None => kind,
        }
    }

    /// The kind of a read of another TVIEW's table: `propagated` when it
    /// is joined on that TVIEW's `pk_<entity>` by a TVIEW embedding it (refreshing
    /// the inner TVIEW looks the embedding rows up); otherwise its refreshes are
    /// mapped like writes to a base table, never by a row trigger.
    fn tview_kind(
        &self,
        occ: usize,
        inner: &str,
        kind: Kind,
        propagates: &dyn Fn(&str, u32) -> bool,
    ) -> Kind {
        let path = match &kind {
            Kind::Local(_) => self.occurrence_paths(occ, &kind).pop().unwrap_or_default(),
            Kind::Mapped(path) => path.clone(),
            _ => return kind,
        };
        let key = super::plan::key_column(inner);
        let by_key = path
            .first()
            .and_then(|&i| self.conjuncts[i].equality.as_ref())
            .is_some_and(|(x, y)| [x, y].iter().any(|c| c.occ == occ && c.name == key));
        if by_key && propagates(inner, self.occurrences[occ].relid) {
            Kind::Propagated(inner.to_string())
        } else {
            Kind::Mapped(path)
        }
    }

    fn classify_read(&self, occ: usize, propagates: &dyn Fn(&str, u32) -> bool) -> Kind {
        let o = &self.occurrences[occ];
        if let Some(unwatched) = o.unwatched {
            let via = o
                .via_view
                .as_ref()
                .map_or_default(|view| format!(", read through view {view}"));
            return Kind::AllKeys(format!("{}{via}", unwatched.reason()));
        }
        let roots = self.roots_of(occ);
        if roots.is_empty() || self.reaches_hole(occ) {
            // A top level whose rows a write changes beyond its own (a window
            // function, LIMIT…) has no root; say why.
            return Kind::AllKeys(o.opaque_level.clone().unwrap_or_else(|| {
                if self.roots.is_empty() {
                    "the TVIEW key is not a column of a base table".to_string()
                } else {
                    "the TVIEW key is not a column of a base table in every UNION branch"
                        .to_string()
                }
            }));
        }
        if let [root] = roots[..]
            && root.key.occ == occ
        {
            // A virtual or computed key is computed by the mapping query over the
            // changed rows.
            return if self.is_virtual(&root.key) || root.expr.is_some() {
                Kind::Mapped(Vec::new())
            } else {
                Kind::Local(root.key.name.clone())
            };
        }
        if let Some(entity) = &o.via_tview
            && propagates(entity, o.relid)
        {
            return Kind::Propagated(entity.clone());
        }
        if let [root] = roots[..] {
            return match self.path(occ, root.key.occ) {
                Some(path) => match self.local_column(&path, root) {
                    Some(col) => Kind::Local(col),
                    None => Kind::Mapped(path),
                },
                None => Kind::AllKeys(self.unlinked_reason(occ)),
            };
        }
        // Rows of every branch it can meet: a chain to each branch's root.
        let paths: Option<Vec<Vec<usize>>> = roots
            .iter()
            .map(|root| {
                if root.key.occ == occ {
                    Some(Vec::new())
                } else {
                    self.path(occ, root.key.occ)
                }
            })
            .collect();
        paths.map_or_else(|| Kind::AllKeys(self.unlinked_reason(occ)), Kind::Branches)
    }

    /// The shortest chain of usable predicates from `from` to `to`.
    fn path(&self, from: usize, to: usize) -> Option<Vec<usize>> {
        // A state is an occurrence, and whether it was reached through an
        // `IfMatched` step. From there the path ends at the key (a row with no
        // match has a NULL key) or goes on by an equality, which fails on the
        // NULLs of a row with no match; any other predicate might hold for them.
        type State = (usize, bool);
        let mut previous: BTreeMap<State, (State, usize)> = BTreeMap::new();
        let start: State = (from, false);
        let mut queue = VecDeque::from([start]);
        while let Some(state) = queue.pop_front() {
            let (at, pending) = state;
            if at == to {
                let mut path = Vec::new();
                let mut cur = state;
                while cur != start {
                    let (prev, conjunct) = previous[&cur];
                    path.push(conjunct);
                    cur = prev;
                }
                path.reverse();
                return Some(path);
            }
            // Equalities first: `l.fk = o.pk` makes `l` local even when `l.pos > o.min`
            // links the same two occurrences.
            let mut order: Vec<usize> = (0..self.conjuncts.len()).collect();
            order.sort_by_key(|&i| self.conjuncts[i].equality.is_none());
            for i in order {
                let c = &self.conjuncts[i];
                if pending && c.equality.is_none() {
                    continue;
                }
                let next = if c.a == at && c.a_to_b != Maps::No {
                    (c.b, c.a_to_b == Maps::IfMatched)
                } else if c.b == at && c.b_to_a != Maps::No {
                    (c.a, c.b_to_a == Maps::IfMatched)
                } else {
                    continue;
                };
                if next.0 != from && !previous.contains_key(&next) {
                    previous.insert(next, (state, i));
                    queue.push_back(next);
                }
            }
        }
        None
    }

    /// The column of the occurrence equal to the key, when the chain is that single
    /// equality: the key is then read off the changed row (unless it is virtual).
    fn local_column(&self, path: &[usize], root: &Root) -> Option<String> {
        let [only] = path else { return None };
        if root.expr.is_some() {
            return None;
        }
        let (x, y) = self.conjuncts[*only].equality.as_ref()?;
        let own = if *y == root.key {
            x
        } else if *x == root.key {
            y
        } else {
            return None;
        };
        (!self.is_virtual(own)).then(|| own.name.clone())
    }

    fn is_virtual(&self, column: &Column) -> bool {
        self.virtual_columns.contains(&(column.occ, column.attnum))
    }

    fn unlinked_reason(&self, occ: usize) -> String {
        let o = &self.occurrences[occ];
        let mut how = Vec::new();
        if let Some(why) = &o.opaque_level {
            how.push(why.clone());
        }
        if o.in_sublink {
            how.push("read in a subquery".to_string());
        }
        if let Some(view) = &o.via_view {
            how.push(format!("read through view {view}"));
        }
        let how = if how.is_empty() {
            String::new()
        } else {
            format!("{}, ", how.join(", "))
        };
        if self.null_compared.contains(&occ) {
            return format!(
                "{how}compared by an IN shown as a value or negated, where a side may be NULL: a \
                 write may then change every row. Make both sides NOT NULL columns, leave their \
                 NULLs out with WHERE … IS NOT NULL, or write EXISTS"
            );
        }
        format!("{how}with no condition linking it to the TVIEW key")
    }

    /// The mapping query of a table: the keys its changed rows ([`DELTA`]) can
    /// affect, one `SELECT DISTINCT` per occurrence, combined with `UNION`.
    #[must_use]
    pub fn mapping_sql(&self, paths: &[(usize, Vec<usize>)]) -> String {
        let mut queries: Vec<String> = paths
            .iter()
            .filter_map(|(occ, path)| self.path_sql(*occ, path))
            .collect();
        queries.dedup();
        queries.join(" UNION ")
    }

    /// The read sets of a table mapped by `paths`: one per column of the table
    /// its first step joins on, the queries of its paths combined with `UNION`.
    #[must_use]
    pub fn read_sets(&self, paths: &[(usize, Vec<usize>)]) -> Vec<ReadSet> {
        let mut sets: Vec<(i16, Vec<String>)> = Vec::new();
        for (occ, path) in paths {
            let Some((attnum, sql)) = self.read_set_sql(*occ, path) else {
                continue;
            };
            match sets.iter_mut().find(|(a, _)| *a == attnum) {
                Some((_, queries)) => queries.extend(sql.filter(|q| !queries.contains(q))),
                None => sets.push((attnum, sql.into_iter().collect())),
            }
        }
        sets.into_iter()
            .map(|(attnum, queries)| ReadSet {
                attnum,
                sql: (!queries.is_empty()).then(|| queries.join(" UNION ")),
            })
            .collect()
    }

    /// The read set of one path from `occ` to its root: the column of `occ` its
    /// first step compares by equality, and
    /// `SELECT DISTINCT <other side> FROM <root> … <step's other occurrence>
    /// WHERE <root key> = ANY ($1) AND <the other steps>`; `(0, None)` when the
    /// first step is no equality; `None` for the root occurrence itself.
    fn read_set_sql(&self, occ: usize, path: &[usize]) -> Option<(i16, Option<String>)> {
        let root = self.root_at(occ, path)?;
        let (&first, rest) = path.split_first()?;
        // The occurrences in path order, starting at the changed table.
        let mut chain = vec![occ];
        for &i in path {
            let c = &self.conjuncts[i];
            let at = *chain.last()?;
            chain.push(if c.a == at { c.b } else { c.a });
        }
        let next = chain[1];
        let value = match &self.conjuncts[first].equality {
            Some((x, y)) if x.occ == occ && y.occ == next => Some((x.attnum, y)),
            Some((x, y)) if y.occ == occ && x.occ == next => Some((y.attnum, x)),
            _ => None,
        };
        let Some((attnum, value)) = value.filter(|_| chain.last() == Some(&root.key.occ)) else {
            return Some((0, None));
        };
        let alias = |o: usize| format!("o{}", chain.iter().position(|c| *c == o).unwrap_or(o));
        let render = |sql: &Sql| {
            sql.0
                .iter()
                .map(|p| match p {
                    Piece::Text(t) => escape_template(t),
                    Piece::Column { occ, attnum } => format!(
                        "{}.{{c:{}:{attnum}}}",
                        alias(*occ),
                        self.occurrences[*occ].relid
                    ),
                })
                .collect::<String>()
        };
        let from = chain[1..]
            .iter()
            .rev()
            .map(|&o| format!("{{r:{}}} {}", self.occurrences[o].relid, alias(o)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut conditions = vec![format!(
            "{} OPERATOR(pg_catalog.=) ANY ($1)",
            render(&root.sql())
        )];
        conditions.extend(rest.iter().map(|&i| render(&self.conjuncts[i].sql)));
        Some((
            attnum,
            Some(format!(
                "SELECT DISTINCT {} FROM {from} WHERE {}",
                render(&value.sql()),
                conditions.join(" AND ")
            )),
        ))
    }

    /// `(column of occ, column of the root)` when `path` is one equality from `occ`
    /// onto a column of the root other than the key, or two through a table in
    /// between ([`Self::hop_via`]).
    fn root_hop(&self, occ: usize, path: &[usize]) -> Option<(String, String)> {
        let hop = self.hop_columns(occ, path)?;
        Some((hop.own.name.clone(), hop.root.name.clone()))
    }

    /// The columns of a hop from `occ` to a column of the root other than the
    /// key: the column of `occ`, the root's, and for two equalities the two
    /// columns of the occurrence in between (joined to `occ`, joined to the root).
    /// `None` for any other path.
    fn hop_columns(&self, occ: usize, path: &[usize]) -> Option<HopColumns<'_>> {
        let root = self.root_at(occ, path)?;
        if root.expr.is_some() {
            return None;
        }
        let sides = |i: usize, from: usize| {
            let (x, y) = self.conjuncts[i].equality.as_ref()?;
            if x.occ == from {
                Some((x, y))
            } else if y.occ == from {
                Some((y, x))
            } else {
                None
            }
        };
        let (own, other, via) = match path {
            [only] => {
                let (own, other) = sides(*only, occ)?;
                (own, other, None)
            }
            [first, last] => {
                let (own, joined) = sides(*first, occ)?;
                let between = &self.occurrences[joined.occ];
                if joined.occ == occ || joined.occ == root.key.occ || between.in_sublink {
                    return None;
                }
                let (to_root, other) = sides(*last, joined.occ)?;
                (own, other, Some((joined, to_root)))
            }
            _ => return None,
        };
        (other.occ == root.key.occ && *other != root.key).then_some(HopColumns {
            own,
            root: other,
            between: via,
        })
    }

    /// For a hop through a table in between, the query from values of this
    /// table's hop column (`$1`, `int8[]`) to the root column's values they reach:
    /// `(value, root value)` pairs as text, read from that table (a root value
    /// that is no integer leaves the rows to the recompute). The root column is
    /// the template's second placeholder: the lookup locks the rows it reaches
    /// by its value.
    fn hop_via(&self, occ: usize, path: &[usize]) -> Option<String> {
        let (joined, to_root) = self.hop_columns(occ, path)?.between?;
        let relid = self.occurrences[joined.occ].relid;
        Some(format!(
            "SELECT o.{{c:{relid}:{}}}::pg_catalog.text, o.{{c:{relid}:{}}}::pg_catalog.text \
             FROM {{r:{relid}}} o WHERE o.{{c:{relid}:{}}} = ANY ($1::pg_catalog.int8[])",
            joined.attnum, to_root.attnum, joined.attnum
        ))
    }

    /// The fan-out of a write to `occ`, one equality from a root column (or two,
    /// through a table in between): the
    /// output column equal to that root column, and the paths in `data` that
    /// copy columns of `occ` read nowhere else. A path is a chain of
    /// `jsonb_build_object` keys (`FraiseQL` nests a joined entity as an object):
    /// the data walk follows nothing else to a field.
    ///
    /// None when another column of `occ` decides whether its row joins (a
    /// condition besides the hop's equality, `AND o.deleted_at IS NULL`): the
    /// patch would write into rows the view leaves without it (#289). None either
    /// when an outer join on the way leaves the row out by anything but the hop's
    /// equality (theorem T15).
    fn fanout(&self, occ: usize, path: &[usize]) -> Option<(String, CopiedPaths)> {
        let hop = self.hop_columns(occ, path)?;
        let other = hop.root;
        if self.links_unknown
            || self
                .links
                .iter()
                .any(|&(o, attnum)| o == occ && attnum != hop.own.attnum)
        {
            return None;
        }
        let (lookup, held) = self.output_holding(other)?;
        let shown = |own: &Column, other: &Column| {
            self.shown(&(own.occ..own.occ + 1), std::slice::from_ref(own), other)
        };
        let reached = match hop.between {
            None => shown(hop.own, held),
            Some((joined, to_root)) => shown(to_root, held) && shown(hop.own, joined),
        };
        // Mutant S45: a row left out by another condition is patched all the same.
        if !reached && !crate::mutant::on("S45") {
            return None;
        }
        // A part of `data` the walk does not follow may read what changed.
        let data = self.data.as_ref().filter(|d| !d.opaque)?;
        let fields: CopiedPaths = data
            .fields
            .iter()
            .filter(|f| f.column.occ == occ && f.only_in_data && !f.path.is_empty())
            .map(|f| (f.column.name.clone(), f.path.clone()))
            .collect();
        (!fields.is_empty()).then(|| (lookup.clone(), fields))
    }

    /// For each table a mapping query joins (not the changed one), the columns its
    /// conditions look up: what an index should cover.
    #[must_use]
    pub fn lookups(&self, paths: &[(usize, Vec<usize>)]) -> Vec<(String, Vec<String>)> {
        let mut lookups: Vec<(String, Vec<String>)> = Vec::new();
        for (occ, path) in paths {
            for &i in self.kept_conditions(*occ, path) {
                let Some((x, y)) = &self.conjuncts[i].equality else {
                    continue;
                };
                for column in [x, y] {
                    if column.occ == *occ {
                        continue;
                    }
                    let table = &self.occurrences[column.occ].qualified;
                    match lookups.iter_mut().find(|(t, _)| t == table) {
                        Some((_, cols)) if !cols.contains(&column.name) => {
                            cols.push(column.name.clone());
                        }
                        Some(_) => {}
                        None => lookups.push((table.clone(), vec![column.name.clone()])),
                    }
                }
            }
        }
        lookups
    }

    /// The expressions of other occurrences the mapping queries look rows up by.
    #[must_use]
    pub fn index_hints(&self, paths: &[(usize, Vec<usize>)]) -> Vec<IndexHint> {
        let mut hints: Vec<IndexHint> = Vec::new();
        for (occ, path) in paths {
            for &i in self.kept_conditions(*occ, path) {
                for lookup in &self.conjuncts[i].lookups {
                    if lookup.occ == *occ {
                        continue;
                    }
                    let o = &self.occurrences[lookup.occ];
                    let expr = lookup
                        .expr
                        .0
                        .iter()
                        .map(|p| match p {
                            Piece::Text(t) => escape_template(t),
                            Piece::Column { occ, attnum } => {
                                format!("{{c:{}:{attnum}}}", self.occurrences[*occ].relid)
                            }
                        })
                        .collect::<String>();
                    let hint = IndexHint {
                        table: o.qualified.clone(),
                        relname: o.relname.clone(),
                        expr,
                        gin: lookup.gin,
                    };
                    if !hints.contains(&hint) {
                        hints.push(hint);
                    }
                }
            }
        }
        hints
    }

    /// The conditions of `path` its mapping query keeps: all but a last one that
    /// only copies the key (the root is then left out).
    fn kept_conditions<'p>(&self, occ: usize, path: &'p [usize]) -> &'p [usize] {
        match (self.root_at(occ, path), path.split_last()) {
            (Some(root), Some((&last, rest))) if self.copied_key(root, last).is_some() => rest,
            _ => path,
        }
    }

    /// The key written over the other column of `conjunct` when it is an equality
    /// with the root's key column that can stand for the root.
    fn copied_key(&self, root: &Root, conjunct: usize) -> Option<Sql> {
        let (x, y) = self.conjuncts[conjunct].equality.as_ref()?;
        let other = if *y == root.key {
            x
        } else if *x == root.key {
            y
        } else {
            return None;
        };
        root.sql_over(other)
    }

    /// `SELECT DISTINCT <key> FROM <delta>, <tables on the path> WHERE <conditions>`.
    /// The root is left out when the last condition copies its key verbatim.
    fn path_sql(&self, occ: usize, path: &[usize]) -> Option<String> {
        let root = self.root_at(occ, path)?;
        // The occurrences in path order, starting at the changed table.
        let mut chain = vec![occ];
        for &i in path {
            let c = &self.conjuncts[i];
            let at = *chain.last()?;
            chain.push(if c.a == at { c.b } else { c.a });
        }
        let mut conditions: Vec<&Conjunct> = path.iter().map(|&i| &self.conjuncts[i]).collect();
        let mut key = root.sql();
        if chain.len() > 1
            && let Some(&last) = path.last()
            && let Some(copied) = self.copied_key(root, last)
        {
            key = copied;
            conditions.pop();
            chain.pop();
        }
        let alias = |o: usize| {
            if o == occ {
                "d".to_string()
            } else {
                format!("o{}", chain.iter().position(|c| *c == o).unwrap_or(o))
            }
        };
        let column = |o: usize, attnum: i16| {
            format!("{}.{{c:{}:{attnum}}}", alias(o), self.occurrences[o].relid)
        };
        let render = |sql: &Sql| {
            sql.0
                .iter()
                .map(|p| match p {
                    Piece::Text(t) => escape_template(t),
                    Piece::Column { occ, attnum } => column(*occ, *attnum),
                })
                .collect::<String>()
        };
        let from = chain
            .iter()
            .map(|&o| {
                if o == occ {
                    format!("{DELTA} d")
                } else {
                    format!("{{r:{}}} {}", self.occurrences[o].relid, alias(o))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!("SELECT DISTINCT {} FROM {from}", render(&key));
        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(
                &conditions
                    .iter()
                    .map(|c| render(&c.sql))
                    .collect::<Vec<_>>()
                    .join(" AND "),
            );
        }
        Some(sql)
    }

    /// The predicate chain from a `Local` or `Mapped` occurrence to its root's key
    /// (empty for the root itself).
    fn occurrence_paths(&self, occ: usize, kind: &Kind) -> Vec<Vec<usize>> {
        match kind {
            Kind::Mapped(p) => vec![p.clone()],
            Kind::Branches(ps) => ps.clone(),
            // A local occurrence other than the root reads the key through its one
            // equality.
            _ => vec![
                self.roots_of(occ)
                    .first()
                    .filter(|r| r.key.occ != occ)
                    .and_then(|r| self.path(occ, r.key.occ))
                    .unwrap_or_default(),
            ],
        }
    }

    /// The query over [`DELTA`] returning a row when a changed row meets the
    /// guards of one of the `all_keys` occurrences of a table (each `AND`ed); `None`
    /// when one of them has no guard, or no trigger watches it.
    fn guard_sql(&self, kinds: &[(usize, Kind)]) -> Option<String> {
        let mut reads = Vec::new();
        for (occ, kind) in kinds {
            if !matches!(kind, Kind::AllKeys(_)) {
                continue;
            }
            let o = &self.occurrences[*occ];
            let atoms = self.guards.get(occ).filter(|a| !a.is_empty())?;
            if o.unwatched.is_some() {
                return None;
            }
            let render = |sql: &Sql| {
                sql.0
                    .iter()
                    .map(|p| match p {
                        Piece::Text(t) => escape_template(t),
                        Piece::Column { occ, attnum } => {
                            format!("d.{{c:{}:{attnum}}}", self.occurrences[*occ].relid)
                        }
                    })
                    .collect::<String>()
            };
            let read = atoms.iter().map(render).collect::<Vec<_>>().join(" AND ");
            if !reads.contains(&read) {
                reads.push(read);
            }
        }
        (!reads.is_empty()).then(|| {
            format!(
                "SELECT 1::pg_catalog.int8 FROM {DELTA} d WHERE ({})",
                reads.join(") OR (")
            )
        })
    }

    /// Classify every base table, combining the kinds of its occurrences: any
    /// `AllKeys` wins, keeping the mapping of the occurrences that can be traced;
    /// occurrences propagation covers need nothing more; the rest are `Local` when
    /// they all read the key from the same column, else `Mapped`.
    #[must_use]
    pub fn tables(&self, propagates: &dyn Fn(&str, u32) -> bool) -> Vec<TableLineage> {
        let mut by_table: Vec<(u32, Vec<(usize, Kind)>)> = Vec::new();
        for (occ, o) in self.occurrences.iter().enumerate() {
            let kind = self.classify(occ, propagates);
            match by_table.iter_mut().find(|(relid, _)| *relid == o.relid) {
                Some((_, kinds)) => kinds.push((occ, kind)),
                None => by_table.push((o.relid, vec![(occ, kind)])),
            }
        }
        by_table
            .into_iter()
            .map(|(relid, kinds)| {
                let o = &self.occurrences[kinds[0].0];
                let mut paths = Vec::new();
                let mut guard = None;
                let kind = if let Some(reason) = kinds.iter().find_map(|(_, k)| match k {
                    Kind::AllKeys(r) => Some(r.clone()),
                    _ => None,
                }) {
                    // The reads that can be traced keep refreshing; only the rest
                    // is left to the TVIEW's uncascaded_policy.
                    guard = self.guard_sql(&kinds);
                    for (occ, k) in &kinds {
                        if matches!(k, Kind::Local(_) | Kind::Mapped(_) | Kind::Branches(_)) {
                            for path in self.occurrence_paths(*occ, k) {
                                paths.push((*occ, path));
                            }
                        }
                    }
                    TableKind::AllKeys(reason)
                } else {
                    let direct: Vec<&(usize, Kind)> = kinds
                        .iter()
                        .filter(|(_, k)| !matches!(k, Kind::Propagated(_)))
                        .collect();
                    let columns: Vec<&String> = direct
                        .iter()
                        .filter_map(|(_, k)| match k {
                            Kind::Local(c) => Some(c),
                            _ => None,
                        })
                        .collect();
                    if direct.is_empty() {
                        match &kinds[0].1 {
                            Kind::Propagated(e) => TableKind::Propagated(e.clone()),
                            _ => unreachable!("every occurrence is propagated"),
                        }
                    } else if columns.len() == direct.len()
                        && columns.iter().all(|c| *c == columns[0])
                    {
                        TableKind::Local(columns[0].clone())
                    } else {
                        for (occ, k) in direct {
                            for path in self.occurrence_paths(*occ, k) {
                                paths.push((*occ, path));
                            }
                        }
                        TableKind::Mapped
                    }
                };
                let sql = match kind {
                    TableKind::Mapped => Some(self.mapping_sql(&paths)),
                    TableKind::AllKeys(_) if !paths.is_empty() => Some(self.mapping_sql(&paths)),
                    _ => None,
                };
                let reads = if sql.is_some() {
                    self.read_sets(&paths)
                } else {
                    Vec::new()
                };
                let lookups = self.lookups(&paths);
                let index_hints = self.index_hints(&paths);
                let hop = match paths.as_slice() {
                    [(occ, path)] if kind == TableKind::Mapped => self.root_hop(*occ, path),
                    _ => None,
                };
                let (fanout, via) = match paths.as_slice() {
                    [(occ, path)] if hop.is_some() => {
                        (self.fanout(*occ, path), self.hop_via(*occ, path))
                    }
                    _ => (None, None),
                };
                TableLineage {
                    relid,
                    relname: o.relname.clone(),
                    qualified: o.qualified.clone(),
                    kind,
                    paths,
                    sql,
                    reads,
                    columns: Vec::new(),
                    read_set: None,
                    lookups,
                    index_hints,
                    hop,
                    via,
                    fanout,
                    virtual_reads: Vec::new(),
                    unwatched: o.unwatched,
                    tview: o.tview_table.clone(),
                    links: (!self.links_unknown).then(|| {
                        let mut links: Vec<i16> = self
                            .links
                            .iter()
                            .filter(|(occ, _)| self.occurrences[*occ].relid == relid)
                            .map(|(_, attnum)| *attnum)
                            .collect();
                        links.sort_unstable();
                        links.dedup();
                        links
                    }),
                    root: self
                        .roots
                        .iter()
                        .any(|r| self.occurrences[r.key.occ].relid == relid),
                    guard,
                }
            })
            .collect()
    }
}
