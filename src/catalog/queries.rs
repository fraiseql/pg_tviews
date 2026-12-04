//! The catalog's reads and writes for the DDL, the hooks, the maintenance API
//! and the reports: every statement naming `pg_tview_meta` outside the decoding
//! of [`super::TviewMeta`] lives here or beside it in the catalog module.

use crate::error::{TViewError, TViewResult};
use pgrx::pg_sys::Oid;
use pgrx::prelude::*;

// --- Registration ------------------------------------------------------------

/// The declarations of a TVIEW as the catalog stores them: the uncascaded
/// policy, the tables and functions declared, the time refresh.
pub struct Declared<'a> {
    pub policy: &'a str,
    pub table_oids: Vec<Oid>,
    pub table_policies: Vec<String>,
    pub function_read_functions: Vec<String>,
    pub function_read_tables: Vec<Oid>,
    pub time_refresh: Option<&'a str>,
    /// The custom settings the owner frames pin, as a JSON object.
    pub frame_settings: serde_json::Value,
}

/// A TVIEW's row as registration derives it.
pub struct Registration<'a> {
    pub entity: &'a str,
    pub view_oid: Oid,
    pub table_oid: Oid,
    pub definition: &'a str,
    pub plan: serde_json::Value,
    pub group_keys: Option<serde_json::Value>,
    pub uncascaded_oids: Vec<Oid>,
    pub declared: Declared<'a>,
    pub identity_kind: &'a str,
    pub identity_column: &'a str,
    pub identity_type: Oid,
    pub time_dependent: bool,
    /// The declared GraphQL type name; `None` for `PascalCase(entity)`.
    pub typename: Option<&'a str>,
}

/// Insert `row`, or with `replace` overwrite what registration derives of an
/// existing one (keeping `created_at`, the GraphQL type name and
/// `needs_reregister`), as the extension's owner.
///
/// # Errors
/// [`TViewError::TypenameTaken`] when a new row's type name is another TVIEW's,
/// a [`TViewError::SpiError`] when the row cannot be written.
pub fn write_registration(row: Registration<'_>, replace: bool) -> TViewResult<()> {
    let on_conflict = if replace {
        "ON CONFLICT (entity) DO UPDATE SET \
            view_oid = EXCLUDED.view_oid, table_oid = EXCLUDED.table_oid, \
            definition = EXCLUDED.definition, plan = EXCLUDED.plan, \
            group_keys = EXCLUDED.group_keys, uncascaded_oids = EXCLUDED.uncascaded_oids, \
            identity = EXCLUDED.identity, time_refresh = EXCLUDED.time_refresh, \
            time_dependent = EXCLUDED.time_dependent"
    } else {
        "ON CONFLICT (entity) DO NOTHING"
    };
    // Every value is a parameter (Q22).
    let sql = format!(
        "INSERT INTO {} (
            entity, view_oid, table_oid, definition, plan, group_keys,
            uncascaded_oids, uncascaded_policy, identity,
            uncascaded_table_oids, uncascaded_table_policies,
            function_read_functions, function_read_tables, time_refresh, time_dependent,
            graphql_typename, typename, frame_settings
        ) VALUES (
            $1, $2::pg_catalog.oid::pg_catalog.regclass, $3::pg_catalog.oid::pg_catalog.regclass,
            $4, $5, $6, $7::pg_catalog.oid[]::pg_catalog.regclass[], $8,
            pg_catalog.jsonb_build_object('kind', $9::pg_catalog.text, 'columns',
                pg_catalog.jsonb_build_array(pg_catalog.jsonb_build_object(
                    'name', $10::pg_catalog.text,
                    'type', pg_catalog.format_type($11::pg_catalog.oid, NULL)))),
            $12::pg_catalog.oid[]::pg_catalog.regclass[], $13,
            $14, $15::pg_catalog.oid[]::pg_catalog.regclass[], $16, $17, $18, $19, $20)
        {on_conflict}",
        super::meta_table()
    );
    let Registration {
        entity,
        view_oid,
        table_oid,
        definition,
        plan,
        group_keys,
        uncascaded_oids,
        declared,
        identity_kind,
        identity_column,
        identity_type,
        time_dependent,
        typename: declared_typename,
    } = row;
    let typename = super::typename(entity, declared_typename.map(str::to_string));
    if !replace {
        super::row::require_typename_free(entity, &typename)?;
    }
    let args = [
        crate::utils::spi::text(entity),
        crate::utils::spi::oid(view_oid),
        crate::utils::spi::oid(table_oid),
        crate::utils::spi::text(definition),
        crate::utils::spi::jsonb(pgrx::JsonB(plan)),
        crate::utils::spi::jsonb(group_keys.map(pgrx::JsonB)),
        crate::utils::spi::oid_array(uncascaded_oids),
        crate::utils::spi::text(declared.policy),
        crate::utils::spi::text(identity_kind),
        crate::utils::spi::text(identity_column),
        crate::utils::spi::oid(identity_type),
        crate::utils::spi::oid_array(declared.table_oids),
        crate::utils::spi::text_array(declared.table_policies),
        crate::utils::spi::text_array(declared.function_read_functions),
        crate::utils::spi::oid_array(declared.function_read_tables),
        crate::utils::spi::text(declared.time_refresh),
        crate::utils::spi::boolean(time_dependent),
        crate::utils::spi::text(declared_typename),
        crate::utils::spi::text(typename.as_str()),
        crate::utils::spi::jsonb(pgrx::JsonB(declared.frame_settings)),
    ];
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::run(&sql, &args).map_err(|e| TViewError::SpiError {
            query: sql.clone(),
            error: e.to_string(),
        })
    })
}

