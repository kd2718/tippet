use std::sync::Arc;

use arrow_array::{
    Array, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array,
    Int16Array, Int32Array, Int64Array, ListArray, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::{TimeZone, Utc};
use futures_util::StreamExt;
use serde_json::json;
use tempfile::TempDir;
use tippet_core::{
    Cursor, ExtractOptions, FileStateStore, Pipeline, PipelineConfig, Result, Sink, Source,
    StateConfig, StateStore, async_trait,
};
use tippet_postgres::{
    DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE, DEFAULT_STATE_TABLE, PostgresConnection,
    PostgresConnectionConfig, PostgresSource, PostgresSourceConfig, PostgresStateStore,
    PostgresStateStoreConfig, UnknownTypePolicy,
};
use uuid::Uuid;

fn test_postgres_url() -> Option<String> {
    std::env::var("TIPPET_TEST_POSTGRES_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

#[derive(Default)]
struct CollectingSink {
    batches: Vec<RecordBatch>,
    finished: bool,
}

#[async_trait]
impl Sink for CollectingSink {
    async fn write_batch(&mut self, batch: RecordBatch) -> Result<()> {
        self.batches.push(batch);
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.finished = true;
        Ok(())
    }
}

#[tokio::test]
async fn live_extract_pagila_actor_table_in_bounded_portal_batches() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn = PostgresConnection::new(PostgresConnectionConfig::new(url)).unwrap();
    let source = conn
        .source(PostgresSourceConfig::table("actor").with_schema("public"))
        .unwrap();

    let schema = source.schema().await.unwrap();
    assert_eq!(schema.fields().len(), 4);
    assert_eq!(schema.field(0).name(), "actor_id");
    assert_eq!(schema.field(0).data_type(), &DataType::Int32);

    let mut stream = source
        .extract(ExtractOptions {
            batch_size: 3,
            cursor: None,
        })
        .await
        .unwrap();

    let mut batch_sizes = Vec::new();
    let mut total_rows = 0usize;
    while let Some(batch) = stream.next().await {
        let batch = batch.unwrap();
        assert_eq!(batch.schema(), schema);
        batch_sizes.push(batch.num_rows());
        total_rows += batch.num_rows();
    }

    assert!(total_rows >= 10, "expected >= 10 actors, got {total_rows}");
    assert!(
        batch_sizes.len() >= 4,
        "expected multiple portal chunks with batch_size=3, got {batch_sizes:?}"
    );
    assert!(batch_sizes.iter().all(|&n| n <= 3));
}

#[tokio::test]
async fn live_extract_all_standard_pg_types_and_nulls() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn = PostgresConnection::new(PostgresConnectionConfig::new(url)).unwrap();
    let source = conn
        .source(PostgresSourceConfig::query(
            "SELECT * FROM public.tippet_type_coverage ORDER BY id",
        ))
        .unwrap();

    let mut stream = source
        .extract(ExtractOptions {
            batch_size: 100,
            cursor: None,
        })
        .await
        .unwrap();

    let batch = stream.next().await.unwrap().unwrap();
    assert_eq!(batch.num_rows(), 2);

    // Row 0: non-null values across all supported types
    assert_eq!(
        batch
            .column(1)
            .as_any()
            .downcast_ref::<Int16Array>()
            .unwrap()
            .value(0),
        7
    );
    assert_eq!(
        batch
            .column(2)
            .as_any()
            .downcast_ref::<Int32Array>()
            .unwrap()
            .value(0),
        42
    );
    assert_eq!(
        batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        9_000_000_000
    );
    assert_eq!(
        batch
            .column(4)
            .as_any()
            .downcast_ref::<Float32Array>()
            .unwrap()
            .value(0),
        1.5
    );
    assert!(
        (batch
            .column(5)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap()
            .value(0)
            - std::f64::consts::PI)
            .abs()
            < 1e-12
    );
    assert!(
        batch
            .column(6)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap()
            .value(0)
    );
    assert_eq!(
        batch
            .column(7)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        "hello"
    );
    assert_eq!(
        batch
            .column(8)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        "world"
    );
    assert_eq!(
        batch.schema().field(9).data_type(),
        &DataType::Decimal128(DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE)
    );
    assert_eq!(
        batch
            .column(9)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        123_456_789_000_000i128
    );
    assert_eq!(
        batch
            .column(10)
            .as_any()
            .downcast_ref::<Date32Array>()
            .unwrap()
            .value(0),
        20_103
    );
    assert_eq!(
        batch.schema().field(11).data_type(),
        &DataType::Timestamp(TimeUnit::Microsecond, None)
    );
    assert_eq!(
        batch.schema().field(12).data_type(),
        &DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
    );
    assert_eq!(
        batch
            .column(11)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap()
            .value(0),
        batch
            .column(12)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap()
            .value(0)
    );
    assert_eq!(
        batch
            .column(13)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    assert_eq!(
        batch
            .column(14)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .unwrap()
            .value(0),
        &[0xde, 0xad, 0xbe, 0xef]
    );
    assert_eq!(
        batch
            .column(15)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        r#"{"a":1}"#
    );
    let jsonb_str = batch
        .column(16)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(jsonb_str).unwrap(),
        json!({"b": [true, null]})
    );

    // Arrays with embedded NULLs
    let int_list = batch
        .column(17)
        .as_any()
        .downcast_ref::<ListArray>()
        .unwrap();
    let row0_ints = int_list.value(0);
    let row0_ints = row0_ints.as_any().downcast_ref::<Int32Array>().unwrap();
    assert_eq!(row0_ints.len(), 3);
    assert_eq!(row0_ints.value(0), 1);
    assert!(row0_ints.is_null(1));
    assert_eq!(row0_ints.value(2), 3);

    // Row 1: all nullable columns are NULL
    for col_idx in 1..batch.num_columns() {
        assert!(
            batch.column(col_idx).is_null(1),
            "expected column {col_idx} row 1 to be NULL"
        );
    }
}

#[tokio::test]
async fn live_unknown_types_fail_fast_by_default_and_succeed_with_text_fallback() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn = PostgresConnection::new(PostgresConnectionConfig::new(url)).unwrap();

    // Default policy (Fail) rejects Pagila's film table (custom enum mpaa_rating & tsvector fulltext)
    let fail_source = conn
        .source(PostgresSourceConfig::table("film").with_schema("public"))
        .unwrap();
    let err = fail_source
        .schema()
        .await
        .expect_err("film table has custom OIDs and must fail fast by default");
    let msg = err.to_string();
    assert!(
        msg.contains("OID"),
        "expected error naming column and OID, got: {msg}"
    );

    // UnknownTypePolicy::Text casts unknown columns with ::text and succeeds cleanly
    let text_source = conn
        .source(
            PostgresSourceConfig::table("film")
                .with_schema("public")
                .with_unknown_types(UnknownTypePolicy::Text),
        )
        .unwrap();

    let schema = text_source.schema().await.unwrap();
    let rating_idx = schema.index_of("rating").unwrap();
    assert_eq!(schema.field(rating_idx).data_type(), &DataType::Utf8);

    let mut stream = text_source
        .extract(ExtractOptions {
            batch_size: 100,
            cursor: None,
        })
        .await
        .unwrap();

    let batch = stream.next().await.unwrap().unwrap();
    assert!(batch.num_rows() >= 5);
    let ratings = batch
        .column(rating_idx)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    let values: Vec<&str> = (0..ratings.len()).map(|i| ratings.value(i)).collect();
    assert!(values.contains(&"PG"), "expected PG in ratings: {values:?}");
    assert!(values.contains(&"G"), "expected G in ratings: {values:?}");
}

