//! The errors `pg_tviews` raises, each with the SQLSTATE a client can catch.
//!
//! A [`TViewError`] reaches the client through [`ErrorReport`]: a `#[pg_extern]`
//! returns `Result<T, ErrorReport>` (pgrx reports any other error type as 22000),
//! and code that must raise in place calls [`TViewError::raise`]. Either way the
//! client sees the variant's SQLSTATE, its one-line message, and the detail and
//! hint it carries.

use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode};
use std::fmt;

#[cfg(test)]
mod reference;

/// What a statement's refresh exceeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Limit {
    /// The transaction queued more refreshes than `pg_tviews.max_queue_size`.
    Queue { size: usize, max: usize },
    /// The refresh would write more TVIEW rows than `pg_tviews.max_refresh_rows`:
    /// `count` rows of `tview`, written `how` (`via fk_cat`, `by a full refresh`).
    Rows {
        tview: String,
        how: String,
        count: u64,
        max: u64,
    },
    /// A statement linked more than `max` values of one relation its writer may
    /// not write, each locked on its own: the relation is not named.
    Links { max: usize },
}

/// Why a transaction cannot be prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareRefusal {
    /// It claimed the refill of the reset UNLOGGED TVIEW `table`: every writer of
    /// it would wait for `COMMIT PREPARED`.
    Refill { table: String },
    /// It changed TVIEW rows while `pg_tviews.publish_changes` is on: PostgreSQL
    /// cannot carry a notification through PREPARE (ADR 0231).
    Publish,
}

/// An error `pg_tviews` raises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TViewError {
    /// No TVIEW has this name (ADR 0211: an entity, `tv_<entity>` or
    /// `schema.tv_<entity>`).
    TviewNotFound { name: String },

    /// The table or backing view a TVIEW needs is already taken.
    RelationExists { name: String },

    /// Another TVIEW's rows already have this GraphQL type name.
    TypenameTaken { typename: String, holder: String },

    /// A function argument is invalid.
    InvalidInput { parameter: String, reason: String },

    /// `pg_tviews` cannot maintain a TVIEW with this definition.
    DefinitionRefused { reason: String },

    /// Row security applies on a table a TVIEW reads to a role it reads the
    /// table as: a refresh reads every row of every table its TVIEW reads.
    RowSecurity {
        tview: String,
        table: String,
        role: String,
    },

    /// One of `pg_tviews`' trigger functions was attached the wrong way (by
    /// hand, or left by an older release).
    TriggerMisused { reason: String },

    /// The definition's `pk_<entity>` column is not an integer.
    KeyTypeRefused { column: String, found: String },

    /// A statement would change a TVIEW table's columns, which its definition
    /// sets.
    ColumnDdlRefused { table: String, change: String },

    /// A user's index would take a name `pg_tviews` keeps for its own indexes on a
    /// TVIEW's table.
    IndexNameReserved { table: String, index: String },

    /// The current role may not do this.
    PermissionDenied { reason: String },

    /// A function a TVIEW's refresh runs as its owner sets a `search_path` that
    /// does not end in `pg_temp`: a writer's temporary objects would come first.
    FunctionSearchPath {
        function: String,
        path: String,
        fix: String,
    },

    /// TVIEWs read each other in a cycle.
    DependencyCycle { entities: Vec<String> },

    /// Views, TVIEWs or propagation nest deeper than the configured limit.
    DepthExceeded {
        what: &'static str,
        depth: usize,
        max_depth: usize,
    },

    /// The definition is not a single SELECT `pg_tviews` can read.
    InvalidSelectStatement { sql: String, reason: String },

    /// A column every TVIEW needs is missing from the definition.
    RequiredColumnMissing {
        column_name: String,
        context: String,
    },

    /// A statement's refresh is bigger than a limit allows (ADR 0233).
    RefreshLimit { limit: Limit },

    /// The session or transaction is not in a state that allows this.
    WrongState { reason: String },

    /// A read of a TVIEW whose rows `pg_tviews` can no longer vouch for
    /// ([`crate::invalid`]): why, and what repairs it.
    TviewInvalid {
        tview: String,
        reasons: String,
        repair: String,
    },

    /// A TVIEW's backing view returns several rows for one key (ADR 0216).
    DuplicateKey {
        tview: String,
        key_column: String,
        key: String,
    },

    /// PREPARE TRANSACTION of a transaction that must not wait for
    /// `COMMIT PREPARED`.
    PrepareRefused { reason: PrepareRefusal },

    /// Reading or writing the catalog failed (internal).
    CatalogError { operation: String, pg_error: String },

    /// A query `pg_tviews` runs failed (internal).
    SpiError { query: String, error: String },

    /// A stored value could not be decoded (internal).
    SerializationError { message: String },
}

