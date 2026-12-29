use std::error::Error as StdError;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Decimal128Builder, Float32Builder,
    Float64Builder, Int16Builder, Int32Builder, Int64Builder, ListBuilder, StringBuilder,
    TimestampMicrosecondBuilder,
};
use arrow_schema::DataType;
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, Type};
use uuid::Uuid;

use crate::error::PostgresError;
use crate::numeric::PgNumeric;
use crate::types::{
    ColumnKind, DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE, PgScalarKind, SchemaPlan,
};

const UNIX_EPOCH_DATE: NaiveDate = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();

/// Raw UTF-8 JSON text decoded directly from PostgreSQL `JSON` or `JSONB` wire payloads
/// without parsing and re-serializing through `serde_json::Value`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgJsonText(String);

impl PgJsonText {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl<'a> FromSql<'a> for PgJsonText {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        let json_bytes = if *ty == Type::JSONB {
            let (&version, rest) = raw
                .split_first()
                .ok_or("empty PostgreSQL jsonb binary payload")?;
            if version != 1 {
                return Err(format!("unsupported PostgreSQL jsonb version: {version}").into());
            }
            rest
        } else {
            raw
        };

        let text = std::str::from_utf8(json_bytes)?.to_string();
        Ok(Self(text))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::JSON || *ty == Type::JSONB
    }
}

/// Convert a `NaiveDate` to Arrow `Date32` days since 1970-01-01.
pub fn date_to_arrow_days(date: NaiveDate) -> Result<i32, PostgresError> {
    let days = date.signed_duration_since(UNIX_EPOCH_DATE).num_days();
    i32::try_from(days).map_err(|_| {
        PostgresError::Config(format!("date {date} is out of Arrow Date32 range"))
    })
}

/// Convert a timezone-naive PostgreSQL `TIMESTAMP` to Arrow microseconds since 1970-01-01T00:00:00.
pub fn naive_timestamp_to_micros(dt: NaiveDateTime) -> i64 {
    dt.and_utc().timestamp_micros()
}

/// Convert a timezone-aware PostgreSQL `TIMESTAMPTZ` to Arrow UTC microseconds since epoch.
pub fn utc_timestamp_to_micros(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_micros()
}

enum ColumnBuilder {
    Int16(Int16Builder),
    Int32(Int32Builder),
    Int64(Int64Builder),
    Float32(Float32Builder),
    Float64(Float64Builder),
    Bool(BooleanBuilder),
    Utf8(StringBuilder),
    Decimal128(Decimal128Builder),
    Date32(Date32Builder),
    TimestampNaive(TimestampMicrosecondBuilder),
    TimestampUtc(TimestampMicrosecondBuilder),
    Binary(BinaryBuilder),

    Int16List(ListBuilder<Int16Builder>),
    Int32List(ListBuilder<Int32Builder>),
    Int64List(ListBuilder<Int64Builder>),
    Float32List(ListBuilder<Float32Builder>),
    Float64List(ListBuilder<Float64Builder>),
    BoolList(ListBuilder<BooleanBuilder>),
    Utf8List(ListBuilder<StringBuilder>),
    Decimal128List(ListBuilder<Decimal128Builder>),
    Date32List(ListBuilder<Date32Builder>),
    TimestampNaiveList(ListBuilder<TimestampMicrosecondBuilder>),
    TimestampUtcList(ListBuilder<TimestampMicrosecondBuilder>),
    BinaryList(ListBuilder<BinaryBuilder>),
}

