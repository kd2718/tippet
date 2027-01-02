mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow_array::{
    Array, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use chrono::Utc;
use common::{DropGuard, FakeSink, SpyStateStore, TestError, make_id_name_batch as make_batch};
use futures_util::stream;
use serde_json::json;
use tempfile::TempDir;
use tippet_core::{
    Cursor, EXTRACTED_AT_COLUMN, Error, ExtractOptions, ExtractionMetadataConfig, FileStateStore,
    Pipeline, PipelineConfig, RUN_ID_COLUMN, RecordBatchStream, Result, Source, StateConfig,
    StateStore, async_trait,
};
use uuid::Uuid;

fn make_colliding_batch(column_name: &str, id: i64, value: &str) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(column_name, DataType::Utf8, true),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![id])),
            Arc::new(StringArray::from(vec![Some(value)])),
        ],
    )
    .expect("valid colliding test batch")
}

struct DynamicSource {
    batches: Vec<RecordBatch>,
    observed_cursor: Arc<Mutex<Option<Option<Cursor>>>>,
}

impl DynamicSource {
    fn new(batches: Vec<RecordBatch>) -> Self {
        Self {
            batches,
            observed_cursor: Arc::new(Mutex::new(None)),
        }
    }

    fn with_cursor_tracking(
        batches: Vec<RecordBatch>,
    ) -> (Self, Arc<Mutex<Option<Option<Cursor>>>>) {
        let observed_cursor = Arc::new(Mutex::new(None));
        let source = Self {
            batches,
            observed_cursor: Arc::clone(&observed_cursor),
        };
        (source, observed_cursor)
    }
}

#[async_trait]
impl Source for DynamicSource {
    fn has_static_schema(&self) -> bool {
        false
    }

    async fn schema(&self) -> Result<SchemaRef> {
        panic!("schema() must not be called for dynamic-schema Source")
    }

    async fn extract(&self, options: ExtractOptions) -> Result<RecordBatchStream> {
        *self.observed_cursor.lock().unwrap() = Some(options.cursor);
        let items: Vec<Result<RecordBatch>> = self.batches.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(items)))
    }
}

struct StallingDynamicSource {
    ready_batches: Vec<RecordBatch>,
    stream_dropped: Arc<AtomicBool>,
}

#[async_trait]
impl Source for StallingDynamicSource {
    fn has_static_schema(&self) -> bool {
        false
    }

    async fn schema(&self) -> Result<SchemaRef> {
        panic!("schema() must not be called for dynamic-schema Source")
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let ready = self.ready_batches.clone();
        let guard = DropGuard(Arc::clone(&self.stream_dropped));
        let s = stream::unfold(
            (0usize, ready, guard),
            move |(idx, ready, guard)| async move {
                if idx < ready.len() {
                    let batch = ready[idx].clone();
                    Some((Ok(batch), (idx + 1, ready, guard)))
                } else {
                    let _keep_alive = guard;
                    std::future::pending::<()>().await;
                    None
                }
            },
        );
        Ok(Box::pin(s))
    }
}

