use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow_array::{
    Date32Array, Decimal128Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use chrono::Utc;
use futures_util::stream;
use serde_json::json;
use tempfile::TempDir;
use tippet_core::{
    Cursor, Error, ExtractOptions, FileStateStore, Pipeline, PipelineConfig, RecordBatchStream,
    Result, Sink, Source, StateBackend, StateConfig, StateStore, async_trait,
};

fn int_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]))
}

fn make_int_batch(values: &[i64]) -> RecordBatch {
    let array = Int64Array::from(values.to_vec());
    RecordBatch::try_new(int_schema(), vec![Arc::new(array)]).expect("valid test batch")
}

struct RecordingSource {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
    observed_cursor: Arc<Mutex<Option<Option<Cursor>>>>,
}

impl RecordingSource {
    fn new(
        schema: SchemaRef,
        batches: Vec<RecordBatch>,
    ) -> (Self, Arc<Mutex<Option<Option<Cursor>>>>) {
        let observed_cursor = Arc::new(Mutex::new(None));
        let source = Self {
            schema,
            batches,
            observed_cursor: Arc::clone(&observed_cursor),
        };
        (source, observed_cursor)
    }
}

#[async_trait]
impl Source for RecordingSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, options: ExtractOptions) -> Result<RecordBatchStream> {
        *self.observed_cursor.lock().unwrap() = Some(options.cursor);
        let items: Vec<Result<RecordBatch>> = self.batches.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(items)))
    }
}

#[derive(Default)]
struct SinkState {
    received: Mutex<Vec<RecordBatch>>,
    finished: AtomicBool,
}

struct FakeSink {
    state: Arc<SinkState>,
}

impl FakeSink {
    fn new() -> (Self, Arc<SinkState>) {
        let state = Arc::new(SinkState::default());
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

#[async_trait]
impl Sink for FakeSink {
    async fn write_batch(&mut self, batch: RecordBatch) -> Result<()> {
        self.state.received.lock().unwrap().push(batch);
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.state.finished.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Default)]
struct SpyStateStore {
    entries: Mutex<HashMap<String, Cursor>>,
    get_calls: AtomicUsize,
    set_calls: AtomicUsize,
}

#[async_trait]
impl StateStore for SpyStateStore {
    async fn get(&self, pipeline_id: &str) -> Result<Option<Cursor>> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.entries.lock().unwrap().get(pipeline_id).cloned())
    }

    async fn set(&self, cursor: &Cursor) -> Result<()> {
        self.set_calls.fetch_add(1, Ordering::SeqCst);
        self.entries
            .lock()
            .unwrap()
            .insert(cursor.pipeline_id.clone(), cursor.clone());
        Ok(())
    }
}

#[tokio::test]
async fn stateless_pipelines_perform_zero_state_reads_or_writes() {
    // 1. State not configured (default)
    let spy1 = Arc::new(SpyStateStore::default());
    let (source1, observed1) = RecordingSource::new(int_schema(), vec![make_int_batch(&[1, 2])]);
    let (sink1, _) = FakeSink::new();

    let summary1 = Pipeline::new(
        Box::new(source1),
        Box::new(sink1),
        PipelineConfig::default(),
    )
    .with_state_store(Arc::clone(&spy1) as Arc<dyn StateStore>)
    .run()
    .await
    .expect("default stateless pipeline should succeed");

    assert_eq!(summary1.cursor, None);
    assert_eq!(spy1.get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spy1.set_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*observed1.lock().unwrap(), Some(None));

    // 2. Explicitly disabled via StateBackend::None (even if enabled=true)
    let spy2 = Arc::new(SpyStateStore::default());
    let (source2, observed2) = RecordingSource::new(int_schema(), vec![make_int_batch(&[3])]);
    let (sink2, _) = FakeSink::new();

    let config = PipelineConfig {
        state: StateConfig {
            enabled: true,
            pipeline_id: Some("orders".to_string()),
            cursor_column: None,
            backend: StateBackend::None,
        },
        ..Default::default()
    };

    let summary2 = Pipeline::new(Box::new(source2), Box::new(sink2), config)
        .with_state_store(Arc::clone(&spy2) as Arc<dyn StateStore>)
        .run()
        .await
        .expect("none-backend pipeline should succeed");

    assert_eq!(summary2.cursor, None);
    assert_eq!(spy2.get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spy2.set_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*observed2.lock().unwrap(), Some(None));
}

