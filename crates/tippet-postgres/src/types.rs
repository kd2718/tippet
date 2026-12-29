use std::sync::Arc;

use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use tokio_postgres::types::Type;

use crate::config::UnknownTypePolicy;
use crate::error::PostgresError;

/// Default Arrow `Decimal128` precision used for PostgreSQL `numeric` columns.
pub const DEFAULT_NUMERIC_PRECISION: u8 = 38;

/// Default Arrow `Decimal128` scale used for PostgreSQL `numeric` columns.
pub const DEFAULT_NUMERIC_SCALE: i8 = 10;

/// Metadata for a single PostgreSQL result column discovered via `prepare`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnSpec {
    pub(crate) name: String,
    pub(crate) pg_type: Type,
}

impl ColumnSpec {
    pub(crate) fn new(name: impl Into<String>, pg_type: Type) -> Self {
        Self {
            name: name.into(),
            pg_type,
        }
    }
}

/// Supported scalar PostgreSQL types with native Arrow mappings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PgScalarKind {
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Bool,
    Text,
    Numeric,
    Date,
    Timestamp,
    Timestamptz,
    Uuid,
    Bytea,
    Json,
    Jsonb,
}

impl PgScalarKind {
    pub(crate) fn arrow_data_type(self) -> DataType {
        match self {
            Self::Int2 => DataType::Int16,
            Self::Int4 => DataType::Int32,
            Self::Int8 => DataType::Int64,
            Self::Float4 => DataType::Float32,
            Self::Float8 => DataType::Float64,
            Self::Bool => DataType::Boolean,
            Self::Text | Self::Uuid | Self::Json | Self::Jsonb => DataType::Utf8,
            Self::Numeric => {
                DataType::Decimal128(DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            }
            Self::Date => DataType::Date32,
            Self::Timestamp => DataType::Timestamp(TimeUnit::Microsecond, None),
            Self::Timestamptz => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            Self::Bytea => DataType::Binary,
        }
    }
}

/// Internal decoding plan for a single column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnKind {
    Scalar(PgScalarKind),
    Array(PgScalarKind),
    /// Unrecognized OID mapped via `UnknownTypePolicy::Text` (cast with `::text` in SQL).
    TextFallback,
}

/// Result of mapping a single PostgreSQL column to an Arrow field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MappedColumn {
    name: String,
    data_type: DataType,
    kind: ColumnKind,
}

impl MappedColumn {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[cfg(test)]
    pub(crate) fn data_type(&self) -> &DataType {
        &self.data_type
    }

    pub(crate) fn requires_text_cast(&self) -> bool {
        matches!(self.kind, ColumnKind::TextFallback)
    }

    pub(crate) fn kind(&self) -> ColumnKind {
        self.kind
    }

    pub(crate) fn to_field(&self) -> Field {
        Field::new(&self.name, self.data_type.clone(), true)
    }
}

/// Complete Arrow schema and column decoding plan for a PostgreSQL query.
#[derive(Debug, Clone)]
pub(crate) struct SchemaPlan {
    schema: SchemaRef,
    columns: Vec<MappedColumn>,
}

impl SchemaPlan {
    pub(crate) fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    pub(crate) fn columns(&self) -> &[MappedColumn] {
        &self.columns
    }

    pub(crate) fn has_text_cast_columns(&self) -> bool {
        self.columns.iter().any(MappedColumn::requires_text_cast)
    }
}

