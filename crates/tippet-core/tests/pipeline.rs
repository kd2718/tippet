mod common;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow_array::{Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use chrono::Utc;
use common::{DropGuard, FakeSink, SinkState, SpyStateStore, TestError};
use futures_util::stream;
use serde_json::json;
use tippet_core::{
    Connector, Cursor, EXTRACTED_AT_COLUMN, Error, ExtractOptions, ExtractionMetadataConfig,
    Pipeline, PipelineConfig, RUN_ID_COLUMN, RecordBatchStream, Result, Sink, Source, StateBackend,
    StateConfig, StateStore, async_trait,
};
use tokio::sync::{Notify, oneshot};

fn test_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]))
}

fn make_batch(values: &[i64]) -> RecordBatch {
    let array = Int64Array::from(values.to_vec());
    RecordBatch::try_new(test_schema(), vec![Arc::new(array)]).expect("valid test batch")
}

struct FakeSource {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
    observed_batch_size: Arc<AtomicUsize>,
}

impl FakeSource {
    fn new(batches: Vec<RecordBatch>) -> (Self, Arc<AtomicUsize>) {
        let observed_batch_size = Arc::new(AtomicUsize::new(0));
        let source = Self {
            schema: test_schema(),
            batches,
            observed_batch_size: Arc::clone(&observed_batch_size),
        };
        (source, observed_batch_size)
    }
}

#[async_trait]
impl Source for FakeSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, options: ExtractOptions) -> Result<RecordBatchStream> {
        self.observed_batch_size
            .store(options.batch_size, Ordering::SeqCst);
        let items: Vec<Result<RecordBatch>> = self.batches.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(items)))
    }
}

#[tokio::test]
async fn streams_multiple_batches_and_returns_summary() {
    let b1 = make_batch(&[1, 2]);
    let b2 = make_batch(&[3, 4, 5]);
    let b3 = make_batch(&[6]);
    let (source, observed_batch_size) = FakeSource::new(vec![b1.clone(), b2.clone(), b3.clone()]);
    let (sink, sink_state) = FakeSink::new();

    let config = PipelineConfig {
        batch_size: 1_024,
        buffer_size: 2,
        ..Default::default()
    };
    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("pipeline should succeed");

    assert_eq!(observed_batch_size.load(Ordering::SeqCst), 1_024);
    assert_eq!(summary.rows_transferred, 6);
    assert_eq!(summary.batches_processed, 3);
    assert!(sink_state.finished.load(Ordering::SeqCst));

    let received = sink_state.received.lock().unwrap();
    assert_eq!(received.len(), 3);
    assert_eq!(received[0], b1);
    assert_eq!(received[1], b2);
    assert_eq!(received[2], b3);
}

#[tokio::test]
async fn empty_source_completes_with_zero_counts_and_finishes_sink() {
    let (source, _) = FakeSource::new(vec![]);
    let (sink, sink_state) = FakeSink::new();

    let summary = Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect("empty pipeline should succeed");

    assert_eq!(summary.rows_transferred, 0);
    assert_eq!(summary.batches_processed, 0);
    assert!(sink_state.finished.load(Ordering::SeqCst));
    assert!(sink_state.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejects_zero_batch_size() {
    let (source, _) = FakeSource::new(vec![]);
    let (sink, sink_state) = FakeSink::new();

    let config = PipelineConfig {
        batch_size: 0,
        buffer_size: 2,
        ..Default::default()
    };
    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("zero batch_size should fail");

    assert!(
        matches!(err, Error::Config(_)),
        "expected Error::Config, got {err:?}"
    );
    assert!(!sink_state.finished.load(Ordering::SeqCst));
}

#[tokio::test]
async fn rejects_zero_buffer_size() {
    let (source, _) = FakeSource::new(vec![]);
    let (sink, sink_state) = FakeSink::new();

    let config = PipelineConfig {
        batch_size: 100,
        buffer_size: 0,
        ..Default::default()
    };
    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("zero buffer_size should fail");

    assert!(
        matches!(err, Error::Config(_)),
        "expected Error::Config, got {err:?}"
    );
    assert!(!sink_state.finished.load(Ordering::SeqCst));
}

struct CountingSource {
    total_batches: usize,
    emitted: Arc<AtomicUsize>,
}

#[async_trait]
impl Source for CountingSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(test_schema())
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let total = self.total_batches;
        let emitted = Arc::clone(&self.emitted);
        let s = stream::unfold(0usize, move |idx| {
            let emitted = Arc::clone(&emitted);
            async move {
                if idx >= total {
                    return None;
                }
                emitted.fetch_add(1, Ordering::SeqCst);
                let batch = make_batch(&[idx as i64]);
                Some((Ok(batch), idx + 1))
            }
        });
        Ok(Box::pin(s))
    }
}

