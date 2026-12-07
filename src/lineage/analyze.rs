//! The analysis of a registered or new TVIEW: its lineage, embeds and key mappings.

use super::{
    DELTA, DataEmbed, DataShape, Identity, IdentityKind, TableKind, TableLineage, escape_template,
    identity_of, render_template, walk,
};
use std::collections::{BTreeMap, BTreeSet};

/// The lineage of one TVIEW: every base table and how its writes map to keys.
#[derive(Debug, Clone)]
pub struct Lineage {
    pub tables: Vec<TableLineage>,
    pub identity: Identity,
    /// The backing view may return one key twice: its SELECT is a set operation
    /// (UNION, INTERSECT, EXCEPT), its key comes from the branches of one, or its
    /// key does not determine its row where the analysis cannot tell why (a
    /// computed key, a view or subquery, a cross join). A table joined by columns
    /// no unique key covers is refused instead, at create. Its rows are
    /// recomputed, never patched, and a key returned twice is refused (ADR 0216).
    pub keys_may_repeat: bool,
    /// The aggregate TVIEWs the view reads, each with the output column
    /// equal to its key, if any: no `fk_<aggregate>` column propagates a
    /// change of one of its groups, this column does.
    pub aggregate_embeds: Vec<(String, Option<String>)>,
    /// The functions it calls that may read tables it cannot see (not immutable,
    /// outside `pg_catalog`), as `(oid, schema.name(argument types))`.
    pub functions: Vec<(u32, String)>,
    /// How it reads the current time: its rows change with no write.
    pub time_reads: Vec<String>,
    /// Every other TVIEW it reads, with the output columns equal to that TVIEW's
    /// key (none when no output carries it).
    pub tview_reads: BTreeMap<String, Vec<String>>,
    /// The TVIEWs it reads whose rows are named by a column other than
    /// `pk_<entity>` (DISTINCT ON): the key it joins on is not theirs.
    pub keyed_otherwise: BTreeSet<String>,
    /// The shape of its `data` output.
    pub data: Option<DataShape>,
    /// The output columns a foreign key of the root table proves to hold another
    /// table's key.
    pub references: Vec<super::Reference>,
    /// The tables it reads whole or through a system column, by OID: their
    /// links are unknown, and no column of them is patched.
    pub whole_reads: BTreeMap<u32, walk::WholeRead>,
    /// The custom settings it reads by name with `current_setting()`, each once:
    /// its refreshes read them in the owner frame.
    pub settings: Vec<String>,
}

/// What another TVIEW's registration says to the analysis of a new one.
#[derive(Debug, Clone)]
pub struct Registered {
    pub entity: String,
    pub table_oid: pgrx::pg_sys::Oid,
    pub view_oid: pgrx::pg_sys::Oid,
    /// The base tables a write to which is mapped to its keys (not `all_keys`).
    pub mapped: std::collections::HashSet<u32>,
    /// The base tables a write to which refreshes it in full.
    pub full_refresh: std::collections::HashSet<u32>,
    /// An aggregate TVIEW (declared group keys).
    pub aggregate: bool,
    /// Its rows are named by a column other than `pk_<entity>` (DISTINCT ON).
    pub keyed_otherwise: bool,
}

/// How a TVIEW embeds another one's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EmbedKind {
    /// It reads some of the child's columns, not its document.
    #[serde(rename = "scalar")]
    Scalar,
    /// The child's `data` is a value of its own `data`.
    #[serde(rename = "nested_object")]
    Nested,
    /// The children's `data` are aggregated into an array.
    #[serde(rename = "array")]
    Array,
}

/// Another TVIEW this one embeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Embed {
    pub entity: String,
    /// The output columns of this TVIEW equal to the child's key: one per read
    /// of the child.
    pub lookups: Vec<String>,
    pub kind: EmbedKind,
    /// Where its document lands in `data` (empty for a scalar embed).
    pub path: Vec<String>,
}