impl ColumnBuilder {
    fn new(kind: ColumnKind, capacity: usize) -> Result<Self, PostgresError> {
        let dec_builder = || {
            Decimal128Builder::with_capacity(capacity).with_data_type(DataType::Decimal128(
                DEFAULT_NUMERIC_PRECISION,
                DEFAULT_NUMERIC_SCALE,
            ))
        };

        Ok(match kind {
            ColumnKind::TextFallback => Self::Utf8(StringBuilder::with_capacity(capacity, capacity * 16)),
            ColumnKind::Scalar(scalar) => match scalar {
                PgScalarKind::Int2 => Self::Int16(Int16Builder::with_capacity(capacity)),
                PgScalarKind::Int4 => Self::Int32(Int32Builder::with_capacity(capacity)),
                PgScalarKind::Int8 => Self::Int64(Int64Builder::with_capacity(capacity)),
                PgScalarKind::Float4 => Self::Float32(Float32Builder::with_capacity(capacity)),
                PgScalarKind::Float8 => Self::Float64(Float64Builder::with_capacity(capacity)),
                PgScalarKind::Bool => Self::Bool(BooleanBuilder::with_capacity(capacity)),
                PgScalarKind::Text | PgScalarKind::Uuid | PgScalarKind::Json | PgScalarKind::Jsonb => {
                    Self::Utf8(StringBuilder::with_capacity(capacity, capacity * 16))
                }
                PgScalarKind::Numeric => Self::Decimal128(dec_builder()),
                PgScalarKind::Date => Self::Date32(Date32Builder::with_capacity(capacity)),
                PgScalarKind::Timestamp => {
                    Self::TimestampNaive(TimestampMicrosecondBuilder::with_capacity(capacity))
                }
                PgScalarKind::Timestamptz => Self::TimestampUtc(
                    TimestampMicrosecondBuilder::with_capacity(capacity).with_timezone("UTC"),
                ),
                PgScalarKind::Bytea => {
                    Self::Binary(BinaryBuilder::with_capacity(capacity, capacity * 16))
                }
            },
            ColumnKind::Array(elem) => match elem {
                PgScalarKind::Int2 => Self::Int16List(ListBuilder::new(Int16Builder::new())),
                PgScalarKind::Int4 => Self::Int32List(ListBuilder::new(Int32Builder::new())),
                PgScalarKind::Int8 => Self::Int64List(ListBuilder::new(Int64Builder::new())),
                PgScalarKind::Float4 => Self::Float32List(ListBuilder::new(Float32Builder::new())),
                PgScalarKind::Float8 => Self::Float64List(ListBuilder::new(Float64Builder::new())),
                PgScalarKind::Bool => Self::BoolList(ListBuilder::new(BooleanBuilder::new())),
                PgScalarKind::Text | PgScalarKind::Uuid | PgScalarKind::Json | PgScalarKind::Jsonb => {
                    Self::Utf8List(ListBuilder::new(StringBuilder::new()))
                }
                PgScalarKind::Numeric => {
                    let inner = Decimal128Builder::new().with_data_type(DataType::Decimal128(
                        DEFAULT_NUMERIC_PRECISION,
                        DEFAULT_NUMERIC_SCALE,
                    ));
                    Self::Decimal128List(ListBuilder::new(inner))
                }
                PgScalarKind::Date => Self::Date32List(ListBuilder::new(Date32Builder::new())),
                PgScalarKind::Timestamp => {
                    Self::TimestampNaiveList(ListBuilder::new(TimestampMicrosecondBuilder::new()))
                }
                PgScalarKind::Timestamptz => Self::TimestampUtcList(ListBuilder::new(
                    TimestampMicrosecondBuilder::new().with_timezone("UTC"),
                )),
                PgScalarKind::Bytea => Self::BinaryList(ListBuilder::new(BinaryBuilder::new())),
            },
        })
    }

    fn finish(&mut self) -> arrow_array::ArrayRef {
        match self {
            Self::Int16(b) => Arc::new(b.finish()),
            Self::Int32(b) => Arc::new(b.finish()),
            Self::Int64(b) => Arc::new(b.finish()),
            Self::Float32(b) => Arc::new(b.finish()),
            Self::Float64(b) => Arc::new(b.finish()),
            Self::Bool(b) => Arc::new(b.finish()),
            Self::Utf8(b) => Arc::new(b.finish()),
            Self::Decimal128(b) => Arc::new(b.finish()),
            Self::Date32(b) => Arc::new(b.finish()),
            Self::TimestampNaive(b) => Arc::new(b.finish()),
            Self::TimestampUtc(b) => Arc::new(b.finish()),
            Self::Binary(b) => Arc::new(b.finish()),

            Self::Int16List(b) => Arc::new(b.finish()),
            Self::Int32List(b) => Arc::new(b.finish()),
            Self::Int64List(b) => Arc::new(b.finish()),
            Self::Float32List(b) => Arc::new(b.finish()),
            Self::Float64List(b) => Arc::new(b.finish()),
            Self::BoolList(b) => Arc::new(b.finish()),
            Self::Utf8List(b) => Arc::new(b.finish()),
            Self::Decimal128List(b) => Arc::new(b.finish()),
            Self::Date32List(b) => Arc::new(b.finish()),
            Self::TimestampNaiveList(b) => Arc::new(b.finish()),
            Self::TimestampUtcList(b) => Arc::new(b.finish()),
            Self::BinaryList(b) => Arc::new(b.finish()),
        }
    }
}

