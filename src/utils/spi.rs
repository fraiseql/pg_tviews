//! One way to run SQL from `pg_tviews`: every call maps its error once, naming the
//! query, and every argument says its SQL type in its name, checked by the compiler
//! against the Rust value.

use crate::error::{TViewError, TViewResult};
use crate::utils::log_debug;
use pgrx::datum::{DatumWithOid, FromDatum, IntoDatum};
use pgrx::pg_sys::Oid;
use pgrx::prelude::*;
use pgrx::spi::{SpiClient, SpiHeapTupleData, SpiTupleTable};

/// Values bound as `text` (`None` is NULL).
pub trait Text: IntoDatum {}
impl Text for &str {}
impl Text for String {}
impl Text for &String {}
impl<T: Text> Text for Option<T> {}

/// Values bound as `oid` (`None` is NULL).
pub trait OidValue: IntoDatum {}
impl OidValue for Oid {}
impl OidValue for Option<Oid> {}

/// Values bound as `jsonb` (`None` is NULL).
pub trait JsonbValue: IntoDatum {}
impl JsonbValue for pgrx::JsonB {}
impl JsonbValue for Option<pgrx::JsonB> {}

/// A `text` argument.
pub fn text<'a, T: Text>(value: T) -> DatumWithOid<'a> {
    DatumWithOid::from(value)
}

/// A `text[]` argument.
pub fn text_array<'a, T: Text>(values: Vec<T>) -> DatumWithOid<'a> {
    DatumWithOid::from(values)
}

/// A `text[]` argument from a slice.
pub fn text_array_of<'a>(values: &[String]) -> DatumWithOid<'a> {
    DatumWithOid::from(values.to_vec())
}

/// An `oid` argument.
pub fn oid<'a, T: OidValue>(value: T) -> DatumWithOid<'a> {
    DatumWithOid::from(value)
}

/// A `regclass` argument.
pub fn regclass<'a>(relid: Oid) -> DatumWithOid<'a> {
    // SAFETY: a regclass datum is an OID datum: the value is the same, only the
    // type it is labelled with differs.
    unsafe { DatumWithOid::new(relid, pgrx::pg_sys::REGCLASSOID) }
}

/// An `oid[]` argument.
pub fn oid_array<'a>(values: Vec<Oid>) -> DatumWithOid<'a> {
    DatumWithOid::from(values)
}

/// A `bigint` argument.
pub fn int8<'a>(value: i64) -> DatumWithOid<'a> {
    DatumWithOid::from(value)
}

/// A `timestamptz` argument, from PostgreSQL's internal value; an infinite or
/// out-of-range value binds as `NULL`.
pub fn timestamptz<'a>(value: pgrx::pg_sys::TimestampTz) -> DatumWithOid<'a> {
    DatumWithOid::from(pgrx::datum::TimestampWithTimeZone::try_from(value).ok())
}

/// A `bigint[]` argument.
pub fn int8_array<'a>(values: Vec<i64>) -> DatumWithOid<'a> {
    DatumWithOid::from(values)
}

/// The widths a statement looking keys up takes: as many parameters as the
/// smallest width holding the keys. Each width is one statement with a plan
/// of its own, made once per backend.
pub const SHAPES: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];

/// The width of a lookup of `count` keys ([`SHAPES`]); `None` without any, or
/// past the widest.
#[must_use]
pub fn shape(count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    SHAPES.iter().copied().find(|&width| width >= count)
}

/// `count` keys padded to `width` ([`shape`]) by repeating the last one: a
/// repeated key changes no comparison with `= ANY`, where a NULL would.
#[must_use]
pub fn padded<T: Clone>(mut keys: Vec<T>, width: usize) -> Vec<T> {
    if let Some(last) = keys.last().cloned() {
        keys.resize(width.max(keys.len()), last);
    }
    keys
}

/// `ARRAY[…]` of `width` parameters from `$first`, each written by `param`
/// (its cast): an array the planner counts, where it can't count an array
/// parameter.
#[must_use]
pub fn shaped_array(width: usize, first: usize, param: impl Fn(&str) -> String) -> String {
    let elements: Vec<String> = (first..first + width)
        .map(|i| param(&format!("${i}")))
        .collect();
    format!("ARRAY[{}]", elements.join(", "))
}

/// What a column is compared with to hold one of `width` parameters from
/// `$first` ([`shaped_array`]): `ANY (ARRAY[…])`, or the parameter for one.
#[must_use]
pub fn shaped_rhs(width: usize, first: usize, param: impl Fn(&str) -> String) -> String {
    if width == 1 {
        return param(&format!("${first}"));
    }
    format!("ANY ({})", shaped_array(width, first, param))
}

/// The `bigint` keys a statement looks rows up by, in a column that may hold
/// each of them many times (`fk_<entity>`). How many there are decides the
/// statement's shape and plan.
///
/// A generic plan of an array parameter can't see its length: PostgreSQL
/// assumes ten keys, each matching the column's average number of rows, and
/// through a column with few distinct values it scans the whole table for a few
/// rows (#235). An `ARRAY[$1, …, $n]` of parameters is estimated as `n` keys of
/// the average, the assumption a generic plan of `= $1` makes for one key. Up
/// to 128 keys, the statement takes the next width of [`SHAPES`] (the keys
/// padded by repeating the last), its estimate within twice the keys', and is
/// planned once per backend for that width. Wider, the kept plans grow with
/// the width (a 9-table read set's plan of 256 keys keeps about 1.7 MB per
/// backend), and a comparison made outside an index compares each row with
/// every parameter: only an array of constants is hashed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LookupKeys {
    /// Up to 128 keys, padded to their width: one parameter each, from a
    /// generic plan.
    Shaped(Vec<i64>),
    /// More: an array, planned at each execution for its count.
    Many(Vec<i64>),
}

impl LookupKeys {
    /// The lookup of `keys`; `None` without any.
    #[must_use]
    pub fn of(keys: Vec<i64>) -> Option<Self> {
        if keys.is_empty() {
            return None;
        }
        Some(match shape(keys.len()) {
            Some(width) => Self::Shaped(padded(keys, width)),
            None => Self::Many(keys),
        })
    }

