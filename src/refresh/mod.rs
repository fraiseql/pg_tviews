//! Writing TVIEW rows: rows recomputed from the backing view by identity
//! (`recompute`), every row reconciled with it (`full`), and the direct patch of
//! a TVIEW's own columns (`direct`).

#[cfg(feature = "test-hooks")]
mod diag;
pub mod direct;
pub mod full;
pub mod recompute;
pub mod tiers;

pub use recompute::recompute;

pub(crate) use crate::queue::key::{key_array, key_cast, key_lookup, produced_keys};

use crate::catalog::KeyType;
use crate::queue::key::KeyValue;
use crate::utils::ident;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use std::fmt::Write as _;

/// Keys one refresh statement takes: a bulk change is written in batches of it.
pub const BATCH_KEYS: usize = 1_000;

/// The rows of a TVIEW a refresh touched, by the `pk_<entity>` values parents look
/// them up by (ADR 0169, D4).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Touched {
    /// Every row refreshed, before and after.
    pub pks: Vec<i64>,
    /// The rows that were not in the table before: a parent that embeds them
    /// through an inner join may be missing from its own table too.
    pub appeared: Vec<i64>,
}

impl Touched {
    pub fn extend(&mut self, other: Self) {
        self.pks.extend(other.pks);
        self.appeared.extend(other.appeared);
    }
}

/// What the refresh of `keys` touched: when the identity is `pk_<entity>`, the
/// keys themselves and the rows inserted; otherwise the rows' `pk_<entity>` before
/// the refresh (`before`) and those it wrote or deleted, of which the written ones
/// not there before appeared.
pub(crate) fn touched(
    meta: &crate::catalog::TviewMeta,
    keys: &[KeyValue],
    before: Vec<i64>,
    written: Written,
    deleted: Vec<i64>,
) -> Touched {
    if meta.identity.is_pk(meta.key_column()) {
        return Touched {
            // A key read off a column of another type (a domain, numeric) is text.
            pks: keys
                .iter()
                .filter_map(|k| match k {
                    KeyValue::Int(v) => Some(*v),
                    KeyValue::Text(t) => t.parse().ok(),
                })
                .collect(),
            appeared: written.inserted,
        };
    }
    let appeared: Vec<i64> = written
        .inserted
        .iter()
        .chain(&written.updated)
        .copied()
        .filter(|pk| !before.contains(pk))
        .collect();
    let mut pks = before;
    pks.extend(written.inserted);
    pks.extend(written.updated);
    pks.extend(deleted);
    pks.sort_unstable();
    pks.dedup();
    Touched { pks, appeared }
}

/// The `pk_<entity>` of the rows an upsert inserted and updated.
#[derive(Debug, Default)]
pub(crate) struct Written {
    pub inserted: Vec<i64>,
    pub updated: Vec<i64>,
}

/// Refuse a TVIEW whose backing view returns several rows for one key (ADR 0216),
/// among the rows `filter` selects (`$1`… bound to `args`): a key names one row,
/// and no path picks one of several. Nothing to check for a TVIEW whose
/// definition shows its key cannot repeat.
///
/// # Errors
/// [`TViewError::DuplicateKey`](crate::TViewError::DuplicateKey) for the first
/// such key, or the error of the query.
pub(crate) fn refuse_duplicate_keys(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    filter: &str,
    args: &[DatumWithOid],
) -> crate::TViewResult<()> {
    if !meta.plan.keys_may_repeat {
        return Ok(());
    }
    refuse_duplicate_keys_in(
        frame,
        &crate::utils::qualified_relname_from_oid(meta.tview_oid)?,
        &meta.identity.column,
        &crate::utils::qualified_relname_from_oid(meta.view_oid)?,
        filter,
        args,
    )
}