/// Store `declared` for `entity`, as the extension's owner.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the row cannot be written.
pub fn store_declared(entity: &str, declared: Declared<'_>) -> TViewResult<()> {
    // The extension's own catalog, not TVIEW SQL.
    crate::owner::AsOwner::run(crate::owner::Owner::of_extension()?, |_frame| {
        let args = [
            crate::utils::spi::text(entity),
            crate::utils::spi::text(declared.policy),
            crate::utils::spi::oid_array(declared.table_oids),
            crate::utils::spi::text_array(declared.table_policies),
            crate::utils::spi::text_array(declared.function_read_functions),
            crate::utils::spi::oid_array(declared.function_read_tables),
            crate::utils::spi::text(declared.time_refresh),
            crate::utils::spi::jsonb(pgrx::JsonB(declared.frame_settings)),
        ];
        crate::utils::spi::run(
            &format!(
                "UPDATE {} SET uncascaded_policy = $2, frame_settings = $8, \
                     uncascaded_table_oids = $3::pg_catalog.oid[]::pg_catalog.regclass[], \
                     uncascaded_table_policies = $4, function_read_functions = $5, \
                     function_read_tables = $6::pg_catalog.oid[]::pg_catalog.regclass[], \
                     time_refresh = $7 \
                 WHERE entity = $1",
                super::meta_table()
            ),
            &args,
        )
        .map_err(|e| TViewError::CatalogError {
            operation: "Store the uncascaded policies".to_string(),
            pg_error: e.to_string(),
        })
    })
}

/// Rename the group key column `old` of `relname` to `new` in `entity`'s stored
/// group keys, as the extension's owner.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the row cannot be written.
pub fn rename_group_key(entity: &str, relname: &str, old: &str, new: &str) -> TViewResult<()> {
    // The extension's own catalog, not TVIEW SQL.
    crate::owner::AsOwner::run(crate::owner::Owner::of_extension()?, |_frame| {
        crate::utils::spi::run(
            &format!(
                "UPDATE {} SET group_keys = jsonb_set(group_keys, ARRAY[$2], to_jsonb($4)) \
                 WHERE entity = $1 AND group_keys->>$2 = $3",
                super::meta_table()
            ),
            &[
                crate::utils::spi::text(entity),
                crate::utils::spi::text(relname),
                crate::utils::spi::text(old),
                crate::utils::spi::text(new),
            ],
        )
        .map_err(|e| crate::utils::spi::catalog_error("Rename a group key column", &e))
    })
}

/// Delete `entity`'s row, as the extension's owner: the OID its table had, `None`
/// when no row was registered.
///
/// # Errors
/// Returns the statement's error.
pub fn delete(entity: &str) -> TViewResult<Option<Oid>> {
    let args = [crate::utils::spi::text(entity)];
    let sql = format!(
        "DELETE FROM {} WHERE entity = $1 RETURNING table_oid::pg_catalog.oid",
        super::meta_table()
    );
    // The catalog is written as the extension's owner.
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::connect_mut(|client| {
            let deleted = client.update(&sql, None, &args)?;
            if deleted.is_empty() {
                return Ok(None);
            }
            deleted.first().get::<Oid>(1)
        })
        .map_err(|e| crate::utils::spi::error(&sql, &e))
    })
}

// --- Drops -------------------------------------------------------------------

/// Whether the current `sql_drop` event dropped `entity`'s view or table.
///
/// # Errors
/// Returns the query's error (outside a `sql_drop` event trigger, among others).
pub fn dropped_by_event(entity: &str) -> TViewResult<Option<bool>> {
    crate::utils::spi::one::<bool>(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_event_trigger_dropped_objects() d \
             JOIN {} m ON d.objid IN (m.view_oid, m.table_oid) \
             WHERE m.entity = $1 AND d.objsubid = 0 \
               AND d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass)",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
}

/// Whether `entity`'s table is left, and whether the current role owns it.
///
/// # Errors
/// A [`TViewError::SpiError`] when the catalog cannot be read.
pub fn table_left_and_owned(entity: &str) -> TViewResult<(Option<bool>, Option<bool>)> {
    crate::utils::spi::two::<bool, bool>(
        &format!(
            "SELECT t.oid IS NOT NULL, \
                    COALESCE(pg_catalog.pg_has_role(t.relowner, 'USAGE'), false) \
             FROM {} m LEFT JOIN pg_catalog.pg_class t ON t.oid = m.table_oid \
             WHERE m.entity = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
    .map_err(|e| TViewError::SpiError {
        query: "table of a dropped TVIEW".to_string(),
        error: e.to_string(),
    })
}

/// `entity`'s backing view, while it exists.
///
/// # Errors
/// Returns the query's error.
pub fn backing_view(entity: &str) -> TViewResult<Option<Oid>> {
    crate::utils::spi::one::<Oid>(
        &format!(
            "SELECT (SELECT v.oid FROM {} m JOIN pg_catalog.pg_class v ON v.oid = m.view_oid \
             WHERE m.entity = $1)",
            super::meta_table()
        ),
        &[crate::utils::spi::text(entity)],
    )
}

/// The backing views of every registered TVIEW in the extension's schema, read
/// before `DROP EXTENSION pg_tviews` removes the catalog. A view outside
/// it (the layout of releases before 0.1.0-beta.25) is the application's and stays.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn extension_backing_views() -> TViewResult<Vec<Oid>> {
    // An install older than the library (0.1.0 kept its catalog elsewhere, and
    // its backing views were the application's `v_*` views): nothing to drop.
    let current = crate::utils::spi::one::<bool>(
        "SELECT pg_catalog.to_regclass($1) IS NOT NULL",
        &[crate::utils::spi::text(super::meta_table().as_str())],
    )?;
    if current != Some(true) {
        return Ok(Vec::new());
    }
    crate::utils::spi::connect(|client| {
        client
            .select(
                &format!(
                    "SELECT v.oid FROM {} m JOIN pg_catalog.pg_class v ON v.oid = m.view_oid \
                     WHERE v.relnamespace = '{}'::pg_catalog.regnamespace",
                    super::meta_table(),
                    crate::utils::ext_schema()
                ),
                None,
                &[],
            )?
            .map(|row| row.get::<Oid>(1))
            .filter_map(Result::transpose)
            .collect::<Result<Vec<_>, _>>()
    })
    .map_err(|e| TViewError::SpiError {
        query: "backing views of the registered TVIEWs".to_string(),
        error: e.to_string(),
    })
}

/// The view `schema.name` when no TVIEW is registered with it and nothing
/// depends on it.
///
/// # Errors
/// Returns the query's error.
pub fn leftover_view(schema: &str, name: &str) -> TViewResult<Option<Oid>> {
    crate::utils::spi::one::<Oid>(
        &format!(
            "SELECT (SELECT c.oid FROM pg_catalog.pg_class c \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'v' \
                       AND NOT EXISTS (SELECT 1 FROM {} m WHERE m.view_oid = c.oid) \
                       AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                                       WHERE d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
                                         AND d.refobjid = c.oid AND d.deptype = 'n'))",
            super::meta_table()
        ),
        &[
            crate::utils::spi::text(schema),
            crate::utils::spi::text(name),
        ],
    )
}

