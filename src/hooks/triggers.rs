//! `pg_tviews`' triggers switched off or dropped by hand.
//!
//! `ALTER TABLE … DISABLE TRIGGER` (`ALL`, `USER`, or a `pg_tviews` trigger by
//! name, on a table or one partition) lets writes past `pg_tviews`: the TVIEWs
//! reading that table are marked invalid in the same transaction
//! ([`crate::invalid`], cause `triggers_disabled`), and `pg_tviews_refresh`
//! repairs them once the triggers fire again. `ENABLE REPLICA` and `ENABLE
//! ALWAYS` of a `pg_tviews` trigger, and `DROP TRIGGER` of one, are refused:
//! `pg_tviews` alone installs and removes them.

use pgrx::pg_sys;

use crate::TViewResult;

/// A statement switching triggers of a table, or dropping one, resolved before
/// it runs.
pub(super) struct TriggerDdl {
    table: pg_sys::Oid,
    /// Triggers named by `ENABLE REPLICA TRIGGER`, `ENABLE ALWAYS TRIGGER` or
    /// `DROP TRIGGER`.
    refused_if_ours: Vec<(String, &'static str)>,
    /// The statement disables triggers.
    disables: bool,
}

/// The trigger DDL of the hook's statement, if any.
///
/// SAFETY: `pstmt` is null or the hook's valid statement.
pub(super) unsafe fn trigger_ddl_of(pstmt: *const pg_sys::PlannedStmt) -> Option<TriggerDdl> {
    use pg_sys::AlterTableType as A;
    // SAFETY: every pointer is null-checked; an ALTER TABLE's cells are
    // AlterTableCmds, a DROP's objects lists of String nodes.
    unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return None;
        }
        let node = (*pstmt).utilityStmt;
        match (*node).type_ {
            pg_sys::NodeTag::T_AlterTableStmt => {
                #[allow(clippy::cast_ptr_alignment)]
                // Reason: PostgreSQL Node* → AlterTableStmt* cast
                let stmt = &*node.cast::<pg_sys::AlterTableStmt>();
                let mut ddl = TriggerDdl {
                    table: pg_sys::InvalidOid,
                    refused_if_ours: Vec::new(),
                    disables: false,
                };
                let mut found = false;
                for i in 0..pg_sys::list_length(stmt.cmds) {
                    let cmd = pg_sys::list_nth(stmt.cmds, i).cast::<pg_sys::AlterTableCmd>();
                    if cmd.is_null() {
                        continue;
                    }
                    let name = || {
                        (!(*cmd).name.is_null()).then(|| {
                            std::ffi::CStr::from_ptr((*cmd).name)
                                .to_string_lossy()
                                .into_owned()
                        })
                    };
                    match (*cmd).subtype {
                        A::AT_DisableTrig | A::AT_DisableTrigAll | A::AT_DisableTrigUser => {
                            ddl.disables = true;
                            found = true;
                        }
                        A::AT_EnableReplicaTrig => {
                            ddl.refused_if_ours
                                .extend(name().map(|n| (n, "ENABLE REPLICA TRIGGER")));
                            found = true;
                        }
                        A::AT_EnableAlwaysTrig => {
                            ddl.refused_if_ours
                                .extend(name().map(|n| (n, "ENABLE ALWAYS TRIGGER")));
                            found = true;
                        }
                        _ => {}
                    }
                }
                if !found || stmt.relation.is_null() {
                    return None;
                }
                ddl.table = super::resolve_relation_oid(stmt.relation);
                (ddl.table != pg_sys::InvalidOid).then_some(ddl)
            }
            pg_sys::NodeTag::T_DropStmt => {
                #[allow(clippy::cast_ptr_alignment)] // Reason: PostgreSQL Node* → DropStmt* cast
                let stmt = &*node.cast::<pg_sys::DropStmt>();
                if stmt.removeType != pg_sys::ObjectType::OBJECT_TRIGGER
                    || pg_sys::list_length(stmt.objects) != 1
                {
                    return None;
                }
                let names = pg_sys::list_nth(stmt.objects, 0).cast::<pg_sys::List>();
                let len = pg_sys::list_length(names);
                if names.is_null() || len < 2 {
                    return None;
                }
                let last = pg_sys::list_nth(names, len - 1).cast::<pg_sys::String>();
                if last.is_null() || (*last).sval.is_null() {
                    return None;
                }
                let trigger = std::ffi::CStr::from_ptr((*last).sval)
                    .to_string_lossy()
                    .into_owned();
                let table_names = pg_sys::list_copy_head(names, len - 1);
                let table =
                    super::resolve_relation_oid(pg_sys::makeRangeVarFromNameList(table_names));
                (table != pg_sys::InvalidOid).then(|| TriggerDdl {
                    table,
                    refused_if_ours: vec![(trigger, "DROP TRIGGER")],
                    disables: false,
                })
            }
            _ => None,
        }
    }
}