#[tokio::test]
async fn dynamic_source_decorates_batches_with_extraction_metadata_without_calling_schema() {
    let b1 = make_batch(&[1, 2], &[Some("alice"), None]);
    let b2 = make_batch(&[3], &[Some("bob")]);

    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: true,
            include_run_id: true,
            tags: BTreeMap::from([("env".to_string(), "prod".to_string())]),
        },
        ..Default::default()
    };

    let source = DynamicSource::new(vec![b1.clone(), b2.clone()]);
    let (sink, sink_state) = FakeSink::new();

    let before_us = Utc::now().timestamp_micros();
    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("dynamic-schema pipeline with metadata should succeed");
    let after_us = Utc::now().timestamp_micros();

    assert_eq!(summary.rows_transferred, 3);
    assert_eq!(summary.batches_processed, 2);
    assert!(sink_state.finished.load(Ordering::SeqCst));

    let received = sink_state.received.lock().unwrap();
    assert_eq!(received.len(), 2);

    let expected_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
        Field::new(
            EXTRACTED_AT_COLUMN,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
        Field::new("env", DataType::Utf8, false),
    ]));

    let mut run_ts = None;
    let mut run_id = None;
    for (batch, orig) in received.iter().zip([&b1, &b2]) {
        assert_eq!(batch.schema(), expected_schema);
        assert_eq!(batch.column(0).as_ref(), orig.column(0).as_ref());
        assert_eq!(batch.column(1).as_ref(), orig.column(1).as_ref());

        let ts_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        let id_col = batch
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let env_col = batch
            .column(4)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();

        for row in 0..batch.num_rows() {
            let ts = ts_col.value(row);
            assert!(ts >= before_us && ts <= after_us);
            assert_eq!(*run_ts.get_or_insert(ts), ts);

            let rid = id_col.value(row);
            assert_eq!(Uuid::parse_str(rid).unwrap().get_version_num(), 4);
            assert_eq!(run_id.get_or_insert_with(|| rid.to_string()), rid);

            assert_eq!(env_col.value(row), "prod");
        }
    }
}

#[tokio::test]
async fn dynamic_source_first_batch_metadata_collision_fails_before_sink_write_or_finish() {
    let batch_extracted_at = make_colliding_batch(EXTRACTED_AT_COLUMN, 1, "existing");
    let batch_run_id = make_colliding_batch(RUN_ID_COLUMN, 1, "existing");

    let cases = vec![
        (
            batch_extracted_at,
            ExtractionMetadataConfig::standard(),
            EXTRACTED_AT_COLUMN,
        ),
        (
            batch_run_id,
            ExtractionMetadataConfig::standard(),
            RUN_ID_COLUMN,
        ),
        (
            make_batch(&[1], &[Some("alice")]),
            ExtractionMetadataConfig {
                enabled: true,
                include_extracted_at: true,
                include_run_id: true,
                tags: BTreeMap::from([("name".to_string(), "override".to_string())]),
            },
            "name",
        ),
    ];

    for (batch, meta_cfg, colliding_col) in cases {
        let stream_dropped = Arc::new(AtomicBool::new(false));
        let source = StallingDynamicSource {
            ready_batches: vec![batch],
            stream_dropped: Arc::clone(&stream_dropped),
        };
        let (sink, sink_state) = FakeSink::new();
        let spy = Arc::new(SpyStateStore::default());
        let config = PipelineConfig {
            buffer_size: 1,
            extraction_metadata: meta_cfg,
            state: StateConfig::enabled("dynamic_orders"),
            ..Default::default()
        };

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            Pipeline::new(Box::new(source), Box::new(sink), config)
                .with_state_store(Arc::clone(&spy) as Arc<dyn StateStore>)
                .run(),
        )
        .await
        .expect("pipeline must cancel producer and not hang on first-batch collision")
        .expect_err("first-batch metadata collision must fail");

        assert!(
            matches!(err, Error::SchemaCollision { ref column } if column == colliding_col),
            "expected Error::SchemaCollision for '{colliding_col}', got {err:?}"
        );
        assert!(sink_state.received.lock().unwrap().is_empty());
        assert!(!sink_state.finished.load(Ordering::SeqCst));
        assert_eq!(spy.set_calls.load(Ordering::SeqCst), 0);
        assert!(
            stream_dropped.load(Ordering::SeqCst),
            "producer task and source stream must be dropped on first-batch collision"
        );
    }
}

