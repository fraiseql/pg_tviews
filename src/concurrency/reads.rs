//! The read sets of a TVIEW's mapped tables, rendered for its keys: the values
//! a refresh of those keys locks (ADR 0207).

use crate::TViewResult;
use crate::lineage::{KeyMapping, Placeholder, ReadSet};
use crate::queue::key::KeyValue;
use pgrx::pg_sys::Oid;

thread_local! {
    /// `(entity, relid, attnum)` → the rendered read-set query (`None`: a
    /// relation is gone).
    static READ_SETS: crate::cache::Memo<(String, u32, i16), Option<String>> =
        crate::cache::Memo::new();
}

/// The query of `set`, a read set of `entity`'s mapping of `mapping`, with the
/// current names of what it reads and its keys compared with `keys` (cached
/// until a relation it reads changes). `None` when a relation it reads is gone,
/// or the set locks the whole table.
///
/// # Errors
/// Returns an error if the names cannot be read.
pub fn rendered(
    entity: &str,
    mapping: &KeyMapping,
    set: &ReadSet,
    keys: &str,
) -> TViewResult<Option<String>> {
    let Some(template) = &set.sql else {
        return Ok(None);
    };
    let key = (entity.to_string(), mapping.relid, set.attnum);
    let sql = if let Some(sql) = READ_SETS.with(|m| m.get(&key)) {
        sql
    } else {
        let sql = crate::lineage::render_template(template)
            .map_err(|e| crate::utils::spi::error(template, &e))?;
        let relids: Vec<Oid> = crate::lineage::template_placeholders(template)
            .into_iter()
            .map(|p| match p {
                Placeholder::Relation(r) | Placeholder::Column(r, _) => Oid::from(r),
            })
            .collect();
        crate::cache::watch(&relids);
        READ_SETS.with(|m| m.insert(key, sql.clone()));
        sql
    };
    Ok(sql.map(|sql| sql.replace("ANY ($1)", keys)))
}

/// Refresh side: before `meta`'s rows `keys` are computed, lock (shared) every
/// value they read along their join paths: the read sets of the tables its
/// mappings join, and the keys of the rows of the TVIEWs it embeds (read from
/// its backing view, since a row not stored yet has none). With the intent lock
/// on the TVIEW, which a write refreshing the whole TVIEW conflicts with. Run as
/// the TVIEW's owner, before the rows are locked and computed. The values are
/// locked only once the transaction changed a link
/// ([`super::links_changed`]); the intent lock always. One pass
/// ([`super::take`]).
///
/// # Errors
/// Returns an error if a read-set query fails.
pub fn lock_read_set(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    keys: &[KeyValue],
) -> TViewResult<()> {
    let mut pass = super::Pass::default();
    read_set(frame, meta, keys, &mut pass)?;
    super::take(&pass);
    Ok(())
}

