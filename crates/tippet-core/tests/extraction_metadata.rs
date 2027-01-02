mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arrow_array::{Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use chrono::Utc;
use common::{FakeSink, id_name_schema as source_schema, make_id_name_batch as make_batch};
use futures_util::stream;
use tippet_core::{
    EXTRACTED_AT_COLUMN, Error, ExtractOptions, ExtractionMetadataConfig, Pipeline, PipelineConfig,
    RUN_ID_COLUMN, RecordBatchStream, Result, Source, async_trait,
};
use uuid::Uuid;

struct FakeSource {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
    extract_called: Arc<AtomicBool>,
}

impl FakeSource {
    fn new(schema: SchemaRef, batches: Vec<RecordBatch>) -> Self {
        Self {
            schema,
            batches,
            extract_called: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_tracking(schema: SchemaRef, batches: Vec<RecordBatch>) -> (Self, Arc<AtomicBool>) {
        let extract_called = Arc::new(AtomicBool::new(false));
        let source = Self {
            schema,
            batches,
            extract_called: Arc::clone(&extract_called),
        };
        (source, extract_called)
    }
}

#[async_trait]
impl Source for FakeSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        self.extract_called.store(true, Ordering::SeqCst);
        let items: Vec<Result<RecordBatch>> = self.batches.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(items)))
    }
}

#[tokio::test]
async fn disabled_extraction_metadata_passes_batches_and_schema_through_verbatim() {
    let b1 = make_batch(&[1, 2], &[Some("alice"), None]);
    let b2 = make_batch(&[3], &[Some("bob")]);

    let mut config = PipelineConfig::default();
    assert!(!config.extraction_metadata.enabled);
    // Even if tags are populated while disabled, nothing should be appended.
    config.extraction_metadata = ExtractionMetadataConfig {
        enabled: false,
        tags: BTreeMap::from([("env".to_string(), "prod".to_string())]),
        ..Default::default()
    };

    let source = FakeSource::new(source_schema(), vec![b1.clone(), b2.clone()]);
    let (sink, sink_state) = FakeSink::new();

    let summary = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("pipeline should succeed");

    assert_eq!(summary.rows_transferred, 3);
    assert_eq!(summary.batches_processed, 2);
    assert!(sink_state.finished.load(Ordering::SeqCst));

    let received = sink_state.received.lock().unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0], b1);
    assert_eq!(received[1], b2);
    assert_eq!(received[0].schema(), source_schema());
}

struct DelayedSource {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
    delay_between_batches: Duration,
}

#[async_trait]
impl Source for DelayedSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let batches = self.batches.clone();
        let delay = self.delay_between_batches;
        let s = stream::unfold((0usize, batches), move |(idx, batches)| async move {
            if idx >= batches.len() {
                return None;
            }
            if idx > 0 {
                tokio::time::sleep(delay).await;
            }
            let batch = batches[idx].clone();
            Some((Ok(batch), (idx + 1, batches)))
        });
        Ok(Box::pin(s))
    }
}