/// Map a single PostgreSQL column type to an Arrow `DataType` according to `policy`.
pub(crate) fn map_pg_type(
    column: &str,
    pg_type: &Type,
    policy: UnknownTypePolicy,
) -> Result<MappedColumn, PostgresError> {
    let kind = match *pg_type {
        Type::INT2 => Some(ColumnKind::Scalar(PgScalarKind::Int2)),
        Type::INT4 => Some(ColumnKind::Scalar(PgScalarKind::Int4)),
        Type::INT8 => Some(ColumnKind::Scalar(PgScalarKind::Int8)),
        Type::FLOAT4 => Some(ColumnKind::Scalar(PgScalarKind::Float4)),
        Type::FLOAT8 => Some(ColumnKind::Scalar(PgScalarKind::Float8)),
        Type::BOOL => Some(ColumnKind::Scalar(PgScalarKind::Bool)),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
            Some(ColumnKind::Scalar(PgScalarKind::Text))
        }
        Type::NUMERIC => Some(ColumnKind::Scalar(PgScalarKind::Numeric)),
        Type::DATE => Some(ColumnKind::Scalar(PgScalarKind::Date)),
        Type::TIMESTAMP => Some(ColumnKind::Scalar(PgScalarKind::Timestamp)),
        Type::TIMESTAMPTZ => Some(ColumnKind::Scalar(PgScalarKind::Timestamptz)),
        Type::UUID => Some(ColumnKind::Scalar(PgScalarKind::Uuid)),
        Type::BYTEA => Some(ColumnKind::Scalar(PgScalarKind::Bytea)),
        Type::JSON => Some(ColumnKind::Scalar(PgScalarKind::Json)),
        Type::JSONB => Some(ColumnKind::Scalar(PgScalarKind::Jsonb)),

        Type::INT2_ARRAY => Some(ColumnKind::Array(PgScalarKind::Int2)),
        Type::INT4_ARRAY => Some(ColumnKind::Array(PgScalarKind::Int4)),
        Type::INT8_ARRAY => Some(ColumnKind::Array(PgScalarKind::Int8)),
        Type::FLOAT4_ARRAY => Some(ColumnKind::Array(PgScalarKind::Float4)),
        Type::FLOAT8_ARRAY => Some(ColumnKind::Array(PgScalarKind::Float8)),
        Type::BOOL_ARRAY => Some(ColumnKind::Array(PgScalarKind::Bool)),
        Type::TEXT_ARRAY | Type::VARCHAR_ARRAY | Type::BPCHAR_ARRAY | Type::NAME_ARRAY => {
            Some(ColumnKind::Array(PgScalarKind::Text))
        }
        Type::NUMERIC_ARRAY => Some(ColumnKind::Array(PgScalarKind::Numeric)),
        Type::DATE_ARRAY => Some(ColumnKind::Array(PgScalarKind::Date)),
        Type::TIMESTAMP_ARRAY => Some(ColumnKind::Array(PgScalarKind::Timestamp)),
        Type::TIMESTAMPTZ_ARRAY => Some(ColumnKind::Array(PgScalarKind::Timestamptz)),
        Type::UUID_ARRAY => Some(ColumnKind::Array(PgScalarKind::Uuid)),
        Type::BYTEA_ARRAY => Some(ColumnKind::Array(PgScalarKind::Bytea)),
        Type::JSON_ARRAY => Some(ColumnKind::Array(PgScalarKind::Json)),
        Type::JSONB_ARRAY => Some(ColumnKind::Array(PgScalarKind::Jsonb)),

        _ => None,
    };

    let kind = match kind {
        Some(k) => k,
        None => match policy {
            UnknownTypePolicy::Fail => {
                return Err(PostgresError::UnsupportedType {
                    column: column.to_string(),
                    oid: pg_type.oid(),
                    type_name: pg_type.name().to_string(),
                });
            }
            UnknownTypePolicy::Text => ColumnKind::TextFallback,
        },
    };

    let data_type = match kind {
        ColumnKind::Scalar(scalar) => scalar.arrow_data_type(),
        ColumnKind::Array(elem) => {
            DataType::List(Arc::new(Field::new("item", elem.arrow_data_type(), true)))
        }
        ColumnKind::TextFallback => DataType::Utf8,
    };

    Ok(MappedColumn {
        name: column.to_string(),
        data_type,
        kind,
    })
}

/// Build an Arrow `SchemaPlan` from a list of discovered PostgreSQL columns.
pub(crate) fn build_arrow_schema(
    columns: &[ColumnSpec],
    policy: UnknownTypePolicy,
) -> Result<SchemaPlan, PostgresError> {
    let mut mapped = Vec::with_capacity(columns.len());
    let mut fields = Vec::with_capacity(columns.len());

    for col in columns {
        let m = map_pg_type(&col.name, &col.pg_type, policy)?;
        fields.push(Arc::new(m.to_field()));
        mapped.push(m);
    }

    Ok(SchemaPlan {
        schema: Arc::new(Schema::new(fields)),
        columns: mapped,
    })
}