    /// The lookup of `keys` in a statement that also looks up `other` keys:
    /// padded to the width of the longer list, so that the statement has one
    /// plan per width, not one per pair of widths.
    #[must_use]
    pub fn of_with(keys: Vec<i64>, other: usize) -> Option<Self> {
        if keys.is_empty() {
            return None;
        }
        Some(
            match shape(keys.len().max(other)).or_else(|| shape(keys.len())) {
                Some(width) => Self::Shaped(padded(keys, width)),
                None => Self::Many(keys),
            },
        )
    }

    /// The parameters the keys take.
    #[must_use]
    pub const fn width(&self) -> usize {
        match self {
            Self::Shaped(keys) => keys.len(),
            Self::Many(_) => 1,
        }
    }

    /// `column` holds one of the keys, bound from parameter `$first` on.
    #[must_use]
    pub fn predicate(&self, column: &str, first: usize) -> String {
        match self {
            Self::Shaped(keys) => format!(
                "{column} = {}",
                shaped_rhs(keys.len(), first, |p| format!("{p}::pg_catalog.int8"))
            ),
            Self::Many(_) => format!("{column} = ANY (${first}::pg_catalog.int8[])"),
        }
    }

    /// `SELECT {columns} FROM {relation}` for the rows whose `column` holds one of
    /// the keys, bound from parameter `$first` on, where `relation` joins (a view).
    /// Many keys drive the lookup: the relation is planned for one key and probed
    /// once per key, whatever its statistics say. An array condition would sit on
    /// the inner side of the relation's join, evaluated on every rescan.
    #[must_use]
    pub fn select_joined(
        &self,
        columns: &str,
        relation: &str,
        column: &str,
        first: usize,
    ) -> String {
        match self {
            Self::Shaped(_) => format!(
                "SELECT {columns} FROM {relation} WHERE {}",
                self.predicate(column, first)
            ),
            Self::Many(_) => format!(
                "SELECT probed.* FROM pg_catalog.unnest(${first}::pg_catalog.int8[]) AS lookup(key) \
                 CROSS JOIN LATERAL (SELECT {columns} FROM {relation} \
                 WHERE {column} = lookup.key OFFSET 0) AS probed"
            ),
        }
    }

    /// The keys, as the parameters [`Self::predicate`] reads.
    #[must_use]
    pub fn args<'a>(&self) -> Vec<DatumWithOid<'a>> {
        match self {
            Self::Shaped(keys) => keys.iter().map(|&key| int8(key)).collect(),
            Self::Many(keys) => vec![int8_array(keys.clone())],
        }
    }

    /// How a statement looking up these keys is planned.
    #[must_use]
    pub const fn plan(&self) -> Plan {
        match self {
            Self::Shaped(_) => Plan::Generic,
            Self::Many(_) => Plan::PerExecution,
        }
    }
}

/// A `smallint` argument.
pub fn int2<'a>(value: i16) -> DatumWithOid<'a> {
    DatumWithOid::from(value)
}

/// A `smallint[]` argument.
pub fn int2_array<'a>(values: Vec<i16>) -> DatumWithOid<'a> {
    DatumWithOid::from(values)
}

/// A `boolean` argument.
pub fn boolean<'a>(value: bool) -> DatumWithOid<'a> {
    DatumWithOid::from(value)
}

/// A `jsonb` argument.
pub fn jsonb<'a, T: JsonbValue>(value: T) -> DatumWithOid<'a> {
    DatumWithOid::from(value)
}

/// The error of `query`.
pub fn error(query: &str, e: &impl std::fmt::Display) -> TViewError {
    TViewError::SpiError {
        query: query.to_string(),
        error: e.to_string(),
    }
}

/// A failed catalog read or write, described by what it was for.
pub fn catalog_error(operation: &str, e: &impl std::fmt::Display) -> TViewError {
    TViewError::CatalogError {
        operation: operation.to_string(),
        pg_error: e.to_string(),
    }
}

