mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow_array::{Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use chrono::Utc;
use common::{DropGuard, FakeSink, SinkState, TestError};
use futures_util::stream;
use serde_json::json;
use tippet_core::{
    Connector, Cursor, Error, ExtractOptions, ExtractionMetadataConfig, Pipeline, PipelineConfig,
    RUN_ID_COLUMN, RecordBatchStream, Result, Sink, Source, StateBackend, StateConfig, StateStore,
    async_trait,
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

struct DynamicValidateSource {
    schema_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Source for DynamicValidateSource {
    fn has_static_schema(&self) -> bool {
        false
    }

    async fn schema(&self) -> Result<SchemaRef> {
        self.schema_calls.fetch_add(1, Ordering::SeqCst);
        panic!("schema() must not be called for dynamic-schema Source")
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        panic!("extract() must not be called during validation")
    }
}

struct CountingSchemaSource {
    schema: SchemaRef,
    schema_calls: Arc<AtomicUsize>,
    extract_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Source for CountingSchemaSource {
    async fn schema(&self) -> Result<SchemaRef> {
        self.schema_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        self.extract_calls.fetch_add(1, Ordering::SeqCst);
        panic!("extract() must not be called during validation")
    }
}

#[test]
fn pipeline_config_validate_checks_static_invariants() {
    assert!(PipelineConfig::default().validate().is_ok());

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

    let bad_meta = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            tags: std::collections::BTreeMap::from([(String::new(), "v".to_string())]),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(matches!(bad_meta.validate(), Err(Error::Config(_))));

    let bad_state = PipelineConfig {
        state: StateConfig {
            enabled: true,
            pipeline_id: Some("   ".to_string()),
            cursor_column: None,
            backend: StateBackend::default(),
        },
        ..Default::default()
    };
    assert!(matches!(bad_state.validate(), Err(Error::Config(_))));
}

#[tokio::test]
async fn pipeline_config_validate_source_respects_has_static_schema_and_checks_precedence() {
    // 1. Dynamic source: validate_source returns Ok(None) without calling schema()
    let dyn_schema_calls = Arc::new(AtomicUsize::new(0));
    let dyn_source = DynamicValidateSource {
        schema_calls: Arc::clone(&dyn_schema_calls),
    };
    let dyn_config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("deferred_col"),
        ..Default::default()
    };
    let result = dyn_config
        .validate_source(&dyn_source)
        .await
        .expect("dynamic source validation should succeed without schema");
    assert_eq!(result, None);
    assert_eq!(dyn_schema_calls.load(Ordering::SeqCst), 0);

    // 2. Dynamic source still rejects invalid static config upfront
    let bad_dyn_config = PipelineConfig {
        batch_size: 0,
        ..Default::default()
    };
    assert!(matches!(
        bad_dyn_config.validate_source(&dyn_source).await,
        Err(Error::Config(_))
    ));
    assert_eq!(dyn_schema_calls.load(Ordering::SeqCst), 0);

    // 3. Static source: returns Some(schema) without calling extract()
    let schema_calls = Arc::new(AtomicUsize::new(0));
    let extract_calls = Arc::new(AtomicUsize::new(0));
    let static_source = CountingSchemaSource {
        schema: test_schema(),
        schema_calls: Arc::clone(&schema_calls),
        extract_calls: Arc::clone(&extract_calls),
    };
    let valid_cfg = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };
    let returned = valid_cfg
        .validate_source(&static_source)
        .await
        .expect("static source validation should succeed")
        .expect("static source should return schema");
    assert_eq!(returned, test_schema());
    assert_eq!(schema_calls.load(Ordering::SeqCst), 1);
    assert_eq!(extract_calls.load(Ordering::SeqCst), 0);

    // 4. Static source with invalid config does not call schema()
    let calls_before = schema_calls.load(Ordering::SeqCst);
    assert!(matches!(
        bad_dyn_config.validate_source(&static_source).await,
        Err(Error::Config(_))
    ));
    assert_eq!(schema_calls.load(Ordering::SeqCst), calls_before);

    // 5. Static source: metadata collision takes precedence over cursor error
    let colliding_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, true),
    ]));
    let colliding_source = CountingSchemaSource {
        schema: colliding_schema,
        schema_calls: Arc::new(AtomicUsize::new(0)),
        extract_calls: Arc::new(AtomicUsize::new(0)),
    };
    let precedence_cfg = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("missing_cursor"),
        ..Default::default()
    };
    let err = precedence_cfg
        .validate_source(&colliding_source)
        .await
        .expect_err("metadata collision should fail before cursor error");
    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision for '{RUN_ID_COLUMN}', got {err:?}"
    );
}