impl TriggerDdl {
    /// Refuse the statement when it switches a `pg_tviews` trigger to fire in
    /// replica mode or always, or drops one.
    ///
    /// # Errors
    /// [`crate::TViewError::DefinitionRefused`] naming the trigger; a failed
    /// catalog read.
    pub(super) fn refuse(&self) -> TViewResult<()> {
        // pg_tviews' own trigger DDL runs as the table's owner, in an owner frame.
        if crate::owner::in_owner_frame() {
            return Ok(());
        }
        #[cfg(feature = "test-hooks")]
        if crate::config::test_allow_trigger_ddl() {
            return Ok(());
        }
        for (trigger, what) in &self.refused_if_ours {
            if is_watched_ours(self.table, trigger)? {
                return Err(crate::TViewError::DefinitionRefused {
                    reason: format!(
                        "{what} {trigger}: {trigger} is a pg_tviews trigger, which pg_tviews \
                         alone installs, switches and removes (a TVIEW reading {table} would \
                         go stale)",
                        table = crate::utils::qualified_relname_from_oid(self.table)
                            .unwrap_or_default()
                    ),
                });
            }
        }
        Ok(())
    }

    /// After the statement: mark the TVIEWs reading the table invalid when one
    /// of `pg_tviews`' triggers on it (or on one of its partitions) no longer
    /// fires.
    ///
    /// # Errors
    /// A failed catalog read or write.
    pub(super) fn mark_readers(&self) -> TViewResult<()> {
        if !self.disables {
            return Ok(());
        }
        #[cfg(feature = "test-hooks")]
        if crate::config::test_allow_trigger_ddl() {
            return Ok(());
        }
        let (entities, tables): (Vec<String>, Vec<pg_sys::Oid>) =
            crate::catalog::reach::registered_tables()?
                .into_iter()
                .map(|(entity, table, _)| (entity, table))
                .unzip();
        let sql = format!(
            "WITH t AS (SELECT $1::pg_catalog.oid AS relid, \
                               COALESCE(pg_catalog.pg_partition_root($1), $1) AS root) \
             SELECT DISTINCT x.entity, pg_catalog.format('%I.%I', n.nspname, c.relname) \
             FROM t JOIN pg_catalog.pg_class c ON c.oid = t.root \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace, \
                  (SELECT r.entity, r.relid FROM {schema}.reads r \
                      UNION ALL SELECT m.entity, m.relid \
                      FROM ROWS FROM (pg_catalog.unnest($2::pg_catalog.text[]), pg_catalog.unnest($3::pg_catalog.oid[])) \
                           AS m(entity, relid)) x \
             WHERE x.relid IN (t.relid, t.root) \
               AND EXISTS ( \
                   SELECT 1 FROM pg_catalog.pg_trigger g \
                   JOIN pg_catalog.pg_proc p ON p.oid = g.tgfoid \
                   WHERE g.tgrelid IN (SELECT t.relid UNION \
                                       SELECT c.relid FROM pg_catalog.pg_partition_tree(t.relid) c) \
                     AND p.pronamespace = '{schema}'::pg_catalog.regnamespace \
                     AND p.proname IN ({handlers}) \
                     AND g.tgenabled NOT IN ('O', 'A')) \
             ORDER BY 1",
            schema = crate::utils::ext_schema(),
            handlers = crate::dependency::triggers::all_handlers_sql(),
        );
        let readers = crate::utils::spi::rows(
            &sql,
            &[
                crate::utils::spi::oid(self.table),
                crate::utils::spi::text_array_of(&entities),
                crate::utils::spi::oid_array(tables),
            ],
            |row| Ok((row.get::<String>(1)?, row.get::<String>(2)?)),
        )?;
        let marks: Vec<(String, crate::invalid::Mark, Option<String>)> = readers
            .into_iter()
            .filter_map(|(entity, source)| {
                Some((
                    entity?,
                    crate::invalid::Mark {
                        cause: crate::invalid::Cause::TriggersDisabled,
                        source: source?,
                    },
                    None,
                ))
            })
            .collect();
        crate::invalid::mark(&marks)
    }
}

