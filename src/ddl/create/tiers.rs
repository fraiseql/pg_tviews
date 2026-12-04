//! A tiered TVIEW (ADR 0318, Decision 2): its table partitioned by
//! `LIST (tviews_tier)` into `<table>__hot` and `<table>__cold`, and the
//! declarative `settled` conditions that say which rows belong in the cold one.

use crate::error::{TViewError, TViewResult};
use pgrx::pg_sys;
use serde_json::Value;

/// The column `pg_tviews` writes a row's tier to: `h` hot, `c` cold. A definition
/// may not output a column of that name.
pub use crate::catalog::TIER_COLUMN;

/// One condition of `settled`: `data` at `path`, as text, is one of `values`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    pub path: Vec<String>,
    pub values: Vec<String>,
}

/// The `tiers` option as declared: the cold partition's tablespace, by name,
/// and the conditions, all of which make a row settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TiersDeclared {
    pub cold_tablespace: String,
    pub settled: Vec<Settled>,
}

/// The `tiers` option resolved: the cold partition's tablespace
/// (`InvalidOid`: the database's default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiers {
    pub cold_tablespace: pg_sys::Oid,
    pub settled: Vec<Settled>,
}

fn invalid(reason: impl Into<String>) -> TViewError {
    TViewError::InvalidInput {
        parameter: "tiers".to_string(),
        reason: reason.into(),
    }
}

impl TiersDeclared {
    /// Parse the `tiers` option: `{"cold_tablespace": name, "settled": [{"path":
    /// "status", "in": ["closed", …]}, …]}`.
    ///
    /// # Errors
    /// [`TViewError::InvalidInput`] naming what is wrong.
    pub fn parse(value: &Value) -> TViewResult<Self> {
        let Value::Object(map) = value else {
            return Err(invalid(
                "must be an object with cold_tablespace and settled",
            ));
        };
        if let Some(other) = map
            .keys()
            .find(|k| !matches!(k.as_str(), "cold_tablespace" | "settled"))
        {
            return Err(invalid(format!(
                "unknown key \"{other}\" (known: cold_tablespace, settled)"
            )));
        }
        let cold_tablespace = match map.get("cold_tablespace").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => {
                return Err(invalid(
                    "cold_tablespace must name the cold partition's tablespace",
                ));
            }
        };
        let Some(Value::Array(conditions)) = map.get("settled") else {
            return Err(invalid("settled must be an array of conditions"));
        };
        if conditions.is_empty() {
            return Err(invalid(
                "settled needs at least one condition: a row whose document meets all of them \
                 belongs in the cold partition",
            ));
        }
        let settled = conditions
            .iter()
            .map(parse_condition)
            .collect::<TViewResult<_>>()?;
        Ok(Self {
            cold_tablespace,
            settled,
        })
    }

    /// Resolve the cold tablespace; an unknown one raises `PostgreSQL`'s 42704.
    #[must_use]
    pub fn resolve(&self) -> Tiers {
        Tiers {
            cold_tablespace: super::tablespace_oid(&self.cold_tablespace),
            settled: self.settled.clone(),
        }
    }
}

fn parse_condition(value: &Value) -> TViewResult<Settled> {
    let condition =
        || invalid("each settled condition is {\"path\": \"a.b\", \"in\": [\"value\", …]}");
    let Value::Object(map) = value else {
        return Err(condition());
    };
    if map.len() != 2 {
        return Err(condition());
    }
    let path = map
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(condition)?;
    let segments: Vec<String> = path.split('.').map(str::to_string).collect();
    if segments.iter().any(String::is_empty) {
        return Err(invalid(format!(
            "settled path \"{path}\" has an empty segment: name the keys from data down, \
             separated by dots"
        )));
    }
    let Some(Value::Array(values)) = map.get("in") else {
        return Err(condition());
    };
    if values.is_empty() {
        return Err(invalid(format!("settled path \"{path}\" lists no value")));
    }
    let values = values
        .iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(condition))
        .collect::<TViewResult<Vec<_>>>()?;
    Ok(Settled {
        path: segments,
        values,
    })
}

impl Tiers {
    /// The conditions as the catalog and `tviews.registry` hold them.
    #[must_use]
    pub fn settled_json(&self) -> Value {
        Value::Array(
            self.settled
                .iter()
                .map(|s| serde_json::json!({"path": s.path.join("."), "in": s.values}))
                .collect(),
        )
    }