#[tokio::test]
async fn standard_metadata_stamps_consistent_timestamp_and_run_id_preserving_source_columns() {
    let b1 = make_batch(&[10, 20], &[Some("alice"), None]);
    let b2 = make_batch(&[], &[]);
    let b3 = make_batch(&[30], &[Some("charlie")]);

    let source = DelayedSource {
        schema: source_schema(),
        batches: vec![b1.clone(), b2.clone(), b3.clone()],
        delay_between_batches: Duration::from_millis(15),
    };
    let (sink, sink_state) = FakeSink::new();

    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        ..Default::default()
    };

    let before_us = Utc::now().timestamp_micros();
    let summary = Pipeline::new(Box::new(source), Box::new(sink), config.clone())
        .run()
        .await
        .expect("pipeline with standard metadata should succeed");
    let after_us = Utc::now().timestamp_micros();

    assert_eq!(summary.rows_transferred, 3);
    assert_eq!(summary.batches_processed, 3);
    assert!(sink_state.finished.load(Ordering::SeqCst));

    let mut run_ts: Option<i64> = None;
    let mut run_id_str: Option<String> = None;

    {
        let received = sink_state.received.lock().unwrap();
        assert_eq!(received.len(), 3);

        let expected_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new(
                EXTRACTED_AT_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
        ]));

        for (batch, orig) in received.iter().zip([&b1, &b2, &b3]) {
            assert_eq!(batch.schema(), expected_schema);
            // Source columns untouched
            assert_eq!(batch.column(0).as_ref(), orig.column(0).as_ref());
            assert_eq!(batch.column(1).as_ref(), orig.column(1).as_ref());

            let ts_col = batch
                .column(2)
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .expect("_tippet_extracted_at must be TimestampMicrosecondArray");
            let id_col = batch
                .column(3)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("_tippet_run_id must be StringArray");

            assert_eq!(ts_col.len(), orig.num_rows());
            assert_eq!(id_col.len(), orig.num_rows());

            for row in 0..batch.num_rows() {
                let ts = ts_col.value(row);
                assert!(
                    ts >= before_us && ts <= after_us,
                    "extracted_at {ts} outside [{before_us}, {after_us}]"
                );
                match run_ts {
                    Some(prev) => assert_eq!(
                        ts, prev,
                        "_tippet_extracted_at must be identical across all rows and batches"
                    ),
                    None => run_ts = Some(ts),
                }

                let rid = id_col.value(row);
                let parsed = Uuid::parse_str(rid).expect("_tippet_run_id must be a valid UUID");
                assert_eq!(parsed.get_version_num(), 4);
                match &run_id_str {
                    Some(prev) => assert_eq!(
                        rid, prev,
                        "_tippet_run_id must be identical across all rows and batches"
                    ),
                    None => run_id_str = Some(rid.to_string()),
                }
            }
        }
    }

    // A second run must generate a distinct _tippet_run_id.
    let source2 = FakeSource::new(source_schema(), vec![make_batch(&[1], &[Some("x")])]);
    let (sink2, sink_state2) = FakeSink::new();
    Pipeline::new(Box::new(source2), Box::new(sink2), config)
        .run()
        .await
        .expect("second run should succeed");
    let received2 = sink_state2.received.lock().unwrap();
    let second_run_id = received2[0]
        .column(3)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0);
    assert_ne!(Some(second_run_id), run_id_str.as_deref());
}

#[tokio::test]
async fn static_tags_are_appended_in_sorted_order_after_standard_columns() {
    let b1 = make_batch(&[1, 2], &[Some("alice"), Some("bob")]);
    let b2 = make_batch(&[3], &[None]);

    let mut tags = BTreeMap::new();
    tags.insert("source_system".to_string(), "erp".to_string());
    tags.insert("env".to_string(), "prod".to_string());

    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: true,
            include_run_id: true,
            tags,
        },
        ..Default::default()
    };

    let source = FakeSource::new(source_schema(), vec![b1.clone(), b2.clone()]);
    let (sink, sink_state) = FakeSink::new();

    Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("pipeline with static tags should succeed");

    {
        let received = sink_state.received.lock().unwrap();
        assert_eq!(received.len(), 2);

        let schema = received[0].schema();
        let field_names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(
            field_names,
            vec![
                "id",
                "name",
                EXTRACTED_AT_COLUMN,
                RUN_ID_COLUMN,
                "env",
                "source_system",
            ]
        );

        for (batch, orig) in received.iter().zip([&b1, &b2]) {
            assert_eq!(batch.column(0).as_ref(), orig.column(0).as_ref());
            assert_eq!(batch.column(1).as_ref(), orig.column(1).as_ref());

            let env_col = batch
                .column(4)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("env tag column must be StringArray");
            let sys_col = batch
                .column(5)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("source_system tag column must be StringArray");

            assert!(!batch.schema().field(4).is_nullable());
            assert!(!batch.schema().field(5).is_nullable());

            for row in 0..batch.num_rows() {
                assert_eq!(env_col.value(row), "prod");
                assert_eq!(sys_col.value(row), "erp");
            }
        }
    }

    // Also verify tags-only mode (standard columns disabled).
    let tags_only_config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: false,
            include_run_id: false,
            tags: BTreeMap::from([("region".to_string(), "us-west".to_string())]),
        },
        ..Default::default()
    };
    let source2 = FakeSource::new(source_schema(), vec![make_batch(&[42], &[Some("z")])]);
    let (sink2, sink_state2) = FakeSink::new();
    Pipeline::new(Box::new(source2), Box::new(sink2), tags_only_config)
        .run()
        .await
        .expect("tags-only pipeline should succeed");

    let received2 = sink_state2.received.lock().unwrap();
    let schema2 = received2[0].schema();
    let names2: Vec<&str> = schema2.fields().iter().map(|f| f.name().as_str()).collect();
    assert_eq!(names2, vec!["id", "name", "region"]);
    let region_col = received2[0]
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(region_col.value(0), "us-west");
}