impl TViewError {
    /// The SQLSTATE this error is raised with.
    #[must_use]
    pub const fn errcode(&self) -> PgSqlErrorCode {
        match self {
            Self::TviewNotFound { .. } => PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT,
            Self::RelationExists { .. } => PgSqlErrorCode::ERRCODE_DUPLICATE_TABLE,
            Self::TypenameTaken { .. } => PgSqlErrorCode::ERRCODE_DUPLICATE_OBJECT,
            Self::InvalidInput { .. } => PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
            Self::DefinitionRefused { .. } => PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
            Self::RowSecurity { .. } => PgSqlErrorCode::ERRCODE_INVALID_TABLE_DEFINITION,
            Self::TriggerMisused { .. } => {
                PgSqlErrorCode::ERRCODE_E_R_I_E_TRIGGER_PROTOCOL_VIOLATED
            }
            Self::KeyTypeRefused { .. } => PgSqlErrorCode::ERRCODE_DATATYPE_MISMATCH,
            Self::ColumnDdlRefused { .. } => PgSqlErrorCode::ERRCODE_WRONG_OBJECT_TYPE,
            Self::IndexNameReserved { .. } => PgSqlErrorCode::ERRCODE_RESERVED_NAME,
            Self::PermissionDenied { .. } => PgSqlErrorCode::ERRCODE_INSUFFICIENT_PRIVILEGE,
            Self::FunctionSearchPath { .. } => PgSqlErrorCode::ERRCODE_INVALID_FUNCTION_DEFINITION,
            Self::DependencyCycle { .. } => PgSqlErrorCode::ERRCODE_INVALID_OBJECT_DEFINITION,
            Self::DepthExceeded { .. } => PgSqlErrorCode::ERRCODE_STATEMENT_TOO_COMPLEX,
            Self::InvalidSelectStatement { .. } => PgSqlErrorCode::ERRCODE_SYNTAX_ERROR,
            Self::RequiredColumnMissing { .. } => PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN,
            Self::RefreshLimit { .. } => PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED,
            Self::WrongState { .. } | Self::TviewInvalid { .. } => {
                PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE
            }
            Self::PrepareRefused { .. } => PgSqlErrorCode::ERRCODE_INVALID_TRANSACTION_STATE,
            Self::DuplicateKey { .. } => PgSqlErrorCode::ERRCODE_CARDINALITY_VIOLATION,
            Self::CatalogError { .. } | Self::SpiError { .. } | Self::SerializationError { .. } => {
                PgSqlErrorCode::ERRCODE_INTERNAL_ERROR
            }
        }
    }

    /// The five-character SQLSTATE, e.g. `"42704"`.
    #[must_use]
    pub fn sqlstate(&self) -> String {
        sqlstate_text(self.errcode())
    }