/// Add to `pass` the locks [`lock_read_set`] takes for `meta`'s rows `keys`, its
/// queries run in `frame`, the frame of the TVIEW's owner.
///
/// # Errors
/// Returns an error if a read-set query fails, or `frame` is not the owner's.
pub fn read_set(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    keys: &[KeyValue],
    pass: &mut super::Pass,
) -> TViewResult<()> {
    use super::{LockTarget, Side};
    frame.require_owner_of(meta.tview_oid)?;
    let Some(lookup) = crate::queue::key::key_lookup(&meta.key_type, keys)? else {
        return Ok(());
    };
    pass.intent(meta.tview_oid.to_u32(), Side::Refresh);
    // A transaction that changed no link computes rows from links every
    // transaction sees committed: a writer of a value they read finds them, and
    // the row locks order the two refreshes. Locking the values too would only
    // make two such writers wait for each other in a cycle (#263).
    if !super::links_changed() {
        return Ok(());
    }
    let entity = meta.entity_name.as_str();
    // Each read set's query, run as one statement: (target, query, its lock
    // value of `v`).
    let mut sets: Vec<(LockTarget, String, String)> = Vec::new();
    for mapping in &meta.plan.tables {
        for set in &mapping.reads {
            let value = if set.attnum == 0 {
                None
            } else {
                super::lock_value(mapping.relid, set.attnum)?
            };
            let (Some(sql), Some(value)) = (rendered(entity, mapping, set, &lookup.rhs)?, value)
            else {
                // No equality to lock by, or a relation or column it reads is gone.
                pass.relation(mapping.relid, Side::Refresh);
                continue;
            };
            let target = LockTarget {
                relid: mapping.relid,
                attnums: vec![set.attnum],
            };
            sets.push((target, sql, value.of("v")));
        }
    }
    for embed in &meta.plan.embeds {
        let Some(child) = crate::catalog::TviewMeta::load_by_entity(&embed.entity)? else {
            continue;
        };
        if let Some(sql) = embed_keys_sql(meta, &embed.lookups, &lookup.rhs)? {
            sets.push((
                super::embedded_keys_target(child.tview_oid),
                sql,
                "v".to_string(),
            ));
        }
    }
    if sets.is_empty() {
        return Ok(());
    }
    let sql = sets
        .iter()
        .enumerate()
        .map(|(i, (_, query, value))| format!("SELECT {i}, {value} FROM ({query}) s{i}(v)"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let mut values: Vec<Vec<String>> = vec![Vec::new(); sets.len()];
    for row in crate::utils::spi::kept_rows(frame, &sql, &lookup.args, lookup.plan)? {
        if let [Some(i), Some(value)] = row.as_slice()
            && let Ok(i) = i.parse::<usize>()
            && let Some(set) = values.get_mut(i)
        {
            set.push(value.clone());
        }
    }
    for ((target, _, _), values) in sets.iter().zip(values) {
        pass.values(target, Side::Refresh, &values);
    }
    Ok(())
}

/// The relations a computation of every row of `meta` (a full refresh, a
/// rebuild, a fill) locks whole on the refresh side: every table its mappings
/// join and every TVIEW it embeds.
///
/// # Errors
/// Returns an error if an embedded TVIEW's catalog row cannot be read.
pub(crate) fn whole_read_set(meta: &crate::catalog::TviewMeta) -> TViewResult<Vec<u32>> {
    let mut relids: Vec<u32> = meta
        .plan
        .tables
        .iter()
        .filter(|m| !m.reads.is_empty())
        .map(|m| m.relid)
        .collect();
    for embed in &meta.plan.embeds {
        if let Some(child) = crate::catalog::TviewMeta::load_by_entity(&embed.entity)? {
            relids.push(child.tview_oid.to_u32());
        }
    }
    Ok(relids)
}

/// Refresh side, for a computation of every row of `meta`: its
/// [`whole_read_set`], locked whole.
///
/// # Errors
/// Returns an error if an embedded TVIEW's catalog row cannot be read.
pub fn lock_whole_read_set(meta: &crate::catalog::TviewMeta) -> TViewResult<()> {
    for relid in whole_read_set(meta)? {
        super::lock_relation(relid, super::Side::Refresh);
    }
    Ok(())
}

/// Before a write refreshes every row of `meta`: the caller must be able to
/// lock its [`whole_read_set`] itself, that is write each relation of it,
/// unless it has the privileges of the TVIEW's owner. A whole-relation lock
/// blocks every writer of the relation to the end of the transaction, which a
/// role that may not write it could not cause otherwise. Checked before any
/// lock is taken.
///
/// # Errors
/// [`crate::TViewError::PermissionDenied`] naming the first relation the
/// caller may not write; an error reading the catalog.
pub fn require_may_lock_whole_read_set(meta: &crate::catalog::TviewMeta) -> TViewResult<()> {
    let caller = crate::owner::Owner::of_role(crate::owner::caller());
    if caller.has_privileges_of(crate::owner::Owner::of_tview(meta)?) {
        return Ok(());
    }
    let Some(relid) = whole_read_set(meta)?
        .into_iter()
        .find(|&relid| !super::may_write(relid, caller.oid()))
    else {
        return Ok(());
    };
    let tview = crate::utils::qualified_relname_from_oid(meta.tview_oid)?;
    let relation = crate::utils::qualified_relname_from_oid(pgrx::pg_sys::Oid::from(relid))?;
    Err(crate::TViewError::PermissionDenied {
        reason: format!(
            "TVIEW {tview} refreshes in full on this write, which locks {relation} as a whole, \
             and the current role may not write {relation}: grant it INSERT or UPDATE on \
             {relation}, or write as the TVIEW's owner"
        ),
    })
}

/// `SELECT DISTINCT <lookup>::text FROM <backing view> WHERE <identity> = <keys>`,
/// one per lookup column, combined with `UNION`; `None` without lookups.
fn embed_keys_sql(
    meta: &crate::catalog::TviewMeta,
    lookups: &[String],
    keys: &str,
) -> TViewResult<Option<String>> {
    if lookups.is_empty() {
        return Ok(None);
    }
    let view = crate::utils::qualified_relname_from_oid(meta.view_oid)?;
    let identity = crate::utils::ident::quoted(&meta.identity.column);
    Ok(Some(
        lookups
            .iter()
            .map(|lookup| {
                let lookup = crate::utils::ident::quoted(lookup);
                format!(
                    "SELECT DISTINCT {lookup}::pg_catalog.text FROM {view} \
                     WHERE {identity} OPERATOR(pg_catalog.=) {keys} AND {lookup} IS NOT NULL"
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION "),
    ))
}