#[tokio::test]
async fn dynamic_source_later_batch_metadata_collision_fails_without_finishing_sink() {
    let valid_batch = make_batch(&[1], &[Some("alice")]);
    let colliding_batch = make_colliding_batch(RUN_ID_COLUMN, 2, "oops");

    let source = DynamicSource::new(vec![valid_batch, colliding_batch]);
    let (sink, sink_state) = FakeSink::new();
    let spy = Arc::new(SpyStateStore::default());
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("dynamic_orders"),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .with_state_store(Arc::clone(&spy) as Arc<dyn StateStore>)
        .run()
        .await
        .expect_err("later-batch metadata collision must fail");

    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision for '{RUN_ID_COLUMN}', got {err:?}"
    );
    assert_eq!(
        sink_state.received.lock().unwrap().len(),
        1,
        "only the first valid batch should have been written"
    );
    assert!(!sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(spy.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dynamic_source_tracks_cursor_column_lazily_across_batches_without_regressing() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let nullable_schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
    let make_nullable = |values: Vec<Option<i64>>| {
        RecordBatch::try_new(
            Arc::clone(&nullable_schema),
            vec![Arc::new(Int64Array::from(values))],
        )
        .unwrap()
    };

    let config = PipelineConfig {
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    // Run 1: empty 0-row first batch (with valid schema) + unsorted multi-batch values + nulls -> max is 42
    let (source1, observed1) = DynamicSource::with_cursor_tracking(vec![
        make_nullable(vec![]),
        make_nullable(vec![None, Some(42), Some(7)]),
        make_nullable(vec![Some(15), None, Some(3)]),
    ]);
    let (sink1, sink_state1) = FakeSink::new();
    let summary1 = Pipeline::new(Box::new(source1), Box::new(sink1), config.clone())
        .run()
        .await
        .expect("initial dynamic incremental run should succeed");

    assert_eq!(*observed1.lock().unwrap(), Some(None));
    assert!(sink_state1.finished.load(Ordering::SeqCst));
    let cursor1 = summary1.cursor.expect("cursor should be returned");
    assert_eq!(cursor1.cursor_value, Some(json!(42)));

    let store = FileStateStore::new(&state_path);
    assert_eq!(
        store.get("dynamic_orders").await.unwrap(),
        Some(cursor1.clone())
    );

    // Run 2: receives prior cursor and advances max to 105
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (source2, observed2) = DynamicSource::with_cursor_tracking(vec![
        make_nullable(vec![Some(50), Some(105)]),
        make_nullable(vec![Some(99)]),
    ]);
    let (sink2, _) = FakeSink::new();
    let summary2 = Pipeline::new(Box::new(source2), Box::new(sink2), config.clone())
        .run()
        .await
        .expect("second dynamic incremental run should succeed");

    assert_eq!(*observed2.lock().unwrap(), Some(Some(cursor1.clone())));
    let cursor2 = summary2.cursor.expect("cursor should be returned");
    assert_eq!(cursor2.cursor_value, Some(json!(105)));
    assert!(cursor2.last_extracted_at > cursor1.last_extracted_at);
    assert_eq!(
        store.get("dynamic_orders").await.unwrap(),
        Some(cursor2.clone())
    );

    // Run 3: lower values and all-null batch -> does not regress cursor_value (105)
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (source3, observed3) = DynamicSource::with_cursor_tracking(vec![
        make_nullable(vec![Some(9), Some(50)]),
        make_nullable(vec![None, None]),
    ]);
    let (sink3, _) = FakeSink::new();
    let summary3 = Pipeline::new(Box::new(source3), Box::new(sink3), config)
        .run()
        .await
        .expect("third dynamic incremental run should succeed");

    assert_eq!(*observed3.lock().unwrap(), Some(Some(cursor2.clone())));
    let cursor3 = summary3.cursor.expect("cursor should be returned");
    assert_eq!(cursor3.cursor_value, Some(json!(105)));
    assert!(cursor3.last_extracted_at > cursor2.last_extracted_at);
    assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(cursor3));
}

#[tokio::test]
async fn dynamic_source_rejects_missing_or_unsupported_cursor_column_on_first_batch() {
    let bool_schema = Arc::new(Schema::new(vec![Field::new(
        "flag",
        DataType::Boolean,
        false,
    )]));
    let bool_batch =
        RecordBatch::try_new(bool_schema, vec![Arc::new(BooleanArray::from(vec![true]))]).unwrap();

    let cases = vec![
        (
            make_batch(&[1], &[Some("alice")]),
            "nonexistent",
            ExtractionMetadataConfig::default(),
            "nonexistent",
        ),
        (
            bool_batch,
            "flag",
            ExtractionMetadataConfig::default(),
            "flag",
        ),
        (
            make_batch(&[1], &[Some("alice")]),
            RUN_ID_COLUMN,
            ExtractionMetadataConfig::standard(),
            RUN_ID_COLUMN,
        ),
    ];

    for (batch, cursor_col, meta_cfg, expected_substr) in cases {
        let dir = TempDir::new().unwrap();
        let state_path = dir.path().join("state.json");
        let store = FileStateStore::new(&state_path);
        let prior = Cursor {
            pipeline_id: "dynamic_orders".to_string(),
            last_extracted_at: Utc::now(),
            cursor_value: Some(json!(7)),
        };
        store.set(&prior).await.unwrap();

        let stream_dropped = Arc::new(AtomicBool::new(false));
        let source = StallingDynamicSource {
            ready_batches: vec![batch],
            stream_dropped: Arc::clone(&stream_dropped),
        };
        let (sink, sink_state) = FakeSink::new();
        let config = PipelineConfig {
            buffer_size: 1,
            extraction_metadata: meta_cfg,
            state: StateConfig::enabled("dynamic_orders")
                .with_cursor_column(cursor_col)
                .with_file_path(&state_path),
            ..Default::default()
        };

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            Pipeline::new(Box::new(source), Box::new(sink), config).run(),
        )
        .await
        .expect("pipeline must cancel producer and not hang on cursor validation error")
        .expect_err("invalid cursor_column on first batch must fail");

        assert!(
            matches!(err, Error::Config(_)),
            "expected Error::Config for '{cursor_col}', got {err:?}"
        );
        assert!(
            err.to_string().contains(expected_substr),
            "expected error mentioning '{expected_substr}', got: {err}"
        );
        assert!(sink_state.received.lock().unwrap().is_empty());
        assert!(!sink_state.finished.load(Ordering::SeqCst));
        assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(prior));
        assert!(
            stream_dropped.load(Ordering::SeqCst),
            "producer task and source stream must be dropped on cursor validation failure"
        );
    }
}

