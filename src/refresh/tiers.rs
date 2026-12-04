//! The write path of a tiered TVIEW (ADR 0318 "Writes"): which tier a written
//! row belongs in. A row's tier follows its document: a cold row whose document
//! is no longer settled moves to hot in the write's transaction (a promotion); a
//! settled cold row is written in place; every other row is hot. Rows move from
//! hot to cold only by `pg_tviews_move_settled`. No statement changes
//! `tviews_tier` in an `UPDATE`: a row changes tier by `DELETE` + `INSERT`.

use crate::TViewResult;
use crate::catalog::{TIER_COLUMN, TviewMeta};
use crate::utils::{ident, quote_literal};
use serde_json::Value;

/// A tiered TVIEW's `settled` conditions, all of which make a row settled: the
/// text at each path of `data` is one of its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    conditions: Vec<(Vec<String>, Vec<String>)>,
}

impl Settled {
    /// `meta`'s conditions; `None` for a plain TVIEW.
    ///
    /// # Errors
    /// The stored conditions do not decode.
    pub fn of(meta: &TviewMeta) -> TViewResult<Option<Self>> {
        meta.tiers
            .as_ref()
            .map(|tiers| {
                Self::decode(tiers).ok_or_else(|| crate::TViewError::CatalogError {
                    operation: format!("Read the tiers of tv_{}", meta.entity_name),
                    pg_error: format!("the stored settled conditions do not decode: {tiers}"),
                })
            })
            .transpose()
    }

    /// The conditions stored as `tiers` (`{"settled": […]}`).
    #[must_use]
    pub fn from_stored(tiers: &Value) -> Option<Self> {
        Self::decode(tiers)
    }

    /// What a fill writes to the tier column of a row whose document is `data`:
    /// a fill places every row by its document, the settled ones cold (a fill
    /// is no write: nothing waits for a demotion).
    #[must_use]
    pub fn placed(&self, data: &str) -> String {
        format!(
            "CASE WHEN {} THEN 'c'::pg_catalog.\"char\" ELSE 'h'::pg_catalog.\"char\" END",
            self.sql(data)
        )
    }

    fn decode(tiers: &Value) -> Option<Self> {
        let conditions = tiers
            .get("settled")?
            .as_array()?
            .iter()
            .map(|c| {
                let path = c
                    .get("path")?
                    .as_str()?
                    .split('.')
                    .map(str::to_string)
                    .collect();
                let values = c
                    .get("in")?
                    .as_array()?
                    .iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()?;
                Some((path, values))
            })
            .collect::<Option<Vec<_>>>()?;
        (!conditions.is_empty()).then_some(Self { conditions })
    }

    /// Whether the document `data` (an SQL expression of type jsonb) is
    /// settled: never NULL, so `NOT` of it is the not-settled test.
    #[must_use]
    pub fn sql(&self, data: &str) -> String {
        let each: Vec<String> = self
            .conditions
            .iter()
            .map(|(path, values)| {
                let path = path
                    .iter()
                    .map(|s| quote_literal(s))
                    .collect::<Vec<_>>()
                    .join(", ");
                let values = values
                    .iter()
                    .map(|v| quote_literal(v))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "COALESCE(({data} OPERATOR(pg_catalog.#>>) \
                     ARRAY[{path}]::pg_catalog.text[]) OPERATOR(pg_catalog.=) \
                     ANY (ARRAY[{values}]::pg_catalog.text[]), false)"
                )
            })
            .collect();
        format!("({})", each.join(" AND "))
    }
}