#[tokio::test]
async fn cursorless_stateful_run_persists_last_extracted_at_and_passes_prior_cursor_on_next_run() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let config = PipelineConfig {
        state: StateConfig::enabled("orders").with_file_path(&state_path),
        ..Default::default()
    };

    // Initial run: no prior cursor
    let before1 = Utc::now();
    let (source1, observed1) = RecordingSource::new(int_schema(), vec![make_int_batch(&[10, 20])]);
    let (sink1, _) = FakeSink::new();
    let summary1 = Pipeline::new(Box::new(source1), Box::new(sink1), config.clone())
        .run()
        .await
        .expect("initial cursorless run should succeed");
    let after1 = Utc::now();

    assert_eq!(*observed1.lock().unwrap(), Some(None));
    let cursor1 = summary1.cursor.expect("stateful run should return cursor");
    assert_eq!(cursor1.pipeline_id, "orders");
    assert_eq!(cursor1.cursor_value, None);
    assert!(cursor1.last_extracted_at >= before1 && cursor1.last_extracted_at <= after1);

    // Verify persisted via FileStateStore
    let store = FileStateStore::new(&state_path);
    assert_eq!(store.get("orders").await.unwrap(), Some(cursor1.clone()));

    // Subsequent run: receives cursor1 and advances last_extracted_at
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let before2 = Utc::now();
    let (source2, observed2) = RecordingSource::new(int_schema(), vec![make_int_batch(&[30])]);
    let (sink2, _) = FakeSink::new();
    let summary2 = Pipeline::new(Box::new(source2), Box::new(sink2), config)
        .run()
        .await
        .expect("second cursorless run should succeed");
    let after2 = Utc::now();

    assert_eq!(*observed2.lock().unwrap(), Some(Some(cursor1.clone())));
    let cursor2 = summary2.cursor.expect("second run should return cursor");
    assert_eq!(cursor2.pipeline_id, "orders");
    assert_eq!(cursor2.cursor_value, None);
    assert!(cursor2.last_extracted_at >= before2 && cursor2.last_extracted_at <= after2);
    assert!(cursor2.last_extracted_at > cursor1.last_extracted_at);
    assert_eq!(store.get("orders").await.unwrap(), Some(cursor2));
}