// --- Backing view owners and privileges -------------------------------------

/// For each backing view (of the TVIEW whose table is `$1`, of every one when
/// `$1` is NULL) on which a role other than its owner holds a privilege, on the
/// view or on one of its columns, the statement that revokes them all, as
/// `(view, statement)`: `REVOKE ALL` on a relation also revokes its column
/// privileges.
const GRANT_REVOCATIONS: &str = "\
    SELECT v.oid, pg_catalog.format('REVOKE ALL ON %I.%I FROM %s CASCADE', n.nspname, v.relname, \
               pg_catalog.string_agg(DISTINCT CASE WHEN g.grantee = 0 THEN 'PUBLIC' \
                   ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(g.grantee)) END, ', ')) \
    FROM {meta} m \
    CROSS JOIN LATERAL ( \
        SELECT m.view_oid::pg_catalog.oid AS rel \
        UNION ALL \
        SELECT h.inhrelid FROM pg_catalog.pg_inherits h \
        WHERE m.tiers IS NOT NULL AND h.inhparent = m.table_oid::pg_catalog.oid) r \
    JOIN pg_catalog.pg_class v ON v.oid = r.rel \
    JOIN pg_catalog.pg_namespace n ON n.oid = v.relnamespace \
    CROSS JOIN LATERAL ( \
        SELECT a.grantee FROM pg_catalog.aclexplode(v.relacl) a \
        UNION \
        SELECT c.grantee FROM pg_catalog.pg_attribute att \
        CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) c \
        WHERE att.attrelid = v.oid AND att.attnum > 0 AND NOT att.attisdropped) g \
    WHERE ($1 IS NULL OR m.table_oid::pg_catalog.oid = $1) AND g.grantee <> v.relowner \
    GROUP BY v.oid, n.nspname, v.relname ORDER BY v.oid";

/// The `REVOKE` statements that leave the backing view of the TVIEW whose table
/// is `table` (of every TVIEW when `None`), and a tiered TVIEW's partitions, to
/// their owner alone, as `(relation, statement)`. Read-write: a fresh snapshot, which sees the statement
/// just run.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn grant_revocations(table: Option<Oid>) -> TViewResult<Vec<(Option<Oid>, Option<String>)>> {
    let args = [crate::utils::spi::oid(table)];
    crate::utils::spi::connect_mut(|client| {
        client
            .update(
                &GRANT_REVOCATIONS.replace("{meta}", &super::meta_table()),
                None,
                &args,
            )?
            .map(|row| Ok((row.get::<Oid>(1)?, row.get::<String>(2)?)))
            .collect::<Result<Vec<_>, spi::Error>>()
    })
    .map_err(|e| TViewError::CatalogError {
        operation: "Read the grants on backing views".to_string(),
        pg_error: e.to_string(),
    })
}

/// The `ALTER VIEW … OWNER TO` statements that give each backing view, and each
/// tier partition (`ALTER TABLE`), whose owner is not its table's that owner (only the TVIEW whose table is `table`,
/// unless `None`), as `(new owner, statement)`. Read-write: a fresh snapshot.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn owner_changes(table: Option<Oid>) -> TViewResult<Vec<(Option<Oid>, Option<String>)>> {
    let args = [crate::utils::spi::oid(table)];
    crate::utils::spi::connect_mut(|client| {
        client
            .update(
                &format!(
                    "SELECT t.relowner, pg_catalog.format('ALTER %s %I.%I OWNER TO %I', \
                            CASE WHEN v.relkind = 'v' THEN 'VIEW' ELSE 'TABLE' END, \
                            n.nspname, v.relname, pg_catalog.pg_get_userbyid(t.relowner)) \
                     FROM {} m \
                     JOIN pg_catalog.pg_class t ON t.oid = m.table_oid::pg_catalog.oid \
                     CROSS JOIN LATERAL ( \
                         SELECT m.view_oid::pg_catalog.oid AS rel \
                         UNION ALL \
                         SELECT h.inhrelid FROM pg_catalog.pg_inherits h \
                         WHERE m.tiers IS NOT NULL AND h.inhparent = t.oid) r \
                     JOIN pg_catalog.pg_class v ON v.oid = r.rel \
                     JOIN pg_catalog.pg_namespace n ON n.oid = v.relnamespace \
                     WHERE v.relowner <> t.relowner AND ($1 IS NULL OR t.oid = $1) \
                     ORDER BY v.oid",
                    super::meta_table()
                ),
                None,
                &args,
            )?
            .map(|row| Ok((row.get::<Oid>(1)?, row.get::<String>(2)?)))
            .collect::<Result<Vec<_>, spi::Error>>()
    })
    .map_err(|e| TViewError::CatalogError {
        operation: "Compare backing view owners with their tables'".to_string(),
        pg_error: e.to_string(),
    })
}

