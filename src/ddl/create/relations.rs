//! The relations a TVIEW is made of: its backing view and its table, created,
//! keyed and populated; OIDs and names resolved in the catalog.

use super::Storage;
use super::ViewColumns;
use super::index_name;
use super::indexes::create_tview_indexes;
use crate::error::TViewError;
use crate::error::TViewResult;
use crate::utils::ident;
use crate::utils::log_debug;
use pgrx::pg_sys;

/// Make a TVIEW's table keyed on its identity at re-registration (ADR 0169): drop
/// the unique index on `pk_<entity>` a DISTINCT ON TVIEW of beta.22 had, and
/// add the primary key a table created without one lacks (a DISTINCT ON key named
/// `identifier`, `fk_*` or `*_id`). A primary key on another column is refused.
pub(crate) fn key_table_on_identity(table: pg_sys::Oid, identity: &str) -> TViewResult<()> {
    let (schema_name, tview_name) = crate::ddl::relation_name(table)?;
    let (schema_name, tview_name) = (schema_name.as_str(), tview_name.as_str());
    let qualified = crate::utils::qualified_relname_from_oid(table)?;
    let catalog = |e: TViewError| TViewError::CatalogError {
        operation: format!("Read the keys of {qualified}"),
        pg_error: e.to_string(),
    };
    let pk_unique = index_name(tview_name, "pk_unique");
    let leftover = crate::utils::spi::one::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
                        JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
                        WHERE i.indrelid = $1 AND c.relname = $2)",
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::text(pk_unique.as_str()),
        ],
    )
    .map_err(catalog)?;
    if leftover == Some(true) {
        let sql = format!(
            "DROP INDEX {}.{}",
            ident::quoted(schema_name),
            ident::quoted(&pk_unique)
        );
        crate::utils::spi::run_ddl(&sql).map_err(|e| TViewError::SpiError {
            query: sql,
            error: e.to_string(),
        })?;
    }
    let key = crate::utils::spi::one::<Vec<String>>(
        "SELECT pg_catalog.array_agg(a.attname::text ORDER BY a.attnum) \
         FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY (i.indkey) \
         WHERE i.indrelid = $1 AND i.indisprimary \
           AND NOT ($2 AND a.attname = 'tviews_tier')",
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::boolean(
                crate::catalog::queries::is_tiered_table(table).map_err(catalog)?,
            ),
        ],
    )
    .map_err(catalog)?
    .unwrap_or_default();
    match key.as_slice() {
        [column] if column == identity => Ok(()),
        [] => {
            let sql = format!(
                "ALTER TABLE {qualified} ADD PRIMARY KEY ({})",
                ident::quoted(identity)
            );
            crate::utils::spi::run_ddl(&sql).map_err(|e| TViewError::SpiError {
                query: sql,
                error: e.to_string(),
            })
        }
        _ => Err(TViewError::DefinitionRefused {
            reason: format!(
                "{qualified} is keyed on ({}), but its rows are named by {identity}: \
                 pg_tviews_create_or_replace() with the same query rebuilds it",
                key.join(", ")
            ),
        }),
    }
}

/// The OID of relation `schema.name`.
pub(crate) fn relation_oid(schema: &str, name: &str) -> TViewResult<pg_sys::Oid> {
    find_relation(schema, name)?.ok_or_else(|| TViewError::CatalogError {
        operation: format!("Look up {schema}.{name}"),
        pg_error: "relation not found".to_string(),
    })
}

/// Whether relation `schema.name` exists.
pub(crate) fn relation_exists(schema: &str, name: &str) -> TViewResult<bool> {
    Ok(find_relation(schema, name)?.is_some())
}

pub(crate) fn find_relation(schema: &str, name: &str) -> TViewResult<Option<pg_sys::Oid>> {
    crate::utils::spi::one::<pg_sys::Oid>(
        "SELECT (SELECT c.oid FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2)",
        &[
            crate::utils::spi::text(schema),
            crate::utils::spi::text(name),
        ],
    )
    .map_err(|e| TViewError::CatalogError {
        operation: format!("Look up {schema}.{name}"),
        pg_error: e.to_string(),
    })
}

