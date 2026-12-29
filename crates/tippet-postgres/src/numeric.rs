use std::error::Error as StdError;

use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, private::BytesMut};

use crate::error::PostgresError;

const SIGN_POSITIVE: u16 = 0x0000;
const SIGN_NEGATIVE: u16 = 0x4000;
const SIGN_NAN: u16 = 0xC000;
const SIGN_POS_INF: u16 = 0xD000;
const SIGN_NEG_INF: u16 = 0xF000;

/// Raw decoded PostgreSQL `numeric` value from the binary wire protocol.
///
/// Preserves full arbitrary-precision base-10000 digits as well as special
/// values (`NaN`, `+Infinity`, `-Infinity`) so conversion into Arrow
/// `Decimal128(precision, scale)` is deterministic and lossless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgNumeric {
    Finite {
        negative: bool,
        weight: i16,
        dscale: u16,
        digits: Vec<u16>,
    },
    NaN,
    PosInfinity,
    NegInfinity,
}

impl PgNumeric {
    /// Convert this PostgreSQL `numeric` value to an unscaled Arrow `Decimal128`
    /// integer at the given `(precision, scale)`.
    ///
    /// Fails deterministically on `NaN`, `+/-Infinity`, fractional precision
    /// beyond `scale`, or values exceeding `precision` digits.
    pub fn to_decimal128(
        &self,
        column: &str,
        precision: u8,
        scale: i8,
    ) -> Result<i128, PostgresError> {
        let make_err = |reason: String| PostgresError::NumericConversion {
            column: column.to_string(),
            precision,
            scale,
            reason,
        };

        if precision == 0 || precision > 38 {
            return Err(make_err(format!(
                "invalid Decimal128 precision {precision} (must be in 1..=38)"
            )));
        }

        let (negative, weight, digits) = match self {
            Self::NaN => {
                return Err(make_err(
                    "NaN is not representable in Arrow Decimal128".to_string(),
                ));
            }
            Self::PosInfinity => {
                return Err(make_err(
                    "+Infinity is not representable in Arrow Decimal128".to_string(),
                ));
            }
            Self::NegInfinity => {
                return Err(make_err(
                    "-Infinity is not representable in Arrow Decimal128".to_string(),
                ));
            }
            Self::Finite {
                negative,
                weight,
                digits,
                ..
            } => (*negative, *weight, digits),
        };

        let mut acc: i128 = 0;

        for (i, &digit) in digits.iter().enumerate() {
            if digit == 0 {
                continue;
            }
            if digit >= 10_000 {
                return Err(make_err(format!(
                    "invalid PostgreSQL base-10000 digit {digit}"
                )));
            }

            let w = i32::from(weight) - i as i32;
            let exp10 = w
                .checked_mul(4)
                .and_then(|v| v.checked_add(i32::from(scale)))
                .ok_or_else(|| make_err("numeric exponent overflow".to_string()))?;

            if exp10 >= 0 {
                if exp10 > 38 {
                    return Err(make_err("value overflows Decimal128".to_string()));
                }
                let factor = 10i128.pow(exp10 as u32);
                let term = i128::from(digit)
                    .checked_mul(factor)
                    .ok_or_else(|| make_err("value overflows Decimal128".to_string()))?;
                acc = acc
                    .checked_add(term)
                    .ok_or_else(|| make_err("value overflows Decimal128".to_string()))?;
            } else {
                let shift = (-exp10) as u32;
                if shift >= 4 {
                    return Err(make_err(format!(
                        "value has non-zero fractional digits beyond scale {scale}"
                    )));
                }
                let divisor = 10u16.pow(shift);
                if digit % divisor != 0 {
                    return Err(make_err(format!(
                        "value has non-zero fractional digits beyond scale {scale}"
                    )));
                }
                acc = acc
                    .checked_add(i128::from(digit / divisor))
                    .ok_or_else(|| make_err("value overflows Decimal128".to_string()))?;
            }
        }

        let max_abs = 10i128.pow(u32::from(precision)) - 1;
        if acc > max_abs {
            return Err(make_err(format!(
                "value exceeds Decimal128({precision}, {scale}) precision limit"
            )));
        }

        Ok(if negative { -acc } else { acc })
    }

