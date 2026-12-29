//! Single values of one TVIEW's catalog row, for the callers that need one of
//! them rather than the decoded [`super::TviewMeta`].

use crate::error::{TViewError, TViewResult};
use pgrx::pg_sys::Oid;
use std::collections::HashSet;

fn read_error(what: &str, entity: &str, e: &impl std::fmt::Display) -> TViewError {
    TViewError::CatalogError {
        operation: format!("Read the {what} of TVIEW {entity}"),
        pg_error: e.to_string(),
    }
}

/// Whether a TVIEW has the entity `entity`.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn exists(entity: &str) -> TViewResult<bool> {
    crate::utils::spi::one::<bool>(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM {} WHERE entity = $1)",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
    .map(|e| e == Some(true))
    .map_err(|e| read_error("registration", entity, &e))
}

/// The stored definition of `entity`'s TVIEW and the schema of its table; both
/// `None` when there is no such TVIEW.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn definition_and_schema(entity: &str) -> TViewResult<(Option<String>, Option<String>)> {
    crate::utils::spi::connect(|client| {
        let args = [crate::utils::spi::text(entity)];
        client
            .select(
                &format!(
                    "SELECT m.definition, n.nspname::text \
                     FROM {} m \
                     JOIN pg_catalog.pg_class c ON c.oid = m.table_oid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE m.entity = $1",
                    super::meta_table()
                ),
                None,
                &args,
            )?
            .first()
            .get_two::<String, String>()
    })
    .map_err(|e| read_error("definition", entity, &e))
}

/// The stored `group_keys` of `entity`'s TVIEW, as stored (`None` for a plain
/// TVIEW).
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn group_keys(entity: &str) -> TViewResult<Option<serde_json::Value>> {
    crate::utils::spi::one::<pgrx::JsonB>(
        &format!(
            "SELECT group_keys FROM {} WHERE entity = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
    .map(|j| j.map(|j| j.0))
    .map_err(|e| read_error("group keys", entity, &e))
}

/// The GraphQL type name declared for `entity`'s TVIEW; `None` for
/// `PascalCase(entity)`.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn typename(entity: &str) -> TViewResult<Option<String>> {
    crate::utils::spi::one::<String>(
        &format!(
            "SELECT graphql_typename FROM {} WHERE entity = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
    .map_err(|e| read_error("GraphQL type name", entity, &e))
}

/// Every TVIEW's entity and GraphQL type name ([`super::typename`]), by entity.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn typenames() -> TViewResult<Vec<(String, String)>> {
    let sql = format!(
        "SELECT entity, typename FROM {} ORDER BY entity",
        super::meta_table()
    );
    crate::utils::spi::rows(&sql, &[], |row| {
        let text = |i: usize| -> TViewResult<String> {
            Ok(row
                .get::<String>(i)
                .map_err(|e| crate::utils::spi::error(&sql, &e))?
                .unwrap_or_default())
        };
        Ok((text(1)?, text(2)?))
    })
}

/// Refuse `typename` for `entity`'s rows when another TVIEW's rows have it: a
/// type name names one TVIEW.
///
/// # Errors
/// [`TViewError::TypenameTaken`] naming the other TVIEW, or a failed catalog read.
pub fn require_typename_free(entity: &str, typename: &str) -> TViewResult<()> {
    let holder = crate::utils::spi::one::<String>(
        &format!(
            "SELECT entity FROM {} WHERE typename = $1 AND entity <> $2",
            super::meta_table()
        ),
        &[
            crate::utils::spi::text(typename),
            crate::utils::spi::text(entity),
        ],
    )
    .map_err(|e| read_error("GraphQL type names", entity, &e))?;
    holder.map_or(Ok(()), |holder| {
        Err(TViewError::TypenameTaken {
            typename: typename.to_string(),
            holder,
        })
    })
}

/// Store the GraphQL type name declared for `entity`'s TVIEW (`None`:
/// `PascalCase(entity)`), and the name it makes ([`super::typename`]).
///
/// # Errors
/// [`TViewError::TypenameTaken`] when another TVIEW's rows have that name, or a
/// failed catalog write.
pub fn set_typename(entity: &str, declared: Option<&str>) -> TViewResult<()> {
    let typename = super::typename(entity, declared.map(str::to_string));
    require_typename_free(entity, &typename)?;
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::run(
            &format!(
                "UPDATE {} SET graphql_typename = $2, typename = $3 WHERE entity = $1",
                super::meta_table()
            ),
            &[
                crate::utils::spi::text(entity),
                crate::utils::spi::text(declared),
                crate::utils::spi::text(typename.as_str()),
            ],
        )
        .map_err(|e| crate::utils::spi::catalog_error("Store the GraphQL type name", &e))
    })
}