/// Whether `trigger` on `table` is one of `pg_tviews`' triggers of this release
/// (an older release's took the entity as argument), and a TVIEW reads the table
/// (or the root of its partition tree) or it is a TVIEW's table. An orphaned or
/// older trigger may go.
fn is_watched_ours(table: pg_sys::Oid, trigger: &str) -> TViewResult<bool> {
    let tables: Vec<pg_sys::Oid> = crate::catalog::reach::registered_tables()?
        .into_iter()
        .map(|(_, table, _)| table)
        .collect();
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger g \
                        JOIN pg_catalog.pg_proc p ON p.oid = g.tgfoid \
                        WHERE g.tgrelid = $1 AND g.tgname = $2 AND g.tgnargs = 0 \
                          AND p.pronamespace = '{schema}'::pg_catalog.regnamespace \
                          AND p.proname IN ({handlers})) \
            AND EXISTS (SELECT 1 FROM {schema}.reads r \
                        WHERE r.relid IN ($1, COALESCE(pg_catalog.pg_partition_root($1), $1)) \
                        UNION ALL \
                        SELECT 1 WHERE $1 = ANY ($3::pg_catalog.oid[]))",
        schema = crate::utils::ext_schema(),
        handlers = crate::dependency::triggers::all_handlers_sql(),
    );
    Ok(crate::utils::spi::one::<bool>(
        &sql,
        &[
            crate::utils::spi::oid(table),
            crate::utils::spi::text(trigger),
            crate::utils::spi::oid_array(tables),
        ],
    )?
    .unwrap_or(false))
}

/// The tables a `COPY … FROM` or a `TRUNCATE` writes, with its verb, when the
/// session runs in replica mode ([`crate::replica_role`]): nothing otherwise.
///
/// SAFETY: `pstmt` is null or the hook's valid statement.
pub(super) unsafe fn replica_writes_of(
    pstmt: *const pg_sys::PlannedStmt,
) -> Vec<(pg_sys::Oid, &'static str)> {
    if !crate::replica_role::is_replica() {
        return Vec::new();
    }
    // SAFETY: every pointer is null-checked; a TRUNCATE's relations are RangeVars.
    unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return Vec::new();
        }
        let node = (*pstmt).utilityStmt;
        let mut names: Vec<(*mut pg_sys::RangeVar, &'static str)> = Vec::new();
        match (*node).type_ {
            pg_sys::NodeTag::T_CopyStmt => {
                #[allow(clippy::cast_ptr_alignment)] // Reason: PostgreSQL Node* → CopyStmt* cast
                let stmt = &*node.cast::<pg_sys::CopyStmt>();
                if stmt.is_from && !stmt.relation.is_null() {
                    names.push((stmt.relation, "COPY FROM"));
                }
            }
            pg_sys::NodeTag::T_TruncateStmt => {
                #[allow(clippy::cast_ptr_alignment)]
                // Reason: PostgreSQL Node* → TruncateStmt* cast
                let stmt = &*node.cast::<pg_sys::TruncateStmt>();
                for i in 0..pg_sys::list_length(stmt.relations) {
                    let rv = pg_sys::list_nth(stmt.relations, i).cast::<pg_sys::RangeVar>();
                    if !rv.is_null() {
                        names.push((rv, "TRUNCATE"));
                    }
                }
            }
            _ => {}
        }
        names
            .into_iter()
            .map(|(rv, what)| (super::resolve_relation_oid(rv), what))
            .filter(|(relid, _)| *relid != pg_sys::InvalidOid)
            .collect()
    }
}