impl Lineage {
    /// The TVIEWs this one embeds, in entity order.
    #[must_use]
    pub fn embeds(&self, entity: &str) -> Vec<Embed> {
        let placed = self.data.iter().flat_map(|d| &d.embeds);
        self.tview_reads
            .iter()
            .filter(|(child, _)| child.as_str() != entity)
            .filter(|(_, lookups)| !lookups.is_empty())
            .map(|(child, lookups)| {
                // The parent joins on the child's pk_<child>, which is not the key
                // of a DISTINCT ON child: its document is read, not followed.
                let placements: Vec<&DataEmbed> = if self.keyed_otherwise.contains(child) {
                    Vec::new()
                } else {
                    placed.clone().filter(|e| &e.entity == child).collect()
                };
                let kind = if placements.iter().any(|e| e.array) {
                    EmbedKind::Array
                } else if placements.is_empty() {
                    EmbedKind::Scalar
                } else {
                    EmbedKind::Nested
                };
                // A document placed at two paths has no single path to patch,
                // nor one read elsewhere too.
                let path = match placements.as_slice() {
                    [one] if one.only_in_data => one.path.clone(),
                    _ => Vec::new(),
                };
                Embed {
                    entity: child.clone(),
                    lookups: lookups.clone(),
                    kind,
                    path,
                }
            })
            .collect()
    }

    /// The direct-patch map: `(column, data key)` for each column of the table
    /// holding the identity that `data` copies under a top-level key and that the
    /// definition reads nowhere else. Never a virtual generated column or an input
    /// of one: the trigger sees it NULL. Empty for a set operation, a DISTINCT
    /// ON TVIEW, and a `data` with a part the walk does not follow (`opaque`),
    /// whose rows are recomputed.
    #[must_use]
    pub fn direct_fields(&self) -> Vec<(String, String)> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        if self.keys_may_repeat || self.identity.kind == IdentityKind::DistinctOn || data.opaque {
            return Vec::new();
        }
        let Some(&(root, _)) = self.identity.columns.first() else {
            return Vec::new();
        };
        // A copy of a column stands for no read of the whole row it is in.
        if self.whole_reads.contains_key(&root) {
            return Vec::new();
        }
        let virtual_reads: Vec<&String> = self
            .tables
            .iter()
            .filter(|t| t.relid == root)
            .flat_map(|t| &t.virtual_reads)
            .collect();
        data.fields
            .iter()
            .filter(|f| f.root && f.only_in_data && f.path.len() == 1)
            .filter(|f| !virtual_reads.contains(&&f.column.name))
            .filter(|f| {
                data.fields
                    .iter()
                    .filter(|g| g.column == f.column)
                    .all(|g| g.path.len() == 1 && g.only_in_data)
            })
            .map(|f| (f.column.name.clone(), f.path[0].clone()))
            .collect()
    }
}

/// A table a function reads, declared with the TVIEW.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionRead {
    /// The function, `schema.name(argument types)`.
    pub function: String,
    pub relid: u32,
    pub relname: String,
    pub qualified: String,
    pub unwatched: Option<super::Unwatched>,
    /// The table of another TVIEW, of that entity.
    pub tview: Option<String>,
}

impl Lineage {
    /// Add the tables functions read: no cascade reaches them, so each is
    /// `all_keys`, read inside its function. A table the view also reads keeps
    /// mapping the reads of it that can be traced; what the function reads of it
    /// is unknown.
    pub fn add_function_reads(&mut self, reads: &[FunctionRead]) {
        for read in reads {
            let reason = format!("read inside {}", read.function);
            match self.tables.iter_mut().find(|t| t.relid == read.relid) {
                Some(table) => {
                    let (kind, sql) = match (&table.kind, table.sql.take()) {
                        (TableKind::AllKeys(r), sql) => (format!("{r}; {reason}"), sql),
                        (TableKind::Local(column), _) => (
                            reason,
                            Some(format!(
                                "SELECT DISTINCT {} FROM {DELTA}",
                                escape_template(&crate::utils::ident::quoted(column))
                            )),
                        ),
                        (TableKind::Mapped, sql) => (reason, sql),
                        (TableKind::Propagated(_), _) => (reason, None),
                    };
                    if !matches!(table.kind, TableKind::Mapped | TableKind::AllKeys(_)) {
                        table.reads.clear();
                    }
                    table.kind = TableKind::AllKeys(kind);
                    table.sql = sql;
                    table.hop = None;
                    table.via = None;
                    table.fanout = None;
                    // What the function reads of it is unknown.
                    table.links = None;
                    table.read_set = None;
                    table.guard = None;
                }
                None => self.tables.push(TableLineage {
                    relid: read.relid,
                    relname: read.relname.clone(),
                    qualified: read.qualified.clone(),
                    kind: TableKind::AllKeys(reason),
                    paths: Vec::new(),
                    sql: None,
                    reads: Vec::new(),
                    columns: Vec::new(),
                    read_set: None,
                    lookups: Vec::new(),
                    index_hints: Vec::new(),
                    hop: None,
                    via: None,
                    fanout: None,
                    root: false,
                    virtual_reads: Vec::new(),
                    unwatched: read.unwatched,
                    tview: read.tview.clone(),
                    links: None,
                    guard: None,
                }),
            }
        }
    }

