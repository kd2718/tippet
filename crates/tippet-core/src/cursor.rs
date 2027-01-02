use std::cmp::Ordering;
use std::sync::Arc;

use arrow_array::{
    Array, Date32Array, Date64Array, Decimal128Array, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, LargeStringArray, RecordBatch, StringArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Schema, SchemaRef, TimeUnit};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

const DATE_FORMAT: &str = "%Y-%m-%d";
const NAIVE_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.f";

/// Persisted high-water mark for an incremental `Pipeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub pipeline_id: String,
    pub last_extracted_at: DateTime<Utc>,
    pub cursor_value: Option<Value>,
}

/// Supported Arrow column types for `cursor_column` tracking, parsed once from
/// `DataType` so JSON decoding and array extraction share exhaustive handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorType {
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Float32,
    Float64,
    Utf8,
    LargeUtf8,
    Date32,
    Date64,
    TimestampUtc(TimeUnit),
    TimestampNaive(TimeUnit),
    Decimal128 { scale: i8 },
}

impl CursorType {
    fn from_data_type(data_type: &DataType) -> Option<Self> {
        match data_type {
            DataType::Int8 => Some(Self::Int8),
            DataType::Int16 => Some(Self::Int16),
            DataType::Int32 => Some(Self::Int32),
            DataType::Int64 => Some(Self::Int64),
            DataType::UInt8 => Some(Self::UInt8),
            DataType::UInt16 => Some(Self::UInt16),
            DataType::UInt32 => Some(Self::UInt32),
            DataType::UInt64 => Some(Self::UInt64),
            DataType::Float32 => Some(Self::Float32),
            DataType::Float64 => Some(Self::Float64),
            DataType::Utf8 => Some(Self::Utf8),
            DataType::LargeUtf8 => Some(Self::LargeUtf8),
            DataType::Date32 => Some(Self::Date32),
            DataType::Date64 => Some(Self::Date64),
            DataType::Timestamp(unit, Some(_)) => Some(Self::TimestampUtc(*unit)),
            DataType::Timestamp(unit, None) => Some(Self::TimestampNaive(*unit)),
            DataType::Decimal128(_, scale) => Some(Self::Decimal128 { scale: *scale }),
            _ => None,
        }
    }