    /// Supporting detail for the client, kept out of the one-line message.
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::InvalidSelectStatement { sql, .. } if !sql.is_empty() => Some(format!(
                "Definition: {}",
                crate::utils::truncate_chars(sql, 200)
            )),
            Self::SpiError { query, .. } if !query.is_empty() => Some(format!(
                "Query: {}",
                crate::utils::truncate_chars(query, 200)
            )),
            _ => None,
        }
    }

    /// What the client can do about it.
    #[must_use]
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::TviewNotFound { .. } => Some(
                "SELECT schema, name, entity FROM tviews.registry lists the TVIEWs; name one by \
                 its entity, tv_<entity> or schema.tv_<entity>."
                    .into(),
            ),
            Self::RelationExists { .. } => {
                Some("pg_tviews_create_or_replace() changes an existing TVIEW.".into())
            }
            Self::TypenameTaken { .. } => Some(
                "Name this TVIEW's type with the typename option, or rename the other one's."
                    .into(),
            ),
            Self::TviewInvalid { repair, .. } => Some(format!(
                "To repair it, {repair}. tviews.registry lists each TVIEW's marks (column invalid)."
            )),
            Self::KeyTypeRefused { .. } => Some(
                "Key the rows on an integer column, and keep a uuid key in the id column.".into(),
            ),
            Self::RowSecurity { .. } => Some(
                "The roles a TVIEW reads its tables as must be exempt from row security on them: \
                 make the TVIEW's owner the owner of those tables, and do not set them to FORCE \
                 ROW LEVEL SECURITY."
                    .into(),
            ),
            Self::ColumnDdlRefused { .. } => Some(
                "Change the definition with tviews.pg_tviews_create_or_replace(): the table \
                 follows it."
                    .into(),
            ),
            Self::IndexNameReserved { .. } => Some(
                "Give the index another name. pg_tviews creates its own indexes on a TVIEW \
                 (tviews.registry.managed_indexes lists them)."
                    .into(),
            ),
            Self::RefreshLimit {
                limit: Limit::Queue { .. },
            } => Some(
                "Write in smaller transactions, or make a bulk change after \
                 pg_tviews_suspend_triggers(), as a role granted it."
                    .into(),
            ),
            Self::RefreshLimit {
                limit: Limit::Rows { tview, .. },
            } => Some(format!(
                "Don't embed this entity in {tview}, batch the change offline, or make it \
                 after pg_tviews_suspend_triggers(), as a role granted it: the TVIEWs it \
                 changed are then rebuilt once, at resume or commit."
            )),
            Self::RefreshLimit {
                limit: Limit::Links { .. },
            } => Some(
                "Link fewer rows in one statement, or run it as a role with INSERT or UPDATE \
                 on the tables the TVIEW reads: pg_tviews then locks such a table once."
                    .into(),
            ),
            Self::FunctionSearchPath { function, fix, .. } => {
                Some(format!("ALTER FUNCTION {function} SET search_path = {fix}"))
            }
            Self::DepthExceeded { what, .. } if *what == "dependency" => {
                Some("Flatten the views the TVIEW reads.".into())
            }
            Self::DuplicateKey { .. } => Some(
                "A key names one row. Aggregate the rows of a table joined by a column that is \
                 not a key of it (jsonb_agg in a subquery), make UNION branches' keys disjoint \
                 (a sign or an offset per branch), or keep one row per key with DISTINCT ON, \
                 ordered by preference."
                    .into(),
            ),
            Self::PrepareRefused {
                reason: PrepareRefusal::Refill { .. },
            } => Some(
                "Refill it in a transaction of its own first (any write to a table it reads), \
                 then run the work to prepare."
                    .into(),
            ),
            Self::PrepareRefused {
                reason: PrepareRefusal::Publish,
            } => Some(
                "Commit it without two-phase commit, or have a superuser turn publishing off \
                 for the role that prepares (ALTER ROLE … SET pg_tviews.publish_changes = off)."
                    .into(),
            ),
            Self::CatalogError { .. } | Self::SerializationError { .. } => {
                Some("tviews.pg_tviews_reregister(name) re-derives a TVIEW's metadata.".into())
            }
            _ => None,
        }
    }

    /// This error without what it quotes of the rows or of `PostgreSQL`'s report:
    /// for a caller without the privileges of the owner whose work raised it.
    /// The variant, so the SQLSTATE, stays.
    #[must_use]
    pub fn without_values(self) -> Self {
        match self {
            Self::SpiError { .. } => Self::SpiError {
                query: String::new(),
                error: WITHHELD.to_string(),
            },
            Self::CatalogError { operation, .. } => Self::CatalogError {
                operation,
                pg_error: WITHHELD.to_string(),
            },
            Self::SerializationError { .. } => Self::SerializationError {
                message: WITHHELD.to_string(),
            },
            Self::DuplicateKey {
                tview, key_column, ..
            } => Self::DuplicateKey {
                tview,
                key_column,
                key: WITHHELD.to_string(),
            },
            other => other,
        }
    }

    /// Raise this error as a `PostgreSQL` ERROR. Does not return.
    #[track_caller]
    pub fn raise(self) -> ! {
        ErrorReport::from(self).report(PgLogLevel::ERROR);
        unreachable!("an ERROR report does not return")
    }

    /// This error with `context` before its message, keeping its SQLSTATE, detail
    /// and hint.
    #[track_caller]
    #[must_use]
    pub fn report_in(self, context: &str) -> ErrorReport {
        let mut report =
            ErrorReport::new(self.errcode(), format!("{context}: {self}"), "pg_tviews");
        if let Some(detail) = self.detail() {
            report = report.set_detail(detail);
        }
        if let Some(hint) = self.hint() {
            report = report.set_hint(hint);
        }
        report
    }

    /// Raise this error with `context` before its message. Does not return.
    #[track_caller]
    pub fn raise_in(self, context: &str) -> ! {
        self.report_in(context).report(PgLogLevel::ERROR);
        unreachable!("an ERROR report does not return")
    }
}