/// Promote the rows among `pks` of `meta`'s TVIEW that are cold and no longer
/// settled after an in-place patch: `DELETE` from the parent and `INSERT` into it
/// hot, under their row locks (the patch holds them) and their key locks. Both
/// statements name the parent: a TVIEW reading this one sees them. Returns how
/// many moved; none for a plain TVIEW.
///
/// # Errors
/// What the statements return.
pub fn promote(
    frame: &crate::owner::OwnerFrame,
    meta: &TviewMeta,
    pks: &[i64],
) -> TViewResult<usize> {
    let Some(settled) = Settled::of(meta)? else {
        return Ok(0);
    };
    if pks.is_empty() {
        return Ok(0);
    }
    let qi_tv = crate::utils::qualified_relname_from_oid(meta.tview_oid)?;
    let qi_pk = ident::quoted(meta.key_column());
    let qi_key = ident::quoted(&meta.identity.column);
    let tier = tier_column();
    let unsettled = format!(
        "t.{qi_pk} OPERATOR(pg_catalog.=) ANY ($1::pg_catalog.int8[]) \
         AND t.{tier} OPERATOR(pg_catalog.=) 'c' AND NOT {}",
        settled.sql("t.data")
    );
    let args = [crate::utils::spi::int8_array(pks.to_vec())];
    let keys: Vec<String> = crate::utils::spi::kept_rows(
        frame,
        &format!("SELECT t.{qi_key}::pg_catalog.text FROM {qi_tv} t WHERE {unsettled} ORDER BY 1"),
        &args,
        crate::utils::spi::Plan::Generic,
    )?
    .into_iter()
    .filter_map(|row| row.into_iter().next().flatten())
    .collect();
    if keys.is_empty() {
        return Ok(0);
    }
    crate::concurrency::lock_new_keys(meta.tview_oid, &keys);
    let columns = super::column_list(&meta.view_columns);
    // Mutants T01 and T02 break the two rules the test builds' oracles check,
    // spelled so the static checks cannot see them: T01 deletes from the cold
    // partition by name, T02 moves the rows with an UPDATE of their tier.
    let mut target = qi_tv.clone();
    if crate::mutant::on("T01") {
        let partition = crate::catalog::queries::partition_of(meta.tview_oid, 'c')?
            .map(crate::utils::qualified_relname_from_oid)
            .transpose()?;
        target = partition.unwrap_or(target);
    }
    if crate::mutant::on("T02") {
        let column = tier;
        return Ok(crate::utils::spi::kept_rows(
            frame,
            &format!("UPDATE {qi_tv} t SET {column} = 'h' WHERE {unsettled} RETURNING 1"),
            &args,
            crate::utils::spi::Plan::Generic,
        )?
        .len());
    }
    let moved = crate::utils::spi::kept_rows(
        frame,
        &format!(
            "WITH moved AS (DELETE FROM {target} t WHERE {unsettled} RETURNING t.*) \
             INSERT INTO {qi_tv} ({columns}, {tier}) \
             SELECT {columns}, 'h'::pg_catalog.\"char\" FROM moved \
             RETURNING 1"
        ),
        &args,
        crate::utils::spi::Plan::Generic,
    )?;
    crate::stats::add(
        &meta.entity_name,
        crate::stats::Counter::Promotions,
        moved.len() as u64,
    );
    Ok(moved.len())
}

