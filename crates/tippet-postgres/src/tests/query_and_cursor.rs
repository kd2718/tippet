use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::json;
use tokio_postgres::types::{IsNull, Kind, ToSql, Type, private::BytesMut};

use crate::config::{PostgresConnectionConfig, PostgresSourceConfig, UnknownTypePolicy};
use crate::connection::PostgresConnection;
use crate::error::PostgresError;
use crate::query::{PgCursorParam, build_base_sql, wrap_sql_with_text_casts};
use crate::types::{ColumnSpec, build_arrow_schema};

#[test]
fn table_mode_generates_quoted_select_without_cursor() {
    let cfg = PostgresSourceConfig::table("film");
    assert_eq!(
        build_base_sql(&cfg, false).unwrap(),
        r#"SELECT * FROM "film""#
    );

    let cfg = PostgresSourceConfig::table("film").with_schema("public");
    assert_eq!(
        build_base_sql(&cfg, false).unwrap(),
        r#"SELECT * FROM "public"."film""#
    );

    // Embedded quotes in identifiers are escaped by doubling.
    let cfg = PostgresSourceConfig::table(r#"weird"table"#);
    assert_eq!(
        build_base_sql(&cfg, false).unwrap(),
        r#"SELECT * FROM "weird""table""#
    );
}

#[test]
fn table_mode_appends_where_clause_when_cursor_is_present() {
    let cfg = PostgresSourceConfig::table("film")
        .with_schema("public")
        .with_cursor_column("last_update");

    // First run (no prior cursor value): no WHERE filter.
    assert_eq!(
        build_base_sql(&cfg, false).unwrap(),
        r#"SELECT * FROM "public"."film""#
    );

    // Incremental run (prior cursor value present): WHERE "last_update" > $1.
    assert_eq!(
        build_base_sql(&cfg, true).unwrap(),
        r#"SELECT * FROM "public"."film" WHERE "last_update" > $1"#
    );
}

#[test]
fn query_mode_trims_whitespace_and_trailing_semicolon() {
    let cfg = PostgresSourceConfig::query("  SELECT film_id, title FROM film WHERE active = true;  ");
    assert_eq!(
        build_base_sql(&cfg, false).unwrap(),
        "SELECT film_id, title FROM film WHERE active = true"
    );
}

#[test]
fn config_validation_rejects_empty_table_query_or_cursor_column() {
    assert!(PostgresSourceConfig::table("   ").validate().is_err());
    assert!(PostgresSourceConfig::query(" ; ").validate().is_err());
    assert!(
        PostgresSourceConfig::table("film")
            .with_cursor_column("  ")
            .validate()
            .is_err()
    );
}

#[test]
fn wrap_sql_with_text_casts_casts_only_unknown_columns() {
    let custom_enum = Type::new(
        "mpaa_rating".into(),
        99_421,
        Kind::Enum(vec!["G".into(), "PG".into()]),
        "public".into(),
    );
    let cols = vec![
        ColumnSpec::new("film_id", Type::INT4),
        ColumnSpec::new("rating", custom_enum),
        ColumnSpec::new("title", Type::TEXT),
    ];
    let plan = build_arrow_schema(&cols, UnknownTypePolicy::Text).unwrap();

    let wrapped = wrap_sql_with_text_casts(r#"SELECT * FROM "film""#, &plan).unwrap();
    assert_eq!(
        wrapped,
        "SELECT \"film_id\", \"rating\"::text AS \"rating\", \"title\" FROM (\nSELECT * FROM \"film\"\n) AS _tippet_src"
    );

    // Trailing SQL line comments must not swallow the closing subquery parenthesis.
    let commented =
        wrap_sql_with_text_casts("SELECT * FROM film -- latest films", &plan).unwrap();
    assert!(commented.ends_with("SELECT * FROM film -- latest films\n) AS _tippet_src"));
}

#[test]
fn wrap_sql_with_text_casts_rejects_duplicate_column_names() {
    let custom = Type::new("custom_t".into(), 99_500, Kind::Simple, "public".into());
    let cols = vec![
        ColumnSpec::new("id", Type::INT4),
        ColumnSpec::new("id", custom),
    ];
    let plan = build_arrow_schema(&cols, UnknownTypePolicy::Text).unwrap();
    let err = wrap_sql_with_text_casts("SELECT a.id, b.id FROM a JOIN b ON true", &plan)
        .expect_err("duplicate column names cannot be safely wrapped");
    assert!(matches!(err, PostgresError::Config(_)));
}

#[test]
fn cursor_param_converts_json_values_to_matching_pg_types() {
    assert_eq!(
        PgCursorParam::from_json("id", &json!(42), &Type::INT2).unwrap(),
        PgCursorParam::Int2(42)
    );
    assert_eq!(
        PgCursorParam::from_json("id", &json!(42), &Type::INT4).unwrap(),
        PgCursorParam::Int4(42)
    );
    assert_eq!(
        PgCursorParam::from_json("id", &json!(9_000_000_000i64), &Type::INT8).unwrap(),
        PgCursorParam::Int8(9_000_000_000)
    );
    assert_eq!(
        PgCursorParam::from_json("score", &json!(1.5), &Type::FLOAT8).unwrap(),
        PgCursorParam::Float8(1.5)
    );
    assert_eq!(
        PgCursorParam::from_json("code", &json!("abc"), &Type::TEXT).unwrap(),
        PgCursorParam::Text("abc".into())
    );
    assert_eq!(
        PgCursorParam::from_json("d", &json!("2025-01-15"), &Type::DATE).unwrap(),
        PgCursorParam::Date(NaiveDate::from_ymd_opt(2025, 1, 15).unwrap())
    );
    assert_eq!(
        PgCursorParam::from_json("ts", &json!("2025-01-15T12:30:45.123456"), &Type::TIMESTAMP)
            .unwrap(),
        PgCursorParam::Timestamp(
            NaiveDateTime::parse_from_str("2025-01-15T12:30:45.123456", "%Y-%m-%dT%H:%M:%S%.f")
                .unwrap()
        )
    );
    let expected_utc: DateTime<Utc> = DateTime::parse_from_rfc3339("2025-01-15T12:30:45.123456Z")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        PgCursorParam::from_json(
            "tsz",
            &json!("2025-01-15T12:30:45.123456Z"),
            &Type::TIMESTAMPTZ
        )
        .unwrap(),
        PgCursorParam::Timestamptz(expected_utc)
    );
    // Non-UTC RFC 3339 offset normalizes to the same UTC instant
    assert_eq!(
        PgCursorParam::from_json(
            "tsz",
            &json!("2025-01-15T17:30:45.123456+05:00"),
            &Type::TIMESTAMPTZ
        )
        .unwrap(),
        PgCursorParam::Timestamptz(expected_utc)
    );
    assert!(matches!(
        PgCursorParam::from_json("amt", &json!("123.45"), &Type::NUMERIC).unwrap(),
        PgCursorParam::Numeric(_)
    ));
}

#[test]
fn cursor_param_rejects_mismatched_json_and_pg_type() {
    let err = PgCursorParam::from_json("id", &json!("not-an-int"), &Type::INT4)
        .expect_err("string should fail for INT4");
    assert!(matches!(err, PostgresError::CursorBinding { .. }));

    let err = PgCursorParam::from_json("id", &json!(100_000), &Type::INT2)
        .expect_err("overflowing i16 should fail for INT2");
    assert!(matches!(err, PostgresError::CursorBinding { .. }));

    let err = PgCursorParam::from_json("score", &json!(1e40), &Type::FLOAT4)
        .expect_err("overflowing f32 should fail for FLOAT4");
    assert!(matches!(err, PostgresError::CursorBinding { .. }));
}

#[test]
fn cursor_param_null_binds_as_sql_null_for_any_pg_type() {
    let mut buf = BytesMut::new();
    let is_null = PgCursorParam::Null
        .to_sql(&Type::TIMESTAMPTZ, &mut buf)
        .unwrap();
    assert!(matches!(is_null, IsNull::Yes));
    assert!(buf.is_empty());

    let custom = Type::new("custom_t".into(), 99_600, Kind::Simple, "public".into());
    assert!(PgCursorParam::accepts(&custom));
    let is_null = PgCursorParam::Null.to_sql(&custom, &mut buf).unwrap();
    assert!(matches!(is_null, IsNull::Yes));
}

#[test]
fn connection_config_validation_rejects_invalid_settings() {
    assert!(PostgresConnection::new(PostgresConnectionConfig::new("   ")).is_err());
    assert!(
        PostgresConnection::new(
            PostgresConnectionConfig::new("postgres://localhost/pagila").with_max_pool_size(0)
        )
        .is_err()
    );
    assert!(
        PostgresConnection::new(PostgresConnectionConfig::new("not a valid ::: url")).is_err()
    );
}