    /// The tables no cascade reaches (`all_keys`), with the reason, which says when
    /// some reads of the table still refresh the rows they reach, and whether
    /// `pg_tviews` learns when the table changes (not for a foreign table or a
    /// sequence).
    #[must_use]
    pub fn all_keys(&self) -> Vec<(u32, String, String, bool)> {
        self.tables
            .iter()
            .filter_map(|t| match &t.kind {
                TableKind::AllKeys(reason) => Some((
                    t.relid,
                    t.qualified.clone(),
                    {
                        let mut reason = reason.clone();
                        if t.guard.is_some() {
                            reason.push_str(
                                "; only a write of a row meeting that read's conditions on \
                                 constants takes the policy",
                            );
                        }
                        if t.sql.is_some() {
                            reason.push_str("; the rows its other reads reach are still refreshed");
                        }
                        reason
                    },
                    t.unwatched.is_none_or(super::Unwatched::followed),
                )),
                _ => None,
            })
            .collect()
    }
}

/// A table read with its inheritance children (no `ONLY`) is refused: the
/// triggers on the table don't see writes to its children, which would leave the
/// TVIEW stale. A partitioned table's partitions are followed; this is the
/// older, non-declarative inheritance.
fn refuse_inheritance(tables: &std::collections::BTreeSet<u32>) -> crate::TViewResult<()> {
    if tables.is_empty() {
        return Ok(());
    }
    let oids: Vec<pgrx::pg_sys::Oid> = tables.iter().map(|&t| t.into()).collect();
    let found = crate::utils::spi::two::<String, String>(
        "SELECT i.inhparent::pg_catalog.regclass::pg_catalog.text, \
                pg_catalog.string_agg(i.inhrelid::pg_catalog.regclass::pg_catalog.text, ', ' \
                                      ORDER BY i.inhrelid::pg_catalog.regclass::pg_catalog.text) \
         FROM pg_catalog.pg_inherits i \
         WHERE i.inhparent = ANY ($1) GROUP BY i.inhparent ORDER BY 1 LIMIT 1",
        &[crate::utils::spi::oid_array(oids)],
    );
    match found {
        Ok((Some(table), Some(children))) => Err(crate::TViewError::DefinitionRefused {
            reason: format!(
                "the definition reads {table} with its inheritance children ({children}): \
                 writes to them fire no trigger on {table}, and the TVIEW would go stale; \
                 read FROM ONLY {table}, or make {table} a partitioned table"
            ),
        }),
        Ok(_) => Ok(()),
        Err(e) => Err(crate::TViewError::CatalogError {
            operation: "Read the inheritance children of the tables a TVIEW reads".to_string(),
            pg_error: e.to_string(),
        }),
    }
}

/// Refuse a read of a table whose writes can bypass the triggers `pg_tviews`
/// installs on it: an inheritance parent read with its children, a partition.
fn refuse_hidden_table_writes(graph: &super::QueryGraph) -> crate::TViewResult<()> {
    refuse_inheritance(&graph.inherited_reads)?;
    refuse_partition_read(graph)
}

/// A partition read directly is refused (#331): a write routed through the
/// root, a row moving between partitions, or a `TRUNCATE` of the partition
/// reaches it past the triggers `pg_tviews` installs for that read, which would
/// leave the TVIEW stale. The definition reads the root, with a condition on the
/// partition key. Checked by `relispartition`, so a sub-partition at any depth,
/// a partition read through a view, and a tiered TVIEW's own partitions are
/// covered alike.
fn refuse_partition_read(graph: &super::QueryGraph) -> crate::TViewResult<()> {
    let oids: std::collections::BTreeSet<u32> = graph
        .occurrences
        .iter()
        .map(|o| o.relid)
        .chain(graph.unread_tables.iter().copied())
        .collect();
    if oids.is_empty() {
        return Ok(());
    }
    let oids: Vec<pgrx::pg_sys::Oid> = oids.into_iter().map(Into::into).collect();
    let found = crate::utils::spi::two::<String, String>(
        "SELECT c.oid::pg_catalog.regclass::pg_catalog.text, \
                pg_catalog.pg_partition_root(c.oid)::pg_catalog.oid::pg_catalog.regclass::pg_catalog.text \
         FROM pg_catalog.pg_class c \
         WHERE c.oid = ANY ($1) AND c.relispartition ORDER BY 1 LIMIT 1",
        &[crate::utils::spi::oid_array(oids)],
    );
    match found {
        Ok((Some(partition), Some(root))) => Err(crate::TViewError::DefinitionRefused {
            reason: format!(
                "the definition reads {partition}, a partition of {root}: a write routed \
                 through {root}, a row moving between partitions or a TRUNCATE reaches it \
                 past the triggers pg_tviews installs for that read, and the TVIEW would go \
                 stale; read {root} with a condition on its partition key instead"
            ),
        }),
        Ok(_) => Ok(()),
        Err(e) => Err(crate::TViewError::CatalogError {
            operation: "Read which tables a TVIEW reads are partitions".to_string(),
            pg_error: e.to_string(),
        }),
    }
}