fn decode_cell<'a, T: FromSql<'a>>(
    row: &'a Row,
    index: usize,
    column: &str,
) -> Result<Option<T>, PostgresError> {
    row.try_get::<_, Option<T>>(index)
        .map_err(|err| PostgresError::RowDecode {
            column: column.to_string(),
            index,
            source: Box::new(err),
        })
}

/// Converts a slice of `tokio_postgres::Row`s into an Arrow `RecordBatch` according to `plan`.
pub(crate) fn rows_to_record_batch(
    plan: &SchemaPlan,
    rows: &[Row],
) -> Result<RecordBatch, PostgresError> {
    let num_rows = rows.len();
    let columns = plan.columns();
    let mut builders = Vec::with_capacity(columns.len());
    for col in columns {
        builders.push(ColumnBuilder::new(col.kind(), num_rows)?);
    }

    for row in rows {
        for (idx, (col, builder)) in columns.iter().zip(builders.iter_mut()).enumerate() {
            let name = col.name();
            match (col.kind(), builder) {
                (ColumnKind::TextFallback, ColumnBuilder::Utf8(b))
                | (ColumnKind::Scalar(PgScalarKind::Text), ColumnBuilder::Utf8(b)) => {
                    let v: Option<&str> = decode_cell(row, idx, name)?;
                    b.append_option(v);
                }
                (ColumnKind::Scalar(PgScalarKind::Int2), ColumnBuilder::Int16(b)) => {
                    b.append_option(decode_cell::<i16>(row, idx, name)?);
                }
                (ColumnKind::Scalar(PgScalarKind::Int4), ColumnBuilder::Int32(b)) => {
                    b.append_option(decode_cell::<i32>(row, idx, name)?);
                }
                (ColumnKind::Scalar(PgScalarKind::Int8), ColumnBuilder::Int64(b)) => {
                    b.append_option(decode_cell::<i64>(row, idx, name)?);
                }
                (ColumnKind::Scalar(PgScalarKind::Float4), ColumnBuilder::Float32(b)) => {
                    b.append_option(decode_cell::<f32>(row, idx, name)?);
                }
                (ColumnKind::Scalar(PgScalarKind::Float8), ColumnBuilder::Float64(b)) => {
                    b.append_option(decode_cell::<f64>(row, idx, name)?);
                }
                (ColumnKind::Scalar(PgScalarKind::Bool), ColumnBuilder::Bool(b)) => {
                    b.append_option(decode_cell::<bool>(row, idx, name)?);
                }
                (ColumnKind::Scalar(PgScalarKind::Numeric), ColumnBuilder::Decimal128(b)) => {
                    match decode_cell::<PgNumeric>(row, idx, name)? {
                        Some(num) => {
                            let v = num.to_decimal128(
                                name,
                                DEFAULT_NUMERIC_PRECISION,
                                DEFAULT_NUMERIC_SCALE,
                            )?;
                            b.append_value(v);
                        }
                        None => b.append_null(),
                    }
                }
                (ColumnKind::Scalar(PgScalarKind::Date), ColumnBuilder::Date32(b)) => {
                    match decode_cell::<NaiveDate>(row, idx, name)? {
                        Some(d) => b.append_value(date_to_arrow_days(d)?),
                        None => b.append_null(),
                    }
                }
                (ColumnKind::Scalar(PgScalarKind::Timestamp), ColumnBuilder::TimestampNaive(b)) => {
                    match decode_cell::<NaiveDateTime>(row, idx, name)? {
                        Some(dt) => b.append_value(naive_timestamp_to_micros(dt)),
                        None => b.append_null(),
                    }
                }
                (ColumnKind::Scalar(PgScalarKind::Timestamptz), ColumnBuilder::TimestampUtc(b)) => {
                    match decode_cell::<DateTime<Utc>>(row, idx, name)? {
                        Some(dt) => b.append_value(utc_timestamp_to_micros(dt)),
                        None => b.append_null(),
                    }
                }
                (ColumnKind::Scalar(PgScalarKind::Uuid), ColumnBuilder::Utf8(b)) => {
                    match decode_cell::<Uuid>(row, idx, name)? {
                        Some(u) => b.append_value(u.to_string()),
                        None => b.append_null(),
                    }
                }
                (ColumnKind::Scalar(PgScalarKind::Bytea), ColumnBuilder::Binary(b)) => {
                    let v: Option<&[u8]> = decode_cell(row, idx, name)?;
                    b.append_option(v);
                }
                (
                    ColumnKind::Scalar(PgScalarKind::Json | PgScalarKind::Jsonb),
                    ColumnBuilder::Utf8(b),
                ) => match decode_cell::<PgJsonText>(row, idx, name)? {
                    Some(j) => b.append_value(j.as_str()),
                    None => b.append_null(),
                },

                // Arrays
                (ColumnKind::Array(PgScalarKind::Int2), ColumnBuilder::Int16List(b)) => {
                    match decode_cell::<Vec<Option<i16>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Int4), ColumnBuilder::Int32List(b)) => {
                    match decode_cell::<Vec<Option<i32>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Int8), ColumnBuilder::Int64List(b)) => {
                    match decode_cell::<Vec<Option<i64>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Float4), ColumnBuilder::Float32List(b)) => {
                    match decode_cell::<Vec<Option<f32>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Float8), ColumnBuilder::Float64List(b)) => {
                    match decode_cell::<Vec<Option<f64>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Bool), ColumnBuilder::BoolList(b)) => {
                    match decode_cell::<Vec<Option<bool>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Text), ColumnBuilder::Utf8List(b)) => {
                    match decode_cell::<Vec<Option<String>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Numeric), ColumnBuilder::Decimal128List(b)) => {
                    match decode_cell::<Vec<Option<PgNumeric>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                match item {
                                    Some(num) => {
                                        let v = num.to_decimal128(
                                            name,
                                            DEFAULT_NUMERIC_PRECISION,
                                            DEFAULT_NUMERIC_SCALE,
                                        )?;
                                        b.values().append_value(v);
                                    }
                                    None => b.values().append_null(),
                                }
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Date), ColumnBuilder::Date32List(b)) => {
                    match decode_cell::<Vec<Option<NaiveDate>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                match item {
                                    Some(d) => b.values().append_value(date_to_arrow_days(d)?),
                                    None => b.values().append_null(),
                                }
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (
                    ColumnKind::Array(PgScalarKind::Timestamp),
                    ColumnBuilder::TimestampNaiveList(b),
                ) => match decode_cell::<Vec<Option<NaiveDateTime>>>(row, idx, name)? {
                    Some(items) => {
                        for item in items {
                            match item {
                                Some(dt) => {
                                    b.values().append_value(naive_timestamp_to_micros(dt))
                                }
                                None => b.values().append_null(),
                            }
                        }
                        b.append(true);
                    }
                    None => b.append(false),
                },
                (
                    ColumnKind::Array(PgScalarKind::Timestamptz),
                    ColumnBuilder::TimestampUtcList(b),
                ) => match decode_cell::<Vec<Option<DateTime<Utc>>>>(row, idx, name)? {
                    Some(items) => {
                        for item in items {
                            match item {
                                Some(dt) => b.values().append_value(utc_timestamp_to_micros(dt)),
                                None => b.values().append_null(),
                            }
                        }
                        b.append(true);
                    }
                    None => b.append(false),
                },
                (ColumnKind::Array(PgScalarKind::Uuid), ColumnBuilder::Utf8List(b)) => {
                    match decode_cell::<Vec<Option<Uuid>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                match item {
                                    Some(u) => b.values().append_value(u.to_string()),
                                    None => b.values().append_null(),
                                }
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (ColumnKind::Array(PgScalarKind::Bytea), ColumnBuilder::BinaryList(b)) => {
                    match decode_cell::<Vec<Option<Vec<u8>>>>(row, idx, name)? {
                        Some(items) => {
                            for item in items {
                                b.values().append_option(item);
                            }
                            b.append(true);
                        }
                        None => b.append(false),
                    }
                }
                (
                    ColumnKind::Array(PgScalarKind::Json | PgScalarKind::Jsonb),
                    ColumnBuilder::Utf8List(b),
                ) => match decode_cell::<Vec<Option<PgJsonText>>>(row, idx, name)? {
                    Some(items) => {
                        for item in items {
                            match item {
                                Some(j) => b.values().append_value(j.as_str()),
                                None => b.values().append_null(),
                            }
                        }
                        b.append(true);
                    }
                    None => b.append(false),
                },

                _ => unreachable!("ColumnBuilder variant always matches ColumnKind"),
            }
        }
    }

    let arrays = builders.iter_mut().map(ColumnBuilder::finish).collect();
    let batch = RecordBatch::try_new(plan.schema(), arrays)?;
    Ok(batch)
}