async fn collect_actor_ids(
    source: &PostgresSource,
    pipeline_id: &str,
    after_actor_id: i32,
) -> Vec<i32> {
    let mut stream = source
        .extract(ExtractOptions {
            batch_size: 10,
            cursor: Some(Cursor {
                pipeline_id: pipeline_id.into(),
                last_extracted_at: Utc::now(),
                cursor_value: Some(json!(after_actor_id)),
            }),
        })
        .await
        .unwrap();

    let mut ids = Vec::new();
    while let Some(batch) = stream.next().await {
        let batch = batch.unwrap();
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .unwrap();
        ids.extend(col.iter().flatten());
    }
    ids
}

#[tokio::test]
async fn live_incremental_cursor_filtering_in_table_and_query_modes() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn = PostgresConnection::new(PostgresConnectionConfig::new(url)).unwrap();
    let dir = TempDir::new().unwrap();
    let state_store = Arc::new(FileStateStore::new(dir.path().join("state.json")));

    let state_cfg = StateConfig {
        enabled: true,
        pipeline_id: Some("pagila-actors".into()),
        cursor_column: Some("actor_id".into()),
        ..StateConfig::default()
    };

    // Run 1: full extraction commits max actor_id
    let source1 = conn
        .source(
            PostgresSourceConfig::table("actor")
                .with_schema("public")
                .with_cursor_column("actor_id"),
        )
        .unwrap();
    let summary1 = Pipeline::new(
        Box::new(source1),
        Box::new(CollectingSink::default()),
        PipelineConfig {
            batch_size: 4,
            state: state_cfg.clone(),
            ..PipelineConfig::default()
        },
    )
    .with_state_store(Arc::clone(&state_store) as Arc<dyn tippet_core::StateStore>)
    .run()
    .await
    .unwrap();

    assert!(summary1.rows_transferred >= 10);
    let committed = summary1.cursor.expect("cursor should be committed");
    assert!(committed.cursor_value.is_some());

    // Run 2: with persisted cursor at max actor_id, 0 new rows are extracted
    let source2 = conn
        .source(
            PostgresSourceConfig::table("actor")
                .with_schema("public")
                .with_cursor_column("actor_id"),
        )
        .unwrap();
    let summary2 = Pipeline::new(
        Box::new(source2),
        Box::new(CollectingSink::default()),
        PipelineConfig {
            batch_size: 4,
            state: state_cfg,
            ..PipelineConfig::default()
        },
    )
    .with_state_store(state_store as Arc<dyn tippet_core::StateStore>)
    .run()
    .await
    .unwrap();
    assert_eq!(summary2.rows_transferred, 0);

    // Table mode with an explicit mid-table cursor (actor_id > 5) returns only delta rows
    let table_delta_source = conn
        .source(
            PostgresSourceConfig::table("actor")
                .with_schema("public")
                .with_cursor_column("actor_id"),
        )
        .unwrap();
    let table_delta_ids =
        collect_actor_ids(&table_delta_source, "pagila-actors-table-delta", 5).await;
    assert!(!table_delta_ids.is_empty());
    assert!(table_delta_ids.iter().all(|&id| id > 5));

    // Custom SQL query mode with explicit cursor value > 5
    let query_source = conn
        .source(
            PostgresSourceConfig::query(
                "SELECT actor_id, first_name FROM public.actor WHERE actor_id > $1 ORDER BY actor_id",
            )
            .with_cursor_column("actor_id"),
        )
        .unwrap();
    let ids = collect_actor_ids(&query_source, "pagila-actors-query", 5).await;
    assert!(!ids.is_empty());
    assert!(ids.iter().all(|&id| id > 5));
}