// --- Readers -----------------------------------------------------------------

/// The TVIEWs whose definitions read the current time and whose table the
/// caller owns (or may change as a member of its owner's role), by entity.
///
/// # Errors
/// Returns the query's error.
pub fn owned_time_dependent() -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(
        &format!(
            "SELECT m.entity::text FROM {} m JOIN pg_catalog.pg_class c ON c.oid = m.table_oid \
             WHERE m.time_dependent AND pg_catalog.pg_has_role(c.relowner, 'USAGE') \
             ORDER BY m.entity",
            super::meta_table()
        ),
        &[],
    )
}

/// Every TVIEW whose definition reads the current time.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn time_dependent() -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(
        &format!(
            "SELECT m.entity::text FROM {} m WHERE m.time_dependent ORDER BY m.entity",
            super::meta_table()
        ),
        &[],
    )
}

/// The TVIEWs whose definitions read the current time that the caller does not own
/// (nor may change as a member of its owner's role), schema-qualified: those
/// [`owned_time_dependent`] leaves out.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn unowned_time_dependent() -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(
        &format!(
            "SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname) \
             FROM {} m JOIN pg_catalog.pg_class c ON c.oid = m.table_oid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE m.time_dependent AND NOT pg_catalog.pg_has_role(c.relowner, 'USAGE') \
             ORDER BY 1",
            super::meta_table()
        ),
        &[],
    )
}

/// Record that this transaction wrote rows `keys` of `entity` (`None`: the whole
/// TVIEW) after its time boundary `boundary` was announced, though it began
/// before it: the drain refreshes them again once it commits. As the extension's
/// owner: the writer's right to write them was checked by the write itself.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be written.
pub fn hand_off(
    entity: &str,
    keys: &[Option<i64>],
    boundary: pgrx::pg_sys::TimestampTz,
) -> TViewResult<()> {
    let whole = keys.iter().any(Option::is_none);
    let pks: Vec<i64> = keys.iter().filter_map(|k| *k).collect();
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::run(
            &format!(
                "INSERT INTO {}.pg_tview_time_handoff (entity, pk, boundary) \
                 SELECT $1, k, $3 \
                 FROM pg_catalog.unnest(CASE WHEN $4 THEN ARRAY[NULL::pg_catalog.int8] \
                                             ELSE $2 END) k",
                crate::utils::ext_schema()
            ),
            &[
                crate::utils::spi::text(entity),
                crate::utils::spi::int8_array(pks),
                crate::utils::spi::timestamptz(boundary),
                crate::utils::spi::boolean(whole),
            ],
        )
    })
}

/// Record that the time refresh brought `entity`'s rows to this transaction's
/// `now()`, as the extension's owner: the caller's right to refresh it was checked.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be written.
pub fn record_time_boundary(entity: &str) -> TViewResult<()> {
    crate::owner::as_extension_owner(|| {
        crate::utils::spi::run(
            &format!(
                "INSERT INTO {}.pg_tview_time_boundary AS b (entity, boundary) \
                 VALUES ($1, pg_catalog.now()) \
                 ON CONFLICT (entity) DO UPDATE SET boundary = EXCLUDED.boundary",
                crate::utils::ext_schema()
            ),
            &[crate::utils::spi::text(entity)],
        )
    })
}

/// TVIEWs whose backing view's own rule depends on column `column` of `relid`
/// (the column-level `pg_depend` entries of its rewrite rule): the definitions
/// that name the column, as `(entity, schema, view)`. A view the TVIEW reads
/// follows a rename by itself.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn reading_column(relid: Oid, column: &str) -> TViewResult<Vec<(String, String, Oid)>> {
    let query = format!(
        "{} SELECT DISTINCT m.entity, n.nspname::text AS schema, m.view_oid::oid AS view_oid \
         FROM reads r \
         JOIN {} m ON m.view_oid::oid = r.root \
         JOIN pg_catalog.pg_class t ON t.oid = m.table_oid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = r.relid AND a.attnum = r.attnum \
         WHERE r.depth = 0 AND r.relid = $1 AND a.attname = $2 \
         ORDER BY m.entity",
        crate::lineage::reads::view_reads_cte(&format!(
            "SELECT m.view_oid::pg_catalog.oid, m.view_oid::pg_catalog.oid, 0 FROM {} m",
            super::meta_table()
        )),
        super::meta_table()
    );
    crate::utils::spi::connect(|client| {
        let args = [
            crate::utils::spi::oid(relid),
            crate::utils::spi::text(column),
        ];
        let mut out = Vec::new();
        for row in client.select(&query, None, &args)? {
            let entity: Option<String> = row["entity"].value()?;
            let schema: Option<String> = row["schema"].value()?;
            let view_oid: Option<Oid> = row["view_oid"].value()?;
            if let (Some(e), Some(s), Some(v)) = (entity, schema, view_oid) {
                out.push((e, s, v));
            }
        }
        Ok::<_, spi::Error>(out)
    })
    .map_err(|e| crate::utils::spi::catalog_error("Find TVIEWs reading the renamed column", &e))
}