struct BlockingFirstBatchSink {
    entered: Option<oneshot::Sender<()>>,
    release: Arc<Notify>,
    received_count: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
}

#[async_trait]
impl Sink for BlockingFirstBatchSink {
    async fn write_batch(&mut self, _batch: RecordBatch) -> Result<()> {
        if let Some(tx) = self.entered.take() {
            let _ = tx.send(());
            self.release.notified().await;
        }
        self.received_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.finished.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn applies_backpressure_when_sink_is_slow() {
    let emitted = Arc::new(AtomicUsize::new(0));
    let received_count = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = oneshot::channel();
    let release = Arc::new(Notify::new());

    let source = CountingSource {
        total_batches: 10,
        emitted: Arc::clone(&emitted),
    };
    let sink = BlockingFirstBatchSink {
        entered: Some(entered_tx),
        release: Arc::clone(&release),
        received_count: Arc::clone(&received_count),
        finished: Arc::clone(&finished),
    };

    let config = PipelineConfig {
        batch_size: 1,
        buffer_size: 2,
        ..Default::default()
    };
    let handle = tokio::spawn(Pipeline::new(Box::new(source), Box::new(sink), config).run());

    // Wait until the sink is actively blocked inside write_batch on batch 0.
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("sink should receive first batch")
        .expect("entered channel should not close");

    // Wait until the producer has filled the bounded channel (1 in sink + 2 buffered).
    tokio::time::timeout(Duration::from_secs(2), async {
        while emitted.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("producer should fill bounded channel while sink is blocked");

    // Yield briefly and confirm backpressure prevents emitting past 1 (in sink) + buffer_size (2).
    tokio::time::sleep(Duration::from_millis(20)).await;

    let emitted_while_blocked = emitted.load(Ordering::SeqCst);
    assert_eq!(
        emitted_while_blocked, 3,
        "expected strict backpressure (1 in sink + 2 buffered = 3 emitted), got {emitted_while_blocked}"
    );
    assert_eq!(received_count.load(Ordering::SeqCst), 0);

    // Unblock sink and verify full completion.
    release.notify_one();

    let summary = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("pipeline should complete after sink unblocks")
        .expect("pipeline task should not panic")
        .expect("pipeline should succeed");

    assert_eq!(summary.batches_processed, 10);
    assert_eq!(summary.rows_transferred, 10);
    assert_eq!(received_count.load(Ordering::SeqCst), 10);
    assert!(finished.load(Ordering::SeqCst));
}

struct FailingSource {
    good_batches: Vec<RecordBatch>,
    error_message: &'static str,
}

#[async_trait]
impl Source for FailingSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(test_schema())
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let mut items: Vec<Result<RecordBatch>> =
            self.good_batches.iter().cloned().map(Ok).collect();
        items.push(Err(Error::source(TestError(self.error_message))));
        Ok(Box::pin(stream::iter(items)))
    }
}

#[tokio::test]
async fn mid_stream_source_error_propagates_and_skips_sink_finish() {
    let source = FailingSource {
        good_batches: vec![make_batch(&[1, 2]), make_batch(&[3, 4])],
        error_message: "connection reset mid-stream",
    };
    let (sink, sink_state) = FakeSink::new();

    let err = Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect_err("mid-stream source error should fail pipeline");

    assert!(
        matches!(err, Error::Source(_)),
        "expected Error::Source, got {err:?}"
    );
    assert!(
        err.to_string().contains("connection reset mid-stream"),
        "unexpected error message: {err}"
    );
    assert!(
        !sink_state.finished.load(Ordering::SeqCst),
        "Sink::finish() must not be called when Source fails mid-stream"
    );
}

struct StallingAfterNSource {
    ready_batches: usize,
    stream_dropped: Arc<AtomicBool>,
}

#[async_trait]
impl Source for StallingAfterNSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(test_schema())
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let ready = self.ready_batches;
        let guard = DropGuard(Arc::clone(&self.stream_dropped));
        let s = stream::unfold((0usize, guard), move |(idx, guard)| async move {
            if idx < ready {
                let batch = make_batch(&[idx as i64]);
                Some((Ok(batch), (idx + 1, guard)))
            } else {
                // Simulate a stalled external source; keep `guard` alive across the await.
                let _keep_alive = guard;
                std::future::pending::<()>().await;
                None
            }
        });
        Ok(Box::pin(s))
    }
}