#[tokio::test]
async fn rejects_invalid_state_configuration() {
    let invalid_states = [
        StateConfig {
            enabled: true,
            pipeline_id: None,
            cursor_column: None,
            backend: StateBackend::default(),
        },
        StateConfig {
            enabled: true,
            pipeline_id: Some("   ".to_string()),
            cursor_column: None,
            backend: StateBackend::default(),
        },
        StateConfig {
            enabled: true,
            pipeline_id: Some("orders".to_string()),
            cursor_column: Some(String::new()),
            backend: StateBackend::default(),
        },
    ];

    for state_cfg in invalid_states {
        let spy = Arc::new(SpyStateStore::default());
        let (source, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[1])]);
        let (sink, sink_state) = FakeSink::new();
        let config = PipelineConfig {
            state: state_cfg,
            ..Default::default()
        };

        let err = Pipeline::new(Box::new(source), Box::new(sink), config)
            .with_state_store(Arc::clone(&spy) as Arc<dyn StateStore>)
            .run()
            .await
            .expect_err("invalid state config should fail");

        assert!(
            matches!(err, Error::Config(_)),
            "expected Error::Config, got {err:?}"
        );
        assert_eq!(spy.get_calls.load(Ordering::SeqCst), 0);
        assert_eq!(spy.set_calls.load(Ordering::SeqCst), 0);
        assert!(!sink_state.finished.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn incremental_run_tracks_max_cursor_column_across_batches_and_advances_on_subsequent_run() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let config = PipelineConfig {
        state: StateConfig::enabled("orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    // Initial run with unsorted values across multiple batches -> max is 42
    let (source1, observed1) = RecordingSource::new(
        int_schema(),
        vec![
            make_int_batch(&[10, 42, 7]),
            make_int_batch(&[15, 3]),
            make_int_batch(&[25]),
        ],
    );
    let (sink1, _) = FakeSink::new();
    let summary1 = Pipeline::new(Box::new(source1), Box::new(sink1), config.clone())
        .run()
        .await
        .expect("initial incremental run should succeed");

    assert_eq!(*observed1.lock().unwrap(), Some(None));
    let cursor1 = summary1.cursor.expect("cursor should be returned");
    assert_eq!(cursor1.cursor_value, Some(json!(42)));

    let store = FileStateStore::new(&state_path);
    assert_eq!(store.get("orders").await.unwrap(), Some(cursor1.clone()));

    // Subsequent run receives prior cursor and advances max to 105
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (source2, observed2) = RecordingSource::new(
        int_schema(),
        vec![make_int_batch(&[50, 105]), make_int_batch(&[99])],
    );
    let (sink2, _) = FakeSink::new();
    let summary2 = Pipeline::new(Box::new(source2), Box::new(sink2), config)
        .run()
        .await
        .expect("subsequent incremental run should succeed");

    assert_eq!(*observed2.lock().unwrap(), Some(Some(cursor1.clone())));
    let cursor2 = summary2.cursor.expect("cursor should be returned");
    assert_eq!(cursor2.cursor_value, Some(json!(105)));
    assert!(cursor2.last_extracted_at > cursor1.last_extracted_at);
    assert_eq!(store.get("orders").await.unwrap(), Some(cursor2));
}

#[tokio::test]
async fn cursor_column_handles_nulls_and_all_null_batches_without_regressing() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let nullable_schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
    let config = PipelineConfig {
        state: StateConfig::enabled("events")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    // Run 1: mixed nulls and integers -> max is 12
    let b1 = RecordBatch::try_new(
        Arc::clone(&nullable_schema),
        vec![Arc::new(Int64Array::from(vec![None, Some(5), None]))],
    )
    .unwrap();
    let b2 = RecordBatch::try_new(
        Arc::clone(&nullable_schema),
        vec![Arc::new(Int64Array::from(vec![Some(12), None]))],
    )
    .unwrap();
    let (source1, _) = RecordingSource::new(Arc::clone(&nullable_schema), vec![b1, b2]);
    let (sink1, _) = FakeSink::new();
    let summary1 = Pipeline::new(Box::new(source1), Box::new(sink1), config.clone())
        .run()
        .await
        .unwrap();
    let cursor1 = summary1.cursor.unwrap();
    assert_eq!(cursor1.cursor_value, Some(json!(12)));

    // Run 2: all-null batch -> preserves prior cursor_value (12) and updates last_extracted_at
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let all_null = RecordBatch::try_new(
        Arc::clone(&nullable_schema),
        vec![Arc::new(Int64Array::from(vec![None, None]))],
    )
    .unwrap();
    let (source2, _) = RecordingSource::new(Arc::clone(&nullable_schema), vec![all_null]);
    let (sink2, _) = FakeSink::new();
    let summary2 = Pipeline::new(Box::new(source2), Box::new(sink2), config)
        .run()
        .await
        .unwrap();
    let cursor2 = summary2.cursor.unwrap();
    assert_eq!(cursor2.cursor_value, Some(json!(12)));
    assert!(cursor2.last_extracted_at > cursor1.last_extracted_at);
}

#[tokio::test]
async fn empty_run_and_lower_values_do_not_regress_prior_cursor() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let config = PipelineConfig {
        state: StateConfig::enabled("orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    // Seed cursor_value = 100
    let (source1, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[100])]);
    let (sink1, _) = FakeSink::new();
    let cursor1 = Pipeline::new(Box::new(source1), Box::new(sink1), config.clone())
        .run()
        .await
        .unwrap()
        .cursor
        .unwrap();
    assert_eq!(cursor1.cursor_value, Some(json!(100)));

    // Empty run (0 batches) -> preserves 100, advances last_extracted_at
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (source2, observed2) = RecordingSource::new(int_schema(), vec![]);
    let (sink2, _) = FakeSink::new();
    let cursor2 = Pipeline::new(Box::new(source2), Box::new(sink2), config.clone())
        .run()
        .await
        .unwrap()
        .cursor
        .unwrap();
    assert_eq!(*observed2.lock().unwrap(), Some(Some(cursor1.clone())));
    assert_eq!(cursor2.cursor_value, Some(json!(100)));
    assert!(cursor2.last_extracted_at > cursor1.last_extracted_at);

    // Lower values (e.g. 9, 50) -> does NOT regress 100 (also verifies numeric ordering: 100 > 9)
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (source3, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[9, 50])]);
    let (sink3, _) = FakeSink::new();
    let cursor3 = Pipeline::new(Box::new(source3), Box::new(sink3), config)
        .run()
        .await
        .unwrap()
        .cursor
        .unwrap();
    assert_eq!(cursor3.cursor_value, Some(json!(100)));
    assert!(cursor3.last_extracted_at > cursor2.last_extracted_at);
}