/// The first column of every row of `sql`, skipping NULLs.
///
/// # Errors
/// Returns the query's error.
pub fn strings(sql: &str, args: &[DatumWithOid<'_>]) -> TViewResult<Vec<String>> {
    Ok(rows(sql, args, |row| Ok(row.get::<String>(1)?))?
        .into_iter()
        .flatten()
        .collect())
}

/// The first column of every row of `sql`, skipping NULLs.
///
/// # Errors
/// Returns the query's error.
pub fn oids(sql: &str, args: &[DatumWithOid<'_>]) -> TViewResult<Vec<Oid>> {
    Ok(rows(sql, args, |row| Ok(row.get::<Oid>(1)?))?
        .into_iter()
        .flatten()
        .collect())
}

/// The first column of the first row of `sql`, `None` without one.
///
/// # Errors
/// Returns the query's error.
pub fn one<T: FromDatum + IntoDatum>(
    sql: &str,
    args: &[DatumWithOid<'_>],
) -> TViewResult<Option<T>> {
    match Spi::get_one_with_args::<T>(sql, args) {
        Ok(value) => Ok(value),
        Err(pgrx::spi::Error::InvalidPosition) => Ok(None),
        Err(e) => Err(error(sql, &e)),
    }
}

/// Run `sql` for its effect.
///
/// # Errors
/// Returns the query's error.
pub fn run(sql: &str, args: &[DatumWithOid<'_>]) -> TViewResult<()> {
    Spi::run_with_args(sql, args).map_err(|e| error(sql, &e))
}

/// The first two columns of the first row of `sql`, `None`s without one.
///
/// # Errors
/// Returns the query's error.
pub fn two<A: FromDatum + IntoDatum, B: FromDatum + IntoDatum>(
    sql: &str,
    args: &[DatumWithOid<'_>],
) -> TViewResult<(Option<A>, Option<B>)> {
    match Spi::get_two_with_args::<A, B>(sql, args) {
        Ok(values) => Ok(values),
        Err(pgrx::spi::Error::InvalidPosition) => Ok((None, None)),
        Err(e) => Err(error(sql, &e)),
    }
}

/// The first three columns of the first row of `sql`.
///
/// # Errors
/// Returns the query's error.
pub fn three<A: FromDatum + IntoDatum, B: FromDatum + IntoDatum, C: FromDatum + IntoDatum>(
    sql: &str,
) -> TViewResult<(Option<A>, Option<B>, Option<C>)> {
    Spi::get_three::<A, B, C>(sql).map_err(|e| error(sql, &e))
}

/// Run `f` in a read-only SPI connection: the extension reaches SPI through this
/// module only (`scripts/check-spi-facade.sh`).
pub fn connect<R>(f: impl FnOnce(&pgrx::spi::SpiClient<'_>) -> R) -> R {
    Spi::connect(f)
}

/// Run `f` in an SPI connection that may change data and sees the transition
/// tables of the trigger whose data is `trigger_data` (an AFTER statement
/// trigger's).
///
/// # Errors
/// The registration's failure, or what `f` returns.
pub fn connect_over_transition_tables<T>(
    trigger_data: *mut pgrx::pg_sys::TriggerData,
    f: impl FnOnce(&mut pgrx::spi::SpiClient<'_>) -> TViewResult<T>,
) -> TViewResult<T> {
    Spi::connect_mut(|client| {
        // SAFETY: inside an AFTER statement trigger the TriggerData is valid; this
        // registers its transition tables with the SPI connection just opened.
        let registered = unsafe { pgrx::pg_sys::SPI_register_trigger_data(trigger_data) };
        if registered != pgrx::pg_sys::SPI_OK_TD_REGISTER.cast_signed() {
            return Err(TViewError::SpiError {
                query: "SPI_register_trigger_data".to_string(),
                error: format!("returned {registered}"),
            });
        }
        f(client)
    })
}

/// Run `f` in an SPI connection that may change data.
pub fn connect_mut<R>(f: impl FnOnce(&mut pgrx::spi::SpiClient<'_>) -> R) -> R {
    Spi::connect_mut(f)
}

/// The rows of the table `table_oid`.
///
/// # Errors
/// Returns the query's error.
pub fn count_rows(table_oid: Oid) -> TViewResult<u64> {
    let sql = format!(
        "SELECT pg_catalog.count(*) FROM {}",
        crate::utils::qualified_relname_from_oid(table_oid)?
    );
    let count = Spi::get_one::<i64>(&sql).map_err(|e| error(&sql, &e))?;
    Ok(count.unwrap_or(0).unsigned_abs())
}

/// Run a data-modifying statement without RETURNING; the rows it processed.
///
/// # Errors
/// Returns the statement's error.
pub fn run_counted(sql: &str) -> TViewResult<u64> {
    Spi::connect_mut(|client| client.update(sql, None, &[]).map(|done| done.len() as u64))
        .map_err(|e| error(sql, &e))
}

/// [`run`] for SQL derived from a TVIEW, in `frame`, the open frame of its owner.
///
/// # Errors
/// As [`run`]; an internal error when `frame` is not the innermost one.
pub fn run_in(frame: &impl Frame, sql: &str, args: &[DatumWithOid<'_>]) -> TViewResult<()> {
    frame.require_current()?;
    run(sql, args)
}

/// [`one`] for SQL derived from a TVIEW, in `frame` ([`run_in`]).
///
/// # Errors
/// As [`one`]; an internal error when `frame` is not the innermost one.
pub fn one_in<T: FromDatum + IntoDatum>(
    frame: &impl Frame,
    sql: &str,
    args: &[DatumWithOid<'_>],
) -> TViewResult<Option<T>> {
    frame.require_current()?;
    one(sql, args)
}

/// [`run_counted`] for SQL derived from a TVIEW, in `frame` ([`run_in`]).
///
/// # Errors
/// As [`run_counted`]; an internal error when `frame` is not the innermost one.
pub fn run_counted_in(frame: &impl Frame, sql: &str) -> TViewResult<u64> {
    frame.require_current()?;
    run_counted(sql)
}

/// Each row of `sql`, read by `read`.
///
/// # Errors
/// Returns the query's error, or `read`'s.
pub fn rows<T>(
    sql: &str,
    args: &[DatumWithOid<'_>],
    mut read: impl FnMut(&SpiHeapTupleData<'_>) -> TViewResult<T>,
) -> TViewResult<Vec<T>> {
    Spi::connect(|client| {
        let mut out = Vec::new();
        for row in client.select(sql, None, args).map_err(|e| error(sql, &e))? {
            out.push(read(&row)?);
        }
        Ok(out)
    })
}

/// Run a statement that writes and returns rows (`… RETURNING`), and read each
/// with `read`.
///
/// # Errors
/// Returns an error if the statement fails or `read` does.
pub fn rows_written<T>(
    sql: &str,
    args: &[DatumWithOid<'_>],
    mut read: impl FnMut(&SpiHeapTupleData<'_>) -> TViewResult<T>,
) -> TViewResult<Vec<T>> {
    Spi::connect_mut(|client| {
        let mut out = Vec::new();
        for row in client.update(sql, None, args).map_err(|e| error(sql, &e))? {
            out.push(read(&row)?);
        }
        Ok(out)
    })
}

/// Run a DDL statement (atomically, unless the caller may commit).
///
/// # Errors
/// Returns the statement's error.
pub fn run_ddl(sql: &str) -> TViewResult<()> {
    ddl(sql).map_err(|e| error(sql, &e))
}

/// Execute a DDL statement via SPI in non-atomic mode.
///
/// In `PostgreSQL` 18.1 compiled with assertions enabled, calling `SPI_execute()` for DDL
/// (CREATE VIEW, CREATE TABLE, CREATE TRIGGER, etc.) from within an atomic SPI context
/// triggers an assertion failure → SIGSEGV.  The fix is two-fold:
///
/// 1. Connect via `SPI_connect_ext(SPI_OPT_NONATOMIC)` to open a non-atomic SPI context.
/// 2. Execute via `SPI_execute_extended()` with `allow_nonatomic = true`, which suppresses
///    `PostgreSQL`'s internal assertion that DDL cannot run in an atomic transaction context.
///
/// Using `SPI_execute()` even after `SPI_connect_ext(SPI_OPT_NONATOMIC)` still fires the
/// assertion in PG18 assert builds; `SPI_execute_extended` with `allow_nonatomic` is the
/// correct API for DDL executed from SPI callbacks.
///
/// This function is used for all DDL calls issued internally by `pg_tviews_create` and
/// related functions.
///
/// # Errors
/// Returns an error string if `SPI_connect_ext` or `SPI_execute` fails.
///
/// # Safety
/// Calls raw `PostgreSQL` SPI functions.  Must only be called from a `PostgreSQL` backend.
fn ddl(sql: &str) -> Result<(), String> {
    use std::ffi::CString;

    log_debug!(
        "run_ddl() called with SQL ({} chars): {}",
        sql.len(),
        super::truncate_chars(sql, 200)
    );

    let c_sql = CString::new(sql).map_err(|e| format!("DDL SQL contains null byte: {e}"))?;

    // SAFETY: run_ddl is only called from PostgreSQL backend context where SPI
    // functions are valid. SPI_connect_ext/SPI_execute_extended/SPI_finish
    // are thread-local PostgreSQL operations.
    unsafe {
        // Atomic, as the caller is (a trigger, a hook, a function called from a
        // query): only a caller that may itself commit (a procedure) gets a
        // non-atomic connection, so the DDL can never end its transaction.
        let nonatomic = pg_sys::SPI_inside_nonatomic_context();
        #[allow(clippy::cast_possible_wrap)]
        // Reason: PostgreSQL SPI constants are u32, API takes i32
        let connect_result = pg_sys::SPI_connect_ext(if nonatomic {
            pg_sys::SPI_OPT_NONATOMIC as i32
        } else {
            0
        });
        #[allow(clippy::cast_possible_wrap)]
        // Reason: PostgreSQL SPI constants are u32, API takes i32
        if connect_result != pg_sys::SPI_OK_CONNECT as i32 {
            error!(
                "run_ddl() FAILED: SPI_connect_ext returned error code: {}",
                connect_result
            );
        }

        let opts = pg_sys::SPIExecuteOptions {
            read_only: false,
            allow_nonatomic: nonatomic,
            tcount: 0,
            ..pg_sys::SPIExecuteOptions::default()
        };

        // This text, and no statement it makes other code run, passes through
        // the hook unhandled while pg_tviews works for a statement.
        let issuing = crate::internal_ddl::issuing(c_sql.as_ptr());
        let execute_result =
            pg_sys::SPI_execute_extended(c_sql.as_ptr(), std::ptr::from_ref(&opts));
        drop(issuing);

        // Always finish even on error
        pg_sys::SPI_finish();

        if execute_result < 0 {
            error!(
                "run_ddl() FAILED: SPI_execute_extended error {} for DDL: {}",
                execute_result, sql
            );
        }
    }

    log_debug!("run_ddl() succeeded");
    Ok(())
}

/// The statement `sql` kept for the backend: prepared on first use for the
/// types of `args` (allowed to change data when `mutating`), then run from its
/// plan. `PostgreSQL` picks custom or generic plans for it, and plans it again when
/// what it reads changes; a changed TVIEW changes the SQL `pg_tviews` generates.
/// Inside `client`'s connection. A statement over a trigger's transition tables
/// names them alike whatever the table: it is kept per table (`over`), as
/// PL/pgSQL keeps a trigger function's plans per relation, and dropped with the
/// other caches when the table changes.
fn statement(
    client: &SpiClient<'_>,
    sql: &str,
    args: &[DatumWithOid<'_>],
    mutating: bool,
    over: Option<Oid>,
) -> pgrx::spi::Result<std::rc::Rc<pgrx::spi::OwnedPreparedStatement>> {
    let types: Vec<Oid> = args.iter().map(DatumWithOid::oid).collect();
    let key = KeptKey::Statement((sql.to_string(), types, mutating, over));
    if let Some(Kept::Statement(kept)) = KEPT.with(|m| m.get(&key)) {
        return Ok(kept);
    }
    let KeptKey::Statement((_, types, _, _)) = &key else {
        unreachable!("a statement's key")
    };
    let pg_types: Vec<pgrx::PgOid> = types.iter().map(|&t| pgrx::PgOid::from(t)).collect();
    let prepared = if mutating {
        client.prepare_mut(sql, &pg_types)?
    } else {
        client.prepare(sql, &pg_types)?
    };
    // Kept, its contexts become the newest children of CacheMemoryContext.
    // SAFETY: CacheMemoryContext exists once the backend is initialized.
    let before = unsafe { (*pg_sys::CacheMemoryContext).firstchild };
    let kept = std::rc::Rc::new(prepared.keep());
    // SAFETY: `before` was a child of CacheMemoryContext, or null.
    let bytes = unsafe { cache_children_since(before) };
    crate::metrics::metrics_api::record_plan_prepared();
    if let Some(table) = over {
        crate::cache::watch(&[table]);
    }
    KEPT.with(|m| {
        m.insert(
            key,
            Kept::Statement(kept.clone()),
            bytes,
            kept_plan_budget(),
        );
    });
    Ok(kept)
}

/// Run the read-only query `sql`, derived from a TVIEW, from its kept plan
/// ([`statement`]), in `frame`, the open frame of the TVIEW's owner.
///
/// A call without a frame does not compile: the frame is the proof the SQL
/// runs as the TVIEW's owner.
///
/// # Errors
/// The query's error, or a frame that is not the innermost one.
pub fn kept_select<'conn>(
    frame: &impl Frame,
    client: &SpiClient<'conn>,
    sql: &str,
    args: &[DatumWithOid<'_>],
) -> pgrx::spi::Result<SpiTupleTable<'conn>> {
    in_frame(frame);
    let kept = statement(client, sql, args, false, None)?;
    client.select(&*kept, None, args)
}

/// Run `sql`, derived from a TVIEW and which may change data, from its kept
/// plan ([`statement`]), in `frame` ([`kept_select`]).
///
/// # Errors
/// The statement's error, or a frame that is not the innermost one.
pub fn kept_update<'conn>(
    frame: &impl Frame,
    client: &mut SpiClient<'conn>,
    sql: &str,
    args: &[DatumWithOid<'_>],
) -> pgrx::spi::Result<SpiTupleTable<'conn>> {
    in_frame(frame);
    let kept = statement(client, sql, args, true, None)?;
    client.update(&*kept, None, args)
}

/// Run `sql`, a statement over the transition tables of `table`'s trigger, from
/// its kept plan ([`statement`]), in `frame` ([`kept_select`]).
///
/// # Errors
/// The statement's error, or a frame that is not the innermost one.
pub fn kept_update_over<'conn>(
    frame: &impl Frame,
    client: &mut SpiClient<'conn>,
    table: Oid,
    sql: &str,
    args: &[DatumWithOid<'_>],
) -> pgrx::spi::Result<SpiTupleTable<'conn>> {
    in_frame(frame);
    let kept = statement(client, sql, args, true, Some(table))?;
    client.update(&*kept, None, args)
}

/// An open frame of a TVIEW's owner (`crate::owner::OwnerFrame`): what every
/// executor of SQL derived from a TVIEW takes, so running it outside its owner's
/// frame does not compile.
pub trait Frame {
    /// Fail unless this is the innermost open frame and the current user is its
    /// owner.
    ///
    /// # Errors
    /// An internal error otherwise.
    fn require_current(&self) -> TViewResult<()>;
}

/// Raise unless `frame` is the innermost open frame: a TVIEW's SQL runs only as
/// its owner. An internal error, never expected.
fn in_frame(frame: &impl Frame) {
    if let Err(e) = frame.require_current() {
        pgrx::error!("{e}");
    }
}

/// A row of a query, its columns as text (`None` for NULL).
pub type TextRow = Vec<Option<String>>;

thread_local! {
    /// The plans this backend keeps, bounded by the memory they take
    /// ([`KEPT_PLAN_BUDGET`]), the least recently used freed first. A plan
    /// ([`KeptKey::Plan`]) is kept across an invalidation: PostgreSQL revalidates
    /// it when what it reads changes, and a changed TVIEW changes the SQL
    /// generated for it. So is a statement ([`KeptKey::Statement`]), but one
    /// over transition tables: PostgreSQL does not revalidate those when their
    /// table changes.
    static KEPT: crate::cache::SizedMemo<KeptKey, Kept> =
        crate::cache::SizedMemo::keeping(KEPT_PLAN_BUDGET, KeptKey::outlives_invalidation);
}

/// What a kept plan is found by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum KeptKey {
    /// How it is planned and its SQL, for the queries every refresh runs and the
    /// catalog reads.
    Plan(Plan, String),
    /// A statement run through pgrx.
    Statement(StatementKey),
}

impl KeptKey {
    const fn outlives_invalidation(&self) -> bool {
        match self {
            Self::Plan(..) => true,
            Self::Statement((_, _, _, over)) => over.is_none(),
        }
    }
}

/// A kept plan.
#[derive(Clone)]
enum Kept {
    Plan(std::rc::Rc<KeptPlan>),
    Statement(std::rc::Rc<pgrx::spi::OwnedPreparedStatement>),
}

/// What a kept statement is found by: its SQL, its argument types, whether it
/// may change data, and the table whose transition tables it reads.
type StatementKey = (String, Vec<Oid>, bool, Option<Oid>);

/// How a kept statement is planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Plan {
    /// One plan, made without the arguments and never again: for a statement
    /// whose best plan doesn't depend on them, as a lookup by a unique key (a
    /// primary key, a TVIEW's identity, a catalog key) or by one key compared
    /// with `=` ([`LookupKeys`]).
    Generic,
    /// Planned at each execution for its arguments, its parse and analysis
    /// kept: for a lookup by an array of keys of a column that isn't unique,
    /// whose generic plan would assume ten keys of an average value and may scan
    /// the whole table for a few rows.
    PerExecution,
}

impl Plan {
    /// The cursor option `SPI_prepare_cursor` takes for this plan.
    const fn cursor_option(self) -> u32 {
        match self {
            Self::Generic => pg_sys::CURSOR_OPT_GENERIC_PLAN,
            Self::PerExecution => pg_sys::CURSOR_OPT_CUSTOM_PLAN,
        }
    }
}

/// A statement prepared once per backend and kept across transactions, planned
/// as its [`Plan`] says. PostgreSQL revalidates it when what it reads changes.
pub struct KeptPlan(std::ptr::NonNull<pg_sys::_SPI_plan>, std::cell::Cell<bool>);

/// The memory a backend's kept plans may take as measured when prepared (#300).
/// A TVIEW written by insert, update and delete keeps 4 plans, about 30 kB each
/// counted so: the working set of 300 TVIEWs (36 MB) fits, 1,000 stop at about
/// 2,100 plans.
const KEPT_PLAN_BUDGET: usize = 64 << 20;

/// The plans this backend keeps.
#[must_use]
pub fn kept_plans() -> usize {
    KEPT.with(crate::cache::SizedMemo::count)
}

/// The memory this backend's kept plans take, as last measured.
#[must_use]
pub fn kept_plan_bytes() -> usize {
    KEPT.with(crate::cache::SizedMemo::total)
}

/// The memory of the children of `CacheMemoryContext` added in front of
/// `before`, its first child earlier: what was just kept there.
///
/// SAFETY: `before` is a child of `CacheMemoryContext`, or null.
unsafe fn cache_children_since(before: pg_sys::MemoryContext) -> usize {
    let mut bytes = 0;
    // SAFETY: walks CacheMemoryContext's child list, from its head to `before`.
    unsafe {
        let mut child = (*pg_sys::CacheMemoryContext).firstchild;
        while !child.is_null() && child != before {
            bytes += pg_sys::MemoryContextMemAllocated(child, true);
            child = (*child).nextchild;
        }
    }
    bytes
}

/// The budget in force: a test build can lower it.
// Reason: a test build reads a setting here, which is not const.
#[allow(clippy::missing_const_for_fn)]
fn kept_plan_budget() -> usize {
    #[cfg(feature = "test-hooks")]
    if let Some(budget) = crate::config::test_kept_plan_budget() {
        return budget;
    }
    KEPT_PLAN_BUDGET
}

impl KeptPlan {
    /// The memory the plan takes: its plan sources, with their query trees, and
    /// the generic plan each caches once it ran. The SPI plan's own small context
    /// is not counted.
    fn bytes(&self) -> usize {
        // SAFETY: the plan is kept and valid; its plan sources and their cached
        // plans are read, not changed.
        unsafe {
            let sources = pg_sys::SPI_plan_get_plan_sources(self.0.as_ptr());
            if sources.is_null() {
                return 0;
            }
            (0..(*sources).length)
                .map(|i| {
                    let source = pg_sys::list_nth(sources, i).cast::<pg_sys::CachedPlanSource>();
                    let mut bytes = pg_sys::MemoryContextMemAllocated((*source).context, true);
                    if !(*source).gplan.is_null() {
                        bytes +=
                            pg_sys::MemoryContextMemAllocated((*(*source).gplan).context, true);
                    }
                    bytes
                })
                .sum()
        }
    }
}

impl Drop for KeptPlan {
    fn drop(&mut self) {
        // SAFETY: the plan was kept by SPI_keepplan and is freed once, here.
        unsafe {
            pg_sys::SPI_freeplan(self.0.as_ptr());
        }
    }
}

/// The rows of `sql` as text, run read-write (a fresh snapshot under READ
/// COMMITTED) from its statement kept with `plan`, prepared on first use. A
/// [`Plan::Generic`] statement is never planned again, where `PostgreSQL`'s
/// own choice would plan it at every execution whenever a custom plan looks
/// cheaper.
///
/// # Errors
/// Returns an error if the query can't be prepared or doesn't return rows, or
/// `frame` is not the innermost one.
pub fn kept_rows(
    frame: &impl Frame,
    sql: &str,
    args: &[DatumWithOid<'_>],
    plan: Plan,
) -> TViewResult<Vec<TextRow>> {
    kept_rows_as(frame, sql, args, plan, |row| Ok(row.texts()))
}

/// The rows of `sql`, run as [`kept_rows`] runs it, each read by `read` with
/// its columns typed ([`KeptRow::get`]).
///
/// # Errors
/// Returns an error if the query can't be prepared or doesn't return rows, or
/// `frame` is not the innermost one, or what `read` returns.
pub fn kept_rows_as<R>(
    frame: &impl Frame,
    sql: &str,
    args: &[DatumWithOid<'_>],
    plan: Plan,
    read: impl FnMut(&KeptRow<'_>) -> TViewResult<R>,
) -> TViewResult<Vec<R>> {
    frame.require_current()?;
    run_kept_rows(sql, args, plan, read)
}

/// [`kept_rows_as`] without a frame: for the catalog reads ([`catalog_rows`]) and
/// the reads made as the caller, outside every frame
/// (`crate::visibility::caller_rows_as`). SQL derived from a TVIEW and run as its
/// owner goes through [`kept_rows_as`].
///
/// # Errors
/// As [`kept_rows_as`].
pub(crate) fn run_kept_rows<R>(
    sql: &str,
    args: &[DatumWithOid<'_>],
    plan: Plan,
    read: impl FnMut(&KeptRow<'_>) -> TViewResult<R>,
) -> TViewResult<Vec<R>> {
    let (mut types, mut values, nulls) = bind(args);
    Spi::connect(|_| {
        if plan == Plan::PerExecution {
            crate::metrics::metrics_api::record_per_execution_plan();
        }
        let plan = kept_plan(sql, &mut types, plan)?;
        // SAFETY: inside an SPI connection, with a valid kept plan and arguments
        // of the types it was prepared for, living until the call returns.
        unsafe {
            let rc = pg_sys::SPI_execute_plan(
                plan.0.as_ptr(),
                values.as_mut_ptr(),
                nulls.as_ptr(),
                false,
                0,
            );
            tuptable_map(sql, rc, read)
        }
    })
}

/// The rows of the catalog query `sql`, each read by `read` ([`kept_rows_as`]),
/// counted as a catalog lookup. A catalog read is a lookup by key: its plan is
/// made once per backend and outlives the caches, whose invalidations are what
/// `PostgreSQL` revalidates it for.
///
/// # Errors
/// Returns an error if the query can't be prepared or doesn't return rows, or
/// what `read` returns.
pub fn catalog_rows<R>(
    sql: &str,
    args: &[DatumWithOid<'_>],
    read: impl FnMut(&KeptRow<'_>) -> TViewResult<R>,
) -> TViewResult<Vec<R>> {
    crate::metrics::metrics_api::record_catalog_lookup();
    run_kept_rows(sql, args, Plan::Generic, read)
}

/// The rows of the catalog query `sql` as text ([`catalog_rows`]).
///
/// # Errors
/// As [`catalog_rows`].
pub fn catalog_text_rows(sql: &str, args: &[DatumWithOid<'_>]) -> TViewResult<Vec<TextRow>> {
    catalog_rows(sql, args, |row| Ok(row.texts()))
}

/// The first column of the first row of the catalog query `sql`
/// ([`catalog_rows`]), `None` without one.
///
/// # Errors
/// As [`catalog_rows`].
pub fn catalog_one<T: OwnedColumn>(sql: &str, args: &[DatumWithOid<'_>]) -> TViewResult<Option<T>> {
    Ok(catalog_rows(sql, args, |row| row.get::<T>(1))?
        .into_iter()
        .next()
        .flatten())
}

/// `sql` for arguments of `types`, kept with `mode`, prepared on first use.
/// Inside an SPI connection.
fn kept_plan(sql: &str, types: &mut [Oid], mode: Plan) -> TViewResult<std::rc::Rc<KeptPlan>> {
    let key = KeptKey::Plan(mode, sql.to_string());
    if let Some(Kept::Plan(plan)) = KEPT.with(|m| m.get(&key)) {
        // Measured again at its second use: its first run cached its generic plan.
        if !plan.1.replace(true) {
            KEPT.with(|m| m.resize(&key, plan.bytes()));
        }
        return Ok(plan);
    }
    let src = std::ffi::CString::new(sql).map_err(|e| error(sql, &e))?;
    let nargs = i32::try_from(types.len()).map_err(|e| error(sql, &e))?;
    // SAFETY: inside an SPI connection; the plan is kept before the connection
    // ends, and owned by the cache from then on.
    let plan = unsafe {
        let plan = pg_sys::SPI_prepare_cursor(
            src.as_ptr(),
            nargs,
            types.as_mut_ptr(),
            mode.cursor_option().cast_signed(),
        );
        let plan = std::ptr::NonNull::new(plan).ok_or_else(|| {
            error(
                sql,
                &format!("SPI_prepare failed ({})", { pg_sys::SPI_result }),
            )
        })?;
        pg_sys::SPI_keepplan(plan.as_ptr());
        std::rc::Rc::new(KeptPlan(plan, std::cell::Cell::new(false)))
    };
    crate::metrics::metrics_api::record_plan_prepared();
    // A plan the budget frees while a caller holds it lives until it lets it go.
    KEPT.with(|m| {
        m.insert(
            key,
            Kept::Plan(plan.clone()),
            plan.bytes(),
            kept_plan_budget(),
        );
    });
    Ok(plan)
}

/// The types, values and null flags of `args`, as SPI takes them.
fn bind(args: &[DatumWithOid<'_>]) -> (Vec<Oid>, Vec<pg_sys::Datum>, Vec<std::ffi::c_char>) {
    let types = args.iter().map(DatumWithOid::oid).collect();
    let values = args
        .iter()
        .map(|a| {
            a.datum()
                .map_or_else(|| pg_sys::Datum::from(0), pgrx::datum::Datum::sans_lifetime)
        })
        .collect();
    let nulls = args
        .iter()
        .map(|a| if a.datum().is_some() { b' ' } else { b'n' }.cast_signed())
        .collect();
    (types, values, nulls)
}

/// A row of the last SPI result, valid while the function reading it runs.
pub struct KeptRow<'a> {
    sql: &'a str,
    tuple: pg_sys::HeapTuple,
    tupdesc: pg_sys::TupleDesc,
}

/// The types a [`KeptRow`] column is read as: owned values, copied out of the
/// row before the result is freed (a `&str` would point into it).
pub trait OwnedColumn: FromDatum + IntoDatum + sealed::Sealed {}
impl OwnedColumn for i64 {}
impl OwnedColumn for i32 {}
impl OwnedColumn for i16 {}
impl OwnedColumn for bool {}
impl OwnedColumn for Oid {}
impl OwnedColumn for String {}
impl OwnedColumn for pgrx::JsonB {}
impl OwnedColumn for Vec<Oid> {}
impl OwnedColumn for Vec<Option<Oid>> {}
impl OwnedColumn for Vec<String> {}
impl OwnedColumn for Vec<i16> {}

mod sealed {
    pub trait Sealed {}
    impl Sealed for i64 {}
    impl Sealed for i32 {}
    impl Sealed for i16 {}
    impl Sealed for bool {}
    impl Sealed for super::Oid {}
    impl Sealed for String {}
    impl Sealed for pgrx::JsonB {}
    impl Sealed for Vec<super::Oid> {}
    impl Sealed for Vec<Option<super::Oid>> {}
    impl Sealed for Vec<String> {}
    impl Sealed for Vec<i16> {}
}

impl KeptRow<'_> {
    /// Column `column` (from 1) as `T`, `None` for NULL.
    ///
    /// # Errors
    /// The column is not of `T`'s SQL type.
    pub fn get<T: OwnedColumn>(&self, column: i32) -> TViewResult<Option<T>> {
        // SAFETY: the tuple and its descriptor belong to the last SPI result,
        // which `tuptable_map` frees only after the reading function returned.
        unsafe {
            let mut is_null = false;
            let datum = pg_sys::SPI_getbinval(self.tuple, self.tupdesc, column, &raw mut is_null);
            let type_oid = pg_sys::SPI_gettypeid(self.tupdesc, column);
            T::try_from_datum(datum, is_null, type_oid).map_err(|e| error(self.sql, &e))
        }
    }

    /// Column `name` as `T`, `None` for NULL.
    ///
    /// # Errors
    /// The row has no such column, or it is not of `T`'s SQL type.
    pub fn named<T: OwnedColumn>(&self, name: &str) -> TViewResult<Option<T>> {
        let c_name = std::ffi::CString::new(name).map_err(|e| error(self.sql, &e))?;
        // SAFETY: as in `get`; the name is a NUL-terminated string.
        let column = unsafe { pg_sys::SPI_fnumber(self.tupdesc, c_name.as_ptr()) };
        if column <= 0 {
            return Err(error(self.sql, &format!("no column {name}")));
        }
        self.get(column)
    }

    /// Every column as text (`None` for NULL).
    fn texts(&self) -> TextRow {
        // SAFETY: as in `get`.
        unsafe {
            (1..=(*self.tupdesc).natts)
                .map(|column| {
                    let value = pg_sys::SPI_getvalue(self.tuple, self.tupdesc, column);
                    if value.is_null() {
                        None
                    } else {
                        let text = std::ffi::CStr::from_ptr(value)
                            .to_string_lossy()
                            .into_owned();
                        pg_sys::pfree(value.cast());
                        Some(text)
                    }
                })
                .collect()
        }
    }
}

/// The rows of the result an SPI call returned with `rc`, each read by `read`.
///
/// # Safety
/// The SPI call that returned `rc` was the last one, in the current connection.
unsafe fn tuptable_map<R>(
    sql: &str,
    rc: i32,
    mut read: impl FnMut(&KeptRow<'_>) -> TViewResult<R>,
) -> TViewResult<Vec<R>> {
    let returning = [
        pg_sys::SPI_OK_SELECT,
        pg_sys::SPI_OK_INSERT_RETURNING,
        pg_sys::SPI_OK_UPDATE_RETURNING,
        pg_sys::SPI_OK_DELETE_RETURNING,
    ];
    if !returning.iter().any(|&ok| rc == ok.cast_signed()) {
        return Err(error(sql, &format!("SPI returned {rc}")));
    }
    // SAFETY: per the contract, SPI_tuptable holds the last result, freed once
    // every row was read.
    unsafe {
        let table = pg_sys::SPI_tuptable;
        let tupdesc = (*table).tupdesc;
        let rows = (0..usize::try_from(pg_sys::SPI_processed).unwrap_or(0))
            .map(|i| {
                read(&KeptRow {
                    sql,
                    tuple: *(*table).vals.add(i),
                    tupdesc,
                })
            })
            .collect();
        pg_sys::SPI_freetuptable(table);
        rows
    }
}

/// Safe wrapper for `crate::utils::spi::one::<String>(, &[])` that avoids SIGABRT in pgrx 0.16.1.
///
/// `crate::utils::spi::one::<String>(, &[])` invokes `SPI_getvalue` which returns a `*const c_char`
/// owned by the SPI memory context. The `String` conversion attempts to free that
/// pointer after the SPI call returns, causing an abort. This helper keeps the SPI
/// context alive during value extraction.
pub fn get_string(query: &str) -> crate::TViewResult<Option<String>> {
    crate::utils::spi::connect(|client| {
        let mut rows = client.select(query, Some(1), &[])?;
        match rows.next() {
            Some(row) => Ok(row[1].value::<String>()?),
            None => Ok(None),
        }
    })
}

thread_local! {
    /// Relation → its column names, in order.
    static COLUMNS: crate::cache::Memo<Oid, Vec<String>> = crate::cache::Memo::new();
}

/// The column names of relation `rel_oid`, in order (cached per backend). Used
/// for the column lists of upserts.
///
/// # Errors
/// Returns an error if the catalog cannot be read.
pub fn get_view_columns_by_oid(rel_oid: Oid) -> crate::TViewResult<Vec<String>> {
    COLUMNS.with(|m| {
        m.get_or_load(rel_oid, || {
            crate::cache::watch(&[rel_oid]);
            Ok(crate::utils::spi::catalog_rows(
                "SELECT a.attname::pg_catalog.text FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum",
                &[crate::utils::spi::oid(rel_oid)],
                |row| row.get::<String>(1),
            )?
            .into_iter()
            .flatten()
            .collect())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{LookupKeys, Plan, padded, shape};

    #[test]
    fn no_keys_is_no_lookup() {
        assert!(LookupKeys::of(Vec::new()).is_none());
        assert_eq!(shape(0), None);
    }

    #[test]
    fn a_count_takes_the_next_width() {
        assert_eq!(shape(1), Some(1));
        assert_eq!(shape(2), Some(2));
        assert_eq!(shape(3), Some(4));
        assert_eq!(shape(33), Some(64));
        assert_eq!(shape(64), Some(64));
        assert_eq!(shape(65), Some(128));
        assert_eq!(shape(128), Some(128));
        assert_eq!(shape(129), None);
    }

    #[test]
    fn padding_repeats_the_last_key() {
        assert_eq!(padded(vec![7, 8, 9], 4), vec![7, 8, 9, 9]);
        assert_eq!(padded(vec![7], 1), vec![7]);
        assert_eq!(padded(Vec::<i64>::new(), 4), Vec::<i64>::new());
    }

    #[test]
    fn one_key_is_compared_from_a_generic_plan() {
        let keys = LookupKeys::of(vec![7]).expect("a key");
        assert_eq!(
            keys.predicate("t.\"fk_cat\"", 1),
            "t.\"fk_cat\" = $1::pg_catalog.int8"
        );
        assert_eq!((keys.width(), keys.plan()), (1, Plan::Generic));
    }

    #[test]
    fn a_few_keys_take_a_padded_shape_from_a_generic_plan() {
        let keys = LookupKeys::of(vec![7, 8, 9]).expect("keys");
        assert_eq!(keys, LookupKeys::Shaped(vec![7, 8, 9, 9]));
        assert_eq!(
            keys.predicate("\"fk_cat\"", 2),
            "\"fk_cat\" = ANY (ARRAY[$2::pg_catalog.int8, $3::pg_catalog.int8, \
             $4::pg_catalog.int8, $5::pg_catalog.int8])"
        );
        assert_eq!((keys.width(), keys.plan()), (4, Plan::Generic));
    }

    #[test]
    fn two_lists_of_one_statement_take_one_width() {
        assert_eq!(
            LookupKeys::of_with(vec![1], 3),
            Some(LookupKeys::Shaped(vec![1, 1, 1, 1]))
        );
        assert_eq!(
            LookupKeys::of_with(vec![1, 2, 3], 1),
            Some(LookupKeys::Shaped(vec![1, 2, 3, 3]))
        );
        assert_eq!(
            LookupKeys::of_with(vec![1], 200),
            Some(LookupKeys::Shaped(vec![1]))
        );
        assert_eq!(LookupKeys::of_with(Vec::new(), 3), None);
    }

    #[test]
    fn many_keys_are_an_array_planned_per_execution() {
        let keys = LookupKeys::of((0..129).collect()).expect("keys");
        assert_eq!(
            keys.predicate("\"fk_cat\"", 2),
            "\"fk_cat\" = ANY ($2::pg_catalog.int8[])"
        );
        assert_eq!((keys.width(), keys.plan()), (1, Plan::PerExecution));
    }

    #[test]
    fn many_keys_drive_a_lookup_in_a_join() {
        let keys = LookupKeys::of((0..129).collect()).expect("keys");
        assert_eq!(
            keys.select_joined("a, b", "v", "\"fk_cat\"", 2),
            "SELECT probed.* FROM pg_catalog.unnest($2::pg_catalog.int8[]) AS lookup(key) \
             CROSS JOIN LATERAL (SELECT a, b FROM v WHERE \"fk_cat\" = lookup.key OFFSET 0) AS probed"
        );
        let few = LookupKeys::of(vec![7]).expect("a key");
        assert_eq!(
            few.select_joined("a", "v", "c", 1),
            format!("SELECT a FROM v WHERE {}", few.predicate("c", 1))
        );
    }
}