/// `pg_depend` and the query tree must agree on the base tables `entity` reads.
fn check_tables_agree(
    entity: &str,
    graph: &super::QueryGraph,
    base_tables: &[pgrx::pg_sys::Oid],
) -> crate::TViewResult<()> {
    use std::collections::HashSet;
    let found: HashSet<u32> = graph
        .occurrences
        .iter()
        .filter(|o| o.tview_table.is_none())
        .map(|o| o.relid)
        .chain(graph.unread_tables.iter().copied())
        .collect();
    let expected: HashSet<u32> = base_tables.iter().map(|o| o.to_u32()).collect();
    if found == expected {
        return Ok(());
    }
    let name = |relid: &u32| {
        crate::utils::qualified_relname_from_oid(relid.to_owned().into())
            .unwrap_or_else(|_| relid.to_string())
    };
    let missing: Vec<String> = expected.difference(&found).map(name).collect();
    let extra: Vec<String> = found.difference(&expected).map(name).collect();
    Err(crate::TViewError::DefinitionRefused {
        reason: format!(
            "pg_tviews could not follow how tv_{entity} reads its base tables \
             (not found in the view's query: [{}]; not in pg_depend: [{}])",
            missing.join(", "),
            extra.join(", ")
        ),
    })
}

/// Every column `pg_depend` records the definition naming of `table` (`named`)
/// must be among those the full walk of its views' Vars found (`walked`), and the
/// read set (`read`, the demand-driven walk's) among those: the read set leaves
/// out only columns the definition names in outputs nothing reads, and
/// `pg_depend` checks the walk that finds them.
///
/// # Errors
/// An internal error naming the columns the walk missed, or read without
/// naming.
fn check_columns_agree(
    entity: &str,
    table: &TableLineage,
    named: &[(String, i16)],
    walked: &BTreeSet<i16>,
    read: &BTreeSet<i16>,
) -> crate::TViewResult<()> {
    let missed: Vec<&str> = named
        .iter()
        .filter(|(_, attnum)| !walked.contains(attnum))
        .map(|(name, _)| name.as_str())
        .collect();
    let invented: Vec<String> = read.difference(walked).map(i16::to_string).collect();
    let problem = match (missed.is_empty(), invented.is_empty()) {
        (true, true) => return Ok(()),
        (false, _) => format!(
            "pg_depend records columns the walk of its views did not find: {}",
            missed.join(", ")
        ),
        (true, false) => format!(
            "the read set holds columns the walk of its views did not find: {}",
            invented.join(", ")
        ),
    };
    Err(crate::TViewError::CatalogError {
        operation: format!("Find the columns tv_{entity} reads of {}", table.qualified),
        pg_error: problem,
    })
}

/// The read set of a table the walk found reading the columns `read`: those
/// and the inputs of the virtual columns among them, or `None` (unknown) when
/// it reads the table whole or through a system column (`reads_whole`).
fn read_set(
    reads_whole: bool,
    read: &BTreeSet<i16>,
    virtual_columns: &[(i16, Vec<(String, i16)>)],
) -> Option<Vec<i16>> {
    // Mutants W01/W02: the derivation reads a table read whole column by
    // column, for the read-set checks to catch (test/sql/differential/readset-checks.sh).
    let reads_whole = reads_whole && !crate::mutant::on("W01") && !crate::mutant::on("W02");
    (!reads_whole).then(|| {
        let read: Vec<(String, i16)> = read.iter().map(|&attnum| (String::new(), attnum)).collect();
        expand_read_columns(read, virtual_columns)
            .into_iter()
            .map(|(_, attnum)| attnum)
            .collect()
    })
}