#[tokio::test]
async fn dynamic_source_rejects_incompatible_prior_cursor_on_first_batch_without_committing() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let store = FileStateStore::new(&state_path);
    let bad_prior = Cursor {
        pipeline_id: "dynamic_orders".to_string(),
        last_extracted_at: Utc::now(),
        cursor_value: Some(json!("not-an-integer")),
    };
    store.set(&bad_prior).await.unwrap();

    let source = DynamicSource::new(vec![make_batch(&[1, 2], &[Some("a"), Some("b")])]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("incompatible prior cursor_value must fail on first batch");

    assert!(
        matches!(err, Error::Config(_)),
        "expected Error::Config, got {err:?}"
    );
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(!sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(bad_prior));
}

#[tokio::test]
async fn dynamic_source_rejects_cursor_column_drift_on_subsequent_batch() {
    let valid_batch = make_batch(&[10], &[Some("a")]);

    let type_changed_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new("name", DataType::Utf8, true),
    ]));
    let type_changed_batch = RecordBatch::try_new(
        type_changed_schema,
        vec![
            Arc::new(StringArray::from(vec!["20"])),
            Arc::new(StringArray::from(vec![Some("b")])),
        ],
    )
    .unwrap();

    let dropped_col_schema = Arc::new(Schema::new(vec![Field::new("name", DataType::Utf8, true)]));
    let dropped_col_batch = RecordBatch::try_new(
        dropped_col_schema,
        vec![Arc::new(StringArray::from(vec![Some("b")]))],
    )
    .unwrap();

    for drifting_batch in [type_changed_batch, dropped_col_batch] {
        let dir = TempDir::new().unwrap();
        let state_path = dir.path().join("state.json");
        let store = FileStateStore::new(&state_path);
        let prior = Cursor {
            pipeline_id: "dynamic_orders".to_string(),
            last_extracted_at: Utc::now(),
            cursor_value: Some(json!(5)),
        };
        store.set(&prior).await.unwrap();

        let source = DynamicSource::new(vec![valid_batch.clone(), drifting_batch]);
        let (sink, sink_state) = FakeSink::new();
        let config = PipelineConfig {
            state: StateConfig::enabled("dynamic_orders")
                .with_cursor_column("id")
                .with_file_path(&state_path),
            ..Default::default()
        };

        let err = Pipeline::new(Box::new(source), Box::new(sink), config)
            .run()
            .await
            .expect_err("cursor column drift on subsequent batch must fail");

        assert!(
            matches!(err, Error::Config(_)),
            "expected Error::Config, got {err:?}"
        );
        assert!(!sink_state.finished.load(Ordering::SeqCst));
        assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(prior));
    }
}

