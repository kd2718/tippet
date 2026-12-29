use std::sync::Arc;

use arrow_schema::{DataType, Field, TimeUnit};
use chrono::{NaiveDate, TimeZone, Utc};
use tokio_postgres::types::{FromSql, Kind, ToSql, Type, private::BytesMut};

use crate::config::UnknownTypePolicy;
use crate::convert::{
    PgJsonText, date_to_arrow_days, naive_timestamp_to_micros, utc_timestamp_to_micros,
};
use crate::error::PostgresError;
use crate::numeric::PgNumeric;
use crate::types::{
    ColumnSpec, DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE, build_arrow_schema, map_pg_type,
};

#[test]
fn maps_all_standard_scalar_pg_types_to_arrow() {
    let cases = [
        (Type::INT2, DataType::Int16),
        (Type::INT4, DataType::Int32),
        (Type::INT8, DataType::Int64),
        (Type::FLOAT4, DataType::Float32),
        (Type::FLOAT8, DataType::Float64),
        (Type::BOOL, DataType::Boolean),
        (Type::TEXT, DataType::Utf8),
        (Type::VARCHAR, DataType::Utf8),
        (Type::BPCHAR, DataType::Utf8),
        (Type::NAME, DataType::Utf8),
        (
            Type::NUMERIC,
            DataType::Decimal128(DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE),
        ),
        (Type::DATE, DataType::Date32),
        (
            Type::TIMESTAMP,
            DataType::Timestamp(TimeUnit::Microsecond, None),
        ),
        (
            Type::TIMESTAMPTZ,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        ),
        (Type::UUID, DataType::Utf8),
        (Type::BYTEA, DataType::Binary),
        (Type::JSON, DataType::Utf8),
        (Type::JSONB, DataType::Utf8),
    ];

    for (pg_type, expected) in cases {
        let mapped = map_pg_type("col", &pg_type, UnknownTypePolicy::Fail)
            .unwrap_or_else(|e| panic!("expected {pg_type} to map, got error: {e}"));
        assert_eq!(
            mapped.data_type(),
            &expected,
            "mismatch for PostgreSQL type {pg_type}"
        );
        assert!(
            !mapped.requires_text_cast(),
            "known type {pg_type} should not require text cast"
        );
    }
}

#[test]
fn maps_standard_pg_array_types_to_arrow_list() {
    let cases = [
        (Type::INT2_ARRAY, DataType::Int16),
        (Type::INT4_ARRAY, DataType::Int32),
        (Type::INT8_ARRAY, DataType::Int64),
        (Type::FLOAT4_ARRAY, DataType::Float32),
        (Type::FLOAT8_ARRAY, DataType::Float64),
        (Type::BOOL_ARRAY, DataType::Boolean),
        (Type::TEXT_ARRAY, DataType::Utf8),
        (Type::VARCHAR_ARRAY, DataType::Utf8),
        (
            Type::NUMERIC_ARRAY,
            DataType::Decimal128(DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE),
        ),
        (Type::DATE_ARRAY, DataType::Date32),
        (
            Type::TIMESTAMP_ARRAY,
            DataType::Timestamp(TimeUnit::Microsecond, None),
        ),
        (
            Type::TIMESTAMPTZ_ARRAY,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        ),
        (Type::UUID_ARRAY, DataType::Utf8),
        (Type::BYTEA_ARRAY, DataType::Binary),
        (Type::JSON_ARRAY, DataType::Utf8),
        (Type::JSONB_ARRAY, DataType::Utf8),
    ];

    for (pg_array_type, expected_elem) in cases {
        let mapped = map_pg_type("arr_col", &pg_array_type, UnknownTypePolicy::Fail)
            .unwrap_or_else(|e| panic!("expected {pg_array_type} to map, got error: {e}"));
        let expected = DataType::List(Arc::new(Field::new("item", expected_elem, true)));
        assert_eq!(
            mapped.data_type(),
            &expected,
            "mismatch for PostgreSQL array type {pg_array_type}"
        );
    }
}