    fn parse_json(self, value: &Value) -> Option<CursorScalar> {
        match self {
            Self::Int8 | Self::Int16 | Self::Int32 | Self::Int64 => {
                value.as_i64().map(CursorScalar::Int)
            }
            Self::UInt8 | Self::UInt16 | Self::UInt32 | Self::UInt64 => {
                value.as_u64().map(CursorScalar::UInt)
            }
            Self::Float32 | Self::Float64 => value
                .as_f64()
                .filter(|v| v.is_finite())
                .map(CursorScalar::Float),
            Self::Utf8 | Self::LargeUtf8 => {
                value.as_str().map(|s| CursorScalar::Utf8(s.to_string()))
            }
            Self::Date32 | Self::Date64 => value
                .as_str()
                .and_then(|s| NaiveDate::parse_from_str(s, DATE_FORMAT).ok())
                .map(CursorScalar::Date),
            Self::TimestampUtc(unit) => value
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| CursorScalar::TimestampUtc(dt.with_timezone(&Utc), unit)),
            Self::TimestampNaive(_) => value
                .as_str()
                .and_then(|s| NaiveDateTime::parse_from_str(s, NAIVE_TIMESTAMP_FORMAT).ok())
                .map(CursorScalar::TimestampNaive),
            Self::Decimal128 { scale } => value
                .as_str()
                .and_then(|s| parse_decimal(s, scale))
                .map(|v| CursorScalar::Decimal { value: v, scale }),
        }
    }

    fn max_in_array(self, array: &dyn Array) -> Result<Option<CursorScalar>> {
        if array.is_empty() || array.null_count() == array.len() {
            return Ok(None);
        }

        match self {
            Self::Int8 => Ok(downcast_max!(array, Int8Array).map(|v| CursorScalar::Int(v as i64))),
            Self::Int16 => {
                Ok(downcast_max!(array, Int16Array).map(|v| CursorScalar::Int(v as i64)))
            }
            Self::Int32 => {
                Ok(downcast_max!(array, Int32Array).map(|v| CursorScalar::Int(v as i64)))
            }
            Self::Int64 => Ok(downcast_max!(array, Int64Array).map(CursorScalar::Int)),
            Self::UInt8 => {
                Ok(downcast_max!(array, UInt8Array).map(|v| CursorScalar::UInt(v as u64)))
            }
            Self::UInt16 => {
                Ok(downcast_max!(array, UInt16Array).map(|v| CursorScalar::UInt(v as u64)))
            }
            Self::UInt32 => {
                Ok(downcast_max!(array, UInt32Array).map(|v| CursorScalar::UInt(v as u64)))
            }
            Self::UInt64 => Ok(downcast_max!(array, UInt64Array).map(CursorScalar::UInt)),
            Self::Float32 => {
                let arr = array.as_any().downcast_ref::<Float32Array>().unwrap();
                max_finite_float(arr.iter().flatten().map(f64::from))
            }
            Self::Float64 => {
                let arr = array.as_any().downcast_ref::<Float64Array>().unwrap();
                max_finite_float(arr.iter().flatten())
            }
            Self::Utf8 => {
                Ok(downcast_max!(array, StringArray).map(|s| CursorScalar::Utf8(s.to_string())))
            }
            Self::LargeUtf8 => {
                Ok(downcast_max!(array, LargeStringArray)
                    .map(|s| CursorScalar::Utf8(s.to_string())))
            }
            Self::Date32 => {
                let Some(days) = downcast_max!(array, Date32Array) else {
                    return Ok(None);
                };
                let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
                let date = epoch
                    .checked_add_signed(chrono::Duration::days(days as i64))
                    .ok_or_else(|| Error::config(format!("out-of-range Date32 value: {days}")))?;
                Ok(Some(CursorScalar::Date(date)))
            }
            Self::Date64 => {
                let Some(ms) = downcast_max!(array, Date64Array) else {
                    return Ok(None);
                };
                let dt = DateTime::from_timestamp_millis(ms)
                    .ok_or_else(|| Error::config(format!("out-of-range Date64 value: {ms}")))?;
                Ok(Some(CursorScalar::Date(dt.date_naive())))
            }
            Self::TimestampUtc(unit) => {
                let Some(raw) = max_timestamp_raw(array, unit) else {
                    return Ok(None);
                };
                Ok(Some(CursorScalar::TimestampUtc(
                    timestamp_to_utc(raw, unit)?,
                    unit,
                )))
            }
            Self::TimestampNaive(unit) => {
                let Some(raw) = max_timestamp_raw(array, unit) else {
                    return Ok(None);
                };
                Ok(Some(CursorScalar::TimestampNaive(
                    timestamp_to_utc(raw, unit)?.naive_utc(),
                )))
            }
            Self::Decimal128 { scale } => Ok(downcast_max!(array, Decimal128Array)
                .map(|v| CursorScalar::Decimal { value: v, scale })),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum CursorScalar {
    Int(i64),
    UInt(u64),
    Float(f64),
    Utf8(String),
    Date(NaiveDate),
    TimestampUtc(DateTime<Utc>, TimeUnit),
    TimestampNaive(NaiveDateTime),
    Decimal { value: i128, scale: i8 },
}

impl CursorScalar {
    fn cmp_same_kind(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(b)),
            (Self::UInt(a), Self::UInt(b)) => Some(a.cmp(b)),
            (Self::Float(a), Self::Float(b)) => Some(a.total_cmp(b)),
            (Self::Utf8(a), Self::Utf8(b)) => Some(a.cmp(b)),
            (Self::Date(a), Self::Date(b)) => Some(a.cmp(b)),
            (Self::TimestampUtc(a, _), Self::TimestampUtc(b, _)) => Some(a.cmp(b)),
            (Self::TimestampNaive(a), Self::TimestampNaive(b)) => Some(a.cmp(b)),
            (
                Self::Decimal {
                    value: a,
                    scale: sa,
                },
                Self::Decimal {
                    value: b,
                    scale: sb,
                },
            ) if sa == sb => Some(a.cmp(b)),
            _ => None,
        }
    }

    fn to_json(&self) -> Result<Value> {
        match self {
            Self::Int(v) => Ok(Value::Number((*v).into())),
            Self::UInt(v) => Ok(Value::Number((*v).into())),
            Self::Float(v) => serde_json::Number::from_f64(*v)
                .map(Value::Number)
                .ok_or_else(|| Error::config(format!("non-finite float cursor value: {v}"))),
            Self::Utf8(s) => Ok(Value::String(s.clone())),
            Self::Date(d) => Ok(Value::String(d.format(DATE_FORMAT).to_string())),
            Self::TimestampUtc(dt, unit) => {
                let fmt = match unit {
                    TimeUnit::Second => SecondsFormat::Secs,
                    TimeUnit::Millisecond => SecondsFormat::Millis,
                    TimeUnit::Microsecond => SecondsFormat::Micros,
                    TimeUnit::Nanosecond => SecondsFormat::Nanos,
                };
                Ok(Value::String(dt.to_rfc3339_opts(fmt, true)))
            }
            Self::TimestampNaive(dt) => {
                Ok(Value::String(dt.format(NAIVE_TIMESTAMP_FORMAT).to_string()))
            }
            Self::Decimal { value, scale } => Ok(Value::String(format_decimal(*value, *scale))),
        }
    }
}