struct FailOnBatchSink {
    fail_on_batch: usize,
    seen: usize,
    finished: Arc<AtomicBool>,
}

#[async_trait]
impl Sink for FailOnBatchSink {
    async fn write_batch(&mut self, _batch: RecordBatch) -> Result<()> {
        self.seen += 1;
        if self.seen == self.fail_on_batch {
            return Err(Error::sink(TestError("disk full")));
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.finished.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn mid_stream_sink_error_propagates_and_cancels_producer_without_leaking() {
    let stream_dropped = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));

    let source = StallingAfterNSource {
        ready_batches: 2,
        stream_dropped: Arc::clone(&stream_dropped),
    };
    let sink = FailOnBatchSink {
        fail_on_batch: 2,
        seen: 0,
        finished: Arc::clone(&finished),
    };

    let config = PipelineConfig {
        batch_size: 1,
        buffer_size: 1,
        ..Default::default()
    };
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        Pipeline::new(Box::new(source), Box::new(sink), config).run(),
    )
    .await
    .expect("pipeline must not hang on mid-stream sink error")
    .expect_err("mid-stream sink error should fail pipeline");

    assert!(
        matches!(err, Error::Sink(_)),
        "expected Error::Sink, got {err:?}"
    );
    assert!(
        err.to_string().contains("disk full"),
        "unexpected error message: {err}"
    );
    assert!(!finished.load(Ordering::SeqCst));
    assert!(
        stream_dropped.load(Ordering::SeqCst),
        "producer task and source stream must be cancelled and dropped before run() returns"
    );
}

struct FailOnFinishSink;

#[async_trait]
impl Sink for FailOnFinishSink {
    async fn write_batch(&mut self, _batch: RecordBatch) -> Result<()> {
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        Err(Error::sink(TestError("commit failed")))
    }
}