    /// Parse a decimal string (e.g. `"-123.45"`) into a `PgNumeric` suitable for
    /// sending as a binary PostgreSQL `NUMERIC` parameter.
    pub fn parse_str(input: &str) -> Result<Self, String> {
        let s = input.trim();
        let (negative, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };

        let (int_raw, frac_raw) = match rest.split_once('.') {
            Some((i, f)) => (i, f),
            None => (rest, ""),
        };

        if (int_raw.is_empty() && frac_raw.is_empty())
            || !int_raw.chars().all(|c| c.is_ascii_digit())
            || !frac_raw.chars().all(|c| c.is_ascii_digit())
        {
            return Err(format!("invalid decimal string: '{input}'"));
        }

        let dscale = u16::try_from(frac_raw.len())
            .map_err(|_| format!("decimal scale too large: '{input}'"))?;

        let int_trimmed = int_raw.trim_start_matches('0');
        let frac_trimmed = frac_raw.trim_end_matches('0');

        if int_trimmed.is_empty() && frac_trimmed.is_empty() {
            return Ok(Self::Finite {
                negative: false,
                weight: 0,
                dscale,
                digits: Vec::new(),
            });
        }

        let mut int_digits = Vec::new();
        if !int_trimmed.is_empty() {
            let pad = (4 - (int_trimmed.len() % 4)) % 4;
            let padded = format!("{}{int_trimmed}", "0".repeat(pad));
            for chunk in padded.as_bytes().as_chunks::<4>().0 {
                let val: u16 = std::str::from_utf8(chunk)
                    .unwrap()
                    .parse()
                    .map_err(|_| format!("invalid decimal string: '{input}'"))?;
                int_digits.push(val);
            }
        }

        let mut frac_digits = Vec::new();
        if !frac_trimmed.is_empty() {
            let pad = (4 - (frac_trimmed.len() % 4)) % 4;
            let padded = format!("{frac_trimmed}{}", "0".repeat(pad));
            for chunk in padded.as_bytes().as_chunks::<4>().0 {
                let val: u16 = std::str::from_utf8(chunk)
                    .unwrap()
                    .parse()
                    .map_err(|_| format!("invalid decimal string: '{input}'"))?;
                frac_digits.push(val);
            }
        }

        let mut weight = i16::try_from(int_digits.len() as isize - 1)
            .map_err(|_| format!("decimal weight overflow: '{input}'"))?;
        let mut digits = int_digits;
        digits.extend(frac_digits);

        // Trim leading zero base-10000 digits (for values < 1 like 0.0005).
        let leading_zeros = digits.iter().take_while(|&&d| d == 0).count();
        if leading_zeros > 0 {
            digits.drain(..leading_zeros);
            weight = weight
                .checked_sub(
                    i16::try_from(leading_zeros)
                        .map_err(|_| format!("decimal weight underflow: '{input}'"))?,
                )
                .ok_or_else(|| format!("decimal weight underflow: '{input}'"))?;
        }
        while digits.last() == Some(&0) {
            digits.pop();
        }

        Ok(Self::Finite {
            negative,
            weight,
            dscale,
            digits,
        })
    }
}

impl ToSql for PgNumeric {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        match self {
            Self::Finite {
                negative,
                weight,
                dscale,
                digits,
            } => {
                let ndigits = u16::try_from(digits.len())?;
                let sign = if *negative {
                    SIGN_NEGATIVE
                } else {
                    SIGN_POSITIVE
                };
                out.extend_from_slice(&ndigits.to_be_bytes());
                out.extend_from_slice(&weight.to_be_bytes());
                out.extend_from_slice(&sign.to_be_bytes());
                out.extend_from_slice(&dscale.to_be_bytes());
                for &d in digits {
                    out.extend_from_slice(&d.to_be_bytes());
                }
                Ok(IsNull::No)
            }
            Self::NaN => {
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&0i16.to_be_bytes());
                out.extend_from_slice(&SIGN_NAN.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
                Ok(IsNull::No)
            }
            Self::PosInfinity => {
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&0i16.to_be_bytes());
                out.extend_from_slice(&SIGN_POS_INF.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
                Ok(IsNull::No)
            }
            Self::NegInfinity => {
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&0i16.to_be_bytes());
                out.extend_from_slice(&SIGN_NEG_INF.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }

    tokio_postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for PgNumeric {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        if raw.len() < 8 {
            return Err(format!(
                "invalid PostgreSQL numeric payload: expected at least 8 bytes, got {}",
                raw.len()
            )
            .into());
        }

        let ndigits = u16::from_be_bytes([raw[0], raw[1]]) as usize;
        let weight = i16::from_be_bytes([raw[2], raw[3]]);
        let sign = u16::from_be_bytes([raw[4], raw[5]]);
        let dscale = u16::from_be_bytes([raw[6], raw[7]]);

        let expected_len = 8 + ndigits * 2;
        if raw.len() != expected_len {
            return Err(format!(
                "invalid PostgreSQL numeric payload: expected {expected_len} bytes for {ndigits} digits, got {}",
                raw.len()
            )
            .into());
        }

        match sign {
            SIGN_NAN => Ok(Self::NaN),
            SIGN_POS_INF => Ok(Self::PosInfinity),
            SIGN_NEG_INF => Ok(Self::NegInfinity),
            SIGN_POSITIVE | SIGN_NEGATIVE => {
                let mut digits = Vec::with_capacity(ndigits);
                for &chunk in raw[8..].as_chunks::<2>().0 {
                    digits.push(u16::from_be_bytes(chunk));
                }
                Ok(Self::Finite {
                    negative: sign == SIGN_NEGATIVE,
                    weight,
                    dscale,
                    digits,
                })
            }
            other => Err(format!("unknown PostgreSQL numeric sign flag: 0x{other:04x}").into()),
        }
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}