fn format_decimal(value: i128, scale: i8) -> String {
    let negative = value < 0;
    let abs = value.unsigned_abs();
    let sign = if negative { "-" } else { "" };

    if scale <= 0 {
        if abs == 0 {
            return "0".to_string();
        }
        let zeros = "0".repeat(i16::from(scale).unsigned_abs() as usize);
        return format!("{sign}{abs}{zeros}");
    }

    let scale_usize = scale as usize;
    let digits = abs.to_string();
    if digits.len() <= scale_usize {
        let leading_zeros = "0".repeat(scale_usize - digits.len());
        format!("{sign}0.{leading_zeros}{digits}")
    } else {
        let split = digits.len() - scale_usize;
        format!("{sign}{}.{}", &digits[..split], &digits[split..])
    }
}

fn parse_decimal(s: &str, scale: i8) -> Option<i128> {
    let s = s.trim();
    let (negative, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };

    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, f),
        None => (rest, ""),
    };

    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.chars().all(|c| c.is_ascii_digit())
        || !frac_part.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }

    let combined = if scale >= 0 {
        let target_frac = scale as usize;
        if frac_part.len() > target_frac {
            return None;
        }
        let pad = "0".repeat(target_frac - frac_part.len());
        format!("{int_part}{frac_part}{pad}")
    } else {
        if !frac_part.is_empty() {
            return None;
        }
        if int_part.chars().all(|c| c == '0') {
            return Some(0);
        }
        let trim = i16::from(scale).unsigned_abs() as usize;
        if int_part.len() <= trim || !int_part[int_part.len() - trim..].chars().all(|c| c == '0') {
            return None;
        }
        int_part[..int_part.len() - trim].to_string()
    };

    let mag: i128 = combined.parse().ok()?;
    Some(if negative { -mag } else { mag })
}

fn timestamp_to_utc(value: i64, unit: TimeUnit) -> Result<DateTime<Utc>> {
    let dt = match unit {
        TimeUnit::Second => DateTime::from_timestamp(value, 0),
        TimeUnit::Millisecond => DateTime::from_timestamp_millis(value),
        TimeUnit::Microsecond => DateTime::from_timestamp_micros(value),
        TimeUnit::Nanosecond => Some(DateTime::from_timestamp_nanos(value)),
    };
    dt.ok_or_else(|| Error::config(format!("out-of-range timestamp value: {value}")))
}

fn max_finite_float(iter: impl Iterator<Item = f64>) -> Result<Option<CursorScalar>> {
    let mut best: Option<f64> = None;
    for v in iter {
        if !v.is_finite() {
            return Err(Error::config(format!(
                "non-finite float value in cursor column: {v}"
            )));
        }
        best = Some(match best {
            Some(cur) if cur.total_cmp(&v) != Ordering::Less => cur,
            _ => v,
        });
    }
    Ok(best.map(CursorScalar::Float))
}

macro_rules! downcast_max {
    ($array:expr, $arr_ty:ty) => {
        $array
            .as_any()
            .downcast_ref::<$arr_ty>()
            .expect("Arrow array data_type must match concrete type")
            .iter()
            .flatten()
            .max()
    };
}

use downcast_max;

fn max_timestamp_raw(array: &dyn Array, unit: TimeUnit) -> Option<i64> {
    match unit {
        TimeUnit::Second => downcast_max!(array, TimestampSecondArray),
        TimeUnit::Millisecond => downcast_max!(array, TimestampMillisecondArray),
        TimeUnit::Microsecond => downcast_max!(array, TimestampMicrosecondArray),
        TimeUnit::Nanosecond => downcast_max!(array, TimestampNanosecondArray),
    }
}

/// Validate that `column` exists in `schema` and has an Arrow `DataType` supported
/// for incremental **Cursor** tracking.
pub fn validate_cursor_column(column: &str, schema: &Schema) -> Result<()> {
    let _ = ResolvedCursor::from_schema(column, schema)?;
    Ok(())
}

struct ResolvedCursor {
    column_index: usize,
    data_type: DataType,
    cursor_type: CursorType,
}

