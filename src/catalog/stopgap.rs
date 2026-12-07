//! When what a TVIEW's plan says it reads of a table is not all a refresh reads.
//!
//! A write may skip a TVIEW whose plan reads none of the columns it changed, and
//! may copy a value into a document instead of recomputing it, only on the
//! plan's word. Its column list of a table comes from `pg_depend`, which records
//! the columns the definition names, and not:
//!
//! - what it reads of the table through a whole row (`to_jsonb(t)`, `f(t)`,
//!   `t::text`, a join alias) or a system column (`xmin`, `ctid`);
//! - what a declared function reads of it;
//! - anything, when the plan is from an earlier release (`needs_reregister`).
//!
//! No write to such a table is skipped or patched for that TVIEW: its columns are
//! unknown ([`columns_known`]).
//!
//! A refresh reads every row of every table its TVIEW reads: a TVIEW is refused
//! while row security applies on one of them to a role it reads that table as
//! ([`refuse_row_security`]).

use crate::error::{TViewError, TViewResult};
use crate::lineage::walk::{WholeRead, WholeReads};
use pgrx::pg_sys::{self, Oid};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Entity → the command its row-security probe ran in, and its refusal.
type RowSecurity = HashMap<String, (pg_sys::CommandId, Option<TViewError>)>;

thread_local! {
    /// Forgotten at the end of the transaction.
    static ROW_SECURITY: RefCell<RowSecurity> = RefCell::new(HashMap::new());
    /// Backing view → what it reads beyond the columns it names; dropped when a
    /// view it walked changes.
    static WHOLE_READS: crate::cache::Memo<u32, Rc<WholeReads>> = crate::cache::Memo::new();
}

/// Whether a write to table `relid` may skip `meta`'s TVIEW, or patch it, on
/// the columns its plan says it reads of the table: the plan's reads hold
/// ([`plan_reads_hold`]), no declared function reads the table, and the
/// definition does not read it whole or through a system column.
#[must_use]
pub fn columns_known(meta: &super::TviewMeta, relid: u32) -> bool {
    plan_reads_hold(meta)
        && !read_by_function(meta, relid)
        && matches!(whole_read(meta.view_oid, relid), Ok(None))
}

/// Whether backing view `view`'s chain reads table `relid` beyond the columns
/// its views name: whole or through a system column. True when the chain
/// cannot be walked.
#[must_use]
pub fn read_beyond_columns(view: Oid, relid: Oid) -> bool {
    !matches!(whole_read(view, relid.to_u32()), Ok(None))
}

/// Whether a write may skip or patch `meta`'s TVIEW on what its plan says it
/// reads at all: the plan is this release's.
#[must_use]
pub fn plan_reads_hold(meta: &super::TviewMeta) -> bool {
    meta.plan_release == super::PlanRelease::This
}

/// Refuse to refresh `meta`'s TVIEW, or to skip or patch it, while row security
/// applies on a table it reads (its plan's, and those its declared functions
/// read) to a role it reads that table as ([`reading_roles`]). Syscache lookups,
/// once per TVIEW and command.
///
/// # Errors
/// [`TViewError::RowSecurity`] naming the table and the role.
pub fn refuse_row_security(meta: &super::TviewMeta) -> TViewResult<()> {
    // SAFETY: reads the transaction's current command id.
    let command = unsafe { pg_sys::GetCurrentCommandId(false) };
    if let Some(refusal) = ROW_SECURITY.with_borrow(|m| {
        m.get(&meta.entity_name)
            .filter(|(at, _)| *at == command)
            .map(|(_, refusal)| refusal.clone())
    }) {
        return refusal.map_or(Ok(()), Err);
    }
    let refusal = check_refresh(meta).err();
    ROW_SECURITY.with_borrow_mut(|m| {
        m.insert(meta.entity_name.clone(), (command, refusal.clone()));
    });
    refusal.map_or(Ok(()), Err)
}