/// `CREATE SUBSCRIPTION` or `ALTER SUBSCRIPTION … REFRESH | ADD | SET
/// PUBLICATION`: the apply worker writes the tables it subscribes without
/// firing `pg_tviews`' statement triggers. The readers of each table read by a
/// TVIEW and newly subscribed are marked invalid (cause `subscribed`) after a
/// `CREATE`, whose remote slot a rollback would orphan; an `ALTER` is refused.
pub(super) struct SubscriptionDdl {
    create: bool,
    /// The (TVIEW, table) pairs subscribed before the statement.
    before: std::collections::BTreeSet<(String, String)>,
}

/// The subscription DDL of the hook's statement, if any.
///
/// SAFETY: `pstmt` is null or the hook's valid statement.
pub(super) unsafe fn subscription_ddl_of(
    pstmt: *const pg_sys::PlannedStmt,
) -> TViewResult<Option<SubscriptionDdl>> {
    use pg_sys::AlterSubscriptionType as K;
    // SAFETY: every pointer is null-checked.
    let create = unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return Ok(None);
        }
        let node = (*pstmt).utilityStmt;
        match (*node).type_ {
            pg_sys::NodeTag::T_CreateSubscriptionStmt => true,
            pg_sys::NodeTag::T_AlterSubscriptionStmt => {
                #[allow(clippy::cast_ptr_alignment)]
                // Reason: PostgreSQL Node* → AlterSubscriptionStmt* cast
                let stmt = &*node.cast::<pg_sys::AlterSubscriptionStmt>();
                if !matches!(
                    stmt.kind,
                    K::ALTER_SUBSCRIPTION_REFRESH
                        | K::ALTER_SUBSCRIPTION_ADD_PUBLICATION
                        | K::ALTER_SUBSCRIPTION_SET_PUBLICATION
                ) {
                    return Ok(None);
                }
                false
            }
            _ => return Ok(None),
        }
    };
    Ok(Some(SubscriptionDdl {
        create,
        before: subscribed_reads()?,
    }))
}

impl SubscriptionDdl {
    /// After the statement: refuse an `ALTER` that subscribed a table a TVIEW
    /// reads, mark the readers after a `CREATE`.
    ///
    /// # Errors
    /// [`crate::TViewError::DefinitionRefused`] naming the TVIEW and the table;
    /// a failed catalog read or write.
    pub(super) fn follow(&self) -> TViewResult<()> {
        let added: Vec<(String, String)> = subscribed_reads()?
            .into_iter()
            .filter(|pair| !self.before.contains(pair))
            .collect();
        let Some((entity, table)) = added.first() else {
            return Ok(());
        };
        if !self.create {
            return Err(crate::TViewError::DefinitionRefused {
                reason: format!(
                    "the subscription would write {table}, which tv_{entity} reads: the apply \
                     worker fires no statement trigger, and the TVIEW would go stale. Take \
                     {table} out of the publication, or drop the TVIEW first"
                ),
            });
        }
        let marks: Vec<(String, crate::invalid::Mark, Option<String>)> = added
            .into_iter()
            .map(|(entity, table)| {
                (
                    entity,
                    crate::invalid::Mark {
                        cause: crate::invalid::Cause::Subscribed,
                        source: table,
                    },
                    None,
                )
            })
            .collect();
        crate::invalid::mark(&marks)
    }
}