/// The TVIEWs other than `entity` whose view reads its view `view_oid` or its
/// table `table_oid`, directly or through views, as `(entity, table)`, each after
/// the others it reads.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn readers_of(entity: &str, view_oid: Oid, table_oid: Oid) -> TViewResult<Vec<(String, Oid)>> {
    let (meta_table, reads) = (
        super::meta_table(),
        format!("{}.reads", crate::utils::ext_schema()),
    );
    // Its view or its table. A TVIEW reads everything the TVIEWs it reads do, and
    // their views: it reads more of the others' views and tables than any of them.
    crate::utils::spi::connect(|client| {
        let mut dependents = Vec::new();
        for row in client.select(
            &format!(
                "SELECT m.entity::text, m.table_oid FROM {meta_table} m \
                 JOIN pg_catalog.pg_class c ON c.oid = m.table_oid \
                 WHERE m.entity <> $1 \
                   AND EXISTS (SELECT 1 FROM {reads} r \
                               WHERE r.entity = m.entity AND r.relid IN ($2, $3)) \
                 ORDER BY (SELECT count(*) FROM {reads} r JOIN {meta_table} o \
                           ON r.relid IN (o.view_oid, o.table_oid) AND o.entity <> r.entity \
                           WHERE r.entity = m.entity), m.entity"
            ),
            None,
            &[
                crate::utils::spi::text(entity),
                crate::utils::spi::oid(view_oid),
                crate::utils::spi::oid(table_oid),
            ],
        )? {
            if let (Some(dependent), Some(table)) = (row.get::<String>(1)?, row.get::<Oid>(2)?) {
                dependents.push((dependent, table));
            }
        }
        Ok::<_, spi::Error>(dependents)
    })
    .map_err(|e| crate::utils::spi::catalog_error("Find the TVIEWs reading a replaced one", &e))
}

/// The TVIEWs reading any of `columns` of `table` (or reading it with columns
/// unknown), by entity: what a new generation expression of those columns
/// changes.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn column_readers_of(table: Oid, columns: &[String]) -> TViewResult<Vec<String>> {
    entities(
        &format!(
            "SELECT DISTINCT m.entity::text FROM {} m, {}.pg_tviews_plan_tables(m.plan) t \
             WHERE t.relid = $1 \
               AND (pg_catalog.cardinality(t.columns) = 0 \
                    OR t.columns OPERATOR(pg_catalog.&&) $2::pg_catalog.text[]) \
             ORDER BY 1",
            super::meta_table(),
            crate::utils::ext_schema()
        ),
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::text_array(columns.to_vec()),
        ],
        "Find the TVIEWs reading a column",
    )
}

/// The TVIEWs whose values show the enum `enum_type`, by entity: they read a
/// column of it (directly, through a domain over it or as an array of it), or
/// their backing view names it. What renaming one of its labels changes.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn type_readers_of(enum_type: Oid) -> TViewResult<Vec<String>> {
    entities(
        &format!(
            "WITH RECURSIVE types(oid) AS ( \
                 SELECT $1::pg_catalog.oid \
                 UNION SELECT t.oid FROM pg_catalog.pg_type t, types \
                       WHERE t.typbasetype = types.oid OR t.typelem = types.oid) \
             SELECT DISTINCT m.entity::text FROM {} m \
             WHERE EXISTS (SELECT 1 FROM pg_catalog.pg_depend d \
                           JOIN pg_catalog.pg_rewrite r ON r.oid = d.objid \
                           WHERE d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass \
                             AND r.ev_class = m.view_oid::pg_catalog.oid \
                             AND d.refclassid = 'pg_catalog.pg_type'::pg_catalog.regclass \
                             AND d.refobjid IN (SELECT oid FROM types)) \
                OR EXISTS (SELECT 1 FROM {}.pg_tviews_plan_tables(m.plan) t \
                           JOIN pg_catalog.pg_attribute a \
                             ON a.attrelid = t.relid AND a.attnum > 0 AND NOT a.attisdropped \
                           WHERE a.atttypid IN (SELECT oid FROM types)) \
             ORDER BY 1",
            super::meta_table(),
            crate::utils::ext_schema()
        ),
        &[crate::utils::spi::oid(enum_type)],
        "Find the TVIEWs showing an enum",
    )
}

/// The entities `sql` returns, as `operation` names the failure.
fn entities(
    sql: &str,
    args: &[pgrx::datum::DatumWithOid<'_>],
    operation: &str,
) -> TViewResult<Vec<String>> {
    crate::utils::spi::strings(sql, args)
        .map_err(|e| crate::utils::spi::catalog_error(operation, &e))
}

/// The TVIEWs whose plan does not know which columns of `table` they read (a
/// whole-row read, a system column, a declared function reading it, a plan
/// stored without read sets), by entity: what a change of its row type (a
/// column added, dropped or renamed) may change without a trigger firing.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn whole_readers_of(table: Oid) -> TViewResult<Vec<String>> {
    let mut readers = Vec::new();
    for entity in table_readers_of(table)? {
        let unknown = super::TviewMeta::load_by_entity(&entity)?.is_none_or(|meta| {
            super::facts::read_set(&meta, table.to_u32()) == crate::decide::ReadSet::Unknown
        });
        if unknown {
            readers.push(entity);
        }
    }
    Ok(readers)
}

