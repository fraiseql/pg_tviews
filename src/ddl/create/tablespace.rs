//! The tablespaces a TVIEW's table and indexes are placed in (options
//! `tablespace` and `index_tablespace`, ADR 0318). `InvalidOid` stands for the
//! database's default, as in `pg_class.reltablespace`.

use crate::error::{TViewError, TViewResult};
use crate::utils::ident;
use pgrx::pg_sys;

/// The tablespace named `name`; `InvalidOid` when it is the database's default.
/// An unknown name raises `PostgreSQL`'s own error (42704).
#[must_use]
pub fn tablespace_oid(name: &str) -> pg_sys::Oid {
    let name = std::ffi::CString::new(name).unwrap_or_default();
    // SAFETY: a catalog lookup by name; with missing_ok false an unknown name
    // raises an ERROR. MyDatabaseTableSpace is set once connected.
    unsafe {
        let oid = pg_sys::get_tablespace_oid(name.as_ptr(), false);
        if oid == pg_sys::MyDatabaseTableSpace {
            pg_sys::InvalidOid
        } else {
            oid
        }
    }
}

/// The name of tablespace `oid`, the database's default for `InvalidOid`.
fn tablespace_name(oid: pg_sys::Oid) -> TViewResult<String> {
    // SAFETY: a catalog lookup by OID; the name is copied before the next one.
    let name = unsafe {
        let oid = if oid == pg_sys::InvalidOid {
            pg_sys::MyDatabaseTableSpace
        } else {
            oid
        };
        let name = pg_sys::get_tablespace_name(oid);
        (!name.is_null()).then(|| {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        })
    };
    name.ok_or_else(|| TViewError::CatalogError {
        operation: "Name a tablespace".to_string(),
        pg_error: format!("tablespace {oid:?} does not exist"),
    })
}

/// ` TABLESPACE <name>` placing a relation in `oid`, explicit for the database's
/// default too: the session's `default_tablespace` does not decide.
///
/// # Errors
/// The tablespace is gone.
pub fn tablespace_clause(oid: pg_sys::Oid) -> TViewResult<String> {
    Ok(format!(
        " TABLESPACE {}",
        ident::quoted(&tablespace_name(oid)?)
    ))
}

/// [`tablespace_clause`] for a partitioned table or index, which `PostgreSQL`
/// refuses to place in the database's default by name: empty for `InvalidOid`,
/// under [`crate::owner::DefaultTablespace`] so the session's setting does not
/// place it either.
///
/// # Errors
/// The tablespace is gone.
pub fn partitioned_clause(oid: pg_sys::Oid) -> TViewResult<String> {
    if oid == pg_sys::InvalidOid {
        Ok(String::new())
    } else {
        tablespace_clause(oid)
    }
}

/// Refuse placing `role`'s TVIEW in a tablespace it may not create in (42501),
/// naming the option. The database's default needs no privilege.
///
/// # Errors
/// [`TViewError::PermissionDenied`], or the catalog cannot be read.
pub fn check_tablespaces(
    role: pg_sys::Oid,
    tablespace: pg_sys::Oid,
    index_tablespace: pg_sys::Oid,
) -> TViewResult<()> {
    for (oid, option) in [
        (tablespace, "tablespace"),
        (index_tablespace, "index_tablespace"),
    ] {
        if oid == pg_sys::InvalidOid {
            continue;
        }
        let allowed = crate::utils::spi::one::<bool>(
            "SELECT pg_catalog.has_tablespace_privilege($1, $2, 'CREATE')",
            &[crate::utils::spi::oid(role), crate::utils::spi::oid(oid)],
        )?;
        if allowed != Some(true) {
            // SAFETY: a catalog lookup by OID.
            let who = unsafe { std::ffi::CStr::from_ptr(pg_sys::GetUserNameFromId(role, false)) }
                .to_string_lossy()
                .into_owned();
            return Err(TViewError::PermissionDenied {
                reason: format!(
                    "permission denied for tablespace {}: role {who} may not create in it \
                     (option \"{option}\")",
                    tablespace_name(oid)?
                ),
            });
        }
    }
    Ok(())
}

/// The tablespace of `table`'s primary key: where its managed indexes go.
///
/// # Errors
/// The catalog cannot be read.
pub fn index_tablespace_of(table: pg_sys::Oid) -> TViewResult<pg_sys::Oid> {
    Ok(crate::utils::spi::one::<pg_sys::Oid>(
        "SELECT ic.reltablespace FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
         WHERE i.indrelid = $1 AND i.indisprimary",
        &[crate::utils::spi::oid(table)],
    )?
    .unwrap_or(pg_sys::InvalidOid))
}

/// Move `table` and its primary key and managed indexes from `current` to
/// `desired` placement.
///
/// # Errors
/// A failed `ALTER … SET TABLESPACE`.
pub fn move_relations(
    qualified_tv: &str,
    table: pg_sys::Oid,
    current: (pg_sys::Oid, pg_sys::Oid),
    desired: (pg_sys::Oid, pg_sys::Oid),
) -> TViewResult<()> {
    if desired.0 != current.0 {
        crate::utils::spi::run_ddl(&format!(
            "ALTER TABLE {qualified_tv} SET{}",
            tablespace_clause(desired.0)?
        ))?;
    }
    if desired.1 != current.1 {
        let clause = tablespace_clause(desired.1)?;
        let managed = crate::catalog::indexes::recorded(table)?;
        for index in crate::utils::spi::strings(
            "SELECT i.indexrelid::pg_catalog.regclass::pg_catalog.text \
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
             WHERE i.indrelid = $1 AND (i.indisprimary OR ic.relname = ANY ($2)) \
             ORDER BY 1",
            &[
                crate::utils::spi::oid(table),
                crate::utils::spi::text_array_of(&managed),
            ],
        )? {
            crate::utils::spi::run_ddl(&format!("ALTER INDEX {index} SET{clause}"))?;
        }
    }
    Ok(())
}