/// [`refuse_duplicate_keys`] for a TVIEW not registered yet: its table
/// `qualified_tv`, key column and backing view `qualified_view`.
///
/// # Errors
/// As [`refuse_duplicate_keys`].
pub(crate) fn refuse_duplicate_keys_in(
    frame: &crate::owner::OwnerFrame,
    qualified_tv: &str,
    key_column: &str,
    qualified_view: &str,
    filter: &str,
    args: &[DatumWithOid],
) -> crate::TViewResult<()> {
    let qi_key = ident::quoted(key_column);
    let sql = format!(
        "SELECT (SELECT {qi_key}::pg_catalog.text FROM {qualified_view} WHERE {filter} \
                 GROUP BY {qi_key} HAVING pg_catalog.count(*) > 1 LIMIT 1)"
    );
    let duplicate = crate::utils::spi::connect(|client| {
        crate::utils::spi::kept_select(frame, client, &sql, args)?
            .first()
            .get::<String>(1)
    })
    .map_err(|e| crate::utils::spi::error(&sql, &e))?;
    match duplicate {
        Some(key) => Err(crate::TViewError::DuplicateKey {
            tview: qualified_tv.to_string(),
            key_column: key_column.to_string(),
            key,
        }),
        None => Ok(()),
    }
}

/// Quoted, comma-separated column list of a refresh upsert (`INSERT INTO tv (…)`
/// and the matching `SELECT …`), so reserved-word and mixed-case columns work.
pub(crate) fn column_list(col_names: &[String]) -> String {
    col_names
        .iter()
        .map(|c| ident::quoted(c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `ON CONFLICT` action for a refresh upsert: `DO UPDATE SET <cols> = EXCLUDED.<cols>`
/// guarded by a comparison of the non-key columns.
///
/// The guard compares record images ([`rows_differ`]), with the operator and type
/// qualified. The flush runs under the owner's
/// `search_path = pg_catalog, pg_temp`, so a per-type `=` installed elsewhere
/// (ltree, citext, hstore) would not be found, and some types (json, point) have no
/// `=` at all. `*=` needs neither. The `::record` casts stop the parser from
/// expanding `ROW(..) op ROW(..)` into one per-column `*=`. Equality is binary: NULL
/// equals NULL, but citext `'A'` vs `'a'` or numeric `1.0` vs `1.00` count as changes,
/// which is what a materialized copy should record.
///
/// A recomputed row that equals the stored one gets no new tuple version, no index
/// entries and no dead tuple.
/// `key_col` is the conflict key (excluded from the SET list); target columns are
/// qualified with `qi_tv`, the quoted (schema-qualified) TVIEW table, because the
/// source relation is in scope too.
pub(crate) fn upsert_conflict_action(qi_tv: &str, col_names: &[String], key_col: &str) -> String {
    let cols: Vec<(String, String)> = col_names
        .iter()
        .filter(|c| c.as_str() != key_col)
        .map(|c| {
            let q = ident::quoted(c);
            let fresh = format!("EXCLUDED.{q}");
            (q, fresh)
        })
        .collect();
    if cols.is_empty() {
        return "DO NOTHING".to_string();
    }
    let set = cols
        .iter()
        .map(|(c, fresh)| format!("{c} = {fresh}"))
        .collect::<Vec<_>>()
        .join(", ");
    let stored: Vec<String> = cols.iter().map(|(c, _)| format!("{qi_tv}.{c}")).collect();
    let fresh: Vec<String> = cols.iter().map(|(_, fresh)| fresh.clone()).collect();
    // Mutant S31: a recomputed row never replaces the stored one.
    if crate::mutant::on("S31") {
        return format!("DO UPDATE SET {set} WHERE false");
    }
    format!("DO UPDATE SET {set} WHERE {}", rows_differ(&stored, &fresh))
}

/// `NOT (ROW(<stored>)::record *= ROW(<fresh>)::record)`: true when the two column
/// lists differ, compared as record images (see [`upsert_conflict_action`]).
///
/// Safe under the owner's `search_path = pg_catalog, pg_temp` for any column type,
/// including types whose `=` lives outside `pg_catalog` or that have none.
pub(crate) fn rows_differ(stored: &[String], fresh: &[String]) -> String {
    let equal = match crate::decide::noop_guard() {
        crate::decide::Equality::Binary => "OPERATOR(pg_catalog.*=)",
    };
    format!(
        "NOT (ROW({})::pg_catalog.record {equal} ROW({})::pg_catalog.record)",
        stored.join(", "),
        fresh.join(", ")
    )
}

/// What a refresh upsert's source produced, and what it wrote.
#[derive(Debug, Default)]
pub(crate) struct Produced {
    /// The identities of the rows the source produced, as text (none: the keys
    /// are gone from the view).
    pub keys: Vec<String>,
    /// The rows written.
    pub written: Written,
}

/// Where [`run_counted_upsert`] writes: the TVIEW's table, its column list,
/// and the statement's `ON CONFLICT` clause.
#[derive(Clone, Copy)]
pub(crate) struct UpsertInto<'a> {
    pub table: &'a str,
    pub columns: &'a str,
    pub conflict: &'a str,
}

/// How a refresh upsert refuses a key its source returns twice (ADR 0216): from
/// the rows it reads, writing none, so the view is read once. Only for a TVIEW
/// whose definition does not show its key determines its row
/// (`keys_may_repeat`): the check is SQL every write of the TVIEW pays. Where
/// the definition shows it, a second row for a key cannot come from the view;
/// should one come all the same, PostgreSQL's `ON CONFLICT` refuses the command
/// (21000, which `pg_tviews.test_diag_21000` explains), and nothing is written.
struct DuplicateCheck {
    /// The `dup` CTE, with its trailing comma, or nothing.
    cte: String,
    /// The INSERT's filter: no row when `dup` found a key.
    unless: &'static str,
    /// The duplicate key the statement returns, or NULL.
    key: &'static str,
}

impl DuplicateCheck {
    fn new(keys_may_repeat: bool, qi_key: &str) -> Self {
        if keys_may_repeat {
            Self {
                cte: format!(
                    "dup AS (SELECT {qi_key}::pg_catalog.text AS key FROM src \
                     GROUP BY {qi_key} HAVING pg_catalog.count(*) > 1 LIMIT 1), "
                ),
                unless: "WHERE NOT EXISTS (SELECT FROM dup)",
                key: "(SELECT key FROM dup)",
            }
        } else {
            Self {
                cte: String::new(),
                unless: "",
                key: "NULL::pg_catalog.text",
            }
        }
    }
}

/// Run `INSERT INTO qi_tv (col_list) <source_sql> ON CONFLICT (<conflict_key>) <action>`,
/// record the rows its no-op guard skipped and journal the
/// rows it inserted or updated.
///
/// The source runs once, in a CTE; the statement returns the identities
/// (`key_col`) of the rows the source produced and the `pk_<entity>` of each row
/// written, split into inserted (`xmax = 0`, a tiered TVIEW: no row of the
/// identity before) and updated. The skipped count is
/// added to `refresh_noop_skipped`. `old` holds the reference keys of the rows
/// [`lock_rows`] read; without it the statement reads them itself (a pre-image).
pub(crate) fn run_counted_upsert(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    into: &UpsertInto<'_>,
    source_sql: &str,
    args: &[DatumWithOid],
    old: Option<&crate::catalog::collections::OldKeys>,
) -> crate::TViewResult<Produced> {
    use crate::queue::log::{Change, Recorded, record};
    let UpsertInto {
        table: qi_tv,
        columns: col_list,
        conflict,
    } = *into;
    let entity = &meta.entity_name;
    let qi_pk = ident::quoted(meta.key_column());
    let qi_key = ident::quoted(&meta.identity.column);
    // Test builds can make the upsert write each row twice in one command, the
    // conflict `pg_tviews.test_diag_21000` reports (#278).
    #[cfg(feature = "test-hooks")]
    let insert_from = if crate::config::test_double_insert() {
        "(SELECT * FROM src UNION ALL SELECT * FROM src) src"
    } else {
        "src"
    };
    #[cfg(not(feature = "test-hooks"))]
    let insert_from = "src";
    let DuplicateCheck { cte, unless, key } =
        DuplicateCheck::new(meta.plan.keys_may_repeat, &qi_key);
    let TierUpsert {
        cte: tier_cte,
        column: tier_column,
        value: tier_value,
        inserted,
        promoted,
        oracle_pass: _oracle_pass,
    } = TierUpsert::new(meta, qi_tv, &qi_key)?;
    let sql = format!(
        "WITH src AS ({source_sql}), {cte}{tier_cte}\
         written AS (INSERT INTO {qi_tv} ({col_list}{tier_column}) \
                     SELECT {col_list}{tier_value} FROM {insert_from} \
                     {unless} \
                     {conflict} RETURNING {qi_pk}::pg_catalog.int8 AS k, {} AS i, {} AS r, \
                                          {inserted} AS inserted, \
                                          {qi_key}::pg_catalog.text AS key, {promoted} AS p) \
         SELECT (SELECT array_agg({qi_key}::pg_catalog.text) FROM src), \
                (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(k, i, inserted, r, key, p)) \
                 FROM written), {key}",
        meta.id_text(qi_tv),
        meta.reference_values(qi_tv, old.is_none())
    );
    let upsert = || {
        crate::utils::spi::connect_mut(|client| {
            let row = crate::utils::spi::kept_update(frame, client, &sql, args)?.first();
            Ok::<_, spi::Error>((
                row.get::<Vec<String>>(1)?,
                row.get::<pgrx::JsonB>(2)?,
                row.get::<String>(3)?,
            ))
        })
    };
    #[cfg(feature = "test-hooks")]
    let (keys, rows, duplicate) = diag::upsert(qi_tv, &qi_pk, source_sql, args, upsert)?;
    #[cfg(not(feature = "test-hooks"))]
    let (keys, rows, duplicate) = upsert()?;
    if let Some(key) = duplicate {
        return Err(crate::TViewError::DuplicateKey {
            tview: qi_tv.to_string(),
            key_column: meta.identity.column.clone(),
            key,
        });
    }
    let keys = keys.unwrap_or_default();
    let rows = match rows {
        Some(pgrx::JsonB(serde_json::Value::Array(rows))) => rows,
        _ => Vec::new(),
    };
    crate::stats::record_noop_skipped(entity, keys.len().saturating_sub(rows.len()) as u64);
    let mut written = Written::default();
    let mut created = Vec::new();
    let promotions = rows
        .iter()
        .filter(|row| row[5].as_bool() == Some(true))
        .count();
    crate::stats::add(entity, crate::stats::Counter::Promotions, promotions as u64);
    for row in rows {
        let (Some(pk), id, Some(inserted)) = (
            row[0].as_i64(),
            row[1].as_str().map(str::to_string),
            row[2].as_bool(),
        ) else {
            continue;
        };
        if inserted {
            written.inserted.push(pk);
            created.extend(row[4].as_str().map(str::to_string));
        } else {
            written.updated.push(pk);
        }
        let change = if inserted {
            Change::Inserted
        } else {
            Change::Updated
        };
        let references: Vec<Option<String>> = row[3]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let held = old.and_then(|o| o.get(&pk)).map(Vec::as_slice);
        record(Recorded::of(meta, pk, id, change, &references, held));
    }
    refuse_unlocked_creations(meta, qi_tv, &created)?;
    Ok(Produced { keys, written })
}

/// The parts of a refresh upsert placing a tiered TVIEW's rows (ADR 0318): the
/// cold rows the write leaves unsettled are deleted first (`promoted`), in the
/// statement that inserts them hot again; a settled cold row is written in
/// place, every other row hot. A promoted row counts as updated: its identity
/// stays. All empty for a plain TVIEW.
struct TierUpsert {
    cte: String,
    column: String,
    value: String,
    inserted: String,
    /// Whether a written row was promoted (its cold row deleted in the statement).
    promoted: String,
    /// Mutant T03's pass of the oracle, held while the statement runs.
    oracle_pass: Option<tiers::Moving>,
}

impl TierUpsert {
    fn new(
        meta: &crate::catalog::TviewMeta,
        qi_tv: &str,
        qi_key: &str,
    ) -> crate::TViewResult<Self> {
        let Some(settled) = tiers::Settled::of(meta)? else {
            return Ok(Self {
                cte: String::new(),
                column: String::new(),
                value: String::new(),
                inserted: "xmax = 0".to_string(),
                promoted: "false".to_string(),
                oracle_pass: None,
            });
        };
        let tier = tiers::tier_column();
        let data = ident::quoted("data");
        let (promoted_from, oracle_pass) = tiers::promoted_from(meta, qi_tv)?;
        Ok(Self {
            oracle_pass,
            cte: format!(
                "promoted AS (DELETE FROM {promoted_from} t USING src s \
                 WHERE t.{tier} OPERATOR(pg_catalog.=) 'c' \
                   AND t.{qi_key} OPERATOR(pg_catalog.=) s.{qi_key} AND NOT {} \
                 RETURNING t.{qi_key}), ",
                settled.sql(&format!("s.{data}"))
            ),
            column: format!(", {tier}"),
            value: format!(
                ", CASE WHEN {} AND EXISTS (SELECT FROM {qi_tv} c \
                   WHERE c.{qi_key} OPERATOR(pg_catalog.=) src.{qi_key} \
                     AND c.{tier} OPERATOR(pg_catalog.=) 'c') \
                   THEN 'c'::pg_catalog.\"char\" ELSE 'h'::pg_catalog.\"char\" END",
                settled.sql(&format!("src.{data}"))
            ),
            // A partitioned table has no xmax to read. A subquery reads the
            // table as the statement found it: a row no identity had is new; a
            // promoted row (its cold one was there) is not.
            promoted: format!(
                "EXISTS (SELECT FROM promoted p \
                 WHERE p.{qi_key} OPERATOR(pg_catalog.=) {qi_tv}.{qi_key})"
            ),
            inserted: format!(
                "NOT EXISTS (SELECT FROM {qi_tv} e \
                 WHERE e.{qi_key} OPERATOR(pg_catalog.=) {qi_tv}.{qi_key})"
            ),
        })
    }
}

/// A refresh creates a TVIEW row only under its key lock (ADR 0207): every other
/// transaction creating the same row waits for it, and one that finds the row
/// then locks it before computing ([`lock_rows`]). The found rows are locked, so
/// a row created without its lock is a defect.
///
/// # Errors
/// An internal error for a row created without its key lock.
fn refuse_unlocked_creations(
    meta: &crate::catalog::TviewMeta,
    qi_tv: &str,
    created: &[String],
) -> crate::TViewResult<()> {
    if created
        .iter()
        .all(|key| crate::concurrency::holds_new_key(meta.tview_oid, key))
    {
        return Ok(());
    }
    Err(crate::TViewError::CatalogError {
        operation: format!("Create a row of {qi_tv}"),
        pg_error: "the row was created without its key lock".to_string(),
    })
}

/// Lock the existing rows of `keys` in the TVIEW (in key order) before
/// recomputing them, then the keys of those it doesn't hold yet, then the rows
/// of those keys created in between, and return the rows' `pk_<entity>`. A
/// concurrent writer recomputing one of these rows, or creating it, is then
/// waited for here, and the recompute that follows, a new statement, sees what
/// it committed; without the lock it waited inside its own upsert and wrote a
/// document computed before that commit (ADR 0207).
pub(crate) fn lock_rows(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    qi_tv: &str,
    keys: &[KeyValue],
) -> crate::TViewResult<Locked> {
    if keys.is_empty() {
        return Ok(Locked::default());
    }
    let key_type = &meta.key_type;
    let qi_key = ident::quoted(&meta.identity.column);
    let qi_pk = ident::quoted(meta.key_column());
    // The reference keys the rows hold before the recompute: what the change
    // feed names as the collections a row leaves.
    let references = meta.publishes_collections();
    let sql = format!(
        "SELECT t.{qi_pk}::pg_catalog.int8 AS pk, t.{qi_key}::pg_catalog.text AS key, {} \
         FROM {qi_tv} t WHERE t.{qi_key} OPERATOR(pg_catalog.=) ANY({}) ORDER BY t.{qi_key} FOR UPDATE",
        meta.reference_keys("t"),
        key_cast(key_type, "$1", true)
    );
    let args = [key_array(key_type, keys)?];
    let (mut pks, held, mut old) = locked_rows(frame, &sql, &args, references)?;
    // As the identity's type writes them, as the rows found are compared:
    // the same uuid can be queued in another spelling.
    let keys: Vec<String> = match &key_type {
        KeyType::Int => keys.iter().map(ToString::to_string).collect(),
        KeyType::Text(_) => crate::utils::spi::strings(
            &format!(
                "SELECT k::pg_catalog.text FROM pg_catalog.unnest({}) k",
                key_cast(key_type, "$1", true)
            ),
            &args,
        )?,
    };
    let missing: Vec<String> = keys.into_iter().filter(|k| !held.contains(k)).collect();
    crate::concurrency::lock_new_keys(meta.tview_oid, &missing);
    // A cold row the write may promote is created again in `__hot`: under its
    // key lock too (ADR 0318).
    if meta.tiers.is_some() && !held.is_empty() {
        let cold = crate::utils::spi::strings(
            &format!(
                "SELECT t.{qi_key}::pg_catalog.text FROM {qi_tv} t \
                 WHERE t.{qi_key} OPERATOR(pg_catalog.=) ANY({}) \
                   AND t.{} OPERATOR(pg_catalog.=) 'c'",
                key_cast(key_type, "$1", true),
                tiers::tier_column()
            ),
            &args,
        )?;
        crate::concurrency::lock_new_keys(meta.tview_oid, &cold);
    }
    // A missing row another transaction created and committed since the first
    // statement, and a third one may hold now, is locked too, in a new
    // statement: the key lock only stops new creations of it. Without this the
    // upsert waits for that row's lock inside ON CONFLICT DO UPDATE and writes
    // what it computed before the wait.
    if !missing.is_empty() {
        let created: Vec<KeyValue> = missing.into_iter().map(KeyValue::Text).collect();
        let args = [key_array(key_type, &created)?];
        let (more, _, more_old) = locked_rows(frame, &sql, &args, references)?;
        pks.extend(more);
        old.extend(more_old);
    }
    Ok(Locked {
        pks,
        old: Some(old),
    })
}

/// The rows `sql` (from [`lock_rows`]) returns: their `pk_<entity>`, their keys
/// as text, and, for `references`, the reference keys they hold.
fn locked_rows(
    frame: &crate::owner::OwnerFrame,
    sql: &str,
    args: &[pgrx::datum::DatumWithOid<'_>],
    references: bool,
) -> crate::TViewResult<(
    Vec<i64>,
    std::collections::HashSet<String>,
    crate::catalog::collections::OldKeys,
)> {
    // Read-write: a read-only SPI call refuses FOR UPDATE.
    Ok(crate::utils::spi::connect_mut(|client| {
        let mut pks = Vec::new();
        let mut held = std::collections::HashSet::new();
        let mut old = crate::catalog::collections::OldKeys::new();
        for row in crate::utils::spi::kept_update(frame, client, sql, args)? {
            if let Some(pk) = row.get::<i64>(1)? {
                if references {
                    old.insert(pk, row.get::<Vec<Option<String>>>(3)?.unwrap_or_default());
                }
                pks.push(pk);
            }
            held.extend(row.get::<String>(2)?);
        }
        Ok::<_, spi::Error>((pks, held, old))
    })?)
}

/// Lock the existing rows of `keys` in `meta`'s TVIEW in key order, and read
/// `columns` (integer lookup columns) off the version locked, the latest
/// committed one, by `pk_<entity>`. A refresh that writes rows in several
/// statements (direct patches, grouped by shape, then recomputes) then takes
/// their row locks in the order every concurrent refresh does, so two of them
/// never wait for each other in a cycle (#263); and a patch written into a parent
/// can be checked against what the parent embeds now. A row being updated is
/// waited for in key order too.
///
/// # Errors
/// Returns an error if the rows cannot be locked.
pub(crate) fn lock_in_key_order(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    keys: &[KeyValue],
    columns: &[String],
) -> crate::TViewResult<std::collections::HashMap<i64, Vec<Option<i64>>>> {
    let key_type = &meta.key_type;
    let qi_tv = crate::utils::qualified_relname_from_oid(meta.tview_oid)?;
    let qi_key = ident::quoted(&meta.identity.column);
    let qi_pk = ident::quoted(meta.key_column());
    let mut read = String::new();
    for column in columns {
        let _ = write!(read, ", t.{}::pg_catalog.int8", ident::quoted(column));
    }
    let sql = format!(
        "SELECT t.{qi_pk}::pg_catalog.int8{read} FROM {qi_tv} t \
         WHERE t.{qi_key} OPERATOR(pg_catalog.=) ANY({}) ORDER BY t.{qi_key} FOR UPDATE",
        key_cast(key_type, "$1", true)
    );
    let args = [key_array(key_type, keys)?];
    // Read-write: a read-only SPI call refuses FOR UPDATE.
    let rows = crate::utils::spi::connect_mut(|client| {
        let mut rows = std::collections::HashMap::new();
        for row in crate::utils::spi::kept_update(frame, client, &sql, &args)? {
            let Some(pk) = row.get::<i64>(1)? else {
                continue;
            };
            let mut values = Vec::with_capacity(columns.len());
            for i in 0..columns.len() {
                values.push(row.get::<i64>(i + 2)?);
            }
            rows.insert(pk, values);
        }
        Ok::<_, spi::Error>(rows)
    })?;
    Ok(rows)
}

/// What [`lock_rows`] read of the rows it locked.
#[derive(Debug, Default)]
pub(crate) struct Locked {
    /// The existing rows' `pk_<entity>`.
    pub pks: Vec<i64>,
    /// Their reference keys, when the change feed names collections (empty
    /// otherwise); `None` when no key was given, so a recompute reads them
    /// itself.
    pub old: Option<crate::catalog::collections::OldKeys>,
}

/// Run `sql`, a write of `meta`'s TVIEW `RETURNING pk_<entity>::int8` and what
/// [`crate::catalog::TviewMeta::returned`] lists, journal each row it returns as
/// `change`, and return their `pk_<entity>`.
pub(crate) fn run_journaled(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    sql: &str,
    args: &[DatumWithOid],
    change: crate::queue::log::Change,
) -> crate::TViewResult<Vec<i64>> {
    let written = crate::utils::spi::connect_mut(|client| {
        let mut out = Vec::new();
        for row in crate::utils::spi::kept_update(frame, client, sql, args)? {
            let pk: Option<i64> = row.get(1)?;
            let id: Option<String> = row.get(2)?;
            let references: Option<Vec<Option<String>>> = row.get(3)?;
            if let Some(pk) = pk {
                out.push((pk, id, references.unwrap_or_default()));
            }
        }
        Ok::<_, spi::Error>(out)
    })?;
    Ok(written
        .into_iter()
        .map(|(pk, id, references)| {
            crate::queue::log::record(crate::queue::log::Recorded::of(
                meta,
                pk,
                id,
                change,
                &references,
                None,
            ));
            pk
        })
        .collect())
}

/// [`run_journaled`] for a DELETE: the `pk_<entity>` of the rows it removed.
pub(crate) fn run_journaled_delete(
    frame: &crate::owner::OwnerFrame,
    meta: &crate::catalog::TviewMeta,
    sql: &str,
    args: &[DatumWithOid],
) -> crate::TViewResult<Vec<i64>> {
    run_journaled(frame, meta, sql, args, crate::queue::log::Change::Deleted)
}

#[cfg(test)]
mod tests {
    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn duplicate_check_runs_only_where_keys_may_repeat() {
        let check = super::DuplicateCheck::new(true, r#""pk_post""#);
        assert_eq!(
            (check.cte.as_str(), check.unless, check.key),
            (
                r#"dup AS (SELECT "pk_post"::pg_catalog.text AS key FROM src GROUP BY "pk_post" HAVING pg_catalog.count(*) > 1 LIMIT 1), "#,
                "WHERE NOT EXISTS (SELECT FROM dup)",
                "(SELECT key FROM dup)"
            )
        );
        let none = super::DuplicateCheck::new(false, r#""pk_post""#);
        assert_eq!(
            (none.cte.as_str(), none.unless, none.key),
            ("", "", "NULL::pg_catalog.text")
        );
    }

    #[test]
    fn conflict_action_guards_every_non_key_column() {
        assert_eq!(
            super::upsert_conflict_action(
                r#""app"."tv_post""#,
                &cols(&["pk_post", "id", "data"]),
                "pk_post"
            ),
            r#"DO UPDATE SET "id" = EXCLUDED."id", "data" = EXCLUDED."data" WHERE NOT (ROW("app"."tv_post"."id", "app"."tv_post"."data")::pg_catalog.record OPERATOR(pg_catalog.*=) ROW(EXCLUDED."id", EXCLUDED."data")::pg_catalog.record)"#
        );
    }

    #[test]
    fn conflict_action_single_column_compares_one_column_records() {
        assert_eq!(
            super::upsert_conflict_action(r#""tv_x""#, &cols(&["pk_x", "data"]), "pk_x"),
            r#"DO UPDATE SET "data" = EXCLUDED."data" WHERE NOT (ROW("tv_x"."data")::pg_catalog.record OPERATOR(pg_catalog.*=) ROW(EXCLUDED."data")::pg_catalog.record)"#
        );
    }

    #[test]
    fn conflict_action_quotes_reserved_and_mixed_case_columns() {
        assert_eq!(
            super::upsert_conflict_action(r#""tv_x""#, &cols(&["pk_x", "order", "Label"]), "pk_x"),
            r#"DO UPDATE SET "order" = EXCLUDED."order", "Label" = EXCLUDED."Label" WHERE NOT (ROW("tv_x"."order", "tv_x"."Label")::pg_catalog.record OPERATOR(pg_catalog.*=) ROW(EXCLUDED."order", EXCLUDED."Label")::pg_catalog.record)"#
        );
    }

    #[test]
    fn rows_differ_compares_record_images_qualified() {
        assert_eq!(
            super::rows_differ(&cols(&["t.a", "t.b"]), &cols(&["v.a", "v.b"])),
            "NOT (ROW(t.a, t.b)::pg_catalog.record OPERATOR(pg_catalog.*=) ROW(v.a, v.b)::pg_catalog.record)"
        );
    }

    #[test]
    fn column_list_quotes_every_column() {
        assert_eq!(
            super::column_list(&cols(&["pk_x", "order", "Label", "a\"b"])),
            r#""pk_x", "order", "Label", "a""b""#
        );
    }

    #[test]
    fn key_cast_binds_int8_or_text_cast_to_the_type() {
        use crate::catalog::KeyType;
        assert_eq!(
            super::key_cast(&KeyType::Int, "$1", true),
            "$1::pg_catalog.int8[]"
        );
        assert_eq!(
            super::key_cast(&KeyType::Int, "$2", false),
            "$2::pg_catalog.int8"
        );
        let uuid = KeyType::Text("pg_catalog.uuid".into());
        assert_eq!(
            super::key_cast(&uuid, "$1", true),
            "$1::pg_catalog.text[]::pg_catalog.uuid[]"
        );
        assert_eq!(
            super::key_cast(&uuid, "$1", false),
            "$1::pg_catalog.text::pg_catalog.uuid"
        );
    }

    #[test]
    fn shaped_identity_keys_cast_each_element() {
        use crate::catalog::KeyType;
        // A cast of the whole array (`ARRAY[…]::text[]::uuid[]`) is an
        // ArrayCoerceExpr, which a generic plan estimates as ten keys (#235).
        let uuid = KeyType::Text("pg_catalog.uuid".into());
        let rhs = crate::utils::spi::shaped_rhs(2, 1, |p| super::key_cast(&uuid, p, false));
        assert_eq!(
            rhs,
            "ANY (ARRAY[$1::pg_catalog.text::pg_catalog.uuid, $2::pg_catalog.text::pg_catalog.uuid])"
        );
        for width in crate::utils::spi::SHAPES {
            for key_type in [KeyType::Int, uuid.clone()] {
                let rhs = crate::utils::spi::shaped_rhs(width, 1, |p| {
                    super::key_cast(&key_type, p, false)
                });
                assert!(!rhs.contains("]::"), "{rhs}");
            }
        }
    }

    #[test]
    fn conflict_action_key_only_does_nothing() {
        assert_eq!(
            super::upsert_conflict_action(r#""tv_x""#, &cols(&["pk_x"]), "pk_x"),
            "DO NOTHING"
        );
    }
}
