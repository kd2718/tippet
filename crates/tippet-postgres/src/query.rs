use std::collections::HashSet;
use std::error::Error as StdError;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::Value;
use tokio_postgres::types::{IsNull, ToSql, Type, private::BytesMut};
use uuid::Uuid;

use crate::config::{PostgresSourceConfig, SourceMode};
use crate::error::PostgresError;
use crate::numeric::PgNumeric;
use crate::types::SchemaPlan;

const DATE_FORMAT: &str = "%Y-%m-%d";
const NAIVE_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.f";

pub(crate) fn sanitize_sql(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim()
}

/// Safely double-quote a PostgreSQL identifier, escaping embedded `"` as `""`.
pub(crate) fn quote_ident(ident: &str) -> String {
    let escaped = ident.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

/// Safely double-quote an optionally schema-qualified PostgreSQL table name.
pub(crate) fn quote_table(schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(s) => format!("{}.{}", quote_ident(s), quote_ident(table)),
        None => quote_ident(table),
    }
}

/// Build the base SQL query for a `PostgresSourceConfig`.
///
/// In table mode, appends `WHERE "<cursor_column>" > $1` only when
/// `has_prior_cursor` is `true` and `cursor_column` is configured.
/// In query mode, trims surrounding whitespace and any trailing semicolons.
pub fn build_base_sql(
    config: &PostgresSourceConfig,
    has_prior_cursor: bool,
) -> Result<String, PostgresError> {
    config.validate()?;

    match &config.mode {
        SourceMode::Table { schema, table } => {
            let target = quote_table(schema.as_deref(), table);
            if has_prior_cursor
                && let Some(ref cursor_col) = config.cursor_column
            {
                Ok(format!(
                    "SELECT * FROM {target} WHERE {} > $1",
                    quote_ident(cursor_col)
                ))
            } else {
                Ok(format!("SELECT * FROM {target}"))
            }
        }
        SourceMode::Query { sql } => Ok(sanitize_sql(sql).to_string()),
    }
}

/// Wrap `base_sql` in an outer `SELECT` that casts any `UnknownTypePolicy::Text`
/// columns with `::text` so PostgreSQL invokes `typoutput` and returns native
/// `TEXT` (OID 25) over the binary wire protocol.
pub fn wrap_sql_with_text_casts(
    base_sql: &str,
    plan: &SchemaPlan,
) -> Result<String, PostgresError> {
    let mut seen = HashSet::with_capacity(plan.columns().len());
    let mut projections = Vec::with_capacity(plan.columns().len());

    for col in plan.columns() {
        if !seen.insert(col.name()) {
            return Err(PostgresError::Config(format!(
                "cannot apply unknown_types = \"text\" to query with duplicate column name '{}'; alias duplicate columns explicitly",
                col.name()
            )));
        }
        let quoted = quote_ident(col.name());
        if col.requires_text_cast() {
            projections.push(format!("{quoted}::text AS {quoted}"));
        } else {
            projections.push(quoted);
        }
    }

    Ok(format!(
        "SELECT {} FROM (\n{base_sql}\n) AS _tippet_src",
        projections.join(", ")
    ))
}

/// Typed PostgreSQL bind parameter derived from a persisted `tippet_core::Cursor` value.
#[derive(Debug, Clone, PartialEq)]
pub enum PgCursorParam {
    Null,
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    Text(String),
    Date(NaiveDate),
    Timestamp(NaiveDateTime),
    Timestamptz(DateTime<Utc>),
    Uuid(Uuid),
    Numeric(PgNumeric),
}