async fn run_single_batch_cursor(
    schema: SchemaRef,
    batch: RecordBatch,
    pipeline_id: &str,
    cursor_column: &str,
    state_path: std::path::PathBuf,
) -> Option<serde_json::Value> {
    let (src, _) = RecordingSource::new(schema, vec![batch]);
    let (sink, _) = FakeSink::new();
    let cfg = PipelineConfig {
        state: StateConfig::enabled(pipeline_id)
            .with_cursor_column(cursor_column)
            .with_file_path(state_path),
        ..Default::default()
    };
    Pipeline::new(Box::new(src), Box::new(sink), cfg)
        .run()
        .await
        .unwrap()
        .cursor
        .unwrap()
        .cursor_value
}

#[tokio::test]
async fn tracks_max_for_string_timestamp_date_and_decimal_cursor_columns() {
    let dir = TempDir::new().unwrap();

    // 1. Utf8
    let str_schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, true)]));
    let str_batch = RecordBatch::try_new(
        Arc::clone(&str_schema),
        vec![Arc::new(StringArray::from(vec![
            Some("2026-01-02"),
            None,
            Some("2026-01-10"),
            Some("2026-01-03"),
        ]))],
    )
    .unwrap();
    assert_eq!(
        run_single_batch_cursor(
            str_schema,
            str_batch,
            "p_str",
            "key",
            dir.path().join("str.json")
        )
        .await,
        Some(json!("2026-01-10"))
    );

    // 2. Timestamp(Microsecond, Some("UTC"))
    let ts_schema = Arc::new(Schema::new(vec![Field::new(
        "updated_at",
        DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        true,
    )]));
    // 2026-01-01T00:00:01Z = 1_767_225_601_000_000 us
    // 2026-01-01T00:00:02.500000Z = 1_767_225_602_500_000 us
    let ts_array = TimestampMicrosecondArray::from(vec![
        Some(1_767_225_601_000_000),
        None,
        Some(1_767_225_602_500_000),
    ])
    .with_timezone("UTC");
    let ts_batch = RecordBatch::try_new(Arc::clone(&ts_schema), vec![Arc::new(ts_array)]).unwrap();
    assert_eq!(
        run_single_batch_cursor(
            ts_schema,
            ts_batch,
            "p_ts",
            "updated_at",
            dir.path().join("ts.json")
        )
        .await,
        Some(json!("2026-01-01T00:00:02.500000Z"))
    );

    // 3. Date32 (days since 1970-01-01: 20454 = 2026-01-01, 20460 = 2026-01-07)
    let date_schema = Arc::new(Schema::new(vec![Field::new("d", DataType::Date32, true)]));
    let date_batch = RecordBatch::try_new(
        Arc::clone(&date_schema),
        vec![Arc::new(Date32Array::from(vec![
            Some(20454),
            None,
            Some(20460),
        ]))],
    )
    .unwrap();
    assert_eq!(
        run_single_batch_cursor(
            date_schema,
            date_batch,
            "p_date",
            "d",
            dir.path().join("date.json")
        )
        .await,
        Some(json!("2026-01-07"))
    );

    // 4. Decimal128(10, 2)
    let dec_schema = Arc::new(Schema::new(vec![Field::new(
        "seq",
        DataType::Decimal128(10, 2),
        true,
    )]));
    let dec_array = Decimal128Array::from(vec![Some(950), None, Some(10025)])
        .with_precision_and_scale(10, 2)
        .unwrap();
    let dec_batch =
        RecordBatch::try_new(Arc::clone(&dec_schema), vec![Arc::new(dec_array)]).unwrap();
    assert_eq!(
        run_single_batch_cursor(
            dec_schema,
            dec_batch,
            "p_dec",
            "seq",
            dir.path().join("dec.json")
        )
        .await,
        Some(json!("100.25"))
    );
}