/// The TVIEWs whose plan reads `table`, by entity, whatever triggers they have
/// on it.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn table_readers_of(table: Oid) -> TViewResult<Vec<String>> {
    entities(
        &format!(
            "SELECT DISTINCT m.entity::text FROM {} m, {}.pg_tviews_plan_tables(m.plan) t \
             WHERE t.relid = $1 ORDER BY 1",
            super::meta_table(),
            crate::utils::ext_schema()
        ),
        &[crate::utils::spi::oid(table)],
        "Find the TVIEWs reading a table",
    )
}

/// The TVIEWs reading the materialized view `matview` under the `full_refresh`
/// policy (their own for it, or the TVIEW's), by entity.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn full_refresh_readers_of(matview: Oid) -> TViewResult<Vec<String>> {
    let args = [crate::utils::spi::oid(matview)];
    crate::utils::spi::connect(|client| {
        client
            .select(
                &format!(
                    "SELECT entity::text FROM {} \
                     WHERE $1::pg_catalog.oid::pg_catalog.regclass = ANY (uncascaded_oids) \
                       AND COALESCE(uncascaded_table_policies[pg_catalog.array_position( \
                               uncascaded_table_oids, $1::pg_catalog.oid::pg_catalog.regclass)], \
                           uncascaded_policy) = 'full_refresh' \
                     ORDER BY entity",
                    super::meta_table()
                ),
                None,
                &args,
            )?
            .map(|row| row.get::<String>(1))
            .collect::<Result<Vec<_>, _>>()
            .map(|entities| entities.into_iter().flatten().collect())
    })
    .map_err(|e| TViewError::CatalogError {
        operation: "Find the TVIEWs reading a refreshed materialized view".to_string(),
        pg_error: e.to_string(),
    })
}

// --- Relations ---------------------------------------------------------------

/// The catalog table's OID, once it exists: read from the system caches, without
/// a query (the kept plans' cache, which every catalog read goes through, asks
/// for it).
#[must_use]
pub fn meta_table_oid() -> Option<Oid> {
    let schema = std::ffi::CString::new(crate::utils::ext_schema()).ok()?;
    // SAFETY: catalog lookups by name inside a transaction; the names are
    // NUL-terminated.
    unsafe {
        let schema = pg_sys::get_namespace_oid(schema.as_ptr(), true);
        let table = pg_sys::get_relname_relid(c"pg_tview_meta".as_ptr(), schema);
        (schema != pg_sys::InvalidOid && table != pg_sys::InvalidOid).then_some(table)
    }
}

/// Table `table`, read inside a function, as `(relname, relkind, entity)`: the
/// entity when it is a TVIEW's table.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn function_read_relation(
    table: Oid,
) -> TViewResult<(Option<String>, Option<String>, Option<String>)> {
    crate::utils::spi::connect(|client| {
        client
            .select(
                &format!(
                    "SELECT c.relname::text, c.relkind::text, \
                            (SELECT m.entity::text FROM {} m WHERE m.table_oid::pg_catalog.oid = c.oid) \
                     FROM pg_catalog.pg_class c WHERE c.oid = $1",
                    super::meta_table()
                ),
                None,
                &[crate::utils::spi::oid(table)],
            )?
            .first()
            .get_three::<String, String, String>()
    })
    .map_err(|e| TViewError::CatalogError {
        operation: "Read a table a function reads".to_string(),
        pg_error: e.to_string(),
    })
}

/// The type of column `column` of the backing view of the TVIEW whose table is
/// `table`; `None` when there is no such column.
///
/// # Errors
/// Returns the query's error.
pub fn view_column_type(table: Oid, column: &str) -> TViewResult<Option<Oid>> {
    crate::utils::spi::one::<Oid>(
        &format!(
            "SELECT a.atttypid FROM {} m JOIN pg_catalog.pg_attribute a \
             ON a.attrelid = m.view_oid::pg_catalog.oid \
             WHERE m.table_oid::pg_catalog.oid = $1 AND a.attname = $2 AND NOT a.attisdropped",
            super::meta_table()
        ),
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::text(column),
        ],
    )
}

/// A TVIEW's table, as [`tables`] lists it.
pub struct Table {
    pub entity: String,
    pub unlogged: bool,
    pub oid: Oid,
}

/// The table of every registered TVIEW (or only `entity`'s), ordered by entity.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn tables(entity: Option<&str>) -> TViewResult<Vec<Table>> {
    let query = format!(
        "SELECT m.entity, t.relpersistence = 'u' AS unlogged, \
                m.table_oid::oid AS table_oid \
         FROM {} m \
         JOIN pg_class t ON t.oid = m.table_oid \
         WHERE $1::text IS NULL OR m.entity = $1 \
         ORDER BY m.entity",
        super::meta_table()
    );
    crate::utils::spi::connect(|client| {
        let args = [crate::utils::spi::text(entity)];
        let mut out = Vec::new();
        for row in client.select(&query, None, &args)? {
            out.push(Table {
                entity: row["entity"].value()?.unwrap_or_default(),
                unlogged: row["unlogged"].value()?.unwrap_or(false),
                oid: row["table_oid"].value()?.unwrap_or(pg_sys::InvalidOid),
            });
        }
        Ok::<_, spi::Error>(out)
    })
    .map_err(|e| TViewError::CatalogError {
        operation: "Load TVIEW relations".to_string(),
        pg_error: e.to_string(),
    })
}