thread_local! {
    /// A move of settled rows is running: its statements name the partitions.
    static MOVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a move of settled rows is running (the one write naming a tier
/// partition): test builds check every other write names the TVIEW's table.
#[cfg(feature = "test-hooks")]
#[must_use]
pub fn moving() -> bool {
    MOVING.with(std::cell::Cell::get)
}

/// While alive, a move is running; dropped, also when an error unwinds past
/// it (a caught one included), it is not.
pub(crate) struct Moving;

impl Moving {
    pub(crate) fn begin() -> Self {
        MOVING.with(|m| m.set(true));
        Self
    }
}

impl Drop for Moving {
    fn drop(&mut self) {
        MOVING.with(|m| m.set(false));
    }
}

/// Move up to `max_rows` settled rows of `meta`'s TVIEW from `__hot` to
/// `__cold`, in identity order, as its owner, and return how many moved (ADR 0318
/// "Demotion"). A row another transaction holds, or a key it holds the creation
/// lock of, is skipped: the move never waits for a writer. A move does not
/// change a row's content: the statements name the partitions, so no trigger
/// on the TVIEW's table fires (a TVIEW reading this one does not recompute),
/// and it publishes nothing and counts as no write. An invalid TVIEW (marked,
/// or reading an invalid one) is not moved.
///
/// # Errors
/// What the statements return.
pub fn move_settled(meta: &TviewMeta, max_rows: i64) -> TViewResult<i64> {
    let Some(settled) = Settled::of(meta)? else {
        return Ok(0);
    };
    let entity = &meta.entity_name;
    if !crate::invalid::marks_of(entity)?.is_empty()
        || crate::invalid::derived()?.contains_key(entity)
    {
        return Ok(0);
    }
    let partition = |tier: char| -> TViewResult<String> {
        let oid =
            crate::catalog::queries::partition_of(meta.tview_oid, tier)?.ok_or_else(|| {
                crate::TViewError::WrongState {
                    reason: format!("tiered TVIEW tv_{entity} has lost a partition"),
                }
            })?;
        crate::utils::qualified_relname_from_oid(oid)
    };
    let qi_key = ident::quoted(&meta.identity.column);
    let tier = tier_column();
    let columns = super::column_list(&meta.view_columns);
    let is_settled = settled.sql("t.data");
    crate::owner::AsOwner::run(crate::owner::Owner::of_tview(meta)?, |frame| {
        frame.require_owner_of(meta.tview_oid)?;
        // A full refresh rewrites the rows the move would hold: the move skips
        // the TVIEW while one runs, and one waits for the move. First, before
        // anything opens the partitions (a rebuild holds them under TRUNCATE).
        if !crate::concurrency::try_lock_refresh_intent(meta.tview_oid.to_u32()) {
            return Ok(0);
        }
        let (hot, cold) = (partition('h')?, partition('c')?);
        let candidates: Vec<String> = crate::utils::spi::kept_rows(
            frame,
            &format!(
                "SELECT t.{qi_key}::pg_catalog.text FROM {hot} t WHERE {is_settled} \
                 ORDER BY t.{qi_key} LIMIT $1 FOR UPDATE SKIP LOCKED"
            ),
            &[crate::utils::spi::int8(max_rows)],
            crate::utils::spi::Plan::Generic,
        )?
        .into_iter()
        .filter_map(|row| row.into_iter().next().flatten())
        .collect();
        let keys = crate::concurrency::try_lock_new_keys(meta.tview_oid, &candidates);
        if keys.is_empty() {
            return Ok(0);
        }
        let keys: Vec<crate::queue::key::KeyValue> = keys
            .into_iter()
            .map(crate::queue::key::KeyValue::Text)
            .collect();
        let _moving = Moving::begin();
        let moved = crate::utils::spi::kept_rows(
            frame,
            &format!(
                "WITH moved AS (DELETE FROM {hot} t \
                     WHERE t.{qi_key} OPERATOR(pg_catalog.=) ANY({}) AND {is_settled} \
                     RETURNING t.*) \
                 INSERT INTO {cold} ({columns}, {tier}) \
                 SELECT {columns}, 'c'::pg_catalog.\"char\" FROM moved ORDER BY {qi_key} \
                 RETURNING 1",
                super::key_cast(&meta.key_type, "$1", true)
            ),
            &[super::key_array(&meta.key_type, &keys)?],
            crate::utils::spi::Plan::Generic,
        )?;
        crate::stats::add(
            &meta.entity_name,
            crate::stats::Counter::Demotions,
            moved.len() as u64,
        );
        Ok(i64::try_from(moved.len()).unwrap_or(i64::MAX))
    })
}

/// How many identities of tiered TVIEW `meta` have a row in both tiers: an
/// anti-join from the hot partition probing the cold one's primary key, as the
/// owner. Zero when a partition is missing (`tier_partitions` reports that).
///
/// # Errors
/// The catalog or the table cannot be read.
pub fn identities_in_both(meta: &TviewMeta) -> TViewResult<i64> {
    let (Some(hot), Some(cold)) = (
        crate::catalog::queries::partition_of(meta.tview_oid, 'h')?,
        crate::catalog::queries::partition_of(meta.tview_oid, 'c')?,
    ) else {
        return Ok(0);
    };
    let (hot, cold) = (
        crate::utils::qualified_relname_from_oid(hot)?,
        crate::utils::qualified_relname_from_oid(cold)?,
    );
    let qi_key = ident::quoted(&meta.identity.column);
    crate::owner::AsOwner::run(crate::owner::Owner::of_tview(meta)?, |_frame| {
        Ok(crate::utils::spi::one::<i64>(
            &format!(
                "SELECT pg_catalog.count(*) FROM {hot} h WHERE EXISTS \
                 (SELECT FROM {cold} c WHERE c.{qi_key} OPERATOR(pg_catalog.=) h.{qi_key})"
            ),
            &[],
        )?
        .unwrap_or(0))
    })
}

/// `tviews_tier`, quoted.
#[must_use]
pub fn tier_column() -> String {
    ident::quoted(TIER_COLUMN)
}

/// A TVIEW's rows per tier as `tviews.stats` shows them: NULL but for a
/// tiered TVIEW. The row counts are the partitions' planner estimates (NULL
/// before the first ANALYZE or VACUUM); the settled hot rows, the move's
/// backlog, are counted, for a caller with its owner's privileges only.
#[derive(Debug, Default)]
pub struct Sizes {
    pub tiered: bool,
    pub rows_hot: Option<i64>,
    pub rows_cold: Option<i64>,
    pub settled_hot: Option<i64>,
}

/// [`Sizes`] of `entity`'s TVIEW; empty when it cannot be read.
#[must_use]
pub fn sizes(entity: &str) -> Sizes {
    let Ok(Some(meta)) = TviewMeta::load_by_entity(entity) else {
        return Sizes::default();
    };
    let Ok(Some(settled)) = Settled::of(&meta) else {
        return Sizes::default();
    };
    let estimate = |tier: char| {
        let partition = crate::catalog::queries::partition_of(meta.tview_oid, tier).ok()??;
        let tuples = crate::utils::spi::one::<f32>(
            "SELECT reltuples FROM pg_catalog.pg_class WHERE oid OPERATOR(pg_catalog.=) $1",
            &[crate::utils::spi::oid(partition)],
        )
        .ok()??;
        // Reason: an estimate, never above the 2^63 rows a table can hold
        #[allow(clippy::cast_possible_truncation)]
        (tuples >= 0.0).then(|| tuples.round() as i64)
    };
    let settled_hot = (|| {
        let owner = crate::owner::relation_owner(meta.tview_oid).ok()?;
        // SAFETY: a role membership check by OID.
        if !unsafe { pgrx::pg_sys::has_privs_of_role(pgrx::pg_sys::GetUserId(), owner) } {
            return None;
        }
        let hot = crate::catalog::queries::partition_of(meta.tview_oid, 'h').ok()??;
        let hot = crate::utils::qualified_relname_from_oid(hot).ok()?;
        crate::owner::AsOwner::run(crate::owner::Owner::of_tview(&meta).ok()?, |_frame| {
            crate::utils::spi::one::<i64>(
                &format!(
                    "SELECT pg_catalog.count(*) FROM {hot} t WHERE {}",
                    settled.sql("t.data")
                ),
                &[],
            )
        })
        .ok()?
    })();
    Sizes {
        tiered: true,
        rows_hot: estimate('h'),
        rows_cold: estimate('c'),
        settled_hot,
    }
}

/// Mutant T03: the recompute's promotion deletes a tiered TVIEW's cold rows
/// from its cold partition by name, past the test builds' oracle, so a TVIEW
/// reading it misses the deletion. The relation the promotion deletes from,
/// and the oracle's pass while the statement runs.
///
/// # Errors
/// The catalog cannot be read.
pub(crate) fn promoted_from(
    meta: &TviewMeta,
    qi_tv: &str,
) -> TViewResult<(String, Option<Moving>)> {
    if !crate::mutant::on("T03") {
        return Ok((qi_tv.to_string(), None));
    }
    let cold = crate::catalog::queries::partition_of(meta.tview_oid, 'c')?
        .map(crate::utils::qualified_relname_from_oid)
        .transpose()?
        .unwrap_or_else(|| qi_tv.to_string());
    Ok((cold, Some(Moving::begin())))
}

#[cfg(test)]
mod tests {
    use super::Settled;

    #[test]
    fn renders_every_condition() {
        let settled = Settled::decode(&serde_json::json!({"settled": [
            {"path": "status", "in": ["closed", "it's"]},
            {"path": "a.b", "in": ["x"]}
        ]}))
        .unwrap();
        assert_eq!(
            settled.sql("f.data"),
            "(COALESCE((f.data OPERATOR(pg_catalog.#>>) ARRAY['status']::pg_catalog.text[]) \
             OPERATOR(pg_catalog.=) ANY (ARRAY['closed', 'it''s']::pg_catalog.text[]), false) \
             AND COALESCE((f.data OPERATOR(pg_catalog.#>>) ARRAY['a', 'b']::pg_catalog.text[]) \
             OPERATOR(pg_catalog.=) ANY (ARRAY['x']::pg_catalog.text[]), false))"
        );
        assert!(Settled::decode(&serde_json::json!({"settled": []})).is_none());
        assert!(
            Settled::decode(&serde_json::json!({"settled": [{"path": "s", "in": [1]}]})).is_none()
        );
    }
}
