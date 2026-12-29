use std::cmp::Ordering;

use arrow_array::{
    Array, Date32Array, Date64Array, Decimal128Array, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, LargeStringArray, RecordBatch, StringArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Schema, TimeUnit};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// Persisted high-water mark for an incremental `Pipeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub pipeline_id: String,
    pub last_extracted_at: DateTime<Utc>,
    pub cursor_value: Option<Value>,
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
            Self::Date(d) => Ok(Value::String(d.format("%Y-%m-%d").to_string())),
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
                Ok(Value::String(dt.format("%Y-%m-%dT%H:%M:%S%.f").to_string()))
            }
            Self::Decimal { value, scale } => Ok(Value::String(format_decimal(*value, *scale))),
        }
    }

    fn from_json(value: &Value, data_type: &DataType) -> Option<Self> {
        match data_type {
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
                value.as_i64().map(Self::Int)
            }
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                value.as_u64().map(Self::UInt)
            }
            DataType::Float32 | DataType::Float64 => {
                value.as_f64().filter(|v| v.is_finite()).map(Self::Float)
            }
            DataType::Utf8 | DataType::LargeUtf8 => {
                value.as_str().map(|s| Self::Utf8(s.to_string()))
            }
            DataType::Date32 | DataType::Date64 => value
                .as_str()
                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                .map(Self::Date),
            DataType::Timestamp(unit, Some(_)) => value
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| Self::TimestampUtc(dt.with_timezone(&Utc), *unit)),
            DataType::Timestamp(_, None) => value
                .as_str()
                .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok())
                .map(Self::TimestampNaive),
            DataType::Decimal128(_, scale) => value
                .as_str()
                .and_then(|s| parse_decimal(s, *scale))
                .map(|v| Self::Decimal {
                    value: v,
                    scale: *scale,
                }),
            _ => None,
        }
    }
}

fn format_decimal(value: i128, scale: i8) -> String {
    let negative = value < 0;
    let abs = value.unsigned_abs();
    let sign = if negative { "-" } else { "" };

    if scale <= 0 {
        let zeros = "0".repeat((-scale) as usize);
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
        let trim = (-scale) as usize;
        if int_part.len() <= trim || !int_part[int_part.len() - trim..].chars().all(|c| c == '0') {
            return None;
        }
        int_part[..int_part.len() - trim].to_string()
    };

    let mag: i128 = combined.parse().ok()?;
    Some(if negative { -mag } else { mag })
}

fn is_supported_cursor_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Decimal128(_, _)
    )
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

fn max_in_array(array: &dyn Array) -> Result<Option<CursorScalar>> {
    if array.is_empty() || array.null_count() == array.len() {
        return Ok(None);
    }

    match array.data_type() {
        DataType::Int8 => Ok(downcast_max!(array, Int8Array).map(|v| CursorScalar::Int(v as i64))),
        DataType::Int16 => {
            Ok(downcast_max!(array, Int16Array).map(|v| CursorScalar::Int(v as i64)))
        }
        DataType::Int32 => {
            Ok(downcast_max!(array, Int32Array).map(|v| CursorScalar::Int(v as i64)))
        }
        DataType::Int64 => Ok(downcast_max!(array, Int64Array).map(CursorScalar::Int)),
        DataType::UInt8 => {
            Ok(downcast_max!(array, UInt8Array).map(|v| CursorScalar::UInt(v as u64)))
        }
        DataType::UInt16 => {
            Ok(downcast_max!(array, UInt16Array).map(|v| CursorScalar::UInt(v as u64)))
        }
        DataType::UInt32 => {
            Ok(downcast_max!(array, UInt32Array).map(|v| CursorScalar::UInt(v as u64)))
        }
        DataType::UInt64 => Ok(downcast_max!(array, UInt64Array).map(CursorScalar::UInt)),
        DataType::Float32 => {
            let arr = array.as_any().downcast_ref::<Float32Array>().unwrap();
            max_finite_float(arr.iter().flatten().map(f64::from))
        }
        DataType::Float64 => {
            let arr = array.as_any().downcast_ref::<Float64Array>().unwrap();
            max_finite_float(arr.iter().flatten())
        }
        DataType::Utf8 => {
            Ok(downcast_max!(array, StringArray).map(|s| CursorScalar::Utf8(s.to_string())))
        }
        DataType::LargeUtf8 => {
            Ok(downcast_max!(array, LargeStringArray).map(|s| CursorScalar::Utf8(s.to_string())))
        }
        DataType::Date32 => {
            let Some(days) = downcast_max!(array, Date32Array) else {
                return Ok(None);
            };
            let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
            let date = epoch
                .checked_add_signed(chrono::Duration::days(days as i64))
                .ok_or_else(|| Error::config(format!("out-of-range Date32 value: {days}")))?;
            Ok(Some(CursorScalar::Date(date)))
        }
        DataType::Date64 => {
            let Some(ms) = downcast_max!(array, Date64Array) else {
                return Ok(None);
            };
            let dt = DateTime::from_timestamp_millis(ms)
                .ok_or_else(|| Error::config(format!("out-of-range Date64 value: {ms}")))?;
            Ok(Some(CursorScalar::Date(dt.date_naive())))
        }
        DataType::Timestamp(unit, tz) => {
            let raw_max = match unit {
                TimeUnit::Second => downcast_max!(array, TimestampSecondArray),
                TimeUnit::Millisecond => downcast_max!(array, TimestampMillisecondArray),
                TimeUnit::Microsecond => downcast_max!(array, TimestampMicrosecondArray),
                TimeUnit::Nanosecond => downcast_max!(array, TimestampNanosecondArray),
            };
            let Some(raw) = raw_max else {
                return Ok(None);
            };
            let utc = timestamp_to_utc(raw, *unit)?;
            if tz.is_some() {
                Ok(Some(CursorScalar::TimestampUtc(utc, *unit)))
            } else {
                Ok(Some(CursorScalar::TimestampNaive(utc.naive_utc())))
            }
        }
        DataType::Decimal128(_, scale) => {
            Ok(
                downcast_max!(array, Decimal128Array).map(|v| CursorScalar::Decimal {
                    value: v,
                    scale: *scale,
                }),
            )
        }
        other => Err(Error::config(format!(
            "unsupported cursor_column data type: {other}"
        ))),
    }
}