/// Store `entity`'s settled conditions (`tiers`); `None`: the TVIEW is not
/// tiered. The cold partition's tablespace is read from the catalog.
///
/// # Errors
/// The catalog cannot be written.
pub fn set_tiers(entity: &str, settled: Option<serde_json::Value>) -> TViewResult<()> {
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::run(
            &format!(
                "UPDATE {} SET tiers = $2 WHERE entity = $1",
                super::meta_table()
            ),
            &[
                crate::utils::spi::text(entity),
                crate::utils::spi::jsonb(
                    settled.map(|s| pgrx::JsonB(serde_json::json!({"settled": s}))),
                ),
            ],
        )
        .map_err(|e| crate::utils::spi::catalog_error("Store the tiers", &e))
    })
}

/// `entity`'s stored settled conditions; `None` for a plain TVIEW.
///
/// # Errors
/// The catalog cannot be read.
pub fn tiers_settled(entity: &str) -> TViewResult<Option<serde_json::Value>> {
    Ok(crate::utils::spi::one::<pgrx::JsonB>(
        &format!(
            "SELECT tiers->'settled' FROM {} WHERE entity = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )?
    .map(|j| j.0))
}

/// Whether `entity`'s definition reads the current time.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn time_dependent(entity: &str) -> TViewResult<bool> {
    crate::utils::spi::one::<bool>(
        &format!(
            "SELECT time_dependent FROM {} WHERE entity = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
    .map(|t| t == Some(true))
    .map_err(|e| read_error("time dependence", entity, &e))
}

/// Clear `needs_reregister` of `entity`'s TVIEW, re-registered by this release.
///
/// # Errors
/// Returns an error if the catalog cannot be written.
pub fn clear_needs_reregister(entity: &str) -> TViewResult<()> {
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::run(
            &format!(
                "UPDATE {} SET needs_reregister = false WHERE entity = $1",
                super::meta_table()
            ),
            &[crate::utils::spi::text(entity)],
        )
        .map_err(|e| TViewError::CatalogError {
            operation: format!("Clear needs_reregister of TVIEW {entity}"),
            pg_error: e.to_string(),
        })
    })
}

/// The entities an update left to re-register.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn left_to_reregister() -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(
        &format!(
            "SELECT entity FROM {} WHERE needs_reregister",
            super::meta_table()
        ),
        &[],
    )
}

/// The tables of every TVIEW.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn table_oids() -> TViewResult<HashSet<Oid>> {
    Ok(crate::utils::spi::oids(
        &format!(
            "SELECT table_oid::pg_catalog.oid FROM {}",
            super::meta_table()
        ),
        &[],
    )?
    .into_iter()
    .collect())
}

/// The backing view of the TVIEW whose table is `table`, if it is one.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn view_of_table(table: Oid) -> TViewResult<Option<Oid>> {
    crate::utils::spi::one::<Oid>(
        &format!(
            "SELECT m.view_oid::pg_catalog.oid FROM {} m \
             WHERE m.table_oid::pg_catalog.oid = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::oid(table)],
    )
}