/// The text form of a `PostgreSQL` error code: five characters of six bits each
/// (`MAKE_SQLSTATE`).
/// `undefined_object` for `ERRCODE_UNDEFINED_OBJECT`.
#[must_use]
pub fn condition(code: PgSqlErrorCode) -> String {
    format!("{code:?}")
        .trim_start_matches("ERRCODE_")
        .to_lowercase()
}

/// What replaces a value-bearing part of an error for a caller without the
/// privileges of the role whose work raised it.
const WITHHELD: &str = "withheld: the work ran as the TVIEW's owner; the server log has the error";

/// The five-character SQLSTATE of `code`.
#[must_use]
pub fn sqlstate_of(code: PgSqlErrorCode) -> String {
    sqlstate_text(code)
}

fn sqlstate_text(code: PgSqlErrorCode) -> String {
    let packed = code as isize;
    (0..5)
        .map(|i| {
            let six = u8::try_from((packed >> (6 * i)) & 0x3F).unwrap_or(0);
            char::from(six + b'0')
        })
        .collect()
}

impl From<TViewError> for ErrorReport {
    #[track_caller]
    fn from(e: TViewError) -> Self {
        let mut report = Self::new(e.errcode(), e.to_string(), "pg_tviews");
        if let Some(detail) = e.detail() {
            report = report.set_detail(detail);
        }
        if let Some(hint) = e.hint() {
            report = report.set_hint(hint);
        }
        report
    }
}