/// The GraphQL type name ([`super::typename`]), quoted, schema-qualified table
/// and table OID of each of `entities`, as `(entity, typename, table, oid)`.
///
/// # Errors
/// A [`TViewError::CatalogError`] when the catalog cannot be read.
pub fn typenames_and_tables(
    entities: Vec<String>,
) -> TViewResult<Vec<(String, String, String, Oid)>> {
    crate::utils::spi::connect(|client| {
        let args = [crate::utils::spi::text_array(entities)];
        let mut out = Vec::new();
        for row in client.select(
            &format!(
                "SELECT m.entity, m.typename, m.table_oid, \
                        quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS tbl \
                 FROM {} m \
                 JOIN pg_class c ON c.oid = m.table_oid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE m.entity = ANY($1)",
                super::meta_table()
            ),
            None,
            &args,
        )? {
            let entity: String = row["entity"].value()?.unwrap_or_default();
            let typename: String = row["typename"].value()?.unwrap_or_default();
            let table: String = row["tbl"].value()?.unwrap_or_default();
            let oid: Oid = row["table_oid"].value()?.unwrap_or(pg_sys::InvalidOid);
            out.push((entity, typename, table, oid));
        }
        Ok::<_, spi::Error>(out)
    })
    .map_err(|e| TViewError::CatalogError {
        operation: "Load TVIEWs for the report".to_string(),
        pg_error: e.to_string(),
    })
}

// --- Visibility (the guard, row security on tv_*) ------------------------------

/// The guards of the TVIEWs' own tables (`crate::guard`, whose trigger function
/// is `handler`) as the trigger check's problem rows: one missing, disabled, switched to `ENABLE
/// REPLICA`, or on a table a logical replication subscription writes (its apply
/// worker fires no ordinary trigger: `pg_tviews` is no longer the table's only
/// writer).
pub fn guard_problems_sql(handler: &str) -> String {
    format!(
        "WITH guards AS ( \
             SELECT m.entity, m.table_oid::pg_catalog.oid AS relid, t.tgname, t.tgenabled \
             FROM {schema}.pg_tview_meta m \
             LEFT JOIN (pg_catalog.pg_trigger t \
                        JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
                         AND p.pronamespace = '{schema}'::pg_catalog.regnamespace \
                         AND p.proname = '{handler}') \
               ON t.tgrelid = m.table_oid::pg_catalog.oid \
         ) \
         SELECT 'missing', pg_catalog.format('{handler} on %s (%s)', \
                                             g.relid::pg_catalog.regclass, g.entity) \
         FROM guards g WHERE g.tgname IS NULL \
         UNION ALL \
         SELECT 'disabled', pg_catalog.format('%I on %s%s', g.tgname, \
                                              g.relid::pg_catalog.regclass, \
                                              CASE g.tgenabled WHEN 'R' THEN \
                                                ' (ENABLE REPLICA: refuses writes only when \
                                                 session_replication_role is replica)' \
                                              WHEN 'D' THEN '' \
                                              ELSE ' (a logical replication subscription \
                                                 writes the TVIEW table: pg_tviews is no \
                                                 longer its only writer)' END) \
         FROM guards g WHERE g.tgenabled IN ('D', 'R') \
            OR (g.tgname IS NOT NULL \
                AND EXISTS (SELECT 1 FROM pg_catalog.pg_subscription_rel s \
                            WHERE s.srrelid = g.relid)) \
         ORDER BY 1, 2",
        schema = crate::utils::ext_schema(),
    )
}

/// The TVIEW tables with row security enabled.
///
/// # Errors
/// The catalog cannot be read.
pub fn tables_with_row_security() -> TViewResult<Vec<Oid>> {
    crate::utils::spi::oids(
        &format!(
            "SELECT m.table_oid::pg_catalog.oid FROM {} m \
             JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) m.table_oid::pg_catalog.oid \
             WHERE c.relrowsecurity ORDER BY 1",
            super::meta_table()
        ),
        &[],
    )
}

/// The health check's `tv_policies` warnings, one message per row: a TVIEW others
/// read without row security while a table it reads filters its readers, and one
/// embedding rows of a table whose policies differ from its own (its root tables,
/// whose rows are its own, aside).
///
/// # Errors
/// The catalog or the policies cannot be read.
pub fn tv_policy_warnings() -> TViewResult<Vec<String>> {
    let (entities, roots): (Vec<String>, Vec<Oid>) = super::TviewMeta::load_all()?
        .iter()
        .flat_map(|meta| {
            meta.plan
                .paths
                .iter()
                .filter(|path| path.root)
                .map(|path| (meta.entity_name.clone(), path.source_oid))
                .collect::<Vec<_>>()
        })
        .unzip();
    crate::utils::spi::strings(
        &tv_policy_warnings_sql(),
        &[
            crate::utils::spi::text_array(entities),
            crate::utils::spi::oid_array(roots),
        ],
    )
}

