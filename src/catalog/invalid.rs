//! The catalog's `invalid` column: the marks of TVIEWs whose reads are refused
//! until repaired. What a mark means is [`crate::invalid`]'s; these are its reads
//! and writes of the catalog table.

use crate::error::TViewResult;
use pgrx::pg_sys::Oid;

/// Add the mark `key` to `entity`'s row, with its `sqlstate` and the time.
///
/// # Errors
/// A failed catalog write.
pub fn add_mark(entity: &str, key: &str, sqlstate: Option<&str>) -> TViewResult<()> {
    crate::utils::spi::run(
        &format!(
            "UPDATE {} SET invalid = invalid || pg_catalog.jsonb_build_object($2::pg_catalog.text, \
             pg_catalog.jsonb_build_object('sqlstate', $3::pg_catalog.text, \
                                           'since', pg_catalog.now())) \
             WHERE entity = $1",
            super::meta_table()
        ),
        &[
            crate::utils::spi::text(entity),
            crate::utils::spi::text(key),
            crate::utils::spi::text(sqlstate),
        ],
    )
}

/// Remove the marks `keys` from `entity`'s row.
///
/// # Errors
/// A failed catalog write.
pub fn remove_marks(entity: &str, keys: &[String]) -> TViewResult<()> {
    crate::utils::spi::run(
        &format!(
            "UPDATE {} SET invalid = invalid - $2::pg_catalog.text[] WHERE entity = $1",
            super::meta_table()
        ),
        &[
            crate::utils::spi::text(entity),
            crate::utils::spi::text_array_of(keys),
        ],
    )
}

/// The keys of `entity`'s marks, read in this transaction: none without a row.
///
/// # Errors
/// A failed catalog read.
pub fn mark_keys(entity: &str) -> TViewResult<Vec<String>> {
    let found = crate::utils::spi::catalog_one::<pgrx::JsonB>(
        &format!(
            "SELECT invalid FROM {} WHERE entity = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )?;
    Ok(found
        .and_then(|j| j.0.as_object().map(|o| o.keys().cloned().collect()))
        .unwrap_or_default())
}

/// Lock the catalog rows of `entities`, in entity order, `FOR NO KEY UPDATE`.
///
/// # Errors
/// A failed catalog read.
pub fn lock_rows(entities: &[String]) -> TViewResult<()> {
    crate::utils::spi::run(
        &format!(
            "SELECT 1 FROM {} WHERE entity = ANY ($1) ORDER BY entity FOR NO KEY UPDATE",
            super::meta_table()
        ),
        &[crate::utils::spi::text_array_of(entities)],
    )
}

/// The tables `entity` reads, each partition of one, and its own table, in OID
/// order.
///
/// # Errors
/// A failed catalog read.
pub fn sources_of(entity: &str) -> TViewResult<Vec<Oid>> {
    let sql = format!(
        "SELECT DISTINCT t.relid \
         FROM (SELECT r.relid FROM {schema}.reads r \
               JOIN pg_catalog.pg_class c ON c.oid = r.relid AND c.relkind IN ('r', 'p', 'f') \
               WHERE r.entity = $1 \
               UNION SELECT m.table_oid::pg_catalog.oid FROM {meta} m WHERE m.entity = $1) s, \
              LATERAL (SELECT s.relid \
                       UNION SELECT p.relid::pg_catalog.oid \
                       FROM pg_catalog.pg_partition_tree(s.relid) p) t(relid) \
         ORDER BY 1",
        schema = crate::utils::ext_schema(),
        meta = super::meta_table(),
    );
    crate::utils::spi::oids(&sql, &[crate::utils::spi::text(entity)])
}

/// Each TVIEW marked invalid, as `tv_<entity>: <cause> (<source>), …`, in
/// entity order.
///
/// # Errors
/// A failed catalog read.
pub fn marked_summaries() -> TViewResult<Vec<String>> {
    let sql = format!(
        "SELECT pg_catalog.format('tv_%s: %s', m.entity, \
                pg_catalog.string_agg(pg_catalog.replace(k, ':', ' ('), '), ' ORDER BY k) || ')') \
         FROM {meta} m, pg_catalog.jsonb_object_keys(m.invalid) k \
         GROUP BY m.entity ORDER BY m.entity",
        meta = super::meta_table(),
    );
    crate::utils::spi::strings(&sql, &[])
}