#[tokio::test]
async fn dynamic_source_metadata_collision_takes_precedence_over_cursor_error_on_first_batch() {
    let colliding_batch = make_colliding_batch(RUN_ID_COLUMN, 1, "oops");

    let source = DynamicSource::new(vec![colliding_batch]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("dynamic_orders").with_cursor_column("missing_cursor"),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("metadata collision should fail before cursor error");

    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision for '{RUN_ID_COLUMN}', got {err:?}"
    );
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(!sink_state.finished.load(Ordering::SeqCst));
}

#[tokio::test]
async fn dynamic_source_zero_batches_initial_run_commits_timestamp_and_none_cursor_value() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let (source, observed) = DynamicSource::with_cursor_tracking(vec![]);
    let (sink, sink_state) = FakeSink::new();

    let before = Utc::now();
    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("empty initial dynamic-schema run should succeed");
    let after = Utc::now();

    assert_eq!(summary.rows_transferred, 0);
    assert_eq!(summary.batches_processed, 0);
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(*observed.lock().unwrap(), Some(None));

    let cursor = summary.cursor.expect("cursor should be committed");
    assert_eq!(cursor.pipeline_id, "dynamic_orders");
    assert_eq!(cursor.cursor_value, None);
    assert!(cursor.last_extracted_at >= before && cursor.last_extracted_at <= after);

    let store = FileStateStore::new(&state_path);
    assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(cursor));
}

#[tokio::test]
async fn dynamic_source_zero_batches_preserves_prior_cursor_value_and_updates_timestamp() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let store = FileStateStore::new(&state_path);

    let prior = Cursor {
        pipeline_id: "dynamic_orders".to_string(),
        last_extracted_at: Utc::now(),
        cursor_value: Some(json!(42)),
    };
    store.set(&prior).await.unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let (source, observed) = DynamicSource::with_cursor_tracking(vec![]);
    let (sink, sink_state) = FakeSink::new();

    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("empty subsequent dynamic-schema run should succeed");

    assert_eq!(summary.rows_transferred, 0);
    assert_eq!(summary.batches_processed, 0);
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(*observed.lock().unwrap(), Some(Some(prior.clone())));

    let cursor = summary.cursor.expect("cursor should be committed");
    assert_eq!(cursor.pipeline_id, "dynamic_orders");
    assert_eq!(cursor.cursor_value, Some(json!(42)));
    assert!(cursor.last_extracted_at > prior.last_extracted_at);
    assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(cursor));
}