/// Check if a TVIEW already exists
pub(crate) fn tview_exists(tview_name: &str) -> TViewResult<bool> {
    crate::catalog::row::exists(tview_name.trim_start_matches("tv_"))
}

/// Create the backing view that contains the user's SELECT definition
pub(crate) fn create_backing_view(
    view_name: &str,
    select_sql: &str,
    schema_name: &str,
) -> TViewResult<()> {
    let qi_schema = ident::quoted(schema_name);
    let qi_view = ident::quoted(view_name);
    let create_view_sql = format!("CREATE VIEW {qi_schema}.{qi_view} AS {select_sql}");

    log_debug!(
        "create_backing_view START - schema='{}', view='{}', sql_len={}",
        schema_name,
        view_name,
        create_view_sql.len()
    );

    // The definition's names resolve as the caller wrote them.
    let created = {
        let _caller = crate::owner::CallerPath::enter();
        crate::utils::spi::run_ddl(&create_view_sql)
    };
    match created {
        Ok(()) => {
            // Log a successful run_ddl
            log_debug!("run_ddl SUCCEEDED for {}.{}", schema_name, view_name);
        }
        Err(e) => {
            // Log a run_ddl failure
            log_debug!(
                "run_ddl FAILED - {}.{} - error: {}",
                schema_name,
                view_name,
                e
            );
            return Err(TViewError::SpiError {
                query: create_view_sql,
                error: e.to_string(),
            });
        }
    }

    // Log before verification check
    log_debug!(
        "checking if view exists - schema='{}', view='{}' in pg_class",
        schema_name,
        view_name
    );

    // Verify the view was created (schema-qualified to avoid false positives across schemas)
    let check_args = vec![
        crate::utils::spi::text(view_name),
        crate::utils::spi::text(schema_name),
    ];
    let exists = match crate::utils::spi::one::<i32>(
        "SELECT 1 FROM pg_class c \
         JOIN pg_namespace n ON c.relnamespace = n.oid \
         WHERE c.relname = $1 AND n.nspname = $2 AND c.relkind = 'v'",
        &check_args,
    ) {
        Ok(result) => {
            if result.is_some() {
                // Log successful verification
                log_debug!(
                    "VERIFIED - backing view {}.{} exists in pg_class",
                    schema_name,
                    view_name
                );
                true
            } else {
                // Log verification failure
                log_debug!(
                    "VERIFICATION FAILED - backing view {}.{} not found in pg_class after run_ddl",
                    schema_name,
                    view_name
                );
                false
            }
        }
        Err(e) => {
            // Log verification query failure
            log_debug!(
                "verification query FAILED - could not check pg_class: {}",
                e
            );
            return Err(TViewError::SpiError {
                query: format!("Check view {schema_name}.{view_name} exists"),
                error: e.to_string(),
            });
        }
    };

    if !exists {
        return Err(TViewError::CatalogError {
            operation: format!("Create view {schema_name}.{view_name}"),
            pg_error: "View was not created (CREATE VIEW succeeded but view missing from pg_class)"
                .to_string(),
        });
    }

    Ok(())
}