#[tokio::test]
async fn rejects_invalid_static_tag_configuration() {
    let invalid_configs = [
        ExtractionMetadataConfig {
            enabled: true,
            tags: BTreeMap::from([(String::new(), "value".to_string())]),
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
    ];

    for meta_cfg in invalid_configs {
        let source = FakeSource::new(source_schema(), vec![make_batch(&[1], &[Some("a")])]);
        let (sink, sink_state) = FakeSink::new();
        let config = PipelineConfig {
            extraction_metadata: meta_cfg,
            ..Default::default()
        };

        let err = Pipeline::new(Box::new(source), Box::new(sink), config)
            .run()
            .await
            .expect_err("invalid tag configuration should fail");

        assert!(
            matches!(err, Error::Config(_)),
            "expected Error::Config, got {err:?}"
        );
        assert!(sink_state.received.lock().unwrap().is_empty());
        assert!(!sink_state.finished.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn schema_collision_with_standard_or_tag_column_fails_fast_before_writing() {
    // 1. Source already has `_tippet_extracted_at`
    let schema_extracted_at = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(EXTRACTED_AT_COLUMN, DataType::Utf8, true),
    ]));
    let batch_extracted_at = RecordBatch::try_new(
        Arc::clone(&schema_extracted_at),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![Some("existing")])),
        ],
    )
    .unwrap();

    // 2. Source already has `_tippet_run_id`
    let schema_run_id = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, true),
    ]));
    let batch_run_id = RecordBatch::try_new(
        Arc::clone(&schema_run_id),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![Some("existing")])),
        ],
    )
    .unwrap();

    // 3. Static tag collides with existing source column `name`
    let cases = vec![
        (
            schema_extracted_at,
            batch_extracted_at,
            ExtractionMetadataConfig::standard(),
            EXTRACTED_AT_COLUMN,
        ),
        (
            schema_run_id,
            batch_run_id,
            ExtractionMetadataConfig::standard(),
            RUN_ID_COLUMN,
        ),
        (
            source_schema(),
            make_batch(&[1], &[Some("alice")]),
            ExtractionMetadataConfig {
                enabled: true,
                include_extracted_at: true,
                include_run_id: true,
                tags: BTreeMap::from([("name".to_string(), "static_override".to_string())]),
            },
            "name",
        ),
    ];

    for (schema, batch, meta_cfg, colliding_col) in cases {
        let (source, extract_called) = FakeSource::with_tracking(schema, vec![batch]);
        let (sink, sink_state) = FakeSink::new();
        let config = PipelineConfig {
            extraction_metadata: meta_cfg,
            ..Default::default()
        };

        let err = Pipeline::new(Box::new(source), Box::new(sink), config)
            .run()
            .await
            .expect_err("schema collision must fail pipeline");

        assert!(
            matches!(err, Error::SchemaCollision { ref column } if column == colliding_col),
            "expected Error::SchemaCollision for '{colliding_col}', got {err:?}"
        );
        assert!(
            err.to_string().contains(colliding_col),
            "error message should name colliding column '{colliding_col}': {err}"
        );
        assert!(
            !extract_called.load(Ordering::SeqCst),
            "extract() should not be called when Source::schema() already collides"
        );
        assert!(sink_state.received.lock().unwrap().is_empty());
        assert!(!sink_state.finished.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn batch_schema_collision_not_in_advertised_schema_still_fails_before_writing() {
    // Source advertises clean schema, but emits a batch containing `_tippet_run_id`.
    let colliding_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
    ]));
    let colliding_batch = RecordBatch::try_new(
        colliding_schema,
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec!["oops"])),
        ],
    )
    .unwrap();

    let source = FakeSource::new(source_schema(), vec![colliding_batch]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        ..Default::default()
    };

    let err = Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect_err("batch schema collision must fail pipeline");

    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision, got {err:?}"
    );
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(!sink_state.finished.load(Ordering::SeqCst));
}