struct ImmediateFailingDynamicSource(&'static str);

#[async_trait]
impl Source for ImmediateFailingDynamicSource {
    fn has_static_schema(&self) -> bool {
        false
    }

    async fn schema(&self) -> Result<SchemaRef> {
        panic!("schema() must not be called for dynamic-schema Source")
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        Ok(Box::pin(stream::once(std::future::ready(Err(
            Error::source(TestError(self.0)),
        )))))
    }
}

#[tokio::test]
async fn dynamic_source_error_after_zero_batches_skips_sink_finish_and_preserves_prior_state() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let store = FileStateStore::new(&state_path);

    let prior = Cursor {
        pipeline_id: "dynamic_orders".to_string(),
        last_extracted_at: Utc::now(),
        cursor_value: Some(json!(42)),
    };
    store.set(&prior).await.unwrap();

    let config = PipelineConfig {
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let (sink, sink_state) = FakeSink::new();
    let err = Pipeline::new(
        Box::new(ImmediateFailingDynamicSource("boom before first batch")),
        Box::new(sink),
        config,
    )
    .run()
    .await
    .expect_err("source error must fail pipeline");

    assert!(matches!(err, Error::Source(_)));
    assert!(err.to_string().contains("boom before first batch"));
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(!sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(prior));
}

#[tokio::test]
async fn dynamic_source_with_extraction_metadata_and_cursor_column_decorates_and_tracks_cursor() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let b1 = make_batch(&[10, 5], &[Some("alice"), None]);
    let b2 = make_batch(&[42, 7], &[Some("bob"), Some("carol")]);

    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: true,
            include_run_id: true,
            tags: BTreeMap::from([("env".to_string(), "staging".to_string())]),
        },
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let source = DynamicSource::new(vec![b1.clone(), b2.clone()]);
    let (sink, sink_state) = FakeSink::new();

    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("dynamic-schema pipeline with metadata and cursor should succeed");

    assert_eq!(summary.rows_transferred, 4);
    assert_eq!(summary.batches_processed, 2);
    assert!(sink_state.finished.load(Ordering::SeqCst));

    {
        let received = sink_state.received.lock().unwrap();
        assert_eq!(received.len(), 2);

        let expected_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new(
                EXTRACTED_AT_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
            Field::new("env", DataType::Utf8, false),
        ]));

        let mut run_id = None;
        for (batch, orig) in received.iter().zip([&b1, &b2]) {
            assert_eq!(batch.schema(), expected_schema);
            assert_eq!(batch.column(0).as_ref(), orig.column(0).as_ref());
            assert_eq!(batch.column(1).as_ref(), orig.column(1).as_ref());

            let id_col = batch
                .column(3)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let env_col = batch
                .column(4)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();

            for row in 0..batch.num_rows() {
                let rid = id_col.value(row);
                assert_eq!(Uuid::parse_str(rid).unwrap().get_version_num(), 4);
                assert_eq!(run_id.get_or_insert_with(|| rid.to_string()), rid);
                assert_eq!(env_col.value(row), "staging");
            }
        }
    }

    let cursor = summary.cursor.expect("cursor should be committed");
    assert_eq!(cursor.pipeline_id, "dynamic_orders");
    assert_eq!(cursor.cursor_value, Some(json!(42)));
    {
        let received = sink_state.received.lock().unwrap();
        let ts_col = received[0]
            .column(2)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        assert_eq!(ts_col.value(0), cursor.last_extracted_at.timestamp_micros());
    }

    let store = FileStateStore::new(&state_path);
    assert_eq!(store.get("dynamic_orders").await.unwrap(), Some(cursor));
}