impl PgCursorParam {
    /// Convert a persisted JSON `cursor_value` into a typed PostgreSQL parameter
    /// matching the prepared statement's `$1` parameter `pg_type`.
    pub fn from_json(
        column: &str,
        value: &Value,
        pg_type: &Type,
    ) -> Result<Self, PostgresError> {
        let bind_err = |reason: String| PostgresError::CursorBinding {
            column: column.to_string(),
            reason,
        };

        match *pg_type {
            Type::INT2 => {
                let v = value
                    .as_i64()
                    .ok_or_else(|| bind_err(format!("expected integer for int2, got {value}")))?;
                let narrowed = i16::try_from(v)
                    .map_err(|_| bind_err(format!("value {v} out of range for int2")))?;
                Ok(Self::Int2(narrowed))
            }
            Type::INT4 => {
                let v = value
                    .as_i64()
                    .ok_or_else(|| bind_err(format!("expected integer for int4, got {value}")))?;
                let narrowed = i32::try_from(v)
                    .map_err(|_| bind_err(format!("value {v} out of range for int4")))?;
                Ok(Self::Int4(narrowed))
            }
            Type::INT8 => {
                let v = value
                    .as_i64()
                    .ok_or_else(|| bind_err(format!("expected integer for int8, got {value}")))?;
                Ok(Self::Int8(v))
            }
            Type::FLOAT4 => {
                let v = value
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .ok_or_else(|| bind_err(format!("expected finite float for float4, got {value}")))?;
                let narrowed = v as f32;
                if !narrowed.is_finite() {
                    return Err(bind_err(format!("value {v} out of range for float4")));
                }
                Ok(Self::Float4(narrowed))
            }
            Type::FLOAT8 => {
                let v = value
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .ok_or_else(|| bind_err(format!("expected finite float for float8, got {value}")))?;
                Ok(Self::Float8(v))
            }
            Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
                let s = value
                    .as_str()
                    .ok_or_else(|| bind_err(format!("expected string for {pg_type}, got {value}")))?;
                Ok(Self::Text(s.to_string()))
            }
            Type::DATE => {
                let s = value
                    .as_str()
                    .ok_or_else(|| bind_err(format!("expected date string for date, got {value}")))?;
                let d = NaiveDate::parse_from_str(s, DATE_FORMAT)
                    .map_err(|err| bind_err(format!("invalid date '{s}': {err}")))?;
                Ok(Self::Date(d))
            }
            Type::TIMESTAMP => {
                let s = value.as_str().ok_or_else(|| {
                    bind_err(format!("expected timestamp string for timestamp, got {value}"))
                })?;
                let dt = NaiveDateTime::parse_from_str(s, NAIVE_TIMESTAMP_FORMAT)
                    .map_err(|err| bind_err(format!("invalid timestamp '{s}': {err}")))?;
                Ok(Self::Timestamp(dt))
            }
            Type::TIMESTAMPTZ => {
                let s = value.as_str().ok_or_else(|| {
                    bind_err(format!(
                        "expected RFC 3339 string for timestamptz, got {value}"
                    ))
                })?;
                let dt = DateTime::parse_from_rfc3339(s)
                    .map_err(|err| bind_err(format!("invalid timestamptz '{s}': {err}")))?;
                Ok(Self::Timestamptz(dt.with_timezone(&Utc)))
            }
            Type::UUID => {
                let s = value
                    .as_str()
                    .ok_or_else(|| bind_err(format!("expected UUID string for uuid, got {value}")))?;
                let u = Uuid::parse_str(s)
                    .map_err(|err| bind_err(format!("invalid UUID '{s}': {err}")))?;
                Ok(Self::Uuid(u))
            }
            Type::NUMERIC => {
                let s = match value {
                    Value::String(s) => s.as_str(),
                    Value::Number(n) => {
                        let owned = n.to_string();
                        let num = PgNumeric::parse_str(&owned).map_err(bind_err)?;
                        return Ok(Self::Numeric(num));
                    }
                    _ => {
                        return Err(bind_err(format!(
                            "expected decimal string or number for numeric, got {value}"
                        )));
                    }
                };
                let num = PgNumeric::parse_str(s).map_err(bind_err)?;
                Ok(Self::Numeric(num))
            }
            _ => Err(bind_err(format!(
                "unsupported PostgreSQL cursor parameter type '{}' (OID {})",
                pg_type.name(),
                pg_type.oid()
            ))),
        }
    }
}

impl ToSql for PgCursorParam {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Int2(v) => v.to_sql(ty, out),
            Self::Int4(v) => v.to_sql(ty, out),
            Self::Int8(v) => v.to_sql(ty, out),
            Self::Float4(v) => v.to_sql(ty, out),
            Self::Float8(v) => v.to_sql(ty, out),
            Self::Text(v) => v.to_sql(ty, out),
            Self::Date(v) => v.to_sql(ty, out),
            Self::Timestamp(v) => v.to_sql(ty, out),
            Self::Timestamptz(v) => v.to_sql(ty, out),
            Self::Uuid(v) => v.to_sql(ty, out),
            Self::Numeric(v) => v.to_sql(ty, out),
        }
    }

    fn accepts(ty: &Type) -> bool {
        // Allow `PgCursorParam::Null` to bind SQL NULL for any parameter type;
        // non-null variants are already validated against `ty` in `from_json`.
        let _ = ty;
        true
    }

    tokio_postgres::types::to_sql_checked!();
}
