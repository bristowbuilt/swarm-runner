//! Fail-loud row decoding and value encoding shared by every table.
//!
//! Enum columns use their `serde` wire name (`"waiting_deps"`, `"P0"`); data-carrying
//! variants (`ProjectCheck(..)`, `Other(..)`, `Revise(..)`, `Failed(..)`) are stored
//! as compact JSON objects. Any value that does not decode is `CorruptRow`.

use rusqlite::Row;
use rusqlite::types::FromSql;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use swarm_core::error::CoreError;

use crate::error::StoreError;

/// Encodes an enum as its bare serde name, or JSON for data-carrying variants.
pub(crate) fn enc<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value).map_err(|err| unencodable(&err))? {
        Value::String(name) => Ok(name),
        other => Ok(other.to_string()),
    }
}

pub(crate) fn enc_opt<T: Serialize>(value: Option<&T>) -> Result<Option<String>, StoreError> {
    value.map(enc).transpose()
}

pub(crate) fn json<T: Serialize + ?Sized>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|err| unencodable(&err))
}

fn unencodable(err: &serde_json::Error) -> StoreError {
    StoreError::ConstraintViolation(format!("value cannot be encoded: {err}"))
}

pub(crate) fn int<T: TryInto<i64> + Copy + std::fmt::Display>(
    value: T,
    what: &str,
) -> Result<i64, StoreError> {
    value
        .try_into()
        .map_err(|_overflow| StoreError::ConstraintViolation(format!("{what}={value} exceeds i64")))
}

/// SQLite silently stores NaN as NULL, so non-finite reals are rejected up front.
pub(crate) fn real(value: Option<f64>, what: &str) -> Result<Option<f64>, StoreError> {
    match value {
        Some(v) if !v.is_finite() => Err(StoreError::ConstraintViolation(format!(
            "{what}={v} is not finite"
        ))),
        other => Ok(other),
    }
}

/// Fail-loud typed accessor over one row of `table`.
#[derive(Debug)]
pub(crate) struct Cols<'a, 'stmt> {
    row: &'a Row<'stmt>,
    table: &'static str,
}

impl<'a, 'stmt> Cols<'a, 'stmt> {
    pub(crate) fn new(row: &'a Row<'stmt>, table: &'static str) -> Self {
        Self { row, table }
    }

    pub(crate) fn corrupt(
        &self,
        column: &'static str,
        detail: impl std::fmt::Display,
    ) -> StoreError {
        StoreError::CorruptRow {
            table: self.table,
            column,
            detail: detail.to_string(),
        }
    }

    pub(crate) fn get<T: FromSql>(&self, column: &'static str) -> Result<T, StoreError> {
        self.row
            .get::<_, T>(column)
            .map_err(|err| self.corrupt(column, err))
    }

    pub(crate) fn text(&self, column: &'static str) -> Result<String, StoreError> {
        self.get(column)
    }

    pub(crate) fn opt_text(&self, column: &'static str) -> Result<Option<String>, StoreError> {
        self.get(column)
    }

    pub(crate) fn id<T: TryFrom<String, Error = CoreError>>(
        &self,
        column: &'static str,
    ) -> Result<T, StoreError> {
        T::try_from(self.text(column)?).map_err(|err| self.corrupt(column, err))
    }

    pub(crate) fn opt_id<T: TryFrom<String, Error = CoreError>>(
        &self,
        column: &'static str,
    ) -> Result<Option<T>, StoreError> {
        self.opt_text(column)?
            .map(|raw| T::try_from(raw).map_err(|err| self.corrupt(column, err)))
            .transpose()
    }

    pub(crate) fn en<T: DeserializeOwned>(&self, column: &'static str) -> Result<T, StoreError> {
        self.decode_enum(column, self.text(column)?)
    }

    pub(crate) fn opt_en<T: DeserializeOwned>(
        &self,
        column: &'static str,
    ) -> Result<Option<T>, StoreError> {
        self.opt_text(column)?
            .map(|raw| self.decode_enum(column, raw))
            .transpose()
    }

    fn decode_enum<T: DeserializeOwned>(
        &self,
        column: &'static str,
        raw: String,
    ) -> Result<T, StoreError> {
        let value = if raw.starts_with('{') {
            serde_json::from_str(&raw).map_err(|err| self.corrupt(column, err))?
        } else {
            Value::String(raw)
        };
        serde_json::from_value(value).map_err(|err| self.corrupt(column, err))
    }

    pub(crate) fn json<T: DeserializeOwned>(&self, column: &'static str) -> Result<T, StoreError> {
        serde_json::from_str(&self.text(column)?).map_err(|err| self.corrupt(column, err))
    }

    pub(crate) fn opt_json<T: DeserializeOwned>(
        &self,
        column: &'static str,
    ) -> Result<Option<T>, StoreError> {
        self.opt_text(column)?
            .map(|raw| serde_json::from_str(&raw).map_err(|err| self.corrupt(column, err)))
            .transpose()
    }

    pub(crate) fn bool(&self, column: &'static str) -> Result<bool, StoreError> {
        match self.get::<i64>(column)? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(self.corrupt(column, format!("expected 0 or 1, got {other}"))),
        }
    }

    /// Reads a non-negative integer into any unsigned width, failing on overflow.
    pub(crate) fn uint<T: TryFrom<i64>>(&self, column: &'static str) -> Result<T, StoreError> {
        let raw = self.get::<i64>(column)?;
        T::try_from(raw).map_err(|_range| self.corrupt(column, format!("{raw} out of range")))
    }

    pub(crate) fn opt_uint<T: TryFrom<i64>>(
        &self,
        column: &'static str,
    ) -> Result<Option<T>, StoreError> {
        self.get::<Option<i64>>(column)?
            .map(|raw| {
                T::try_from(raw)
                    .map_err(|_range| self.corrupt(column, format!("{raw} out of range")))
            })
            .transpose()
    }

    pub(crate) fn opt_real(&self, column: &'static str) -> Result<Option<f64>, StoreError> {
        self.get(column)
    }

    pub(crate) fn non_neg_real(&self, column: &'static str) -> Result<f64, StoreError> {
        let v: f64 = self.get(column)?;
        if !v.is_finite() || v < 0.0 {
            return Err(self.corrupt(column, format!("{v} is negative or non-finite")));
        }
        Ok(v)
    }
}

/// Runs `sql` and decodes every row with `decode`, stopping at the first corrupt row.
pub(crate) fn query_all<T, P: rusqlite::Params>(
    conn: &rusqlite::Connection,
    sql: &str,
    params: P,
    decode: impl Fn(&Row<'_>) -> Result<T, StoreError>,
) -> Result<Vec<T>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(decode(row)?);
    }
    Ok(out)
}

/// Runs `sql` and decodes the first row, if any.
pub(crate) fn query_opt<T, P: rusqlite::Params>(
    conn: &rusqlite::Connection,
    sql: &str,
    params: P,
    decode: impl Fn(&Row<'_>) -> Result<T, StoreError>,
) -> Result<Option<T>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params)?;
    rows.next()?.map(decode).transpose()
}