/// What a refresh of `meta`'s TVIEW is refused for, probed now: row security
/// on a table it reads ([`check_row_security`]), or on its own table for its
/// owner (D6, [`refuse_filtered_owner`]). The second is not
/// [`check_row_security`]'s: `FORCE ROW LEVEL SECURITY` on a TVIEW's table
/// warns rather than fails, since `pg_restore` runs it before its policies.
///
/// # Errors
/// As [`check_row_security`], or [`TViewError::WrongState`].
pub fn check_refresh(meta: &super::TviewMeta) -> TViewResult<()> {
    check_row_security(meta)?;
    refuse_filtered_owner(meta.tview_oid)
}

/// [`refuse_row_security`], probed now: at `CREATE TVIEW`, at a re-derive, at a
/// refresh, and after a statement that may make row security apply.
///
/// # Errors
/// [`TViewError::RowSecurity`] naming the table and the role, or a refusal when
/// a role it reads a table as cannot be resolved.
pub fn check_row_security(meta: &super::TviewMeta) -> TViewResult<()> {
    let tables: Vec<u32> = meta.plan.tables.iter().map(|t| t.relid).collect();
    check_reads(
        &meta.entity_name,
        meta.tview_oid,
        meta.view_oid,
        &tables,
        &meta.function_reads,
    )
}

/// The probe of [`check_row_security`], over a TVIEW's parts: before its
/// registration (`CREATE TVIEW`, before the fill) and after it.
///
/// The tables are `tables` (the plan's), every relation the backing view's chain
/// names as its views read now, and those `function_reads` declares; the roles
/// are [`reading_roles`]'. Every role is probed on every table.
///
/// # Errors
/// As [`check_row_security`].
pub fn check_reads(
    entity: &str,
    tview: Oid,
    view: Oid,
    tables: &[u32],
    function_reads: &[(String, Vec<Oid>)],
) -> TViewResult<()> {
    let unresolved = |e: TViewError| TViewError::DefinitionRefused {
        reason: format!("the roles tv_{entity} reads its tables as cannot be resolved: {e}"),
    };
    let reads = chain(view).map_err(unresolved)?;
    let roles = reading_roles(tview, &reads.views, function_reads).map_err(unresolved)?;
    let mut read: Vec<u32> = tables.to_vec();
    read.extend(reads.relations.iter().copied());
    read.extend(
        function_reads
            .iter()
            .flat_map(|(_, relids)| relids.iter().map(|r| r.to_u32())),
    );
    read.sort_unstable();
    read.dedup();
    for relid in read {
        for &role in &roles {
            // SAFETY: a syscache lookup by OID; `noError` reports instead of
            // raising, and a relation that is gone has no row security.
            let applies = unsafe {
                pg_sys::check_enable_rls(Oid::from(relid), role, true)
                    == pg_sys::CheckEnableRlsResult::RLS_ENABLED.cast_signed()
            };
            if applies {
                return Err(TViewError::RowSecurity {
                    tview: format!("tv_{entity}"),
                    table: crate::utils::qualified_relname_from_oid(Oid::from(relid))?,
                    role: crate::owner::role_name(role),
                });
            }
        }
    }
    Ok(())
}

/// The roles a refresh of TVIEW `tview` reads its tables as: its owner, the
/// owner of every view of its backing view's chain `views` (a view that is not
/// `security_invoker` reads as its owner), and the owner of every declared
/// function that is `SECURITY DEFINER`. Each is counted for every table.
///
/// # Errors
/// One of them cannot be resolved (a declared function among them).
fn reading_roles(
    tview: Oid,
    views: &[Oid],
    function_reads: &[(String, Vec<Oid>)],
) -> TViewResult<Vec<Oid>> {
    let mut roles = vec![crate::owner::relation_owner(tview)?];
    for &view in views {
        let owner = crate::owner::relation_owner(view)?;
        if !roles.contains(&owner) {
            roles.push(owner);
        }
    }
    for (function, _) in function_reads {
        if let Some(owner) = definer(function)?
            && !roles.contains(&owner)
        {
            roles.push(owner);
        }
    }
    Ok(roles)
}