impl fmt::Display for TViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TviewNotFound { name } => write!(f, "TVIEW {name} does not exist"),
            Self::RelationExists { name } => write!(f, "TVIEW {name} already exists"),
            Self::TypenameTaken { typename, holder } => write!(
                f,
                "GraphQL type name \"{typename}\" is already the type of tv_{holder}'s rows"
            ),
            Self::InvalidInput { parameter, reason } => {
                write!(f, "Invalid input for parameter '{parameter}': {reason}")
            }
            Self::RowSecurity { tview, table, role } => write!(
                f,
                "row security applies to role {role} on table {table}, which {tview} reads"
            ),
            Self::DefinitionRefused { reason }
            | Self::TriggerMisused { reason }
            | Self::PermissionDenied { reason }
            | Self::WrongState { reason } => {
                write!(f, "{reason}")
            }
            Self::TviewInvalid { tview, reasons, .. } => write!(
                f,
                "{tview} is invalid: {reasons}; its rows are not served until it is repaired"
            ),
            Self::FunctionSearchPath { function, path, .. } => write!(
                f,
                "{function} sets search_path = {path}: a TVIEW's refresh runs it as the \
                 TVIEW's owner, in the writer's session, where a search_path not ending in \
                 pg_temp looks up the writer's temporary relations and types first"
            ),
            Self::KeyTypeRefused { column, found } => write!(
                f,
                "{column} is {found}: a TVIEW's pk_<entity> must be an integer key \
                 (smallint, integer or bigint)"
            ),
            Self::ColumnDdlRefused { table, change } => write!(
                f,
                "{change} on TVIEW {table} is refused: a TVIEW's columns are its definition's"
            ),
            Self::IndexNameReserved { table, index } => write!(
                f,
                "index name {index} on TVIEW {table} is reserved for pg_tviews' own index"
            ),
            Self::DependencyCycle { entities } => write!(
                f,
                "relations would read each other in a cycle: {}",
                entities.join(", ")
            ),
            Self::DepthExceeded {
                what,
                depth,
                max_depth,
            } => write!(f, "{what} depth {depth} exceeds the maximum of {max_depth}"),
            Self::InvalidSelectStatement { reason, .. } => {
                write!(f, "Invalid SELECT statement: {reason}")
            }
            Self::RequiredColumnMissing {
                column_name,
                context,
            } => write!(f, "Required column '{column_name}' missing in {context}"),
            Self::DuplicateKey {
                tview,
                key_column,
                key,
            } => write!(
                f,
                "TVIEW {tview}: its backing view returned multiple rows for {key_column}={key}"
            ),
            Self::PrepareRefused {
                reason: PrepareRefusal::Refill { table },
            } => write!(
                f,
                "cannot PREPARE TRANSACTION: it refilled the reset UNLOGGED TVIEW {table}, \
                 and every writer of it would wait for COMMIT PREPARED"
            ),
            Self::PrepareRefused {
                reason: PrepareRefusal::Publish,
            } => write!(
                f,
                "cannot PREPARE TRANSACTION: it changed TVIEW rows while \
                 pg_tviews.publish_changes is on, and a prepared transaction cannot publish them"
            ),
            Self::RefreshLimit {
                limit: Limit::Queue { size, max },
            } => write!(
                f,
                "refresh queue backpressure: queue size ({size}) would exceed \
                 max_queue_size ({max})"
            ),
            Self::RefreshLimit {
                limit:
                    Limit::Rows {
                        tview,
                        how,
                        count,
                        max,
                    },
            } => write!(
                f,
                "refreshing {tview} {how} would write {count} rows in one statement \
                 (max_refresh_rows = {max})"
            ),
            Self::RefreshLimit {
                limit: Limit::Links { max },
            } => write!(
                f,
                "too many rows linked in one statement: more than {max} values of a table \
                 its role may not write"
            ),
            Self::CatalogError {
                operation,
                pg_error,
            } => write!(f, "Catalog operation '{operation}' failed: {pg_error}"),
            Self::SpiError { error, .. } => write!(f, "SPI query failed: {error}"),
            Self::SerializationError { message } => write!(f, "Serialization error: {message}"),
        }
    }
}

impl std::error::Error for TViewError {}

/// Result type for TVIEW operations
pub type TViewResult<T> = Result<T, TViewError>;

/// An SPI error from pgrx. The query is unknown here; callers that know it build
/// [`TViewError::SpiError`] themselves.
impl From<pgrx::spi::Error> for TViewError {
    fn from(e: pgrx::spi::Error) -> Self {
        Self::SpiError {
            query: String::new(),
            error: e.to_string(),
        }
    }
}