/// Whether the backing view `view_oid` may return one key twice
/// ([`Lineage::keys_may_repeat`]): a set operation, a UNION read through a view or
/// subquery (one root per branch), or a key that does not determine the row.
///
/// # Errors
/// The error opening the view.
fn keys_may_repeat(
    graph: &super::QueryGraph,
    view_oid: pgrx::pg_sys::Oid,
    identity: &Identity,
    tview_tables: &std::collections::HashMap<pgrx::pg_sys::Oid, String>,
) -> crate::TViewResult<bool> {
    if graph.set_operation || graph.roots.len() > 1 {
        return Ok(true);
    }
    if walk::order::determines_rows(view_oid, &identity.name)? {
        return Ok(false);
    }
    // A join whose rows per key no unique key determines: refused, named.
    // A TVIEW's table holds one row per key: pg_tviews refuses a second.
    if let Some(relation) = walk::order::repeating_relation(view_oid, &identity.name)?
        && !tview_tables.contains_key(&relation.relid)
    {
        let relation = relation.label;
        return Err(crate::TViewError::DefinitionRefused {
            reason: format!(
                "{} does not name one row: no unique key determines the rows of {relation} \
                 joined to it, so one key may stand for several rows. Add a unique index on \
                 the columns it is joined by, aggregate its rows (jsonb_agg in a subquery), \
                 or keep one row per key with DISTINCT ON … ORDER BY",
                identity.name
            ),
        });
    }
    Ok(true)
}

