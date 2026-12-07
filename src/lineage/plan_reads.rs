//! An independent check of the read sets the walk derives, in test builds:
//! the plan `PostgreSQL` makes of the backing view names, at each scan of a
//! table, the columns it reads (`EXPLAIN VERBOSE`). Each must be in the
//! TVIEW's read set of that table, or the table must read as unknown (a
//! whole-row reference `t.*`, a system column). A column the plan reads and the
//! walk missed fails the registration with `XX000`.
//!
//! And the other way, with `pg_tviews.test_plan_reads_both` (the differential
//! and the generator): each column of a read set is read by the plan, at a scan
//! of its table that prints what it reads. A column the walk resolved that the
//! plan never reads (credited to the wrong table, or the wrong column) fails it
//! too, for a table some query level reads in its own FROM. Not checked: a
//! table read only inside a subquery, CTE or view in FROM (the walk counts
//! every output of those, the planner drops the ones nothing reads), one the
//! planner removed (a join to a unique key nothing reads) or scans whole (its
//! physical target list); a virtual generated column is read through its
//! inputs.

use super::Lineage;
use crate::error::{TViewError, TViewResult};
use pgrx::pg_sys::Oid;
use std::collections::{BTreeMap, BTreeSet};

/// A scan of a table in the plan: the table and the name the plan gives it.
struct Scan {
    relid: Oid,
    relation: String,
    alias: String,
    /// Its output is every column of the table, in order (of its index, for an
    /// index-only scan).
    physical: bool,
    /// The expressions of the scan node itself, which name only its table's
    /// columns: its conditions, and its output unless physical.
    own: Vec<String>,
}