impl ResolvedCursor {
    fn from_schema(column: &str, schema: &Schema) -> Result<Self> {
        let idx = schema.index_of(column).map_err(|_| {
            Error::config(format!(
                "cursor_column '{column}' not found in source schema"
            ))
        })?;
        let data_type = schema.field(idx).data_type().clone();
        let cursor_type = CursorType::from_data_type(&data_type).ok_or_else(|| {
            Error::config(format!(
                "cursor_column '{column}' has unsupported data type {data_type}"
            ))
        })?;
        Ok(Self {
            column_index: idx,
            data_type,
            cursor_type,
        })
    }

    fn parse_prior(
        &self,
        column: &str,
        prior_value: Option<&Value>,
    ) -> Result<Option<(Value, CursorScalar)>> {
        let Some(v) = prior_value else {
            return Ok(None);
        };
        let parsed = self.cursor_type.parse_json(v).ok_or_else(|| {
            Error::config(format!(
                "persisted cursor_value {v} is incompatible with cursor_column '{column}' of type {}",
                self.data_type
            ))
        })?;
        Ok(Some((v.clone(), parsed)))
    }
}

enum TrackerState {
    Pending {
        prior: Option<Value>,
    },
    Initialized {
        resolved: ResolvedCursor,
        cached_schema: SchemaRef,
        prior: Option<(Value, CursorScalar)>,
        observed_max: Option<CursorScalar>,
    },
}

/// Tracks the maximum value observed for a configured `cursor_column` across
/// batches in a single `Pipeline` run, without regressing any prior `Cursor`.
pub(crate) struct CursorTracker {
    column: String,
    state: TrackerState,
}

impl CursorTracker {
    pub(crate) fn new(column: String, schema: &SchemaRef) -> Result<Self> {
        let resolved = ResolvedCursor::from_schema(&column, schema.as_ref())?;

        Ok(Self {
            column,
            state: TrackerState::Initialized {
                resolved,
                cached_schema: Arc::clone(schema),
                prior: None,
                observed_max: None,
            },
        })
    }

    pub(crate) fn deferred(column: String) -> Self {
        Self {
            column,
            state: TrackerState::Pending { prior: None },
        }
    }

    pub(crate) fn seed_prior(&mut self, prior_value: Option<Value>) -> Result<()> {
        match &mut self.state {
            TrackerState::Pending { prior } => {
                *prior = prior_value;
                Ok(())
            }
            TrackerState::Initialized {
                resolved, prior, ..
            } => {
                *prior = resolved.parse_prior(&self.column, prior_value.as_ref())?;
                Ok(())
            }
        }
    }

    pub(crate) fn observe_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        let schema = batch.schema_ref();
        if let TrackerState::Pending { prior } = &self.state {
            let resolved = ResolvedCursor::from_schema(&self.column, schema.as_ref())?;
            let parsed_prior = resolved.parse_prior(&self.column, prior.as_ref())?;
            self.state = TrackerState::Initialized {
                resolved,
                cached_schema: Arc::clone(schema),
                prior: parsed_prior,
                observed_max: None,
            };
        }

        let TrackerState::Initialized {
            resolved,
            cached_schema,
            observed_max,
            ..
        } = &mut self.state
        else {
            unreachable!("CursorTracker must be initialized before observing a batch");
        };

        let idx = if Arc::ptr_eq(cached_schema, schema) {
            resolved.column_index
        } else {
            let idx = schema.index_of(&self.column).map_err(|_| {
                Error::config(format!(
                    "cursor_column '{}' not found in batch schema",
                    self.column
                ))
            })?;
            let col_type = schema.field(idx).data_type();
            if col_type != &resolved.data_type {
                return Err(Error::config(format!(
                    "cursor_column '{}' data type changed from {} to {}",
                    self.column, resolved.data_type, col_type
                )));
            }
            resolved.column_index = idx;
            *cached_schema = Arc::clone(schema);
            idx
        };

        let col = batch.column(idx);
        if let Some(batch_max) = resolved.cursor_type.max_in_array(col.as_ref())? {
            let should_replace = match observed_max {
                Some(current) => {
                    matches!(batch_max.cmp_same_kind(current), Some(Ordering::Greater))
                }
                None => true,
            };
            if should_replace {
                *observed_max = Some(batch_max);
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Option<Value>> {
        let (prior, observed_max) = match self.state {
            TrackerState::Pending { prior } => return Ok(prior),
            TrackerState::Initialized {
                prior,
                observed_max,
                ..
            } => (prior, observed_max),
        };

        let Some(observed) = observed_max else {
            return Ok(prior.map(|(v, _)| v));
        };

        if let Some((prior_val, prior_scalar)) = prior
            && !matches!(
                observed.cmp_same_kind(&prior_scalar),
                Some(Ordering::Greater)
            )
        {
            return Ok(Some(prior_val));
        }

        Ok(Some(observed.to_json()?))
    }
}