/// Every (TVIEW, table) pair where a TVIEW reads a table (or the root of the
/// partition tree of one) a subscription writes, the table qualified.
fn subscribed_reads() -> TViewResult<std::collections::BTreeSet<(String, String)>> {
    let sql = format!(
        "SELECT DISTINCT r.entity, pg_catalog.format('%I.%I', n.nspname, c.relname) \
         FROM pg_catalog.pg_subscription_rel s \
         JOIN pg_catalog.pg_class c ON c.oid = s.srrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN {schema}.reads r \
           ON r.relid IN (s.srrelid, COALESCE(pg_catalog.pg_partition_root(s.srrelid), s.srrelid))",
        schema = crate::utils::ext_schema(),
    );
    let rows = crate::utils::spi::rows(&sql, &[], |row| {
        Ok((row.get::<String>(1)?, row.get::<String>(2)?))
    })?;
    Ok(rows
        .into_iter()
        .filter_map(|(entity, table)| Some((entity?, table?)))
        .collect())
}

/// A `COPY … FROM` into `pg_tview_meta` its rebind trigger does not see
/// (disabled, as `pg_restore --disable-triggers` leaves it, or enabled for the
/// origin in replica mode): the plans it loads keep the source database's
/// relation OIDs. The TVIEWs it registers are marked invalid (cause
/// `unbound`) until `pg_tviews_reregister` derives their plans again.
pub(super) struct UnboundCopy {
    /// The entities registered before the statement.
    before: std::collections::BTreeSet<String>,
}

/// The unbound catalog load of the hook's statement, if it is one.
///
/// SAFETY: `pstmt` is null or the hook's valid statement.
pub(super) unsafe fn unbound_copy_of(
    pstmt: *const pg_sys::PlannedStmt,
) -> TViewResult<Option<UnboundCopy>> {
    let Some(meta) = crate::catalog::queries::meta_table_oid() else {
        return Ok(None);
    };
    // SAFETY: every pointer is null-checked.
    let into_meta = unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return Ok(None);
        }
        let node = (*pstmt).utilityStmt;
        if (*node).type_ != pg_sys::NodeTag::T_CopyStmt {
            return Ok(None);
        }
        #[allow(clippy::cast_ptr_alignment)] // Reason: PostgreSQL Node* → CopyStmt* cast
        let stmt = &*node.cast::<pg_sys::CopyStmt>();
        stmt.is_from
            && !stmt.relation.is_null()
            && super::resolve_relation_oid(stmt.relation) == meta
    };
    if !into_meta {
        return Ok(None);
    }
    let fires = crate::catalog::reach::rebind_trigger_enabled(meta)?
        .into_iter()
        .any(|enabled| match enabled.as_str() {
            "A" => true,
            "O" => !crate::replica_role::is_replica(),
            "R" => crate::replica_role::is_replica(),
            _ => false,
        });
    if fires {
        return Ok(None);
    }
    Ok(Some(UnboundCopy {
        before: registered()?
            .into_iter()
            .map(|(entity, _)| entity)
            .collect(),
    }))
}

impl UnboundCopy {
    /// After the load: mark each TVIEW it registered.
    ///
    /// # Errors
    /// A failed catalog read or write.
    pub(super) fn follow(&self) -> TViewResult<()> {
        let marks: Vec<(String, crate::invalid::Mark, Option<String>)> = registered()?
            .into_iter()
            .filter(|(entity, _)| !self.before.contains(entity))
            .map(|(entity, table)| {
                (
                    entity,
                    crate::invalid::Mark {
                        cause: crate::invalid::Cause::Unbound,
                        source: table,
                    },
                    None,
                )
            })
            .collect();
        if marks.is_empty() {
            return Ok(());
        }
        crate::invalid::mark(&marks)
    }
}

/// Every registered TVIEW: its entity and its table.
fn registered() -> TViewResult<Vec<(String, String)>> {
    Ok(crate::catalog::reach::registered_tables()?
        .into_iter()
        .map(|(entity, _, table)| (entity, table))
        .collect())
}