/// How many TVIEWs are registered, how many need re-registering, and how many
/// lost their table.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn counts() -> TViewResult<(i64, i64, i64)> {
    let (total, stale, orphaned) = crate::utils::spi::three::<i64, i64, i64>(&format!(
        "SELECT pg_catalog.count(*), \
                pg_catalog.count(*) FILTER (WHERE m.needs_reregister), \
                pg_catalog.count(*) FILTER (WHERE NOT EXISTS \
                    (SELECT 1 FROM pg_catalog.pg_class c WHERE c.oid = m.table_oid)) \
         FROM {} m",
        super::meta_table()
    ))
    .map_err(|e| crate::utils::spi::catalog_error("Count the TVIEWs", &e))?;
    Ok((
        total.unwrap_or(0),
        stale.unwrap_or(0),
        orphaned.unwrap_or(0),
    ))
}

/// The columns a stored plan numbers whose number no longer has their name, as
/// `tv_<entity> (<table>.<column>)`, comma-separated; `None` when there is none.
/// A plan that does not decode numbers nothing here.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn stale_column_numbers() -> TViewResult<Option<String>> {
    let rows = crate::utils::spi::catalog_rows(
        &format!(
            "SELECT entity::text, plan FROM {} ORDER BY entity",
            super::meta_table()
        ),
        &[],
        |row| Ok((row.get::<String>(1)?, row.get::<pgrx::JsonB>(2)?)),
    )?;
    let (mut entities, mut relids, mut attnums, mut names) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (entity, plan) in rows {
        let (Some(entity), Some(plan)) = (entity, plan) else {
            continue;
        };
        let Ok(plan) = crate::lineage::plan::TviewPlan::decode(&entity, plan.0) else {
            continue;
        };
        for (relid, attnum, name) in plan.numbered_columns() {
            entities.push(entity.clone());
            relids.push(Oid::from(relid));
            attnums.push(attnum);
            names.push(name);
        }
    }
    if entities.is_empty() {
        return Ok(None);
    }
    crate::utils::spi::catalog_one::<String>(
        "SELECT pg_catalog.string_agg(DISTINCT pg_catalog.format('tv_%s (%s.%I)', n.entity, \
                    n.rel::pg_catalog.regclass, n.name), ', ') \
           FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), \
                           pg_catalog.unnest($2::pg_catalog.oid[]), \
                           pg_catalog.unnest($3::pg_catalog.int2[]), \
                           pg_catalog.unnest($4::pg_catalog.text[])) AS n(entity, rel, attnum, name) \
          WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a \
                             WHERE a.attrelid = n.rel AND a.attnum = n.attnum \
                               AND a.attname = n.name AND NOT a.attisdropped)",
        &[
            crate::utils::spi::text_array_of(&entities),
            crate::utils::spi::oid_array(relids),
            crate::utils::spi::int2_array(attnums),
            crate::utils::spi::text_array_of(&names),
        ],
    )
}

/// A TVIEW as [`relations`] lists it.
pub struct Listed {
    pub entity: String,
    pub table: Oid,
    /// The table's schema and name; `None` once the table is gone.
    pub schema: Option<String>,
    pub name: Option<String>,
}

/// Every TVIEW of the database.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn relations() -> TViewResult<Vec<Listed>> {
    crate::utils::spi::connect(|client| {
        let mut out = Vec::new();
        for row in client.select(
            &format!(
                "SELECT m.entity::pg_catalog.text, m.table_oid::pg_catalog.oid, \
                        n.nspname::pg_catalog.text, c.relname::pg_catalog.text \
                 FROM {} m \
                 LEFT JOIN pg_catalog.pg_class c ON c.oid = m.table_oid \
                 LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 ORDER BY m.entity",
                super::meta_table()
            ),
            None,
            &[],
        )? {
            out.push(Listed {
                entity: row.get::<String>(1)?.unwrap_or_default(),
                table: row.get::<Oid>(2)?.unwrap_or(Oid::INVALID),
                schema: row.get::<String>(3)?,
                name: row.get::<String>(4)?,
            });
        }
        Ok::<_, pgrx::spi::Error>(out)
    })
    .map_err(|e| crate::utils::spi::catalog_error("List the TVIEWs", &e))
}