#[tokio::test]
async fn live_shared_connection_pool_serves_concurrent_pipelines() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn =
        PostgresConnection::new(PostgresConnectionConfig::new(url).with_max_pool_size(4)).unwrap();

    let actors = conn
        .source(PostgresSourceConfig::table("actor").with_schema("public"))
        .unwrap();
    let languages = conn
        .source(PostgresSourceConfig::table("language").with_schema("public"))
        .unwrap();

    let p1 = Pipeline::new(
        Box::new(actors),
        Box::new(CollectingSink::default()),
        PipelineConfig::default(),
    );
    let p2 = Pipeline::new(
        Box::new(languages),
        Box::new(CollectingSink::default()),
        PipelineConfig::default(),
    );

    let (r1, r2) = tokio::try_join!(p1.run(), p2.run()).unwrap();
    assert!(r1.rows_transferred >= 10);
    assert!(r2.rows_transferred >= 6);
}

async fn connect_test_client(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

fn quote_ident(ident: &str) -> String {
    format!(r#""{}""#, ident.replace('"', "\"\""))
}

async fn drop_test_table(url: &str, table: &str) {
    let client = connect_test_client(url).await;
    client
        .execute(&format!("DROP TABLE IF EXISTS {}", quote_ident(table)), &[])
        .await
        .unwrap();
}

async fn delete_test_state_rows(url: &str, table: &str, prefix: &str) {
    let client = connect_test_client(url).await;
    let pattern = format!("{prefix}_%");
    client
        .execute(
            &format!(
                "DELETE FROM {} WHERE pipeline_id LIKE $1",
                quote_ident(table)
            ),
            &[&pattern],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn live_postgres_state_store_auto_creates_table_upserts_and_isolates_pipelines() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let table = format!("_tippet_state_test_{}", Uuid::new_v4().simple());
    let conn = PostgresConnection::new(PostgresConnectionConfig::new(&url)).unwrap();

    // Initialization auto-creates the configured table if absent.
    let store = conn
        .state_store(PostgresStateStoreConfig::new(&table))
        .await
        .unwrap();
    assert_eq!(store.config().table, table);

    // Re-initializing against an already-existing table is idempotent.
    let store2 = PostgresStateStore::new(conn.clone(), PostgresStateStoreConfig::new(&table))
        .await
        .unwrap();

    // Unseen pipelines return None.
    assert_eq!(store.get("orders").await.unwrap(), None);
    assert_eq!(store.get("events").await.unwrap(), None);

    // Persist cursors with both non-null and null cursor_value and verify accurate round-trip.
    let orders_v1 = Cursor {
        pipeline_id: "orders".into(),
        last_extracted_at: Utc
            .timestamp_opt(1_700_000_100, 123_456_000)
            .single()
            .unwrap(),
        cursor_value: Some(json!(100)),
    };
    let events_v1 = Cursor {
        pipeline_id: "events".into(),
        last_extracted_at: Utc.timestamp_opt(1_700_000_200, 0).single().unwrap(),
        cursor_value: None,
    };

    store.set(&orders_v1).await.unwrap();
    store.set(&events_v1).await.unwrap();

    assert_eq!(store2.get("orders").await.unwrap(), Some(orders_v1));
    assert_eq!(store2.get("events").await.unwrap(), Some(events_v1.clone()));
    assert_eq!(store2.get("unseen").await.unwrap(), None);

    // Updating one pipeline atomically upserts its row without affecting other pipelines.
    let orders_v2 = Cursor {
        pipeline_id: "orders".into(),
        last_extracted_at: Utc.timestamp_opt(1_700_000_300, 0).single().unwrap(),
        cursor_value: Some(json!("2025-01-15T12:30:45.123456Z")),
    };
    store.set(&orders_v2).await.unwrap();

    assert_eq!(store.get("orders").await.unwrap(), Some(orders_v2));
    assert_eq!(store.get("events").await.unwrap(), Some(events_v1));

    drop_test_table(&url, &table).await;
}

#[tokio::test]
async fn live_postgres_state_store_concurrent_upserts_and_default_table() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn =
        PostgresConnection::new(PostgresConnectionConfig::new(&url).with_max_pool_size(8)).unwrap();

    // Default table name (`_tippet_state`) is auto-created on initialization.
    let store = Arc::new(
        conn.state_store(PostgresStateStoreConfig::default())
            .await
            .unwrap(),
    );
    assert_eq!(store.config().table, DEFAULT_STATE_TABLE);

    let run_prefix = format!("concurrent_{}", Uuid::new_v4().simple());
    let mut handles = Vec::new();
    for i in 0..16i64 {
        let store = Arc::clone(&store);
        let pipeline_id = format!("{run_prefix}_{i}");
        handles.push(tokio::spawn(async move {
            let v1 = Cursor {
                pipeline_id: pipeline_id.clone(),
                last_extracted_at: Utc.timestamp_opt(1_700_000_000 + i, 0).single().unwrap(),
                cursor_value: Some(json!(i)),
            };
            store.set(&v1).await.unwrap();

            let v2 = Cursor {
                pipeline_id,
                last_extracted_at: Utc.timestamp_opt(1_700_001_000 + i, 0).single().unwrap(),
                cursor_value: Some(json!(i * 10)),
            };
            store.set(&v2).await.unwrap();
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    for i in 0..16i64 {
        let pipeline_id = format!("{run_prefix}_{i}");
        let loaded = store
            .get(&pipeline_id)
            .await
            .unwrap()
            .expect("concurrently upserted cursor must be persisted");
        assert_eq!(loaded.pipeline_id, pipeline_id);
        assert_eq!(
            loaded.last_extracted_at,
            Utc.timestamp_opt(1_700_001_000 + i, 0).single().unwrap()
        );
        assert_eq!(loaded.cursor_value, Some(json!(i * 10)));
    }

    delete_test_state_rows(&url, DEFAULT_STATE_TABLE, &run_prefix).await;
}

#[tokio::test]
async fn live_pipeline_with_shared_postgres_connection_and_postgres_state_store() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let table = format!("_tippet_pipeline_state_{}", Uuid::new_v4().simple());
    let conn =
        PostgresConnection::new(PostgresConnectionConfig::new(&url).with_max_pool_size(4)).unwrap();
    let state_store = Arc::new(
        conn.state_store(PostgresStateStoreConfig::new(&table))
            .await
            .unwrap(),
    );

    let state_cfg = StateConfig::enabled("pagila-actors-pg-state").with_cursor_column("actor_id");

    // Run 1: extracts all actors and persists max actor_id in PostgresStateStore.
    let source1 = conn
        .source(
            PostgresSourceConfig::table("actor")
                .with_schema("public")
                .with_cursor_column("actor_id"),
        )
        .unwrap();
    let summary1 = Pipeline::new(
        Box::new(source1),
        Box::new(CollectingSink::default()),
        PipelineConfig {
            batch_size: 4,
            state: state_cfg.clone(),
            ..PipelineConfig::default()
        },
    )
    .with_state_store(Arc::clone(&state_store) as Arc<dyn StateStore>)
    .run()
    .await
    .unwrap();
    assert!(summary1.rows_transferred >= 10);
    assert!(summary1.cursor.is_some());

    // Run 2: loads persisted cursor from PostgresStateStore and extracts 0 new rows.
    let source2 = conn
        .source(
            PostgresSourceConfig::table("actor")
                .with_schema("public")
                .with_cursor_column("actor_id"),
        )
        .unwrap();
    let summary2 = Pipeline::new(
        Box::new(source2),
        Box::new(CollectingSink::default()),
        PipelineConfig {
            batch_size: 4,
            state: state_cfg,
            ..PipelineConfig::default()
        },
    )
    .with_state_store(state_store as Arc<dyn StateStore>)
    .run()
    .await
    .unwrap();
    assert_eq!(summary2.rows_transferred, 0);

    drop_test_table(&url, &table).await;
}
