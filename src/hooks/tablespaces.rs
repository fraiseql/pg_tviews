//! A user's move of a TVIEW's relations to another tablespace, refused: their
//! placement is the TVIEW's options `tablespace` and `index_tablespace` (ADR
//! 0318), which `pg_tviews_create_or_replace()` changes.

use super::statements::resolve_relation_oid;
use crate::error::{TViewError, TViewResult};
use pgrx::pg_sys;

/// A statement that moves relations to another tablespace, resolved before it
/// runs.
pub(super) enum TablespaceMove {
    /// `ALTER TABLE` or `ALTER INDEX … SET TABLESPACE` of one relation.
    One(pg_sys::Oid),
    /// `ALTER TABLE` or `ALTER INDEX … ALL IN TABLESPACE … SET TABLESPACE`: the
    /// relations of `relkinds` in tablespace `from` (`InvalidOid`: the
    /// database's default), owned by one of `roles` when any is named.
    All {
        from: pg_sys::Oid,
        relkinds: &'static str,
        roles: Vec<pg_sys::Oid>,
    },
}

/// The move `pstmt` makes, if it is one.
///
/// SAFETY: `pstmt` is null or the hook's valid statement.
pub(super) unsafe fn tablespace_move_of(
    pstmt: *const pg_sys::PlannedStmt,
) -> Option<TablespaceMove> {
    // SAFETY: every pointer is null-checked before it is dereferenced; the
    // nodes are cast by their tag.
    unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return None;
        }
        let node = (*pstmt).utilityStmt;
        #[allow(clippy::cast_ptr_alignment)] // Reason: PostgreSQL Node* → statement cast by tag
        match (*node).type_ {
            pg_sys::NodeTag::T_AlterTableStmt => {
                let stmt = &*node.cast::<pg_sys::AlterTableStmt>();
                let moves = (0..pg_sys::list_length(stmt.cmds)).any(|i| {
                    let cmd = pg_sys::list_nth(stmt.cmds, i).cast::<pg_sys::AlterTableCmd>();
                    !cmd.is_null() && (*cmd).subtype == pg_sys::AlterTableType::AT_SetTableSpace
                });
                if !moves {
                    return None;
                }
                let relid = resolve_relation_oid(stmt.relation);
                (relid != pg_sys::InvalidOid).then_some(TablespaceMove::One(relid))
            }
            pg_sys::NodeTag::T_AlterTableMoveAllStmt => {
                let stmt = &*node.cast::<pg_sys::AlterTableMoveAllStmt>();
                let relkinds = match stmt.objtype {
                    pg_sys::ObjectType::OBJECT_TABLE => "rp",
                    pg_sys::ObjectType::OBJECT_INDEX => "iI",
                    _ => return None,
                };
                // As PostgreSQL resolves them (AlterTableMoveAll): an unknown
                // tablespace or role raises its own error here.
                let name = |n: *mut std::ffi::c_char| {
                    std::ffi::CStr::from_ptr(n).to_string_lossy().into_owned()
                };
                let from = crate::ddl::create::tablespace_oid(&name(stmt.orig_tablespacename));
                let to = crate::ddl::create::tablespace_oid(&name(stmt.new_tablespacename));
                if from == to {
                    return None;
                }
                let roles = (0..pg_sys::list_length(stmt.roles))
                    .map(|i| {
                        pg_sys::get_rolespec_oid(
                            pg_sys::list_nth(stmt.roles, i).cast::<pg_sys::RoleSpec>(),
                            false,
                        )
                    })
                    .collect();
                Some(TablespaceMove::All {
                    from,
                    relkinds,
                    roles,
                })
            }
            _ => None,
        }
    }
}

impl TablespaceMove {
    /// Refuse the move when it would move a TVIEW's table, its primary key or
    /// one of its managed indexes. A user's own index on a TVIEW's table is
    /// the user's to place.
    ///
    /// # Errors
    /// [`TViewError::DefinitionRefused`] naming the relation and the option, or
    /// the catalog cannot be read.
    pub(super) fn refuse(&self) -> TViewResult<()> {
        let candidates = match self {
            Self::One(relid) => vec![*relid],
            Self::All {
                from,
                relkinds,
                roles,
            } => crate::utils::spi::catalog_rows(
                "SELECT c.oid FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.reltablespace = $1 AND pg_catalog.strpos($2, c.relkind::pg_catalog.text) > 0 \
                   AND (pg_catalog.cardinality($3) = 0 OR c.relowner = ANY ($3)) \
                   AND NOT c.relisshared AND n.nspname <> 'pg_catalog' \
                   AND n.nspname !~ '^pg_(toast|temp_|toast_temp_)' \
                 ORDER BY c.oid",
                &[
                    crate::utils::spi::oid(*from),
                    crate::utils::spi::text(*relkinds),
                    crate::utils::spi::oid_array(roles.clone()),
                ],
                |row| Ok(row.get::<pg_sys::Oid>(1)?.unwrap_or(pg_sys::InvalidOid)),
            )?,
        };
        for relid in candidates {
            if let Some((relation, option)) = tview_relation(relid)? {
                let statement = match self {
                    Self::One(_) => "SET TABLESPACE".to_string(),
                    Self::All { .. } => {
                        format!("ALL IN TABLESPACE … SET TABLESPACE (it would move {relation})")
                    }
                };
                return Err(TViewError::DefinitionRefused {
                    reason: format!(
                        "{statement} of {relation} is refused: a TVIEW's placement is its option \
                         \"{option}\"; tviews.pg_tviews_create_or_replace() with that option \
                         moves it"
                    ),
                });
            }
        }
        Ok(())
    }
}

/// `relid` as a TVIEW relation: its name and the option placing it, when it is
/// a TVIEW's table (`tablespace`), or the primary key or a managed index of one
/// (`index_tablespace`).
fn tview_relation(relid: pg_sys::Oid) -> TViewResult<Option<(String, &'static str)>> {
    if crate::catalog::TviewMeta::entity_of_table(relid)?.is_some() {
        return Ok(Some((
            crate::utils::qualified_relname_from_oid(relid)?,
            "tablespace",
        )));
    }
    let Some((table, primary, name)) = crate::utils::spi::catalog_rows(
        "SELECT i.indrelid, i.indisprimary, c.relname::pg_catalog.text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         WHERE i.indexrelid = $1",
        &[crate::utils::spi::oid(relid)],
        |row| {
            Ok((
                row.get::<pg_sys::Oid>(1)?.unwrap_or(pg_sys::InvalidOid),
                row.get::<bool>(2)?.unwrap_or(false),
                row.get::<String>(3)?.unwrap_or_default(),
            ))
        },
    )?
    .into_iter()
    .next() else {
        return Ok(None);
    };
    if crate::catalog::TviewMeta::entity_of_table(table)?.is_none() {
        return Ok(None);
    }
    if primary || crate::catalog::indexes::recorded(table)?.contains(&name) {
        let relation = format!(
            "{} (an index of {})",
            crate::utils::qualified_relname_from_oid(relid)?,
            crate::utils::qualified_relname_from_oid(table)?
        );
        return Ok(Some((relation, "index_tablespace")));
    }
    Ok(None)
}
