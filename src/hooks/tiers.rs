//! User DDL on a tiered TVIEW's partitions (ADR 0318): `pg_tviews` creates,
//! names and places `__hot` and `__cold`, and refuses a statement that would add,
//! remove, rename or move one, or grant on one: the TVIEW is read through its
//! table, where its grants and row security apply.

use crate::error::{TViewError, TViewResult};
use pgrx::pg_sys;

use super::statements::resolve_relation_oid;

/// A statement changing a tiered TVIEW's partitions: what it does, and the
/// relation it does it to.
pub(super) struct TierDdl {
    statement: &'static str,
    relation: pg_sys::Oid,
}

impl TierDdl {
    /// Refuse the statement (0A000), naming the TVIEW.
    pub(super) fn refuse(&self) -> TViewResult<()> {
        let table = match crate::catalog::queries::tier_partition(self.relation)? {
            Some((parent, _)) => parent,
            None => self.relation,
        };
        Err(TViewError::DefinitionRefused {
            reason: format!(
                "{} on {}: the partitions of tiered TVIEW {} are pg_tviews' own. Change its \
                 option \"tiers\" with pg_tviews_create_or_replace",
                self.statement,
                crate::utils::qualified_relname_from_oid(self.relation)?,
                crate::utils::qualified_relname_from_oid(table)?
            ),
        })
    }
}

/// The change to a tiered TVIEW's partitions `pstmt` makes, if it makes one.
///
/// # Errors
/// The catalog cannot be read.
///
/// SAFETY: `pstmt` must be null or a valid `PlannedStmt` from the `ProcessUtility` hook.
pub(super) unsafe fn tier_ddl_of(
    pstmt: *const pg_sys::PlannedStmt,
) -> TViewResult<Option<TierDdl>> {
    // SAFETY: every pointer is null-checked before it is dereferenced; each cast
    // follows the node's tag.
    let candidates = unsafe {
        if pstmt.is_null() || (*pstmt).utilityStmt.is_null() {
            return Ok(None);
        }
        let node = (*pstmt).utilityStmt;
        // (statement, relation, whether it is the tiered table rather than a partition)
        let mut candidates: Vec<(&'static str, pg_sys::Oid, bool)> = Vec::new();
        #[allow(clippy::cast_ptr_alignment)] // Reason: PostgreSQL Node* → statement cast by tag
        match (*node).type_ {
            pg_sys::NodeTag::T_CreateStmt => {
                let stmt = &*node.cast::<pg_sys::CreateStmt>();
                if !stmt.partbound.is_null() && pg_sys::list_length(stmt.inhRelations) > 0 {
                    let parent = pg_sys::list_nth(stmt.inhRelations, 0).cast::<pg_sys::RangeVar>();
                    candidates.push((
                        "CREATE TABLE … PARTITION OF",
                        resolve_relation_oid(parent),
                        true,
                    ));
                }
            }
            pg_sys::NodeTag::T_AlterTableStmt => {
                let stmt = &*node.cast::<pg_sys::AlterTableStmt>();
                for i in 0..pg_sys::list_length(stmt.cmds) {
                    let cmd = pg_sys::list_nth(stmt.cmds, i).cast::<pg_sys::AlterTableCmd>();
                    if cmd.is_null() {
                        continue;
                    }
                    let statement = match (*cmd).subtype {
                        pg_sys::AlterTableType::AT_AttachPartition => "ATTACH PARTITION",
                        pg_sys::AlterTableType::AT_DetachPartition
                        | pg_sys::AlterTableType::AT_DetachPartitionFinalize => "DETACH PARTITION",
                        _ => continue,
                    };
                    candidates.push((statement, resolve_relation_oid(stmt.relation), true));
                }
            }
            pg_sys::NodeTag::T_DropStmt => {
                let stmt = &*node.cast::<pg_sys::DropStmt>();
                if stmt.removeType == pg_sys::ObjectType::OBJECT_TABLE {
                    for i in 0..pg_sys::list_length(stmt.objects) {
                        let names = pg_sys::list_nth(stmt.objects, i).cast::<pg_sys::List>();
                        if !names.is_null() && pg_sys::list_length(names) > 0 {
                            let relation = pg_sys::makeRangeVarFromNameList(names);
                            candidates.push(("DROP TABLE", resolve_relation_oid(relation), false));
                        }
                    }
                }
            }
            pg_sys::NodeTag::T_RenameStmt => {
                let stmt = &*node.cast::<pg_sys::RenameStmt>();
                if stmt.renameType == pg_sys::ObjectType::OBJECT_TABLE {
                    candidates.push(("RENAME", resolve_relation_oid(stmt.relation), false));
                }
            }
            pg_sys::NodeTag::T_GrantStmt => {
                // A GRANT naming one; a blanket one's grants are taken back after it.
                let stmt = &*node.cast::<pg_sys::GrantStmt>();
                if stmt.is_grant
                    && stmt.objtype == pg_sys::ObjectType::OBJECT_TABLE
                    && stmt.targtype == pg_sys::GrantTargetType::ACL_TARGET_OBJECT
                {
                    for i in 0..pg_sys::list_length(stmt.objects) {
                        let relation = pg_sys::list_nth(stmt.objects, i).cast::<pg_sys::RangeVar>();
                        candidates.push(("GRANT", resolve_relation_oid(relation), false));
                    }
                }
            }
            pg_sys::NodeTag::T_AlterObjectSchemaStmt => {
                let stmt = &*node.cast::<pg_sys::AlterObjectSchemaStmt>();
                if stmt.objectType == pg_sys::ObjectType::OBJECT_TABLE {
                    candidates.push(("SET SCHEMA", resolve_relation_oid(stmt.relation), false));
                }
            }
            _ => {}
        }
        candidates
    };
    for (statement, relation, of_parent) in candidates {
        if relation == pg_sys::InvalidOid {
            continue;
        }
        let tiered = if of_parent {
            crate::catalog::queries::is_tiered_table(relation)?
        } else {
            crate::catalog::queries::tier_partition(relation)?.is_some()
        };
        if tiered {
            return Ok(Some(TierDdl {
                statement,
                relation,
            }));
        }
    }
    Ok(None)
}