/// Tracks the maximum value observed for a configured `cursor_column` across
/// batches in a single `Pipeline` run, without regressing any prior `Cursor`.
pub(crate) struct CursorTracker {
    column: String,
    data_type: DataType,
    prior_value: Option<Value>,
    prior_scalar: Option<CursorScalar>,
    observed_max: Option<CursorScalar>,
}

impl CursorTracker {
    pub(crate) fn new(column: String, schema: &Schema) -> Result<Self> {
        let idx = schema.index_of(&column).map_err(|_| {
            Error::config(format!(
                "cursor_column '{column}' not found in source schema"
            ))
        })?;
        let data_type = schema.field(idx).data_type().clone();
        if !is_supported_cursor_type(&data_type) {
            return Err(Error::config(format!(
                "cursor_column '{column}' has unsupported data type {data_type}"
            )));
        }

        Ok(Self {
            column,
            data_type,
            prior_value: None,
            prior_scalar: None,
            observed_max: None,
        })
    }

    pub(crate) fn seed_prior(&mut self, prior_value: Option<Value>) -> Result<()> {
        match prior_value {
            Some(v) => {
                let parsed = CursorScalar::from_json(&v, &self.data_type).ok_or_else(|| {
                    Error::config(format!(
                        "persisted cursor_value {v} is incompatible with cursor_column '{}' of type {}",
                        self.column, self.data_type
                    ))
                })?;
                self.prior_value = Some(v);
                self.prior_scalar = Some(parsed);
            }
            None => {
                self.prior_value = None;
                self.prior_scalar = None;
            }
        }
        Ok(())
    }

    pub(crate) fn observe_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        let schema = batch.schema();
        let idx = schema.index_of(&self.column).map_err(|_| {
            Error::config(format!(
                "cursor_column '{}' not found in batch schema",
                self.column
            ))
        })?;
        let col = batch.column(idx);
        if col.data_type() != &self.data_type {
            return Err(Error::config(format!(
                "cursor_column '{}' data type changed from {} to {}",
                self.column,
                self.data_type,
                col.data_type()
            )));
        }

        if let Some(batch_max) = max_in_array(col.as_ref())? {
            let should_replace = match &self.observed_max {
                Some(current) => {
                    matches!(batch_max.cmp_same_kind(current), Some(Ordering::Greater))
                }
                None => true,
            };
            if should_replace {
                self.observed_max = Some(batch_max);
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Option<Value>> {
        let Some(observed) = self.observed_max else {
            return Ok(self.prior_value);
        };

        if let Some(ref prior) = self.prior_scalar
            && !matches!(observed.cmp_same_kind(prior), Some(Ordering::Greater))
        {
            return Ok(self.prior_value);
        }

        Ok(Some(observed.to_json()?))
    }
}