/// Create the materialized table with proper schema inferred from the backing view,
/// with its primary key on the TVIEW's identity column (ADR 0169).
pub(crate) fn create_materialized_table(
    tview_name: &str,
    schema: &ViewColumns,
    schema_name: &str,
    identity: &str,
    storage: Storage,
    view_oid: pg_sys::Oid,
    tiers: Option<&super::Tiers>,
) -> TViewResult<Vec<String>> {
    let qi_schema = ident::quoted(schema_name);
    // The creator places its TVIEW only where it may create (as PostgreSQL
    // checks it, but naming the option).
    // SAFETY: reads the backend's current user id.
    let creator = unsafe { pg_sys::GetUserId() };
    super::check_tablespaces(creator, storage.tablespace, storage.index_tablespace)?;
    if let Some(tiers) = tiers {
        super::check_tablespaces(creator, tiers.cold_tablespace, pg_sys::InvalidOid)?;
    }
    // `<name> <type>`, with PRIMARY KEY on the identity column, its index in
    // the indexes' tablespace.
    let primary_key = format!(
        " PRIMARY KEY USING INDEX{}",
        super::tablespace_clause(storage.index_tablespace)?
    );
    // A tiered table is keyed on (identity, tier): a partitioned table's unique
    // keys include its partition key. One row per identity is pg_tviews' to keep.
    let key = |name: &str| {
        if name == identity && tiers.is_none() {
            primary_key.as_str()
        } else {
            ""
        }
    };

    // Build column definitions based on inferred schema
    let mut columns = Vec::new();

    // pk_<entity>: the row identity, or a plain column (DISTINCT ON another key)
    if let Some(pk) = &schema.pk {
        columns.push(format!("{} BIGINT{}", ident::quoted(pk), key(pk)));
    }

    // ID column (Trinity identifier)
    if let Some(id) = &schema.id {
        let not_null = if id == identity { key(id) } else { " NOT NULL" };
        columns.push(format!("{} UUID{not_null}", ident::quoted(id)));
    }

    // Every other column takes the backing view's type, typmod included and
    // schema-qualified (an enum, a domain, a composite, `numeric(6,2)`, `bit(4)`).
    // The convention columns above keep their fixed types: the key is BIGINT,
    // `id` UUID, `data` JSONB and `fk_*` BIGINT whatever the view computes them as.
    let view_types: std::collections::HashMap<String, String> =
        crate::utils::column_types(view_oid)?.into_iter().collect();
    let view_type = |col: &str, fallback: &str| {
        view_types
            .get(col)
            .cloned()
            .unwrap_or_else(|| fallback.to_string())
    };

    // Identifier column (optional Trinity identifier)
    if let Some(identifier) = &schema.identifier {
        columns.push(format!(
            "{} {}{}",
            ident::quoted(identifier),
            view_type(identifier, "TEXT"),
            key(identifier)
        ));
    }

    // Data column (JSONB read model)
    if let Some(data) = &schema.data {
        storage.data_compression.check_available()?;
        columns.push(format!(
            "{} JSONB{}",
            ident::quoted(data),
            storage.data_column_clause()
        ));
    }

    // fk_* columns: the type the definition gives them.
    for fk in &schema.fk {
        columns.push(format!(
            "{} {}{}",
            ident::quoted(fk),
            view_type(fk, "BIGINT"),
            key(fk)
        ));
    }

    // UUID foreign key columns (for filtering): a column named `*_id` may be TEXT.
    for uuid_fk in &schema.uuid_fk {
        columns.push(format!(
            "{} {}{}",
            ident::quoted(uuid_fk),
            view_type(uuid_fk, "UUID"),
            key(uuid_fk)
        ));
    }

    for (col_name, col_type) in &schema.additional {
        columns.push(format!(
            "{} {}{}",
            ident::quoted(col_name),
            view_type(col_name, col_type),
            key(col_name)
        ));
    }
    let quoted_identity = ident::quoted(identity);
    if !columns.iter().any(|c| {
        c.split_once(' ')
            .is_some_and(|(name, _)| name == quoted_identity)
    }) {
        return Err(TViewError::DefinitionRefused {
            reason: format!("{tview_name} has no column {identity} to key its rows on"),
        });
    }
    if tiers.is_some() {
        columns.push(format!(
            "{} \"char\" NOT NULL DEFAULT 'h'",
            ident::quoted(super::TIER_COLUMN)
        ));
        columns.push(format!(
            "PRIMARY KEY ({quoted_identity}, {}){}",
            ident::quoted(super::TIER_COLUMN),
            match super::partitioned_clause(storage.index_tablespace)? {
                clause if clause.is_empty() => clause,
                clause => format!(" USING INDEX{clause}"),
            }
        ));
    }

    let columns_sql = columns.join(",\n    ");
    let _placed = crate::owner::DefaultTablespace::pin();
    for sql in table_statements(&qi_schema, tview_name, &columns_sql, storage, tiers)? {
        crate::utils::spi::run_ddl(&sql).map_err(|e| TViewError::SpiError {
            query: sql,
            error: e.to_string(),
        })?;
    }

    create_tview_indexes(tview_name, schema, schema_name, storage.data_gin_index)
}