#[tokio::test]
async fn incompatible_prior_cursor_value_fails_instead_of_silently_overwriting() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let store = FileStateStore::new(&state_path);

    let bad_prior = Cursor {
        pipeline_id: "orders".to_string(),
        last_extracted_at: Utc::now(),
        cursor_value: Some(json!("not-an-integer")),
    };
    store.set(&bad_prior).await.unwrap();

    let (source, observed) = RecordingSource::new(int_schema(), vec![make_int_batch(&[1])]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        state: StateConfig::enabled("orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("type-mismatched prior cursor_value should fail");

    assert!(
        matches!(err, Error::Config(_)),
        "expected Error::Config, got {err:?}"
    );
    assert_eq!(
        *observed.lock().unwrap(),
        None,
        "extract must not be called"
    );
    assert!(!sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(
        store.get("orders").await.unwrap(),
        Some(bad_prior),
        "persisted state must remain untouched"
    );
}

#[tokio::test]
async fn missing_cursor_column_fails_fast_before_extraction() {
    let spy = Arc::new(SpyStateStore::default());
    let (source, observed) = RecordingSource::new(int_schema(), vec![make_int_batch(&[1, 2])]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        state: StateConfig::enabled("orders").with_cursor_column("nonexistent"),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .with_state_store(Arc::clone(&spy) as Arc<dyn StateStore>)
        .run()
        .await
        .expect_err("missing cursor_column should fail");

    assert!(
        matches!(err, Error::Config(_)),
        "expected Error::Config, got {err:?}"
    );
    assert!(err.to_string().contains("nonexistent"));
    assert_eq!(
        *observed.lock().unwrap(),
        None,
        "extract must not be called"
    );
    assert_eq!(spy.set_calls.load(Ordering::SeqCst), 0);
    assert!(!sink_state.finished.load(Ordering::SeqCst));
}

#[derive(Debug)]
struct TestFailure(&'static str);

impl std::fmt::Display for TestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TestFailure {}

struct FailingMidStreamSource {
    good_batches: Vec<RecordBatch>,
    error_message: &'static str,
}

#[async_trait]
impl Source for FailingMidStreamSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(int_schema())
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let mut items: Vec<Result<RecordBatch>> =
            self.good_batches.iter().cloned().map(Ok).collect();
        items.push(Err(Error::source(TestFailure(self.error_message))));
        Ok(Box::pin(stream::iter(items)))
    }
}

struct FailingSink {
    fail_on_write: bool,
    fail_on_finish: bool,
}

#[async_trait]
impl Sink for FailingSink {
    async fn write_batch(&mut self, _batch: RecordBatch) -> Result<()> {
        if self.fail_on_write {
            return Err(Error::sink(TestFailure("write failed")));
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if self.fail_on_finish {
            return Err(Error::sink(TestFailure("finish failed")));
        }
        Ok(())
    }
}

#[tokio::test]
async fn source_and_sink_failures_leave_persisted_state_unchanged() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let config = PipelineConfig {
        state: StateConfig::enabled("orders")
            .with_cursor_column("id")
            .with_file_path(&state_path),
        ..Default::default()
    };

    // Seed initial persisted cursor = 42
    let (seed_src, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[42])]);
    let (seed_sink, _) = FakeSink::new();
    let initial_cursor = Pipeline::new(Box::new(seed_src), Box::new(seed_sink), config.clone())
        .run()
        .await
        .unwrap()
        .cursor
        .unwrap();
    assert_eq!(initial_cursor.cursor_value, Some(json!(42)));

    let store = FileStateStore::new(&state_path);

    // 1. Mid-stream Source error after yielding higher value 100
    let failing_src = FailingMidStreamSource {
        good_batches: vec![make_int_batch(&[100])],
        error_message: "connection reset",
    };
    let (sink1, _) = FakeSink::new();
    let err = Pipeline::new(Box::new(failing_src), Box::new(sink1), config.clone())
        .run()
        .await
        .expect_err("mid-stream source error should fail pipeline");
    assert!(matches!(err, Error::Source(_)));
    assert_eq!(
        store.get("orders").await.unwrap(),
        Some(initial_cursor.clone()),
        "source error must leave persisted cursor unchanged"
    );

    // 2. Sink::write_batch error after yielding higher value 200
    let (src2, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[200])]);
    let err = Pipeline::new(
        Box::new(src2),
        Box::new(FailingSink {
            fail_on_write: true,
            fail_on_finish: false,
        }),
        config.clone(),
    )
    .run()
    .await
    .expect_err("sink write error should fail pipeline");
    assert!(matches!(err, Error::Sink(_)));
    assert_eq!(
        store.get("orders").await.unwrap(),
        Some(initial_cursor.clone()),
        "sink write error must leave persisted cursor unchanged"
    );

    // 3. Sink::finish error after yielding higher value 300
    let (src3, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[300])]);
    let err = Pipeline::new(
        Box::new(src3),
        Box::new(FailingSink {
            fail_on_write: false,
            fail_on_finish: true,
        }),
        config,
    )
    .run()
    .await
    .expect_err("sink finish error should fail pipeline");
    assert!(matches!(err, Error::Sink(_)));
    assert_eq!(
        store.get("orders").await.unwrap(),
        Some(initial_cursor),
        "sink finish error must leave persisted cursor unchanged"
    );
}