#[test]
fn unknown_oid_fails_fast_by_default_with_column_name_and_oid() {
    let custom_enum = Type::new(
        "mpaa_rating".to_string(),
        99_421,
        Kind::Enum(vec!["G".into(), "PG".into()]),
        "public".to_string(),
    );

    let err = map_pg_type("rating", &custom_enum, UnknownTypePolicy::Fail)
        .expect_err("unknown OID must fail under Fail policy");

    match &err {
        PostgresError::UnsupportedType { column, oid, .. } => {
            assert_eq!(column, "rating");
            assert_eq!(*oid, 99_421);
        }
        other => panic!("expected UnsupportedType, got {other:?}"),
    }
    let msg = err.to_string();
    assert!(msg.contains("rating"), "error should name column: {msg}");
    assert!(msg.contains("99421"), "error should include OID: {msg}");
}

#[test]
fn unknown_oid_maps_to_utf8_with_text_cast_under_text_policy() {
    let custom_enum = Type::new(
        "mpaa_rating".to_string(),
        99_421,
        Kind::Enum(vec!["G".into(), "PG".into()]),
        "public".to_string(),
    );

    let mapped = map_pg_type("rating", &custom_enum, UnknownTypePolicy::Text)
        .expect("unknown OID should map under Text policy");

    assert_eq!(mapped.data_type(), &DataType::Utf8);
    assert!(mapped.requires_text_cast());
}

#[test]
fn build_arrow_schema_preserves_column_order_and_nullability() {
    let cols = vec![
        ColumnSpec::new("id", Type::INT4),
        ColumnSpec::new("title", Type::TEXT),
        ColumnSpec::new("amount", Type::NUMERIC),
    ];

    let plan = build_arrow_schema(&cols, UnknownTypePolicy::Fail).unwrap();
    let schema = plan.schema();
    assert_eq!(schema.fields().len(), 3);
    assert_eq!(schema.field(0).name(), "id");
    assert_eq!(schema.field(0).data_type(), &DataType::Int32);
    assert!(schema.field(0).is_nullable());
    assert_eq!(schema.field(1).name(), "title");
    assert_eq!(schema.field(1).data_type(), &DataType::Utf8);
    assert_eq!(schema.field(2).name(), "amount");
    assert_eq!(
        schema.field(2).data_type(),
        &DataType::Decimal128(DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
    );
    assert!(!plan.has_text_cast_columns());
}

fn encode_pg_numeric(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + digits.len() * 2);
    buf.extend_from_slice(&(digits.len() as u16).to_be_bytes());
    buf.extend_from_slice(&weight.to_be_bytes());
    buf.extend_from_slice(&sign.to_be_bytes());
    buf.extend_from_slice(&dscale.to_be_bytes());
    for &d in digits {
        buf.extend_from_slice(&d.to_be_bytes());
    }
    buf
}