#[tokio::test]
async fn metadata_decorator_reuses_cached_output_schema_across_batches() {
    // Construct two separate Arc<Schema> allocations with identical fields and metadata.
    let make_fresh_batch = |id: i64, name: &str| {
        let schema = Arc::new(Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("name", DataType::Utf8, true),
            ],
            std::collections::HashMap::from([("origin".to_string(), "test".to_string())]),
        ));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![id])),
                Arc::new(StringArray::from(vec![Some(name)])),
            ],
        )
        .unwrap()
    };

    let b1 = make_fresh_batch(1, "alice");
    let b2 = make_fresh_batch(2, "bob");
    assert!(!Arc::ptr_eq(&b1.schema(), &b2.schema()));

    let source = FakeSource::new(b1.schema(), vec![b1, b2]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        ..Default::default()
    };

    Pipeline::new(Box::new(source), Box::new(sink), config)
        .run()
        .await
        .expect("pipeline should succeed");

    let received = sink_state.received.lock().unwrap();
    assert_eq!(received.len(), 2);
    assert!(
        Arc::ptr_eq(&received[0].schema(), &received[1].schema()),
        "MetadataDecorator must cache and reuse the augmented SchemaRef across batches with equal schemas"
    );
}

#[tokio::test]
async fn metadata_decorator_rebuilds_schema_and_detects_collision_when_batch_schema_changes() {
    let b1 = make_batch(&[1], &[Some("alice")]);
    let b2_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
        Field::new("extra", DataType::Int64, true),
    ]));
    let b2 = RecordBatch::try_new(
        b2_schema,
        vec![
            Arc::new(Int64Array::from(vec![2])),
            Arc::new(StringArray::from(vec![Some("bob")])),
            Arc::new(Int64Array::from(vec![Some(99)])),
        ],
    )
    .unwrap();
    let b3 = make_batch(&[3], &[Some("carol")]);

    let source = FakeSource::new(source_schema(), vec![b1, b2, b3]);
    let (sink, sink_state) = FakeSink::new();
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        ..Default::default()
    };

    Pipeline::new(Box::new(source), Box::new(sink), config.clone())
        .run()
        .await
        .expect("pipeline with changed non-colliding schema should succeed");

    {
        let received = sink_state.received.lock().unwrap();
        assert_eq!(received.len(), 3);
        assert_eq!(received[0].schema().fields().len(), 4);
        assert_eq!(received[1].schema().fields().len(), 5);
        assert_eq!(received[2].schema().fields().len(), 4);
        assert!(!Arc::ptr_eq(&received[0].schema(), &received[1].schema()));
    }

    // A clean batch followed by a colliding schema change must still detect the
    // collision when the schema cache is invalidated, without finishing the sink.
    let colliding_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
    ]));
    let colliding_batch = RecordBatch::try_new(
        colliding_schema,
        vec![
            Arc::new(Int64Array::from(vec![2])),
            Arc::new(StringArray::from(vec![Some("bob")])),
            Arc::new(StringArray::from(vec!["oops"])),
        ],
    )
    .unwrap();
    let source2 = FakeSource::new(
        source_schema(),
        vec![make_batch(&[1], &[Some("alice")]), colliding_batch],
    );
    let (sink2, sink_state2) = FakeSink::new();

    let err = Pipeline::new(Box::new(source2), Box::new(sink2), config)
        .run()
        .await
        .expect_err("colliding batch schema change must fail pipeline");

    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision for '{RUN_ID_COLUMN}', got {err:?}"
    );
    assert_eq!(sink_state2.received.lock().unwrap().len(), 1);
    assert!(!sink_state2.finished.load(Ordering::SeqCst));
}