/// Check `lineage`'s read sets against the plan of the backing view `view_oid`.
///
/// # Errors
/// [`TViewError::CatalogError`] when the plan reads a column of a table outside
/// the read set the walk derived, or a table the walk did not find; an SPI error
/// when the view does not plan.
pub fn check(
    frame: &crate::owner::OwnerFrame,
    entity: &str,
    view_oid: Oid,
    lineage: &Lineage,
) -> TViewResult<()> {
    frame.require_current()?;
    // The view's query, not the view: the frame reads its tables, as a refresh
    // does, whoever may select from the view itself.
    let query = crate::utils::spi::one::<String>(
        "SELECT pg_catalog.pg_get_viewdef($1)",
        &[crate::utils::spi::oid(view_oid)],
    )
    .map_err(|e| crate::utils::spi::catalog_error("Read a backing view's query", &e))?
    .unwrap_or_default();
    let explain = format!(
        "EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) {}",
        query.trim().trim_end_matches(';')
    );
    let plan = crate::utils::spi::one::<pgrx::Json>(&explain, &[])
        .map_err(|e| TViewError::SpiError {
            query: explain.clone(),
            error: e.to_string(),
        })?
        .map_or_default(|j| j.0);
    let mut scans = Vec::new();
    collect_scans(&plan, &mut scans)?;
    if row_security_applies(&scans, view_oid)? {
        return Ok(());
    }
    // A scan returning its table's whole tuple (the planner's physical target
    // list, when no projection is needed there) lists every column, read or
    // not: what is read shows in the nodes above it and in the conditions.
    let physical: BTreeSet<&str> = scans
        .iter()
        .filter(|s| s.physical)
        .map(|s| s.alias.as_str())
        .collect();
    let mut texts = Vec::new();
    collect_texts(&plan, &physical, &mut texts);
    let failure = |what: String| TViewError::CatalogError {
        operation: format!("Check the read sets of tv_{entity} against its plan"),
        pg_error: what,
    };
    // Per table of the walk (its root): what its scans read, None once one of
    // them prints no reads (a physical target list).
    let mut plan_reads: BTreeMap<u32, Option<BTreeSet<i16>>> = BTreeMap::new();
    // A plan of one range-table entry prints its columns bare, with no prefix:
    // then a bare name in the scan node's own expressions, of a column of its
    // table, is a read of it. Any other scan (a function, VALUES, a CTE) makes
    // the names ambiguous, and names above the scan may be output aliases.
    let lone = scans.len() == 1 && scan_nodes(&plan) == 1;
    let mut above = Vec::new();
    if lone {
        strings_above_scans(&plan, &mut above);
    }
    for scan in scans {
        let ancestors = ancestors(scan.relid)?;
        let Some(table) = ancestors
            .iter()
            .find_map(|a| lineage.tables.iter().find(|t| t.relid == a.to_u32()))
        else {
            return Err(failure(format!(
                "the plan reads {}, a table the walk did not find",
                scan.relation
            )));
        };
        let root = Oid::from(table.relid);
        let (whole, mut columns) = reads_of(&scan.alias, &texts);
        if lone {
            // A physical scan's output lists every column: what is read shows
            // in its conditions and in the nodes above it, which name only its
            // table's columns too when it is the plan's one scan.
            let names = column_names(scan.relid)?;
            let mut named: Vec<&str> = scan.own.iter().map(String::as_str).collect();
            if scan.physical {
                named.extend(above.iter().map(String::as_str));
            }
            columns.extend(bare_names(&named).into_iter().filter(|n| names.contains(n)));
        }
        let Some(read_set) = &table.read_set else {
            continue;
        };
        let read_by_plan = plan_reads
            .entry(table.relid)
            .or_insert_with(|| Some(BTreeSet::new()));
        if scan.physical || whole {
            *read_by_plan = None;
        } else if let Some(read_by_plan) = read_by_plan {
            for column in &columns {
                read_by_plan.insert(attnum_of(root, column)?);
            }
        }
        if whole {
            return Err(failure(format!(
                "the plan reads {} whole, which the walk read column by column",
                table.qualified
            )));
        }
        for column in columns {
            let attnum = attnum_of(root, &column)?;
            let ignored = attnum
                == i16::try_from(pgrx::pg_sys::TableOidAttributeNumber).unwrap_or(i16::MIN)
                // SAFETY: a syscache lookup by OID.
                && unsafe { pgrx::pg_sys::get_rel_relkind(root) }.cast_unsigned()
                    != pgrx::pg_sys::RELKIND_PARTITIONED_TABLE;
            if !ignored && !read_set.contains(&attnum) {
                return Err(failure(format!(
                    "the plan reads {}.{column}, outside the read set the walk derived ({:?})",
                    table.qualified, read_set
                )));
            }
        }
    }
    // The other direction, where the generated shapes turn it on: the planner
    // drops reads it proves useless (a condition folded to a constant), which a
    // hand-written definition may hold. A column read only through a subquery,
    // CTE or view in FROM may be one of its outputs no enclosing level reads:
    // the walk counts it, the planner drops it. Only the tables a level reads
    // in its own FROM are held to it.
    if !crate::config::test_plan_reads_both() {
        return Ok(());
    }
    let direct = super::walk::direct_relations(view_oid)?;
    for table in lineage.tables.iter().filter(|t| direct.contains(&t.relid)) {
        let (Some(read_set), Some(Some(read_by_plan))) =
            (&table.read_set, plan_reads.get(&table.relid))
        else {
            continue;
        };
        let virtual_columns = virtual_columns(Oid::from(table.relid))?;
        let unread: Vec<i16> = read_set
            .iter()
            .copied()
            .filter(|a| *a > 0 && !read_by_plan.contains(a) && !virtual_columns.contains(a))
            .collect();
        if !unread.is_empty() {
            return Err(failure(format!(
                "the walk derived columns {unread:?} of {} that the plan does not read ({:?})",
                table.qualified, read_by_plan
            )));
        }
    }
    Ok(())
}

/// Whether row security may add its policies' reads to the plan of `scans`:
/// such a TVIEW is refused by the row-security rule once registered, and the
/// check leaves it. Row security the frame's role bypasses as the table's owner
/// (`row_security_active` asks for the frame's role: owner, `BYPASSRLS`,
/// `FORCE`) adds nothing, unless read through a view, whose owner's policies
/// apply: a table with row security that the definition may read through a
/// view is left too.
fn row_security_applies(scans: &[Scan], view_oid: Oid) -> TViewResult<bool> {
    Ok(crate::utils::spi::one::<bool>(
        "SELECT pg_catalog.bool_or(pg_catalog.row_security_active(c.oid) \
                OR (c.relrowsecurity AND (\
                    EXISTS (SELECT FROM pg_catalog.pg_rewrite w \
                        JOIN pg_catalog.pg_depend d \
                          ON d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_rewrite'::pg_catalog.regclass \
                         AND d.objid OPERATOR(pg_catalog.=) w.oid \
                        JOIN pg_catalog.pg_class v ON v.oid OPERATOR(pg_catalog.=) d.refobjid \
                        WHERE w.ev_class OPERATOR(pg_catalog.=) $2 \
                          AND v.oid OPERATOR(pg_catalog.<>) $2 \
                          AND v.relkind OPERATOR(pg_catalog.=) 'v')))) \
         FROM pg_catalog.pg_class c WHERE c.oid OPERATOR(pg_catalog.=) ANY ($1)",
        &[
            crate::utils::spi::oid_array(scans.iter().map(|s| s.relid).collect()),
            crate::utils::spi::oid(view_oid),
        ],
    )
    .map_err(|e| crate::utils::spi::catalog_error("Read the row security of scanned tables", &e))?
    .unwrap_or(false))
}