struct OrderingSink {
    events: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Sink for OrderingSink {
    async fn write_batch(&mut self, _batch: RecordBatch) -> Result<()> {
        self.events.lock().unwrap().push("sink.write_batch");
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.events.lock().unwrap().push("sink.finish");
        Ok(())
    }
}

struct OrderingStateStore {
    events: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl StateStore for OrderingStateStore {
    async fn get(&self, _pipeline_id: &str) -> Result<Option<Cursor>> {
        self.events.lock().unwrap().push("state.get");
        Ok(None)
    }

    async fn set(&self, _cursor: &Cursor) -> Result<()> {
        self.events.lock().unwrap().push("state.set");
        Ok(())
    }
}

#[tokio::test]
async fn state_is_loaded_before_extraction_and_committed_strictly_after_sink_finish() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let (source, _) = RecordingSource::new(int_schema(), vec![make_int_batch(&[1, 2])]);
    let sink = OrderingSink {
        events: Arc::clone(&events),
    };
    let store = Arc::new(OrderingStateStore {
        events: Arc::clone(&events),
    });

    let config = PipelineConfig {
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };

    Pipeline::new(Box::new(source), Box::new(sink), config)
        .with_state_store(store)
        .run()
        .await
        .expect("pipeline should succeed");

    let recorded = events.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec!["state.get", "sink.write_batch", "sink.finish", "state.set"]
    );
}