/// The owner of declared function `function` (`schema.name(argument types)`)
/// when it is `SECURITY DEFINER`.
///
/// # Errors
/// No function has that signature.
fn definer(function: &str) -> TViewResult<Option<Oid>> {
    // `InvalidOid` for a function that is not `SECURITY DEFINER`; no row for
    // none. Matched through `pg_proc` by name, then by the signature as stored.
    let owner = crate::utils::spi::one::<Oid>(
        &format!(
            "SELECT CASE WHEN p.prosecdef THEN p.proowner ELSE 0::pg_catalog.oid END \
             FROM pg_catalog.pg_proc p WHERE p.proname = $2 AND {} = $1 LIMIT 1",
            crate::lineage::FUNCTION_SIGNATURE
        ),
        &[
            crate::utils::spi::text(function),
            crate::utils::spi::text(function_name(function).as_str()),
        ],
    )?;
    match owner {
        Some(owner) => Ok((owner != pg_sys::InvalidOid).then_some(owner)),
        None => Err(TViewError::DefinitionRefused {
            reason: format!("function {function} does not exist"),
        }),
    }
}

/// The name of function `signature` (`schema.name(argument types)`, each part
/// as `quote_ident` writes it), unquoted.
fn function_name(signature: &str) -> String {
    let mut part = String::new();
    let mut quoted = false;
    let mut chars = signature.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                part.push('"');
            }
            '"' => quoted = !quoted,
            '.' if !quoted => part.clear(),
            '(' if !quoted => break,
            c => part.push(c),
        }
    }
    part
}

/// The transaction ended: forget the row-security probes run in it.
pub fn forget() {
    ROW_SECURITY.with_borrow_mut(HashMap::clear);
}

/// Whether a function declared with `meta`'s TVIEW reads table `relid`.
fn read_by_function(meta: &super::TviewMeta, relid: u32) -> bool {
    meta.function_reads
        .iter()
        .any(|(_, relids)| relids.iter().any(|r| r.to_u32() == relid))
}

/// How backing view `view` reads table `relid` beyond the columns it names
/// (`None`: it does not). The walk is memoised until a view it walked changes.
///
/// # Errors
/// A view of the chain cannot be opened.
fn whole_read(view: Oid, relid: u32) -> TViewResult<Option<WholeRead>> {
    chain(view).map(|reads| reads.tables.get(&relid).copied())
}

/// The views of backing view `view`'s chain and what they read beyond the
/// columns they name, memoised until one of them changes.
///
/// # Errors
/// A view of the chain cannot be opened.
fn chain(view: Oid) -> TViewResult<Rc<WholeReads>> {
    WHOLE_READS.with(|memo| {
        memo.get_or_load(view.to_u32(), || {
            let reads = crate::lineage::walk::whole_reads(view)?;
            crate::cache::watch(&reads.views);
            Ok(Rc::new(reads))
        })
    })
}

/// Test builds: why a write to table `relid` may not skip or patch `meta`'s
/// TVIEW on its plan's columns (`stopgap:<reason>`, counted by the caller).
#[cfg(feature = "test-hooks")]
#[must_use]
pub fn reasons(meta: &super::TviewMeta, relid: u32) -> Vec<&'static str> {
    let mut reasons: Vec<&'static str> = Vec::new();
    if meta.plan_release == super::PlanRelease::Earlier {
        reasons.push("reregister");
    }
    if read_by_function(meta, relid) {
        reasons.push("fnread");
    }
    match whole_read(meta.view_oid, relid) {
        Ok(Some(read)) => {
            if read.whole_row {
                reasons.push("wholerow");
            }
            if read.system_column {
                reasons.push("syscol");
            }
        }
        Ok(None) => {}
        Err(_) => reasons.push("unwalked"),
    }
    reasons
}

