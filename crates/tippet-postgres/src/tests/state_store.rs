use crate::config::{DEFAULT_STATE_TABLE, PostgresConnectionConfig, PostgresStateStoreConfig};
use crate::connection::PostgresConnection;
use crate::error::PostgresError;
use crate::state_store::{PostgresStateStore, StateStoreSql};

#[test]
fn state_store_config_defaults_to_tippet_state_table_and_validates() {
    let cfg = PostgresStateStoreConfig::default();
    assert_eq!(cfg.table, DEFAULT_STATE_TABLE);
    assert_eq!(cfg.table, "_tippet_state");
    assert_eq!(cfg.schema, None);
    assert!(cfg.validate().is_ok());

    let custom = PostgresStateStoreConfig::new("custom_state").with_schema("analytics");
    assert_eq!(custom.table, "custom_state");
    assert_eq!(custom.schema.as_deref(), Some("analytics"));
    assert!(custom.validate().is_ok());

    let err = PostgresStateStoreConfig::new("   ")
        .validate()
        .expect_err("blank table name must be rejected");
    assert!(matches!(err, PostgresError::Config(_)));

    let err = PostgresStateStoreConfig::default()
        .with_schema("  ")
        .validate()
        .expect_err("blank schema name must be rejected");
    assert!(matches!(err, PostgresError::Config(_)));
}

#[test]
fn state_store_sql_quotes_identifiers_and_generates_atomic_upsert() {
    let sql = StateStoreSql::from_config(&PostgresStateStoreConfig::default()).unwrap();
    assert_eq!(
        sql.create_table,
        r#"CREATE TABLE IF NOT EXISTS "_tippet_state" (pipeline_id TEXT PRIMARY KEY, cursor JSONB NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW())"#
    );
    assert_eq!(
        sql.get,
        r#"SELECT cursor::text FROM "_tippet_state" WHERE pipeline_id = $1"#
    );
    assert_eq!(
        sql.upsert,
        r#"INSERT INTO "_tippet_state" (pipeline_id, cursor, updated_at) VALUES ($1, $2::text::jsonb, NOW()) ON CONFLICT (pipeline_id) DO UPDATE SET cursor = EXCLUDED.cursor, updated_at = NOW()"#
    );

    let qualified = StateStoreSql::from_config(
        &PostgresStateStoreConfig::new(r#"weird"state"#).with_schema("my_schema"),
    )
    .unwrap();
    assert!(
        qualified
            .create_table
            .starts_with(r#"CREATE TABLE IF NOT EXISTS "my_schema"."weird""state" ("#)
    );
    assert!(
        qualified
            .get
            .contains(r#"FROM "my_schema"."weird""state" WHERE"#)
    );
    assert!(
        qualified
            .upsert
            .starts_with(r#"INSERT INTO "my_schema"."weird""state" ("#)
    );
}

#[test]
fn state_store_config_deserializes_with_default_table_name() {
    let from_empty: PostgresStateStoreConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(from_empty, PostgresStateStoreConfig::default());
    assert_eq!(from_empty.table, "_tippet_state");
    assert_eq!(from_empty.schema, None);

    let custom = PostgresStateStoreConfig::new("tippet_cursors").with_schema("etl");
    let raw = serde_json::to_string(&custom).unwrap();
    let round_tripped: PostgresStateStoreConfig = serde_json::from_str(&raw).unwrap();
    assert_eq!(round_tripped, custom);
}

#[tokio::test]
async fn state_store_new_validates_config_before_connecting() {
    let conn = PostgresConnection::new(PostgresConnectionConfig::new(
        "postgres://invalid:invalid@127.0.0.1:1/nonexistent",
    ))
    .unwrap();

    let err = PostgresStateStore::new(conn, PostgresStateStoreConfig::new("  "))
        .await
        .expect_err("blank table name must fail validation before connecting");
    assert!(matches!(err, PostgresError::Config(_)));
}