#[tokio::test]
async fn sink_finish_error_propagates() {
    let (source, _) = FakeSource::new(vec![make_batch(&[1, 2])]);
    let err = Pipeline::new(
        Box::new(source),
        Box::new(FailOnFinishSink),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect_err("finish error should fail pipeline");

    assert!(
        matches!(err, Error::Sink(_)),
        "expected Error::Sink, got {err:?}"
    );
    assert!(err.to_string().contains("commit failed"));
}

struct InMemoryStateStore {
    entries: Mutex<HashMap<String, Cursor>>,
}

#[async_trait]
impl StateStore for InMemoryStateStore {
    async fn get(&self, pipeline_id: &str) -> Result<Option<Cursor>> {
        Ok(self.entries.lock().unwrap().get(pipeline_id).cloned())
    }

    async fn set(&self, cursor: &Cursor) -> Result<()> {
        self.entries
            .lock()
            .unwrap()
            .insert(cursor.pipeline_id.clone(), cursor.clone());
        Ok(())
    }
}

struct InMemoryConnector {
    batches: Vec<RecordBatch>,
    sink_state: Arc<SinkState>,
}

#[async_trait]
impl Connector for InMemoryConnector {
    fn name(&self) -> &str {
        "in_memory"
    }

    async fn source(&self) -> Result<Option<Box<dyn Source>>> {
        let (src, _) = FakeSource::new(self.batches.clone());
        Ok(Some(Box::new(src)))
    }

    async fn sink(&self) -> Result<Option<Box<dyn Sink>>> {
        Ok(Some(Box::new(FakeSink {
            state: Arc::clone(&self.sink_state),
        })))
    }
}

#[tokio::test]
async fn core_traits_are_object_safe_for_dynamic_dispatch() {
    let sink_state = Arc::new(SinkState::default());
    let connector: Box<dyn Connector> = Box::new(InMemoryConnector {
        batches: vec![make_batch(&[10, 20])],
        sink_state: Arc::clone(&sink_state),
    });

    assert_eq!(connector.name(), "in_memory");
    let source: Box<dyn Source> = connector.source().await.unwrap().expect("source");
    let sink: Box<dyn Sink> = connector.sink().await.unwrap().expect("sink");

    let schema = source.schema().await.expect("schema");
    assert_eq!(schema.fields().len(), 1);
    assert_eq!(schema.field(0).name(), "id");

    let summary = Pipeline::new(source, sink, PipelineConfig::default())
        .run()
        .await
        .expect("pipeline via dyn connector should succeed");
    assert_eq!(summary.rows_transferred, 2);
    assert_eq!(summary.batches_processed, 1);

    let store: Box<dyn StateStore> = Box::new(InMemoryStateStore {
        entries: Mutex::new(HashMap::new()),
    });
    assert_eq!(store.get("orders").await.unwrap(), None);

    let cursor = Cursor {
        pipeline_id: "orders".to_string(),
        last_extracted_at: Utc::now(),
        cursor_value: Some(json!(20)),
    };
    store.set(&cursor).await.unwrap();
    assert_eq!(store.get("orders").await.unwrap(), Some(cursor));
}

#[test]
fn pipeline_config_validate_checks_bounds_metadata_and_state() {
    // Valid default config
    assert!(PipelineConfig::default().validate().is_ok());

    // Disabled metadata/state with invalid-looking fields are ignored
    let disabled_cfg = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: false,
            tags: BTreeMap::from([(String::new(), "v".to_string())]),
            ..Default::default()
        },
        state: StateConfig {
            enabled: false,
            pipeline_id: Some("   ".to_string()),
            cursor_column: Some(String::new()),
            backend: StateBackend::default(),
        },
        ..Default::default()
    };
    assert!(disabled_cfg.validate().is_ok());

    // Valid active metadata + state
    let valid_active = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: true,
            include_run_id: true,
            tags: BTreeMap::from([("env".to_string(), "prod".to_string())]),
        },
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };
    assert!(valid_active.validate().is_ok());

    // Invalid bounds
    let zero_batch = PipelineConfig {
        batch_size: 0,
        ..Default::default()
    };
    assert!(matches!(zero_batch.validate(), Err(Error::Config(_))));

    let zero_buffer = PipelineConfig {
        buffer_size: 0,
        ..Default::default()
    };
    assert!(matches!(zero_buffer.validate(), Err(Error::Config(_))));

    // Invalid extraction metadata tags
    for bad_meta in [
        ExtractionMetadataConfig {
            enabled: true,
            tags: BTreeMap::from([(String::new(), "v".to_string())]),
            ..Default::default()
        },
        ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: true,
            include_run_id: false,
            tags: BTreeMap::from([(EXTRACTED_AT_COLUMN.to_string(), "override".to_string())]),
        },
        ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: false,
            include_run_id: true,
            tags: BTreeMap::from([(RUN_ID_COLUMN.to_string(), "override".to_string())]),
        },
    ] {
        let cfg = PipelineConfig {
            extraction_metadata: bad_meta,
            ..Default::default()
        };
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
    }

    // Invalid state configs
    for bad_state in [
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
        StateConfig::enabled("orders").with_cursor_column("   "),
    ] {
        let cfg = PipelineConfig {
            state: bad_state,
            ..Default::default()
        };
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
    }
}