/// The query of [`tv_policy_warnings`]: `$1` and `$2` pair each TVIEW with a root
/// table of its plan.
fn tv_policy_warnings_sql() -> String {
    format!(
        "WITH tv AS ( \
             SELECT m.entity, m.table_oid::pg_catalog.oid AS tv, c.relrowsecurity AS rls, \
                    c.relowner, c.relacl \
             FROM {schema}.pg_tview_meta m \
             JOIN pg_catalog.pg_class c ON c.oid = m.table_oid::pg_catalog.oid \
         ), \
         policed AS ( \
             SELECT DISTINCT r.entity, r.relid \
             FROM {schema}.reads r \
             JOIN pg_catalog.pg_class c ON c.oid = r.relid \
             WHERE c.relkind IN ('r', 'p') AND c.relrowsecurity \
               AND EXISTS (SELECT 1 FROM pg_catalog.pg_policy p WHERE p.polrelid = r.relid) \
         ), \
         roots AS ( \
             SELECT r.entity, r.relid \
             FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]), \
                            pg_catalog.unnest($2::pg_catalog.oid[])) r(entity, relid) \
         ), \
         sig AS ( \
             SELECT p.polrelid AS relid, \
                    pg_catalog.string_agg(pg_catalog.format('%s/%s/%s/%s', p.polcmd, \
                        p.polpermissive, pg_catalog.pg_get_expr(p.polqual, p.polrelid), \
                        pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid)), ';' ORDER BY 1) AS s \
             FROM pg_catalog.pg_policy p GROUP BY p.polrelid \
         ) \
         SELECT pg_catalog.format('%s has no row security while %s, which it reads, filters \
                                   its readers: whoever reads %s reads what that policy hides', \
                                  tv.tv::pg_catalog.oid::pg_catalog.regclass, x.relid::pg_catalog.oid::pg_catalog.regclass, \
                                  tv.tv::pg_catalog.oid::pg_catalog.regclass) \
         FROM tv JOIN policed x ON x.entity = tv.entity \
         WHERE NOT tv.rls \
           AND EXISTS (SELECT 1 FROM pg_catalog.aclexplode(tv.relacl) a \
                       WHERE a.grantee <> tv.relowner AND a.privilege_type = 'SELECT') \
         UNION ALL \
         SELECT pg_catalog.format('%s embeds rows of %s, whose policies differ from its own: a \
                                   reader may read in a document a row that table hides from it', \
                                  tv.tv::pg_catalog.oid::pg_catalog.regclass, x.relid::pg_catalog.oid::pg_catalog.regclass) \
         FROM tv JOIN policed x ON x.entity = tv.entity \
         LEFT JOIN sig child ON child.relid = x.relid \
         LEFT JOIN sig own ON own.relid = tv.tv \
         WHERE tv.rls \
           AND NOT EXISTS (SELECT 1 FROM roots r WHERE r.entity = tv.entity AND r.relid = x.relid) \
           AND child.s IS DISTINCT FROM own.s \
         ORDER BY 1",
        schema = crate::utils::ext_schema(),
    )
}

/// The first logged TVIEW (`entity`'s, or any when `None`) reading an UNLOGGED
/// relation, a table its plan maps or a partition of one: the TVIEW's table and
/// that relation, by name.
///
/// # Errors
/// A failed catalog read.
pub fn unlogged_read(entity: Option<&str>) -> TViewResult<(Option<String>, Option<String>)> {
    let sql = format!(
        "SELECT m.table_oid::pg_catalog.oid::pg_catalog.regclass::pg_catalog.text, \
                r.oid::pg_catalog.regclass::pg_catalog.text \
         FROM {meta} m \
         JOIN pg_catalog.pg_class tv ON tv.oid = m.table_oid AND tv.relpersistence <> 'u' \
         CROSS JOIN LATERAL {schema}.pg_tviews_plan_tables(m.plan) e \
         CROSS JOIN LATERAL (SELECT p.relid FROM pg_catalog.pg_partition_tree(e.relid) p \
                             UNION SELECT e.relid) t \
         JOIN pg_catalog.pg_class r ON r.oid = t.relid AND r.relpersistence = 'u' \
         WHERE $1::pg_catalog.text IS NULL OR m.entity = $1 \
         ORDER BY 1, 2 LIMIT 1",
        schema = crate::utils::ext_schema(),
        meta = super::meta_table(),
    );
    crate::utils::spi::two::<String, String>(&sql, &[entity.into()])
}

/// Whether `table` is a tiered TVIEW's table (ADR 0318): its primary key holds
/// the tier column besides the identity.
///
/// # Errors
/// The catalog cannot be read.
pub fn is_tiered_table(table: Oid) -> TViewResult<bool> {
    Ok(crate::utils::spi::one::<bool>(
        &format!(
            "SELECT tiers IS NOT NULL FROM {} WHERE table_oid = $1::pg_catalog.oid",
            super::meta_table()
        ),
        &[crate::utils::spi::oid(table)],
    )?
    .unwrap_or(false))
}

/// The tiered TVIEW table `relation` is a tier partition of, and its tier (`h`
/// hot, `c` cold); `None` for any other relation.
///
/// # Errors
/// The catalog cannot be read.
pub fn tier_partition(relation: Oid) -> TViewResult<Option<(Oid, char)>> {
    Ok(crate::utils::spi::catalog_rows(
        &format!(
            "SELECT h.inhparent, \
                    CASE pg_catalog.pg_get_expr(p.relpartbound, p.oid) \
                    WHEN 'FOR VALUES IN (''c'')' THEN 'c' ELSE 'h' END \
             FROM pg_catalog.pg_inherits h \
             JOIN {} m ON m.table_oid = h.inhparent AND m.tiers IS NOT NULL \
             JOIN pg_catalog.pg_class p ON p.oid = h.inhrelid \
             WHERE h.inhrelid = $1",
            super::meta_table()
        ),
        &[crate::utils::spi::oid(relation)],
        |row| {
            Ok((
                row.get::<Oid>(1)?.unwrap_or(Oid::INVALID),
                row.get::<String>(2)?
                    .and_then(|t| t.chars().next())
                    .unwrap_or('h'),
            ))
        },
    )?
    .into_iter()
    .next())
}

/// The partition of tiered `table` that holds tier `tier` (`h`, `c`).
///
/// # Errors
/// The catalog cannot be read.
pub fn partition_of(table: Oid, tier: char) -> TViewResult<Option<Oid>> {
    crate::utils::spi::one::<Oid>(
        "SELECT i.inhrelid FROM pg_catalog.pg_inherits i \
         JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid \
         WHERE i.inhparent = $1 \
           AND pg_catalog.pg_get_expr(c.relpartbound, c.oid) = \
               pg_catalog.format('FOR VALUES IN (%L)', $2::pg_catalog.text)",
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::text(tier.to_string()),
        ],
    )
}