    /// Refuse a settled path the definition's `data` does not produce, when its
    /// shape can be read (no part of it computed in a way the reading does not
    /// follow): a copied field, or inside an embedded TVIEW's document.
    ///
    /// # Errors
    /// [`TViewError::InvalidInput`] naming the path and the known ones.
    pub fn check_paths(&self, data: Option<&crate::lineage::DataShape>) -> TViewResult<()> {
        let Some(shape) = data else {
            return Err(invalid(
                "settled conditions read data, which the definition does not output",
            ));
        };
        if shape.opaque {
            return Ok(());
        }
        let known: Vec<String> = shape
            .fields
            .iter()
            .map(|f| f.path.join("."))
            .chain(
                shape
                    .embeds
                    .iter()
                    .map(|e| format!("{}.…", e.path.join("."))),
            )
            .collect();
        for settled in &self.settled {
            let found = shape.fields.iter().any(|f| f.path == settled.path)
                || shape.embeds.iter().any(|e| {
                    !e.array
                        && settled.path.starts_with(&e.path)
                        && settled.path.len() > e.path.len()
                });
            if !found {
                return Err(invalid(format!(
                    "settled path \"{}\" is not one the definition's data produces (known: {})",
                    settled.path.join("."),
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                )));
            }
        }
        Ok(())
    }
}

/// `entity`'s tiers as they are: the stored conditions, and the cold
/// partition's tablespace; `None` for a plain TVIEW.
///
/// # Errors
/// The catalog cannot be read, or holds conditions that do not decode.
pub fn current(entity: &str, table: pg_sys::Oid) -> TViewResult<Option<Tiers>> {
    let Some(settled) = crate::catalog::row::tiers_settled(entity)? else {
        return Ok(None);
    };
    let settled = match settled {
        Value::Array(conditions) => conditions
            .iter()
            .map(parse_condition)
            .collect::<TViewResult<_>>(),
        _ => Err(invalid("the stored settled conditions are not an array")),
    }
    .map_err(|e| TViewError::CatalogError {
        operation: format!("Read the tiers of tv_{entity}"),
        pg_error: e.to_string(),
    })?;
    Ok(Some(Tiers {
        cold_tablespace: partition_of(table, 'c')?.map_or(Ok(pg_sys::InvalidOid), |p| {
            crate::utils::spi::one::<pg_sys::Oid>(
                "SELECT reltablespace FROM pg_catalog.pg_class WHERE oid = $1",
                &[crate::utils::spi::oid(p)],
            )
            .map(|o| o.unwrap_or(pg_sys::InvalidOid))
        })?,
        settled,
    }))
}

/// The partition of tiered `table` that holds tier `tier` (`h`, `c`).
///
/// # Errors
/// The catalog cannot be read.
pub fn partition_of(table: pg_sys::Oid, tier: char) -> TViewResult<Option<pg_sys::Oid>> {
    crate::utils::spi::one::<pg_sys::Oid>(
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

/// The name of `table`'s partition of `tier` (`hot`, `cold`), fitted to 63 bytes.
#[must_use]
pub fn partition_name(table: &str, tier: &str) -> String {
    crate::utils::fit_identifier(format!("{table}__{tier}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_refuses() {
        let declared = TiersDeclared::parse(&serde_json::json!({
            "cold_tablespace": "hdd", "settled": [{"path": "a.b", "in": ["x", "y"]}]
        }))
        .unwrap();
        assert_eq!(declared.cold_tablespace, "hdd");
        assert_eq!(declared.settled[0].path, vec!["a", "b"]);
        for refused in [
            serde_json::json!([]),
            serde_json::json!({"settled": [{"path": "a", "in": ["x"]}]}),
            serde_json::json!({"cold_tablespace": "hdd", "settled": []}),
            serde_json::json!({"cold_tablespace": "hdd", "settled": [{"path": "a"}]}),
            serde_json::json!({"cold_tablespace": "hdd", "settled": [{"path": "a", "in": []}]}),
            serde_json::json!({"cold_tablespace": "hdd", "settled": [{"path": "a..b", "in": ["x"]}]}),
            serde_json::json!({"cold_tablespace": "hdd", "settled": [{"path": "a", "in": [1]}]}),
            serde_json::json!({"cold_tablespace": "hdd", "settled": [{"path": "a", "in": ["x"]}], "age": 1}),
        ] {
            assert!(TiersDeclared::parse(&refused).is_err(), "{refused}");
        }
    }
}