#[test]
fn pipeline_config_check_schema_enforces_metadata_before_cursor() {
    let colliding_schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, true),
    ]);
    let clean_schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("flag", DataType::Boolean, false),
    ]);

    // Collision + missing cursor_column -> SchemaCollision takes precedence
    let both_bad_missing = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("missing"),
        ..Default::default()
    };
    assert!(matches!(
        both_bad_missing.check_schema(&colliding_schema),
        Err(Error::SchemaCollision { ref column }) if column == RUN_ID_COLUMN
    ));

    // Collision + unsupported cursor_column -> SchemaCollision takes precedence
    let both_bad_type = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };
    let colliding_bool_schema = Schema::new(vec![
        Field::new("id", DataType::Boolean, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, true),
    ]);
    assert!(matches!(
        both_bad_type.check_schema(&colliding_bool_schema),
        Err(Error::SchemaCollision { ref column }) if column == RUN_ID_COLUMN
    ));

    // Clean schema with missing or unsupported cursor_column -> Config error
    let missing_cursor = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("missing"),
        ..Default::default()
    };
    assert!(matches!(
        missing_cursor.check_schema(&clean_schema),
        Err(Error::Config(_))
    ));

    let unsupported_cursor = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("flag"),
        ..Default::default()
    };
    assert!(matches!(
        unsupported_cursor.check_schema(&clean_schema),
        Err(Error::Config(_))
    ));

    // Clean schema with valid cursor_column -> Ok
    let valid = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };
    assert!(valid.check_schema(&clean_schema).is_ok());

    // Inactive metadata and state ignore colliding/missing columns
    assert!(PipelineConfig::default().check_schema(&colliding_schema).is_ok());
    let inactive_with_bad_fields = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: false,
            tags: BTreeMap::from([("id".to_string(), "x".to_string())]),
            ..Default::default()
        },
        state: StateConfig::none().with_cursor_column("missing"),
        ..Default::default()
    };
    assert!(inactive_with_bad_fields.check_schema(&clean_schema).is_ok());
}

struct TrackingValidationSource {
    schema: SchemaRef,
    static_schema: bool,
    schema_calls: Arc<AtomicUsize>,
    extract_calls: Arc<AtomicUsize>,
}

impl TrackingValidationSource {
    fn static_with(schema: SchemaRef) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let schema_calls = Arc::new(AtomicUsize::new(0));
        let extract_calls = Arc::new(AtomicUsize::new(0));
        let source = Self {
            schema,
            static_schema: true,
            schema_calls: Arc::clone(&schema_calls),
            extract_calls: Arc::clone(&extract_calls),
        };
        (source, schema_calls, extract_calls)
    }

    fn dynamic() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let schema_calls = Arc::new(AtomicUsize::new(0));
        let extract_calls = Arc::new(AtomicUsize::new(0));
        let source = Self {
            schema: test_schema(),
            static_schema: false,
            schema_calls: Arc::clone(&schema_calls),
            extract_calls: Arc::clone(&extract_calls),
        };
        (source, schema_calls, extract_calls)
    }
}

#[async_trait]
impl Source for TrackingValidationSource {
    fn has_static_schema(&self) -> bool {
        self.static_schema
    }

    async fn schema(&self) -> Result<SchemaRef> {
        self.schema_calls.fetch_add(1, Ordering::SeqCst);
        if !self.static_schema {
            panic!("schema() must not be called for dynamic-schema Source");
        }
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        self.extract_calls.fetch_add(1, Ordering::SeqCst);
        panic!("extract() must not be called during validate()");
    }
}

