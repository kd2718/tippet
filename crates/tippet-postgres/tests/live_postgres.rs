use std::sync::Arc;

use arrow_array::{
    Array, BinaryArray, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array,
    Int16Array, Int32Array, Int64Array, ListArray, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::json;
use tempfile::TempDir;
use tippet_core::{
    Cursor, ExtractOptions, FileStateStore, Pipeline, PipelineConfig, Result, Sink, Source,
    StateConfig, async_trait,
};
use tippet_postgres::{
    DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE, PostgresConnection,
    PostgresConnectionConfig, PostgresSourceConfig, UnknownTypePolicy,
};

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
        batch.column(1).as_any().downcast_ref::<Int16Array>().unwrap().value(0),
        7
    );
    assert_eq!(
        batch.column(2).as_any().downcast_ref::<Int32Array>().unwrap().value(0),
        42
    );
    assert_eq!(
        batch.column(3).as_any().downcast_ref::<Int64Array>().unwrap().value(0),
        9_000_000_000
    );
    assert_eq!(
        batch.column(4).as_any().downcast_ref::<Float32Array>().unwrap().value(0),
        1.5
    );
    assert!(
        (batch.column(5).as_any().downcast_ref::<Float64Array>().unwrap().value(0)
            - std::f64::consts::PI)
            .abs()
            < 1e-12
    );
    assert!(
        batch.column(6).as_any().downcast_ref::<BooleanArray>().unwrap().value(0)
    );
    assert_eq!(
        batch.column(7).as_any().downcast_ref::<StringArray>().unwrap().value(0),
        "hello"
    );
    assert_eq!(
        batch.column(8).as_any().downcast_ref::<StringArray>().unwrap().value(0),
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
        batch.column(10).as_any().downcast_ref::<Date32Array>().unwrap().value(0),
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
        batch.column(13).as_any().downcast_ref::<StringArray>().unwrap().value(0),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    assert_eq!(
        batch.column(14).as_any().downcast_ref::<BinaryArray>().unwrap().value(0),
        &[0xde, 0xad, 0xbe, 0xef]
    );
    assert_eq!(
        batch.column(15).as_any().downcast_ref::<StringArray>().unwrap().value(0),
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
    let int_list = batch.column(17).as_any().downcast_ref::<ListArray>().unwrap();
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
    let mut table_delta_stream = table_delta_source
        .extract(ExtractOptions {
            batch_size: 10,
            cursor: Some(Cursor {
                pipeline_id: "pagila-actors-table-delta".into(),
                last_extracted_at: Utc::now(),
                cursor_value: Some(json!(5)),
            }),
        })
        .await
        .unwrap();
    let mut table_delta_ids = Vec::new();
    while let Some(batch) = table_delta_stream.next().await {
        let batch = batch.unwrap();
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .unwrap();
        table_delta_ids.extend(col.iter().flatten());
    }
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
    let mut stream = query_source
        .extract(ExtractOptions {
            batch_size: 10,
            cursor: Some(Cursor {
                pipeline_id: "pagila-actors-query".into(),
                last_extracted_at: Utc::now(),
                cursor_value: Some(json!(5)),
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
    assert!(!ids.is_empty());
    assert!(ids.iter().all(|&id| id > 5));
}

#[tokio::test]
async fn live_shared_connection_pool_serves_concurrent_pipelines() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let conn = PostgresConnection::new(
        PostgresConnectionConfig::new(url).with_max_pool_size(4),
    )
    .unwrap();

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