#[tokio::test]
async fn dynamic_source_reuses_cached_metadata_output_schema_and_rebuilds_on_schema_change() {
    let schema_a = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));
    let make_a = |id: i64, name: &str| {
        RecordBatch::try_new(
            Arc::clone(&schema_a),
            vec![
                Arc::new(Int64Array::from(vec![id])),
                Arc::new(StringArray::from(vec![Some(name)])),
            ],
        )
        .unwrap()
    };

    let schema_b_meta = std::collections::HashMap::from([("version".to_string(), "2".to_string())]);
    let schema_b = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("extra", DataType::Utf8, true),
        ],
        schema_b_meta.clone(),
    ));
    let make_b = |id: i64, name: &str, extra: &str| {
        RecordBatch::try_new(
            Arc::clone(&schema_b),
            vec![
                Arc::new(Int64Array::from(vec![id])),
                Arc::new(StringArray::from(vec![Some(name)])),
                Arc::new(StringArray::from(vec![Some(extra)])),
            ],
        )
        .unwrap()
    };

    let schema_c_meta = std::collections::HashMap::from([("version".to_string(), "3".to_string())]);
    let schema_c = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("extra", DataType::Utf8, true),
        ],
        schema_c_meta.clone(),
    ));
    let batch_c = RecordBatch::try_new(
        Arc::clone(&schema_c),
        vec![
            Arc::new(Int64Array::from(vec![5])),
            Arc::new(StringArray::from(vec![Some("e")])),
            Arc::new(StringArray::from(vec![Some("z")])),
        ],
    )
    .unwrap();

    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        ..Default::default()
    };
    let source = DynamicSource::new(vec![
        make_a(1, "a"),
        make_a(2, "b"),
        make_b(3, "c", "x"),
        make_b(4, "d", "y"),
        batch_c,
    ]);
    let (sink, sink_state) = FakeSink::new();

    Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("dynamic pipeline with schema evolution should succeed");

    let received = sink_state.received.lock().unwrap();
    assert_eq!(received.len(), 5);

    assert!(Arc::ptr_eq(&received[0].schema(), &received[1].schema()));
    assert!(!Arc::ptr_eq(&received[1].schema(), &received[2].schema()));
    assert!(Arc::ptr_eq(&received[2].schema(), &received[3].schema()));
    // Identical fields with different schema metadata must still invalidate cache
    assert!(!Arc::ptr_eq(&received[3].schema(), &received[4].schema()));

    let out_b_schema = received[2].schema();
    assert_eq!(out_b_schema.metadata(), &schema_b_meta);
    assert_eq!(received[4].schema().metadata(), &schema_c_meta);
    let field_names: Vec<&str> = out_b_schema
        .fields()
        .iter()
        .map(|f| f.name().as_str())
        .collect();
    assert_eq!(
        field_names,
        vec!["id", "name", "extra", EXTRACTED_AT_COLUMN, RUN_ID_COLUMN]
    );
}

#[tokio::test]
async fn dynamic_source_re_resolves_cursor_column_index_when_schema_reorders_columns() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");

    let schema_1 = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));
    let batch_1 = RecordBatch::try_new(
        schema_1,
        vec![
            Arc::new(Int64Array::from(vec![10])),
            Arc::new(StringArray::from(vec![Some("a")])),
        ],
    )
    .unwrap();

    // `id` moves from index 0 to index 1 in the second batch
    let schema_2 = Arc::new(Schema::new(vec![
        Field::new("prefix", DataType::Utf8, true),
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));
    let batch_2 = RecordBatch::try_new(
        schema_2,
        vec![
            Arc::new(StringArray::from(vec![Some("p")])),
            Arc::new(Int64Array::from(vec![99])),
            Arc::new(StringArray::from(vec![Some("b")])),
        ],
    )
    .unwrap();

    let config = PipelineConfig {
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };
    let source = DynamicSource::new(vec![batch_1, batch_2]);
    let (sink, sink_state) = FakeSink::new();

    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("reordered cursor column should still succeed");

    assert!(sink_state.finished.load(Ordering::SeqCst));
    let cursor = summary.cursor.expect("cursor should be committed");
    assert_eq!(cursor.cursor_value, Some(json!(99)));
}

#[tokio::test]
async fn dynamic_source_later_batch_schema_drift_prefers_metadata_collision_over_cursor_error() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let valid_batch = make_batch(&[1], &[Some("alice")]);

    // Drops `id` cursor column AND introduces `_tippet_run_id` collision
    let colliding_drift_schema = Arc::new(Schema::new(vec![
        Field::new("name", DataType::Utf8, true),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
    ]));
    let colliding_drift_batch = RecordBatch::try_new(
        colliding_drift_schema,
        vec![
            Arc::new(StringArray::from(vec![Some("bob")])),
            Arc::new(StringArray::from(vec!["oops"])),
        ],
    )
    .unwrap();

    let source = DynamicSource::new(vec![valid_batch, colliding_drift_batch]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("dynamic_orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("later-batch collision must fail pipeline");

    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision for '{RUN_ID_COLUMN}', got {err:?}"
    );
    assert!(!sink_state.finished.load(Ordering::SeqCst));
    let store = FileStateStore::new(&state_path);
    assert_eq!(store.get("dynamic_orders").await.unwrap(), None);
}