/// The string values under `value`, depth first.
fn strings_of(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => out.push(text.clone()),
        serde_json::Value::Array(items) => items.iter().for_each(|v| strings_of(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| strings_of(v, out)),
        _ => {}
    }
}

/// Whether a plan node's `key` holds expressions (and not a node type, a name
/// or a strategy).
fn expression_key(key: &str) -> bool {
    key == "Output"
        || key.ends_with("Filter")
        || key.ends_with("Cond")
        || key.ends_with("Key")
        || key == "Run Condition"
}

/// The strings of the plan's nodes that scan nothing (those above the scans).
fn strings_above_scans(node: &serde_json::Value, out: &mut Vec<String>) {
    match node {
        serde_json::Value::Array(items) => items.iter().for_each(|v| strings_above_scans(v, out)),
        serde_json::Value::Object(map) if !map.contains_key("Alias") => {
            for (key, value) in map {
                if key == "Plans" || key == "Plan" {
                    strings_above_scans(value, out);
                } else if expression_key(key) {
                    strings_of(value, out);
                }
            }
        }
        _ => {}
    }
}

/// The scan nodes of a plan, of any kind: the nodes that name a range-table
/// entry (an `Alias`).
fn scan_nodes(node: &serde_json::Value) -> usize {
    match node {
        serde_json::Value::Array(items) => items.iter().map(scan_nodes).sum(),
        serde_json::Value::Object(map) => {
            usize::from(map.contains_key("Alias")) + map.values().map(scan_nodes).sum::<usize>()
        }
        _ => 0,
    }
}

/// The names of the live columns of table `relid`.
fn column_names(relid: Oid) -> TViewResult<BTreeSet<String>> {
    crate::utils::spi::strings(
        "SELECT attname::pg_catalog.text FROM pg_catalog.pg_attribute \
         WHERE attrelid OPERATOR(pg_catalog.=) $1 AND attnum OPERATOR(pg_catalog.>) 0 \
           AND NOT attisdropped",
        &[crate::utils::spi::oid(relid)],
    )
    .map(|names| names.into_iter().collect())
}