/// Why row security can filter what `role` reads or writes of TVIEW table
/// `relid`, `None` when it cannot: row security does not apply to the role (not
/// enabled, or the role owns the table without `FORCE`, or holds
/// `BYPASSRLS`), or a permissive `FOR ALL` policy applying to it reads and
/// writes every row (`USING (true)`, `WITH CHECK` absent or `true`) and no
/// restrictive policy applies to it. One syscache lookup when row security does
/// not apply.
///
/// # Errors
/// The policies cannot be read.
pub fn owner_filtered(relid: pg_sys::Oid, role: pg_sys::Oid) -> TViewResult<Option<String>> {
    // SAFETY: a syscache lookup by OID; `noError` reports instead of raising.
    if unsafe { pg_sys::check_enable_rls(relid, role, true) }
        != pg_sys::CheckEnableRlsResult::RLS_ENABLED.cast_signed()
    {
        return Ok(None);
    }
    crate::utils::spi::one::<String>(
        "WITH applying AS ( \
             SELECT p.polname, p.polpermissive, p.polcmd, \
                    pg_catalog.pg_get_expr(p.polqual, p.polrelid) AS qual, \
                    pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid) AS checks \
             FROM pg_catalog.pg_policy p \
             WHERE p.polrelid OPERATOR(pg_catalog.=) $1 \
               AND (0::pg_catalog.oid OPERATOR(pg_catalog.=) ANY (p.polroles) \
                    OR EXISTS (SELECT 1 FROM pg_catalog.unnest(p.polroles) r \
                               WHERE pg_catalog.pg_has_role($2, r, 'USAGE'))) \
         ) \
         SELECT CASE \
             WHEN EXISTS (SELECT 1 FROM applying WHERE NOT polpermissive) THEN \
                 pg_catalog.format('the restrictive policy %I applies to it', \
                     (SELECT pg_catalog.min(polname) FROM applying WHERE NOT polpermissive)) \
             WHEN NOT EXISTS (SELECT 1 FROM applying \
                              WHERE polpermissive AND polcmd OPERATOR(pg_catalog.=) '*' \
                                AND qual OPERATOR(pg_catalog.=) 'true' \
                                AND (checks IS NULL OR checks OPERATOR(pg_catalog.=) 'true')) THEN \
                 'no policy lets it read and write every row' \
             END",
        &[crate::utils::spi::oid(relid), crate::utils::spi::oid(role)],
    )
}

/// Refuse to refresh TVIEW table `table`, whose owner row security can filter
/// ([`owner_filtered`]): before a refresh reads it, since a filtered read
/// writes nothing the guard would see.
///
/// # Errors
/// [`TViewError::WrongState`] naming the table, its owner and the fix; an
/// error reading the catalog.
pub fn refuse_filtered_owner(table: pg_sys::Oid) -> TViewResult<()> {
    let owner = crate::owner::relation_owner(table)?;
    match owner_filtered(table, owner)? {
        None => Ok(()),
        Some(why) => Err(TViewError::WrongState {
            reason: filtered_message(
                &crate::utils::qualified_relname_from_oid(table)?,
                owner,
                &why,
            ),
        }),
    }
}

/// Why `pg_tviews` refuses to write `table` as `role` ([`owner_filtered`]'s
/// `why`), and the fix.
pub fn filtered_message(table: &str, role: pg_sys::Oid, why: &str) -> String {
    let owner = crate::owner::role_name(role);
    format!(
        "pg_tviews: row security applies to {owner}, the owner of {table}, and {why}: its \
         refresh would miss the rows a policy hides from it. Give the owner a policy that \
         filters nothing (CREATE POLICY tviews_owner ON {table} FOR ALL TO {owner} USING (true) \
         WITH CHECK (true)), or ALTER TABLE {table} NO FORCE ROW LEVEL SECURITY"
    )
}

#[cfg(test)]
mod tests {
    use super::function_name;

    #[test]
    fn a_function_name_is_read_from_its_signature() {
        assert_eq!(function_name("public.extra_label(integer)"), "extra_label");
        assert_eq!(
            function_name(r#""my.schema"."f(""x"")"(text, integer)"#),
            r#"f("x")"#
        );
        assert_eq!(function_name("s.g()"), "g");
    }
}