/// The `CREATE TABLE` statements of a TVIEW's table: one, or for a tiered TVIEW
/// the partitioned table and its `__hot` and `__cold` partitions.
fn table_statements(
    qi_schema: &str,
    tview_name: &str,
    columns_sql: &str,
    storage: Storage,
    tiers: Option<&super::Tiers>,
) -> TViewResult<Vec<String>> {
    let qi_tview = ident::quoted(tview_name);
    let unlogged_keyword = if storage.logged { "" } else { "UNLOGGED " };
    let with = storage.with_clause();
    let tablespace = super::tablespace_clause(storage.tablespace)?;
    let Some(tiers) = tiers else {
        return Ok(vec![format!(
            "CREATE {unlogged_keyword}TABLE {qi_schema}.{qi_tview} (\n    {columns_sql}\n){with}{tablespace}"
        )]);
    };
    // Storage parameters belong to the partitions: a partitioned table has no
    // heap. Its tablespace is the hot partition's.
    let mut statements = vec![format!(
        "CREATE TABLE {qi_schema}.{qi_tview} (\n    {columns_sql}\n) PARTITION BY LIST ({}){}",
        ident::quoted(super::TIER_COLUMN),
        super::partitioned_clause(storage.tablespace)?
    )];
    for (tier, value, placed) in [
        ("hot", 'h', tablespace),
        (
            "cold",
            'c',
            super::tablespace_clause(tiers.cold_tablespace)?,
        ),
    ] {
        statements.push(format!(
            "CREATE TABLE {qi_schema}.{} PARTITION OF {qi_schema}.{qi_tview} \
             FOR VALUES IN ('{value}'){with}{placed}",
            ident::quoted(&super::partition_name(tview_name, tier))
        ));
    }
    Ok(statements)
}

/// Populate the materialized table with initial data from the backing view, and
/// return the number of rows.
pub(crate) fn populate_initial_data(
    tview_name: &str,
    schema_name: &str,
    view_oid: pg_sys::Oid,
    settings: &[(String, String)],
    tiers: Option<&super::Tiers>,
) -> TViewResult<u64> {
    crate::utils::replica_mode::refuse_maintenance(&format!(
        "the fill of {schema_name}.{tview_name}"
    ))?;
    // Get actual column names from the backing view (like pg_tviews_refresh does)
    // This ensures consistency and handles any discrepancies between inferred schema and actual view
    let view = crate::utils::qualified_relname_from_oid(view_oid)?;
    let view_columns = crate::utils::spi::get_view_columns_by_oid(view_oid)?;

    if view_columns.is_empty() {
        return Err(TViewError::CatalogError {
            operation: format!("Get columns for view {view}"),
            pg_error: "View has no selectable columns".to_string(),
        });
    }

    // Use the actual view columns for both insert and select
    let insert_columns = view_columns;

    let qi_schema = ident::quoted(schema_name);
    let qi_tview = ident::quoted(tview_name);
    let col_list = insert_columns
        .iter()
        .map(|c| ident::quoted(c))
        .collect::<Vec<_>>()
        .join(", ");

    // A tiered TVIEW's rows are placed by their documents.
    let (tier_column, placed) = match tiers.and_then(|t| {
        crate::refresh::tiers::Settled::from_stored(
            &serde_json::json!({"settled": t.settled_json()}),
        )
    }) {
        Some(settled) => (
            format!(", {}", ident::quoted(super::TIER_COLUMN)),
            format!(
                ", {}",
                settled.placed(&format!("{view}.{}", ident::quoted("data")))
            ),
        ),
        None => (String::new(), String::new()),
    };
    let insert_sql = format!(
        "INSERT INTO {qi_schema}.{qi_tview} ({col_list}{tier_column}) \
         SELECT {col_list}{placed} FROM {view}"
    );
    // Rendered as every refresh renders; the definition itself was parsed
    // under the caller's settings, as CREATE VIEW parses it. The custom settings
    // are its frames': the session's set back, its settings option pinned.
    let _pin = crate::owner::RenderPin::with_settings(settings);

    let rows = crate::utils::spi::connect_mut(|client| {
        client.update(&insert_sql, None, &[]).map(|t| t.len())
    })
    .map_err(|e| TViewError::SpiError {
        query: insert_sql,
        error: e.to_string(),
    })?;

    Ok(rows as u64)
}