#[test]
fn pg_numeric_converts_positive_negative_zero_and_fractional_values() {
    // 123.45 -> weight=0, digits=[123, 4500]
    let raw = encode_pg_numeric(0, 0x0000, 2, &[123, 4500]);
    let num = PgNumeric::from_sql(&Type::NUMERIC, &raw).unwrap();
    assert_eq!(
        num.to_decimal128("amount", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        1_234_500_000_000i128
    );

    // -0.0005 -> weight=-1, sign=0x4000, digits=[5]
    let raw = encode_pg_numeric(-1, 0x4000, 4, &[5]);
    let num = PgNumeric::from_sql(&Type::NUMERIC, &raw).unwrap();
    assert_eq!(
        num.to_decimal128("amount", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        -5_000_000i128
    );

    // 0 -> ndigits=0
    let raw = encode_pg_numeric(0, 0x0000, 0, &[]);
    let num = PgNumeric::from_sql(&Type::NUMERIC, &raw).unwrap();
    assert_eq!(
        num.to_decimal128("amount", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        0i128
    );

    // 100000000 -> weight=2, digits=[1]
    let raw = encode_pg_numeric(2, 0x0000, 0, &[1]);
    let num = PgNumeric::from_sql(&Type::NUMERIC, &raw).unwrap();
    assert_eq!(
        num.to_decimal128("amount", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        1_000_000_000_000_000_000i128
    );

    // Exact 10 fractional digits: 0.0000000001 -> weight=-3, digits=[100] (100 * 10000^-3 = 100 * 10^-12 = 10^-10)
    let raw = encode_pg_numeric(-3, 0x0000, 10, &[100]);
    let num = PgNumeric::from_sql(&Type::NUMERIC, &raw).unwrap();
    assert_eq!(
        num.to_decimal128("amount", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        1i128
    );
}

#[test]
fn pg_numeric_rejects_nan_infinity_scale_truncation_and_overflow() {
    // NaN -> sign=0xC000
    let nan_raw = encode_pg_numeric(0, 0xC000, 0, &[]);
    let nan = PgNumeric::from_sql(&Type::NUMERIC, &nan_raw).unwrap();
    let err = nan
        .to_decimal128("price", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
        .expect_err("NaN must fail deterministically");
    assert!(matches!(err, PostgresError::NumericConversion { .. }));
    assert!(err.to_string().contains("price"));
    assert!(err.to_string().contains("NaN"));

    // +Infinity -> sign=0xD000
    let inf_raw = encode_pg_numeric(0, 0xD000, 0, &[]);
    let inf = PgNumeric::from_sql(&Type::NUMERIC, &inf_raw).unwrap();
    let err = inf
        .to_decimal128("price", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
        .expect_err("+Infinity must fail deterministically");
    assert!(matches!(err, PostgresError::NumericConversion { .. }));

    // 11th fractional digit non-zero: 0.00000000001 -> weight=-3, digits=[10]
    let too_fine_raw = encode_pg_numeric(-3, 0x0000, 11, &[10]);
    let too_fine = PgNumeric::from_sql(&Type::NUMERIC, &too_fine_raw).unwrap();
    let err = too_fine
        .to_decimal128("price", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
        .expect_err("fractional precision beyond scale must fail");
    assert!(matches!(err, PostgresError::NumericConversion { .. }));

    // Overflow beyond Decimal128(38, 10): 10^28 -> weight=7, digits=[1]
    let overflow_raw = encode_pg_numeric(7, 0x0000, 0, &[1]);
    let overflow = PgNumeric::from_sql(&Type::NUMERIC, &overflow_raw).unwrap();
    let err = overflow
        .to_decimal128("price", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
        .expect_err("value exceeding Decimal128(38, 10) must fail");
    assert!(matches!(err, PostgresError::NumericConversion { .. }));
}

#[test]
fn pg_json_text_decodes_json_and_jsonb_wire_formats() {
    let json = PgJsonText::from_sql(&Type::JSON, br#"{"a":1}"#).unwrap();
    assert_eq!(json.as_str(), r#"{"a":1}"#);

    let mut jsonb_bytes = vec![1u8];
    jsonb_bytes.extend_from_slice(br#"{"b":[true,null]}"#);
    let jsonb = PgJsonText::from_sql(&Type::JSONB, &jsonb_bytes).unwrap();
    assert_eq!(jsonb.as_str(), r#"{"b":[true,null]}"#);

    // Unsupported JSONB version byte fails cleanly
    let bad_jsonb = PgJsonText::from_sql(&Type::JSONB, &[2u8, b'{', b'}']);
    assert!(bad_jsonb.is_err());

    // Empty JSONB payload fails cleanly
    assert!(PgJsonText::from_sql(&Type::JSONB, &[]).is_err());
}

#[test]
fn date_and_timestamp_conversions_handle_epoch_pre_epoch_and_timezones() {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    assert_eq!(date_to_arrow_days(epoch).unwrap(), 0);

    let pre_epoch = NaiveDate::from_ymd_opt(1969, 12, 31).unwrap();
    assert_eq!(date_to_arrow_days(pre_epoch).unwrap(), -1);

    let post_epoch = NaiveDate::from_ymd_opt(2025, 1, 15).unwrap();
    assert_eq!(date_to_arrow_days(post_epoch).unwrap(), 20_103);

    let naive = NaiveDate::from_ymd_opt(2025, 1, 15)
        .unwrap()
        .and_hms_micro_opt(12, 30, 45, 123_456)
        .unwrap();
    let expected_micros = Utc
        .with_ymd_and_hms(2025, 1, 15, 12, 30, 45)
        .unwrap()
        .timestamp_micros()
        + 123_456;
    assert_eq!(naive_timestamp_to_micros(naive), expected_micros);

    let utc = Utc
        .with_ymd_and_hms(2025, 1, 15, 12, 30, 45)
        .unwrap()
        + chrono::Duration::microseconds(123_456);
    assert_eq!(utc_timestamp_to_micros(utc), expected_micros);
}

#[test]
fn pg_numeric_parse_str_round_trips_through_wire_format_and_decimal128() {
    let cases = [
        ("0", 0i128),
        ("0.00", 0i128),
        ("123.45", 1_234_500_000_000i128),
        ("-0.0005", -5_000_000i128),
        ("100000000", 1_000_000_000_000_000_000i128),
        ("-99999999999.1234567890", -999_999_999_991_234_567_890i128),
    ];

    for (input, expected) in cases {
        let parsed = PgNumeric::parse_str(input).unwrap();
        let mut buf = BytesMut::new();
        parsed.to_sql(&Type::NUMERIC, &mut buf).unwrap();
        let decoded = PgNumeric::from_sql(&Type::NUMERIC, &buf).unwrap();
        let dec = decoded
            .to_decimal128("amount", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap();
        assert_eq!(dec, expected, "round-trip mismatch for '{input}'");
    }
}

fn encode_pg_1d_array(elem_oid: u32, elements: &[Option<&[u8]>]) -> Vec<u8> {
    let has_nulls: i32 = if elements.iter().any(Option::is_none) {
        1
    } else {
        0
    };
    let mut buf = Vec::new();
    if elements.is_empty() {
        // 0-dimensional empty PostgreSQL array
        buf.extend_from_slice(&0i32.to_be_bytes()); // ndim = 0
        buf.extend_from_slice(&0i32.to_be_bytes()); // has_null = 0
        buf.extend_from_slice(&elem_oid.to_be_bytes());
        return buf;
    }
    buf.extend_from_slice(&1i32.to_be_bytes()); // ndim = 1
    buf.extend_from_slice(&has_nulls.to_be_bytes());
    buf.extend_from_slice(&elem_oid.to_be_bytes());
    buf.extend_from_slice(&(elements.len() as i32).to_be_bytes()); // dim len
    buf.extend_from_slice(&1i32.to_be_bytes()); // lower bound
    for elem in elements {
        match elem {
            Some(bytes) => {
                buf.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                buf.extend_from_slice(bytes);
            }
            None => buf.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    buf
}

#[test]
fn pg_array_wire_decoding_handles_null_elements_and_empty_arrays() {
    // NUMERIC[] with [123.45, NULL, -0.0005]
    let n1 = encode_pg_numeric(0, 0x0000, 2, &[123, 4500]);
    let n2 = encode_pg_numeric(-1, 0x4000, 4, &[5]);
    let raw_num_arr = encode_pg_1d_array(Type::NUMERIC.oid(), &[Some(&n1), None, Some(&n2)]);
    let decoded_nums =
        Vec::<Option<PgNumeric>>::from_sql(&Type::NUMERIC_ARRAY, &raw_num_arr).unwrap();
    assert_eq!(decoded_nums.len(), 3);
    assert_eq!(
        decoded_nums[0]
            .as_ref()
            .unwrap()
            .to_decimal128("amounts", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        1_234_500_000_000i128
    );
    assert!(decoded_nums[1].is_none());
    assert_eq!(
        decoded_nums[2]
            .as_ref()
            .unwrap()
            .to_decimal128("amounts", DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
            .unwrap(),
        -5_000_000i128
    );

    // Empty JSONB[]
    let raw_empty = encode_pg_1d_array(Type::JSONB.oid(), &[]);
    let decoded_empty =
        Vec::<Option<PgJsonText>>::from_sql(&Type::JSONB_ARRAY, &raw_empty).unwrap();
    assert!(decoded_empty.is_empty());

    // JSONB[] with embedded NULL
    let mut j1 = vec![1u8];
    j1.extend_from_slice(br#"{"k":1}"#);
    let raw_jsonb_arr = encode_pg_1d_array(Type::JSONB.oid(), &[None, Some(&j1)]);
    let decoded_jsonb =
        Vec::<Option<PgJsonText>>::from_sql(&Type::JSONB_ARRAY, &raw_jsonb_arr).unwrap();
    assert_eq!(decoded_jsonb.len(), 2);
    assert!(decoded_jsonb[0].is_none());
    assert_eq!(decoded_jsonb[1].as_ref().unwrap().as_str(), r#"{"k":1}"#);
}