/// Analyze the backing view `view_oid` of `entity`.
///
/// The TVIEWs it embeds are the ones it reads with an output column equal to
/// their key, found by the walk. `base_tables` is what `pg_depend` says the view
/// reads, which the analysis must find exactly.
///
/// # Errors
/// Returns an error if the view cannot be analyzed, or if the analysis and
/// `pg_depend` disagree on the tables the view reads.
pub fn analyze(
    frame: &crate::owner::OwnerFrame,
    entity: &str,
    view_oid: pgrx::pg_sys::Oid,
    base_tables: &[pgrx::pg_sys::Oid],
    others: &[Registered],
) -> crate::TViewResult<Lineage> {
    use std::collections::{HashMap, HashSet};

    let catalog = |e: pgrx::spi::Error| crate::TViewError::CatalogError {
        operation: format!("Read the TVIEW catalog to analyze tv_{entity}"),
        pg_error: e.to_string(),
    };
    // Every other registered TVIEW: its table, its view, what it maps.
    let mut tview_tables: HashMap<pgrx::pg_sys::Oid, String> = HashMap::new();
    let mut tview_views: HashMap<pgrx::pg_sys::Oid, String> = HashMap::new();
    // Per other TVIEW: the tables it maps, and those it refreshes in full.
    let mut mapped_by: HashMap<String, (HashSet<u32>, HashSet<u32>)> = HashMap::new();
    let mut aggregates: Vec<String> = Vec::new();
    let mut keyed_otherwise: BTreeSet<String> = BTreeSet::new();
    for other in others.iter().cloned() {
        if other.keyed_otherwise {
            keyed_otherwise.insert(other.entity.clone());
        }
        tview_tables.insert(other.table_oid, other.entity.clone());
        if other.entity == entity {
            continue;
        }
        if other.aggregate {
            aggregates.push(other.entity.clone());
        }
        tview_views.insert(other.view_oid, other.entity.clone());
        mapped_by.insert(other.entity, (other.mapped, other.full_refresh));
    }

    let key_column = super::plan::key_column(entity);
    let graph = walk::analyze(
        view_oid,
        &walk::Context {
            tview_tables: &tview_tables,
            tview_views: &tview_views,
            entity,
            key_column: &key_column,
        },
    )?;

    crate::utils::log_debug!("lineage of tv_{entity}: {graph:?}");
    let settings = walk::dialect::check(view_oid).and_then(|()| walk::settings::check(view_oid))?;
    refuse_hidden_table_writes(&graph)?;
    let identity = identity_of(entity, view_oid, &graph)?;
    check_tables_agree(entity, &graph, base_tables)?;
    // After the shape's own refusals, which name what to change more precisely.
    walk::order::check(view_oid)?;

    let functions = function_signatures(&graph.untracked_functions).map_err(catalog)?;

    // The aggregate TVIEWs the view reads embed through the output equal to their
    // key.
    let tview_reads = graph.embed_lookups();
    let mut lookups = tview_reads.clone();
    let aggregate_embeds: Vec<(String, Option<String>)> = aggregates
        .into_iter()
        .filter_map(|a| {
            lookups
                .remove(&a)
                .map(|columns| (a, columns.first().cloned()))
        })
        .collect();
    // A TVIEW read with an output column equal to its key is embedded: a refresh
    // of its rows finds the parents by that column.
    let embeds: Vec<&str> = tview_reads
        .iter()
        .filter(|(child, lookups)| !lookups.is_empty() && child.as_str() != entity)
        .map(|(child, _)| child.as_str())
        .collect();
    // Propagation from an embedded TVIEW covers a table only if that TVIEW maps it.
    // Or, for a read of its table, only that it embeds it.
    let propagates = |child: &str, relid: u32| {
        embeds.contains(&child)
            && (tview_tables
                .get(&pgrx::pg_sys::Oid::from(relid))
                .map(String::as_str)
                == Some(child)
                || mapped_by
                    .get(child)
                    .is_some_and(|(mapped, full)| full.contains(&relid) || mapped.contains(&relid)))
    };
    let mut tables = graph.tables(&propagates);
    // pg_depend lists the columns the definition names, not those it reads
    // through a whole row or a system column. The list is kept: other entries
    // of the plan number the table's columns by it.
    let walked = walk::whole_reads(view_oid)?;
    let whole_reads = walked.tables;
    for table in &mut tables {
        let virtual_columns = virtual_inputs(table.relid)?;
        let named = referenced_columns(view_oid, table.relid)?;
        let of = |columns: &BTreeMap<u32, BTreeSet<i16>>| {
            // walk: n/a(a table the walk found no column of: none is read)
            columns.get(&table.relid).cloned().unwrap_or_default()
        };
        let read = of(&walked.columns);
        check_columns_agree(entity, table, &named, &of(&walked.named), &read)?;
        table.columns = expand_read_columns(named, &virtual_columns);
        table.read_set = read_set(
            whole_reads.contains_key(&table.relid),
            &read,
            &virtual_columns,
        );
        if whole_reads.contains_key(&table.relid) {
            // Every column is read: every one may link a row, and none is a
            // copy alone. Writes skip nothing (`catalog::stopgap`).
            table.links = None;
            table.fanout = None;
        }
        table.virtual_reads = virtual_reads(&table.columns, &virtual_columns);
        // A virtual column has no value in the rows a trigger sees: its inputs are
        // links in its place.
        if let Some(links) = &mut table.links {
            let named: Vec<(String, i16)> = links.iter().map(|&a| (String::new(), a)).collect();
            *links = expand_read_columns(named, &virtual_columns)
                .into_iter()
                .map(|(_, attnum)| attnum)
                .collect();
        }
        if let Some(sql) = &table.sql {
            explain(frame, entity, table, sql)?;
        }
    }
    let references = match graph.root_columns() {
        Some((relid, columns)) if !columns.is_empty() => {
            super::references(&columns, &super::root_constraints(relid)?)
        }
        _ => Vec::new(),
    };
    Ok(Lineage {
        tables,
        keys_may_repeat: keys_may_repeat(&graph, view_oid, &identity, &tview_tables)?,
        identity,
        aggregate_embeds,
        functions,
        time_reads: graph.time_reads.clone(),
        tview_reads,
        keyed_otherwise,
        data: graph.data,
        references,
        whole_reads,
        settings,
    })
}

/// `(oid, schema.name(argument types))` of each function.
pub(super) fn function_signatures(oids: &[u32]) -> Result<Vec<(u32, String)>, pgrx::spi::Error> {
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let oids: Vec<pgrx::pg_sys::Oid> = oids.iter().map(|&o| o.into()).collect();
    crate::utils::spi::connect(|client| {
        let mut functions = Vec::new();
        for row in client.select(
            &format!("SELECT oid, {FUNCTION_SIGNATURE} FROM pg_catalog.pg_proc p WHERE p.oid = ANY ($1) ORDER BY 2"),
            None,
            &[crate::utils::spi::oid_array(oids)],
        )? {
            if let (Some(oid), Some(signature)) =
                (row.get::<pgrx::pg_sys::Oid>(1)?, row.get::<String>(2)?)
            {
                functions.push((oid.to_u32(), signature));
            }
        }
        Ok(functions)
    })
}