/// The identifiers the plan's expressions name bare: not in a string literal,
/// not a function's name (followed by `(`), not a type (after `::`), not part
/// of a qualified name (next to a `.`).
fn bare_names(texts: &[&str]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for text in texts {
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\'' {
                // A literal; '' is a quote inside it.
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\'' {
                        if chars.get(i + 1) == Some(&'\'') {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            let start = i;
            let name = if c == '"' {
                let at = text.char_indices().nth(i).map_or(text.len(), |(b, _)| b);
                if let Some(Ident::Name(n)) = identifier(&text[at..]) {
                    // Past the closing quote: each quote inside was doubled.
                    i += n.chars().count() + n.chars().filter(|&q| q == '"').count() + 2;
                    Some(n)
                } else {
                    i += 1;
                    None
                }
            } else if c.is_ascii_lowercase() || c == '_' {
                while i < chars.len()
                    && (chars[i].is_ascii_lowercase()
                        || chars[i].is_ascii_digit()
                        || chars[i] == '_'
                        || chars[i] == '$')
                {
                    i += 1;
                }
                Some(chars[start..i].iter().collect())
            } else {
                i += 1;
                None
            };
            let Some(name) = name else { continue };
            let before = start.checked_sub(1).map(|b| chars[b]);
            let typed = start >= 2 && chars[start - 2] == ':' && chars[start - 1] == ':';
            let after = chars[i..].iter().find(|c| !c.is_whitespace());
            let part_of_word = before.is_some_and(|b| b.is_alphanumeric() || b == '_' || b == '.');
            if !typed && !part_of_word && !matches!(after, Some('(' | '.')) {
                names.insert(name);
            }
        }
    }
    names
}

/// The virtual generated columns of table `relid`.
fn virtual_columns(relid: Oid) -> TViewResult<BTreeSet<i16>> {
    crate::utils::spi::one::<Vec<i16>>(
        "SELECT pg_catalog.array_agg(attnum) FROM pg_catalog.pg_attribute \
         WHERE attrelid OPERATOR(pg_catalog.=) $1 AND attgenerated OPERATOR(pg_catalog.=) 'v' \
           AND NOT attisdropped",
        &[crate::utils::spi::oid(relid)],
    )
    .map_err(|e| crate::utils::spi::catalog_error("Read the virtual columns of a table", &e))
    .map(|a| a.unwrap_or_default().into_iter().collect())
}

/// Every scan of a table in an EXPLAIN JSON plan.
fn collect_scans(node: &serde_json::Value, out: &mut Vec<Scan>) -> TViewResult<()> {
    match node {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_scans(item, out)?;
            }
        }
        serde_json::Value::Object(map) => {
            let field = |k: &str| map.get(k).and_then(serde_json::Value::as_str);
            if let (Some(schema), Some(relation), Some(alias)) =
                (field("Schema"), field("Relation Name"), field("Alias"))
            {
                let relid = crate::utils::spi::one::<Oid>(
                    "SELECT c.oid FROM pg_catalog.pg_class c \
                     JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace \
                     WHERE n.nspname OPERATOR(pg_catalog.=) $1 AND c.relname OPERATOR(pg_catalog.=) $2",
                    &[crate::utils::spi::text(schema), crate::utils::spi::text(relation)],
                )
                .map_err(|e| crate::utils::spi::catalog_error("Resolve a scanned table", &e))?
                .unwrap_or(pgrx::pg_sys::InvalidOid);
                // SAFETY: a syscache lookup by OID.
                let relkind = unsafe { pgrx::pg_sys::get_rel_relkind(relid) }.cast_unsigned();
                // Tables only: a scan of a function, a CTE or VALUES names none.
                if relkind != pgrx::pg_sys::RELKIND_VIEW {
                    let output: Vec<&str> = map
                        .get("Output")
                        .and_then(serde_json::Value::as_array)
                        .map_or_default(|o| {
                            o.iter().filter_map(serde_json::Value::as_str).collect()
                        });
                    // An index-only scan's physical target list is its index's columns.
                    let whole = match (field("Node Type"), field("Index Name")) {
                        (Some("Index Only Scan"), Some(index)) => {
                            index_columns(schema, index, alias)?
                        }
                        _ => every_column(relid, alias)?,
                    };
                    // Qualified, or bare in a plan of one range-table entry.
                    let prefix = format!("{}.", quote(alias));
                    let bare: Vec<&str> = whole
                        .iter()
                        .map(|c| c.strip_prefix(prefix.as_str()).unwrap_or(c))
                        .collect();
                    let physical = !output.is_empty() && (output == whole || output == bare);
                    let mut own = Vec::new();
                    for (key, value) in map {
                        if expression_key(key) && !(physical && key == "Output") {
                            strings_of(value, &mut own);
                        }
                    }
                    out.push(Scan {
                        relid,
                        relation: format!("{schema}.{relation}"),
                        alias: alias.to_string(),
                        physical,
                        own,
                    });
                }
            }
            for value in map.values() {
                collect_scans(value, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Every string of a plan: the expressions of its outputs and conditions, but
/// the output of a scan named in `physical`.
fn collect_texts<'a>(
    node: &'a serde_json::Value,
    physical: &BTreeSet<&str>,
    out: &mut Vec<&'a str>,
) {
    match node {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_texts(item, physical, out);
            }
        }
        serde_json::Value::Object(map) => {
            let whole_tuple = map
                .get("Alias")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|a| physical.contains(a))
                && map.contains_key("Relation Name");
            for (key, value) in map {
                if !(whole_tuple && key == "Output") {
                    collect_texts(value, physical, out);
                }
            }
        }
        serde_json::Value::String(s) => out.push(s),
        _ => {}
    }
}

/// The columns of index `index` in schema `schema` (its keys, then its `INCLUDE`
/// columns), as a plan prints them under the alias `alias`; empty when one is an
/// expression.
fn index_columns(schema: &str, index: &str, alias: &str) -> TViewResult<Vec<String>> {
    let prefix = quote(alias);
    crate::utils::spi::strings(
        "SELECT pg_catalog.quote_ident(a.attname) FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) i.indexrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace \
         CROSS JOIN LATERAL pg_catalog.unnest(i.indkey::pg_catalog.int2[]) WITH ORDINALITY k(attnum, ord) \
         JOIN pg_catalog.pg_attribute a ON a.attrelid OPERATOR(pg_catalog.=) i.indrelid \
          AND a.attnum OPERATOR(pg_catalog.=) k.attnum \
         WHERE n.nspname OPERATOR(pg_catalog.=) $1 AND c.relname OPERATOR(pg_catalog.=) $2 \
           AND i.indexprs IS NULL ORDER BY k.ord",
        &[crate::utils::spi::text(schema), crate::utils::spi::text(index)],
    )
    .map(|names| names.into_iter().map(|n| format!("{prefix}.{n}")).collect())
}

/// Every live column of table `relid`, in order, as a plan prints them under
/// the alias `alias`.
fn every_column(relid: Oid, alias: &str) -> TViewResult<Vec<String>> {
    let prefix = quote(alias);
    crate::utils::spi::strings(
        "SELECT pg_catalog.quote_ident(attname) FROM pg_catalog.pg_attribute \
         WHERE attrelid OPERATOR(pg_catalog.=) $1 AND attnum OPERATOR(pg_catalog.>) 0 \
           AND NOT attisdropped ORDER BY attnum",
        &[crate::utils::spi::oid(relid)],
    )
    .map(|names| names.into_iter().map(|n| format!("{prefix}.{n}")).collect())
}

/// `relid` and the tables it inherits from, nearest first.
fn ancestors(relid: Oid) -> TViewResult<Vec<Oid>> {
    crate::utils::spi::one::<Vec<Oid>>(
        "WITH RECURSIVE up(r, depth) AS ( \
             SELECT $1::pg_catalog.oid, 0 \
             UNION ALL SELECT i.inhparent, up.depth OPERATOR(pg_catalog.+) 1 \
                       FROM pg_catalog.pg_inherits i, up \
                       WHERE i.inhrelid OPERATOR(pg_catalog.=) up.r) \
         SELECT pg_catalog.array_agg(r ORDER BY depth) FROM up",
        &[crate::utils::spi::oid(relid)],
    )
    .map_err(|e| crate::utils::spi::catalog_error("Read the ancestors of a scanned table", &e))
    .map(Option::unwrap_or_default)
}

/// The attribute number of column `name` of table `relid`.
fn attnum_of(relid: Oid, name: &str) -> TViewResult<i16> {
    crate::utils::spi::one::<i16>(
        "SELECT attnum FROM pg_catalog.pg_attribute \
         WHERE attrelid OPERATOR(pg_catalog.=) $1 AND attname OPERATOR(pg_catalog.=) $2 \
           AND NOT attisdropped",
        &[crate::utils::spi::oid(relid), crate::utils::spi::text(name)],
    )
    .map_err(|e| crate::utils::spi::catalog_error("Number a scanned column", &e))?
    .ok_or_else(|| TViewError::CatalogError {
        operation: "Number a scanned column".to_string(),
        pg_error: format!("no column {name} in relation {relid:?}"),
    })
}

/// What the plan's expressions read of the scan named `alias`: whether a
/// whole row (`alias.*`), and the columns (`alias.column`).
fn reads_of(alias: &str, texts: &[&str]) -> (bool, BTreeSet<String>) {
    let quoted = quote(alias);
    let mut whole = false;
    let mut columns = BTreeSet::new();
    for text in texts {
        for prefix in [alias.to_string(), quoted.clone()] {
            let needle = format!("{prefix}.");
            let mut from = 0;
            while let Some(at) = text[from..].find(&needle) {
                let start = from + at;
                from = start + needle.len();
                // Not the tail of a longer name (`xi.` for alias `i`).
                let before = text[..start].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '"' || c == '.') {
                    continue;
                }
                match identifier(&text[from..]) {
                    Some(Ident::Star) => whole = true,
                    Some(Ident::Name(name)) => {
                        columns.insert(name);
                    }
                    None => {}
                }
            }
        }
    }
    (whole, columns)
}

enum Ident {
    Star,
    Name(String),
}

/// The identifier `text` starts with, as `PostgreSQL` prints it: `*`, a quoted
/// name (`""` for a quote) or a lower-case one.
fn identifier(text: &str) -> Option<Ident> {
    if text.starts_with('*') {
        return Some(Ident::Star);
    }
    if let Some(rest) = text.strip_prefix('"') {
        let mut name = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    name.push('"');
                } else {
                    return Some(Ident::Name(name));
                }
            } else {
                name.push(c);
            }
        }
        return None;
    }
    let name: String = text
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '$')
        .collect();
    (!name.is_empty()).then_some(Ident::Name(name))
}

/// `name` as `PostgreSQL` prints an identifier that needs quoting.
fn quote(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$');
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

#[cfg(test)]
mod tests {
    use super::bare_names;

    #[test]
    fn bare_names_skip_literals_functions_types_and_qualified_names() {
        let names = bare_names(&[
            "jsonb_build_object('id', id, 'it''s name', name)",
            "(status)::text = 'open'::text",
            "pg_catalog.upper(\"Odd\"\"Name\") AND c.fk_x = total",
        ]);
        let got: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(got, ["Odd\"Name", "id", "name", "status", "total"]);
    }
}