#[tokio::test]
async fn validate_source_and_pipeline_validate_handle_static_and_dynamic_sources() {
    // 1. Static source with default config (metadata & cursor disabled)
    let (src1, schema_calls1, extract_calls1) =
        TrackingValidationSource::static_with(test_schema());
    let (sink1, sink_state1) = FakeSink::new();
    let spy1 = Arc::new(SpyStateStore::default());
    let p1 = Pipeline::new(Box::new(src1), Box::new(sink1), PipelineConfig::default())
        .with_state_store(Arc::clone(&spy1) as Arc<dyn StateStore>);
    let out1 = p1.validate().await.expect("static default validate should succeed");
    assert_eq!(out1, Some(test_schema()));
    assert_eq!(schema_calls1.load(Ordering::SeqCst), 1);
    assert_eq!(extract_calls1.load(Ordering::SeqCst), 0);
    assert!(!sink_state1.finished.load(Ordering::SeqCst));
    assert_eq!(spy1.get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spy1.set_calls.load(Ordering::SeqCst), 0);

    // 2. Static source with active metadata & cursor via validate_source
    let active_cfg = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };
    let (src2, schema_calls2, extract_calls2) =
        TrackingValidationSource::static_with(test_schema());
    let out2 = active_cfg
        .validate_source(&src2)
        .await
        .expect("static active validate_source should succeed");
    assert_eq!(out2, Some(test_schema()));
    assert_eq!(schema_calls2.load(Ordering::SeqCst), 1);
    assert_eq!(extract_calls2.load(Ordering::SeqCst), 0);

    // 3. Invalid static config fails before calling source.schema()
    let bad_cfg = PipelineConfig {
        batch_size: 0,
        ..Default::default()
    };
    let (src3, schema_calls3, extract_calls3) =
        TrackingValidationSource::static_with(test_schema());
    let err3 = bad_cfg
        .validate_source(&src3)
        .await
        .expect_err("zero batch_size must fail");
    assert!(matches!(err3, Error::Config(_)));
    assert_eq!(schema_calls3.load(Ordering::SeqCst), 0);
    assert_eq!(extract_calls3.load(Ordering::SeqCst), 0);

    // 4. Static source with metadata collision + invalid cursor returns SchemaCollision
    let colliding_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, true),
    ]));
    let collision_cfg = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("missing"),
        ..Default::default()
    };
    let (src4, schema_calls4, _) = TrackingValidationSource::static_with(colliding_schema);
    let err4 = collision_cfg
        .validate_source(&src4)
        .await
        .expect_err("collision must fail");
    assert!(
        matches!(err4, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected SchemaCollision, got {err4:?}"
    );
    assert_eq!(schema_calls4.load(Ordering::SeqCst), 1);

    // 5. Dynamic source skips schema() and extract() and returns Ok(None)
    let (dyn_src, dyn_schema_calls, dyn_extract_calls) = TrackingValidationSource::dynamic();
    let (dyn_sink, dyn_sink_state) = FakeSink::new();
    let dyn_pipeline = Pipeline::new(Box::new(dyn_src), Box::new(dyn_sink), active_cfg.clone());
    let dyn_out = dyn_pipeline
        .validate()
        .await
        .expect("dynamic validate should succeed");
    assert_eq!(dyn_out, None);
    assert_eq!(dyn_schema_calls.load(Ordering::SeqCst), 0);
    assert_eq!(dyn_extract_calls.load(Ordering::SeqCst), 0);
    assert!(!dyn_sink_state.finished.load(Ordering::SeqCst));

    let (dyn_src2, dyn_schema_calls2, dyn_extract_calls2) = TrackingValidationSource::dynamic();
    assert_eq!(active_cfg.validate_source(&dyn_src2).await.unwrap(), None);
    assert_eq!(dyn_schema_calls2.load(Ordering::SeqCst), 0);
    assert_eq!(dyn_extract_calls2.load(Ordering::SeqCst), 0);

    // 6. Dynamic source still rejects invalid static config
    let bad_dyn_buffer = PipelineConfig {
        buffer_size: 0,
        ..Default::default()
    };
    let (dyn_src3, dyn_schema_calls3, _) = TrackingValidationSource::dynamic();
    assert!(matches!(
        bad_dyn_buffer.validate_source(&dyn_src3).await,
        Err(Error::Config(_))
    ));
    assert_eq!(dyn_schema_calls3.load(Ordering::SeqCst), 0);

    let bad_dyn_meta = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            tags: BTreeMap::from([(String::new(), "v".to_string())]),
            ..Default::default()
        },
        ..Default::default()
    };
    let (dyn_src4, dyn_schema_calls4, _) = TrackingValidationSource::dynamic();
    assert!(matches!(
        bad_dyn_meta.validate_source(&dyn_src4).await,
        Err(Error::Config(_))
    ));
    assert_eq!(dyn_schema_calls4.load(Ordering::SeqCst), 0);
}