/// The signature of function `p` (a `pg_proc` row) as the `function_reads` option
/// and `tviews.registry` write it: `schema.name(argument types)`, quoted where SQL
/// needs it.
pub const FUNCTION_SIGNATURE: &str = "pg_catalog.format('%s.%s(%s)', \
     (SELECT pg_catalog.quote_ident(n.nspname::pg_catalog.text) FROM pg_catalog.pg_namespace n \
      WHERE n.oid = p.pronamespace), \
     pg_catalog.quote_ident(p.proname::pg_catalog.text), \
     pg_catalog.oidvectortypes(p.proargtypes))";

/// Rows above which a sequential scan in a mapping query is worth an index.
pub(super) const LARGE_TABLE_ROWS: f64 = 1000.0;

/// Plan the mapping query of `table` and say which index would avoid a
/// sequential scan of a large table. Fails when the query does not plan: a
/// mapping `pg_tviews` cannot run must not be registered.
pub(super) fn explain(
    frame: &crate::owner::OwnerFrame,
    entity: &str,
    table: &TableLineage,
    template: &str,
) -> crate::TViewResult<()> {
    use pgrx::prelude::*;
    let relid = pgrx::pg_sys::Oid::from(table.relid);
    for (relation, rows) in large_seq_scans(frame, relid, &table.qualified, template)? {
        let mut advice: Vec<String> = table
            .lookups
            .iter()
            .filter(|(t, _)| t.rsplit('.').next() == Some(relation.as_str()))
            .map(|(_, columns)| format!("an index on {relation} ({})", columns.join(", ")))
            .collect();
        for hint in table.index_hints.iter().filter(|h| h.relname == relation) {
            let expr = render_template(&hint.expr)
                .ok()
                .flatten()
                .unwrap_or_else(|| hint.expr.clone());
            advice.push(format!(
                "CREATE INDEX ON {} USING {} (({expr}))",
                hint.table,
                if hint.gin { "gin" } else { "btree" }
            ));
        }
        if advice.is_empty() {
            continue;
        }
        notice!(
            "writes to {} map to tv_{entity} keys with a sequential scan of {} (about {rows} rows); \
             {} would make them cheaper",
            table.qualified,
            relation,
            advice.join(" or ")
        );
    }
    Ok(())
}

/// `(relation, estimated rows)` of each sequential scan of a table above
/// [`LARGE_TABLE_ROWS`] rows, once per relation, in the plan of the mapping query
/// `template` of the table `relid` (`table` names it in messages). Fails when the
/// query does not plan.
///
/// # Errors
/// Returns an error if a relation the template names is gone or the query does
/// not plan.
pub fn large_seq_scans(
    frame: &crate::owner::OwnerFrame,
    relid: pgrx::pg_sys::Oid,
    table: &str,
    template: &str,
) -> crate::TViewResult<Vec<(String, f64)>> {
    frame.require_current()?;
    // The changed rows have the table's row type, and planning reads none: no
    // privilege on the table's columns beyond those the definition reads.
    let sql = render_template(&format!(
        "WITH {DELTA} AS (SELECT (NULL::{{r:{}}}).* LIMIT 0) {template}",
        relid.to_u32()
    ))
    .map_err(|e| crate::TViewError::CatalogError {
        operation: format!("Name the relations of the mapping of {table}"),
        pg_error: e.to_string(),
    })?
    .ok_or_else(|| crate::TViewError::CatalogError {
        operation: format!("Name the relations of the mapping of {table}"),
        pg_error: "a relation or column it reads is gone".to_string(),
    })?;
    let explain = format!("EXPLAIN (FORMAT JSON) {sql}");
    let plan = crate::utils::spi::one::<pgrx::Json>(&explain, &[])
        .map_err(|e| crate::TViewError::SpiError {
            query: explain.clone(),
            error: e.to_string(),
        })?
        .map_or_default(|j| j.0);
    let mut scans = Vec::new();
    seq_scans(&plan, &mut scans);
    // Once per relation: the changed rows of a self-join scan it too.
    scans.sort_by(|x, y| x.0.cmp(&y.0).then(y.1.total_cmp(&x.1)));
    scans.dedup_by(|x, y| x.0 == y.0);
    scans.retain(|(_, rows)| *rows >= LARGE_TABLE_ROWS);
    Ok(scans)
}

