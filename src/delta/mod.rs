//! Map a statement's changed rows to TVIEW keys (ADR 0157).
//!
//! A `mapped` base table carries three statement-level triggers that see the
//! statement's transition tables (`INSERT`, `UPDATE`, `DELETE`: a trigger with
//! transition tables takes one event), whatever number of TVIEWs read it. The
//! handler runs each TVIEW's mapping query once over the changed rows, as that
//! TVIEW's owner, and enqueues the keys it returns. `all_keys` tables carry the same triggers: under the `full_refresh`
//! policy they enqueue the whole TVIEW. On a partitioned table every member of
//! the tree carries them: a statement trigger fires only on the table the
//! statement names, and its transition tables hold the rows of that table's
//! subtree, in that table's row type (#341). A tree with a foreign partition maps
//! each row from the row trigger `PostgreSQL` copies onto partitions instead: it
//! collects no transition rows from a foreign partition. `TRUNCATE` refreshes the whole TVIEW, once per
//! statement however many truncated partitions fire.

pub mod capture;
mod mapping;
mod partition;
mod render;
mod transition;
mod trigger;

pub use crate::queue::Event;
pub(crate) use mapping::{mapping_query, read_set_queries};
pub use partition::{map_entering_partition, map_leaving_partition, map_row, refresh_tviews_over};
pub use trigger::{begin_truncate, maps_statements, require_level, require_table_trigger};
