//! What differs between the PostgreSQL majors `pg_tviews` builds for, 18 and 19,
//! in one place. Every other module names the items here and never tests the
//! major itself (`scripts/check-pg-cfg.sh`). Each item says what changed.

use pgrx::pg_sys;

/// The cache id the syscache functions take (`int`). PostgreSQL 19 generates
/// `SysCacheIdentifier` as a signed enum; 18's is unsigned.
#[cfg(not(feature = "pg19"))]
#[must_use]
pub const fn syscache(id: pg_sys::SysCacheIdentifier::Type) -> i32 {
    id.cast_signed()
}

/// The cache id the syscache functions take (`int`). PostgreSQL 19 generates
/// `SysCacheIdentifier` as a signed enum; 18's is unsigned.
#[cfg(feature = "pg19")]
#[must_use]
pub const fn syscache(id: pg_sys::SysCacheIdentifier::Type) -> i32 {
    id
}

/// The range-table indexes (1-based) of the relations a plan writes: 18 lists
/// them (`resultRelations`), 19 keeps them as a set (`resultRelationRelids`).
///
/// # Safety
/// `plan` is a valid `PlannedStmt`.
#[cfg(not(feature = "pg19"))]
#[must_use]
pub unsafe fn result_relations(plan: *const pg_sys::PlannedStmt) -> Vec<i32> {
    // SAFETY: an integer list of a valid plan.
    unsafe {
        let list = (*plan).resultRelations;
        (0..pg_sys::list_length(list))
            .map(|i| pg_sys::list_nth_int(list, i))
            .collect()
    }
}

/// The range-table indexes (1-based) of the relations a plan writes: 18 lists
/// them (`resultRelations`), 19 keeps them as a set (`resultRelationRelids`).
///
/// # Safety
/// `plan` is a valid `PlannedStmt`.
#[cfg(feature = "pg19")]
#[must_use]
pub unsafe fn result_relations(plan: *const pg_sys::PlannedStmt) -> Vec<i32> {
    let mut out = Vec::new();
    // SAFETY: a set of a valid plan, walked by its own iterator.
    unsafe {
        let set = (*plan).resultRelationRelids;
        let mut member = pg_sys::bms_next_member(set, -1);
        while member >= 0 {
            out.push(member);
            member = pg_sys::bms_next_member(set, member);
        }
    }
    out
}

/// Whether `ALTER SUBSCRIPTION` of `kind` may copy table rows into this
/// database: adding, setting or refreshing publications. 19 renames `REFRESH`
/// to `REFRESH PUBLICATION` and adds `REFRESH SEQUENCES`, which copies no row.
#[cfg(not(feature = "pg19"))]
#[must_use]
pub const fn subscription_copies_rows(kind: pg_sys::AlterSubscriptionType::Type) -> bool {
    use pg_sys::AlterSubscriptionType as K;
    matches!(
        kind,
        K::ALTER_SUBSCRIPTION_REFRESH
            | K::ALTER_SUBSCRIPTION_ADD_PUBLICATION
            | K::ALTER_SUBSCRIPTION_SET_PUBLICATION
    )
}

/// Whether `ALTER SUBSCRIPTION` of `kind` may copy table rows into this
/// database: adding, setting or refreshing publications. 19 renames `REFRESH`
/// to `REFRESH PUBLICATION` and adds `REFRESH SEQUENCES`, which copies no row.
#[cfg(feature = "pg19")]
#[must_use]
pub const fn subscription_copies_rows(kind: pg_sys::AlterSubscriptionType::Type) -> bool {
    use pg_sys::AlterSubscriptionType as K;
    matches!(
        kind,
        K::ALTER_SUBSCRIPTION_REFRESH_PUBLICATION
            | K::ALTER_SUBSCRIPTION_ADD_PUBLICATION
            | K::ALTER_SUBSCRIPTION_SET_PUBLICATION
    )
}

/// The parts of a setting's record (`config_generic`) by its type. In 18 each
/// type's struct begins with the generic part, so the record is a pointer to
/// it; in 19 the generic part holds the type's struct in a union.
pub mod guc {
    use pgrx::pg_sys;
    use std::ffi::{c_char, c_int};

    macro_rules! part {
        ($name:ident, $field:ident, $part:ty) => {
            /// The record's part of its type.
            ///
            /// # Safety
            /// `record` is a live record of a setting of that type.
            #[cfg(not(feature = "pg19"))]
            #[must_use]
            pub const unsafe fn $name(record: *mut pg_sys::config_generic) -> *mut $part {
                record.cast()
            }

            /// The record's part of its type.
            ///
            /// # Safety
            /// `record` is a live record of a setting of that type.
            #[cfg(feature = "pg19")]
            #[must_use]
            pub const unsafe fn $name(record: *mut pg_sys::config_generic) -> *mut $part {
                // SAFETY: the union member the record's type names.
                unsafe { &raw mut (*record).__bindgen_anon_1.$field }
            }
        };
    }

    part!(bool_part, _bool, pg_sys::config_bool);
    part!(int_part, _int, pg_sys::config_int);
    part!(real_part, _real, pg_sys::config_real);
    part!(string_part, _string, pg_sys::config_string);
    part!(enum_part, _enum, pg_sys::config_enum);

    /// The name of value `value` of an enum setting; null when it has none.
    ///
    /// # Safety
    /// `record` is a live record of an enum setting.
    #[must_use]
    pub unsafe fn enum_name(record: *mut pg_sys::config_generic, value: c_int) -> *const c_char {
        // SAFETY: as the caller promises.
        unsafe {
            #[cfg(not(feature = "pg19"))]
            let record = enum_part(record);
            pg_sys::config_enum_lookup_by_value(record, value)
        }
    }

    /// The value of an enum setting named `name`, into `value`; false when no
    /// value has that name. (By value, 19 takes the whole record: [`enum_name`].)
    ///
    /// # Safety
    /// `record` is a live record of an enum setting; `name` is NUL-terminated.
    pub unsafe fn enum_value(
        record: *mut pg_sys::config_generic,
        name: *const c_char,
        value: *mut c_int,
    ) -> bool {
        // SAFETY: as the caller promises. Both majors look a name up in the
        // enum's own part.
        unsafe { pg_sys::config_enum_lookup_by_name(enum_part(record), name, value) }
    }
}