/// `(relation, estimated rows)` of every sequential scan in an EXPLAIN JSON plan.
pub(super) fn seq_scans(node: &serde_json::Value, out: &mut Vec<(String, f64)>) {
    match node {
        serde_json::Value::Array(items) => items.iter().for_each(|i| seq_scans(i, out)),
        serde_json::Value::Object(map) => {
            if map.get("Node Type").and_then(|t| t.as_str()) == Some("Seq Scan")
                && let Some(relation) = map.get("Relation Name").and_then(|r| r.as_str())
            {
                let rows = map
                    .get("Plan Rows")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0);
                out.push((relation.to_string(), rows));
            }
            map.values().for_each(|v| seq_scans(v, out));
        }
        _ => {}
    }
}

/// A virtual generated column (`attnum`) and the columns its expression reads.
pub type VirtualInputs = Vec<(i16, Vec<(String, i16)>)>;

/// The columns a TVIEW reads of a table, `read`, with the inputs of every virtual
/// generated column among them: a virtual column has no value in the rows a
/// trigger sees, so a change to it is a change to its inputs. Sorted by attnum.
#[must_use]
pub fn expand_read_columns(
    mut read: Vec<(String, i16)>,
    virtual_inputs: &[(i16, Vec<(String, i16)>)],
) -> Vec<(String, i16)> {
    let virtual_read: Vec<i16> = read
        .iter()
        .map(|(_, attnum)| *attnum)
        .filter(|attnum| virtual_inputs.iter().any(|(v, _)| v == attnum))
        .collect();
    for (virtual_column, inputs) in virtual_inputs {
        if virtual_read.contains(virtual_column) {
            read.extend(inputs.iter().cloned());
        }
    }
    read.sort_by_key(|(_, attnum)| *attnum);
    read.dedup_by_key(|(_, attnum)| *attnum);
    read
}

/// The names of the virtual generated columns among `read` and of their inputs.
#[must_use]
pub fn virtual_reads(
    read: &[(String, i16)],
    virtual_inputs: &[(i16, Vec<(String, i16)>)],
) -> Vec<String> {
    let mut names = Vec::new();
    for (virtual_column, inputs) in virtual_inputs {
        if let Some((name, _)) = read.iter().find(|(_, attnum)| attnum == virtual_column) {
            names.push(name.clone());
            names.extend(inputs.iter().map(|(input, _)| input.clone()));
        }
    }
    names
}

/// The virtual generated columns of table `relid` and their inputs: the columns
/// the dependencies of their `pg_attrdef` entries name. Empty before
/// PostgreSQL 18, which has no virtual generated columns.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn virtual_inputs(relid: u32) -> crate::TViewResult<VirtualInputs> {
    crate::utils::spi::connect(|client| {
        let mut out: VirtualInputs = Vec::new();
        for row in client.select(
            "SELECT g.attnum, i.attname::pg_catalog.text, i.attnum \
             FROM pg_catalog.pg_attribute g \
             JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = g.attrelid AND ad.adnum = g.attnum \
             JOIN pg_catalog.pg_depend d \
               ON d.classid = 'pg_catalog.pg_attrdef'::pg_catalog.regclass AND d.objid = ad.oid \
              AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
              AND d.refobjid = g.attrelid AND d.refobjsubid > 0 AND d.refobjsubid <> g.attnum \
             JOIN pg_catalog.pg_attribute i ON i.attrelid = g.attrelid AND i.attnum = d.refobjsubid \
             WHERE g.attrelid = $1 AND g.attgenerated = 'v' AND NOT i.attisdropped \
             ORDER BY 1, 3",
            None,
            &[crate::utils::spi::oid(pgrx::pg_sys::Oid::from(relid))],
        )? {
            let (Some(column), Some(name), Some(input)) =
                (row.get::<i16>(1)?, row.get::<String>(2)?, row.get::<i16>(3)?)
            else {
                continue;
            };
            match out.iter_mut().find(|(c, _)| *c == column) {
                Some((_, inputs)) => inputs.push((name, input)),
                None => out.push((column, vec![(name, input)])),
            }
        }
        Ok(out)
    })
}

/// The columns of table `relid` that the view `view_oid`, or a view it reads,
/// references (`pg_depend`).
pub(super) fn referenced_columns(
    view_oid: pgrx::pg_sys::Oid,
    relid: u32,
) -> crate::TViewResult<Vec<(String, i16)>> {
    crate::lineage::reads::view_columns_read(view_oid, pgrx::pg_sys::Oid::from(relid))
}