impl From<serde_json::Error> for TViewError {
    fn from(e: serde_json::Error) -> Self {
        Self::SerializationError {
            message: format!("JSON serialization error: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of each variant: a new variant fails to compile here until it is listed.
    fn every_variant() -> Vec<TViewError> {
        let s = String::new;
        let all = vec![
            TViewError::TviewNotFound { name: s() },
            TViewError::RelationExists { name: s() },
            TViewError::TypenameTaken {
                typename: s(),
                holder: s(),
            },
            TViewError::InvalidInput {
                parameter: s(),
                reason: s(),
            },
            TViewError::DefinitionRefused { reason: s() },
            TViewError::RowSecurity {
                tview: s(),
                table: s(),
                role: s(),
            },
            TViewError::TriggerMisused { reason: s() },
            TViewError::KeyTypeRefused {
                column: s(),
                found: s(),
            },
            TViewError::ColumnDdlRefused {
                table: s(),
                change: s(),
            },
            TViewError::IndexNameReserved {
                table: s(),
                index: s(),
            },
            TViewError::PermissionDenied { reason: s() },
            TViewError::FunctionSearchPath {
                function: s(),
                path: s(),
                fix: s(),
            },
            TViewError::DependencyCycle { entities: vec![] },
            TViewError::DepthExceeded {
                what: "dependency",
                depth: 1,
                max_depth: 1,
            },
            TViewError::InvalidSelectStatement {
                sql: s(),
                reason: s(),
            },
            TViewError::RequiredColumnMissing {
                column_name: s(),
                context: s(),
            },
            TViewError::RefreshLimit {
                limit: Limit::Queue { size: 1, max: 1 },
            },
            TViewError::WrongState { reason: s() },
            TViewError::TviewInvalid {
                tview: s(),
                reasons: s(),
                repair: s(),
            },
            TViewError::PrepareRefused {
                reason: PrepareRefusal::Publish,
            },
            TViewError::DuplicateKey {
                tview: s(),
                key_column: s(),
                key: s(),
            },
            TViewError::CatalogError {
                operation: s(),
                pg_error: s(),
            },
            TViewError::SpiError {
                query: s(),
                error: s(),
            },
            TViewError::SerializationError { message: s() },
        ];
        for e in &all {
            // Exhaustive: adding a variant breaks this match until it is listed above.
            match e {
                TViewError::TviewNotFound { .. }
                | TViewError::RelationExists { .. }
                | TViewError::TypenameTaken { .. }
                | TViewError::InvalidInput { .. }
                | TViewError::DefinitionRefused { .. }
                | TViewError::RowSecurity { .. }
                | TViewError::TriggerMisused { .. }
                | TViewError::KeyTypeRefused { .. }
                | TViewError::ColumnDdlRefused { .. }
                | TViewError::IndexNameReserved { .. }
                | TViewError::PermissionDenied { .. }
                | TViewError::FunctionSearchPath { .. }
                | TViewError::DependencyCycle { .. }
                | TViewError::DepthExceeded { .. }
                | TViewError::InvalidSelectStatement { .. }
                | TViewError::RequiredColumnMissing { .. }
                | TViewError::RefreshLimit { .. }
                | TViewError::WrongState { .. }
                | TViewError::TviewInvalid { .. }
                | TViewError::PrepareRefused { .. }
                | TViewError::DuplicateKey { .. }
                | TViewError::CatalogError { .. }
                | TViewError::SpiError { .. }
                | TViewError::SerializationError { .. } => {}
            }
        }
        all
    }

    const fn is_internal(e: &TViewError) -> bool {
        matches!(
            e,
            TViewError::CatalogError { .. }
                | TViewError::SpiError { .. }
                | TViewError::SerializationError { .. }
        )
    }

    #[test]
    fn sqlstate_text_decodes_the_packed_code() {
        assert_eq!(
            sqlstate_text(PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT),
            "42704"
        );
        assert_eq!(
            sqlstate_text(PgSqlErrorCode::ERRCODE_INVALID_OBJECT_DEFINITION),
            "42P17"
        );
        assert_eq!(
            sqlstate_text(PgSqlErrorCode::ERRCODE_INTERNAL_ERROR),
            "XX000"
        );
    }

    #[test]
    fn refresh_limits_name_what_was_exceeded() {
        let queue = TViewError::RefreshLimit {
            limit: Limit::Queue { size: 11, max: 10 },
        };
        assert_eq!(
            queue.to_string(),
            "refresh queue backpressure: queue size (11) would exceed max_queue_size (10)"
        );
        let rows = TViewError::RefreshLimit {
            limit: Limit::Rows {
                tview: "public.tv_item".into(),
                how: "via fk_cat".into(),
                count: 1000,
                max: 100,
            },
        };
        assert_eq!(
            rows.to_string(),
            "refreshing public.tv_item via fk_cat would write 1000 rows in one statement \
             (max_refresh_rows = 100)"
        );
        assert!(rows.hint().is_some_and(
            |h| h.contains("public.tv_item") && h.contains("pg_tviews_suspend_triggers()")
        ));
        assert_eq!(queue.sqlstate(), rows.sqlstate());
    }

    #[test]
    fn each_user_facing_variant_has_its_own_sqlstate() {
        let all = every_variant();
        // A read of a TVIEW marked invalid is refused as an object not in its
        // prerequisite state (55000), like WrongState: the one shared code, by
        // decision (the invalid state's D18); the message and hint tell them apart.
        let user: Vec<String> = all
            .iter()
            .filter(|e| !is_internal(e) && !matches!(e, TViewError::TviewInvalid { .. }))
            .map(TViewError::sqlstate)
            .collect();
        let unique: std::collections::HashSet<&String> = user.iter().collect();
        assert_eq!(unique.len(), user.len(), "shared SQLSTATEs: {user:?}");
        for e in all.iter().filter(|e| is_internal(e)) {
            assert_eq!(e.sqlstate(), "XX000", "{e:?}");
        }
    }

    #[test]
    fn messages_are_one_line() {
        let long = format!("SELECT {}é{}\nFROM t", "x".repeat(99), "y".repeat(300));
        for mut e in every_variant() {
            if let TViewError::SpiError { query, .. }
            | TViewError::InvalidSelectStatement { sql: query, .. } = &mut e
            {
                query.clone_from(&long);
            }
            let msg = e.to_string();
            assert!(!msg.contains('\n'), "{e:?}: {msg}");
        }
    }

    #[test]
    fn long_text_in_detail_is_cut_on_a_char_boundary() {
        // 'é' is two bytes; this puts it across byte 200.
        let query = format!("{}é{}", "x".repeat(199), "y".repeat(50));
        let err = TViewError::SpiError {
            query,
            error: "boom".to_string(),
        };
        assert!(err.to_string().contains("boom"));
        assert!(err.detail().is_some_and(|d| d.ends_with('x')));
    }

    #[test]
    fn documented_codes() {
        let code = |e: TViewError| e.sqlstate();
        assert_eq!(
            code(TViewError::TviewNotFound {
                name: "post".into()
            }),
            "42704"
        );
        assert_eq!(
            code(TViewError::RelationExists {
                name: "tv_post".into()
            }),
            "42P07"
        );
        assert_eq!(
            code(TViewError::TypenameTaken {
                typename: "Post".into(),
                holder: "post".into()
            }),
            "42710"
        );
        assert_eq!(
            code(TViewError::DependencyCycle { entities: vec![] }),
            "42P17"
        );
        assert_eq!(
            code(TViewError::RefreshLimit {
                limit: Limit::Queue { size: 1, max: 1 }
            }),
            "54000"
        );
        assert_eq!(
            code(TViewError::RefreshLimit {
                limit: Limit::Links { max: 1024 }
            }),
            "54000"
        );
        assert_eq!(
            code(TViewError::RefreshLimit {
                limit: Limit::Rows {
                    tview: "public.tv_item".into(),
                    how: "via fk_cat".into(),
                    count: 2,
                    max: 1
                }
            }),
            "54000"
        );
        assert_eq!(
            code(TViewError::WrongState {
                reason: String::new()
            }),
            "55000"
        );
        assert_eq!(
            code(TViewError::PrepareRefused {
                reason: PrepareRefusal::Refill {
                    table: String::new()
                }
            }),
            "25000"
        );
        assert_eq!(
            code(TViewError::DuplicateKey {
                tview: String::new(),
                key_column: String::new(),
                key: String::new()
            }),
            "21000"
        );
        assert_eq!(
            code(TViewError::InvalidSelectStatement {
                sql: String::new(),
                reason: String::new()
            }),
            "42601"
        );
        assert_eq!(
            code(TViewError::PermissionDenied {
                reason: String::new()
            }),
            "42501"
        );
    }
}
