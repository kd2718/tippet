mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use arrow_schema::{DataType, Field, Schema, SchemaRef};
use common::{FakeSink, SpyStateStore, id_name_schema};
use tippet_core::{
    Error, ExtractOptions, ExtractionMetadataConfig, Pipeline, PipelineConfig, RUN_ID_COLUMN,
    RecordBatchStream, Result, Source, StateBackend, StateConfig, StateStore, ValidationSummary,
    async_trait,
};

struct SpyStaticSource {
    schema: SchemaRef,
    schema_calls: Arc<AtomicUsize>,
    extract_called: Arc<AtomicBool>,
}

impl SpyStaticSource {
    fn new(schema: SchemaRef) -> (Self, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let schema_calls = Arc::new(AtomicUsize::new(0));
        let extract_called = Arc::new(AtomicBool::new(false));
        let source = Self {
            schema,
            schema_calls: Arc::clone(&schema_calls),
            extract_called: Arc::clone(&extract_called),
        };
        (source, schema_calls, extract_called)
    }
}

#[async_trait]
impl Source for SpyStaticSource {
    async fn schema(&self) -> Result<SchemaRef> {
        self.schema_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        self.extract_called.store(true, Ordering::SeqCst);
        panic!("extract() must not be called during validation")
    }
}

struct DynamicPanickingSchemaSource {
    extract_called: Arc<AtomicBool>,
}

impl DynamicPanickingSchemaSource {
    fn new() -> (Self, Arc<AtomicBool>) {
        let extract_called = Arc::new(AtomicBool::new(false));
        (
            Self {
                extract_called: Arc::clone(&extract_called),
            },
            extract_called,
        )
    }
}

#[async_trait]
impl Source for DynamicPanickingSchemaSource {
    fn has_static_schema(&self) -> bool {
        false
    }

    async fn schema(&self) -> Result<SchemaRef> {
        panic!("schema() must not be called for dynamic-schema Source during validation")
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        self.extract_called.store(true, Ordering::SeqCst);
        panic!("extract() must not be called during validation")
    }
}

#[test]
fn pipeline_config_validate_accepts_valid_and_rejects_invalid_configs() {
    assert!(PipelineConfig::default().validate().is_ok());

    let valid = PipelineConfig {
        batch_size: 128,
        buffer_size: 2,
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_extracted_at: true,
            include_run_id: true,
            tags: BTreeMap::from([("env".to_string(), "prod".to_string())]),
        },
        state: StateConfig::enabled("orders").with_cursor_column("id"),
    };
    assert!(valid.validate().is_ok());

    let zero_batch = PipelineConfig {
        batch_size: 0,
        ..Default::default()
    };
    assert!(matches!(zero_batch.validate(), Err(Error::Config(msg)) if msg.contains("batch_size")));

    let zero_buffer = PipelineConfig {
        buffer_size: 0,
        ..Default::default()
    };
    assert!(
        matches!(zero_buffer.validate(), Err(Error::Config(msg)) if msg.contains("buffer_size"))
    );

    let empty_tag_key = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            tags: BTreeMap::from([(String::new(), "val".to_string())]),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(matches!(empty_tag_key.validate(), Err(Error::Config(_))));

    let colliding_tag_key = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig {
            enabled: true,
            include_run_id: true,
            tags: BTreeMap::from([(RUN_ID_COLUMN.to_string(), "val".to_string())]),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(matches!(
        colliding_tag_key.validate(),
        Err(Error::Config(_))
    ));

    let missing_pipeline_id = PipelineConfig {
        state: StateConfig {
            enabled: true,
            pipeline_id: None,
            cursor_column: None,
            backend: StateBackend::default(),
        },
        ..Default::default()
    };
    assert!(matches!(
        missing_pipeline_id.validate(),
        Err(Error::Config(_))
    ));

    let blank_pipeline_id = PipelineConfig {
        state: StateConfig::enabled("   "),
        ..Default::default()
    };
    assert!(matches!(
        blank_pipeline_id.validate(),
        Err(Error::Config(_))
    ));

    let blank_cursor = PipelineConfig {
        state: StateConfig::enabled("orders").with_cursor_column("  "),
        ..Default::default()
    };
    assert!(matches!(blank_cursor.validate(), Err(Error::Config(_))));
}

#[tokio::test]
async fn validate_static_source_returns_schema_without_side_effects() {
    let schema = id_name_schema();
    let (source, schema_calls, extract_called) = SpyStaticSource::new(Arc::clone(&schema));
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("id"),
        ..Default::default()
    };

    let summary: ValidationSummary = config
        .validate_source(&source)
        .await
        .expect("static source validation should succeed");
    assert_eq!(summary.schema.as_ref(), Some(&schema));
    assert_eq!(summary.columns(), Some(2));
    assert_eq!(schema_calls.load(Ordering::SeqCst), 1);
    assert!(!extract_called.load(Ordering::SeqCst));

    let (pipe_source, pipe_schema_calls, pipe_extract_called) =
        SpyStaticSource::new(Arc::clone(&schema));
    let (sink, sink_state) = FakeSink::new();
    let spy_store = Arc::new(SpyStateStore::default());
    let pipeline = Pipeline::new(Box::new(pipe_source), Box::new(sink), config)
        .with_state_store(Arc::clone(&spy_store) as Arc<dyn StateStore>);

    let pipe_summary = pipeline
        .validate()
        .await
        .expect("Pipeline::validate should succeed");
    assert_eq!(pipe_summary.columns(), Some(2));
    assert_eq!(pipe_schema_calls.load(Ordering::SeqCst), 1);
    assert!(!pipe_extract_called.load(Ordering::SeqCst));
    assert!(sink_state.received.lock().unwrap().is_empty());
    assert!(!sink_state.finished.load(Ordering::SeqCst));
    assert_eq!(spy_store.get_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spy_store.set_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn validate_static_source_rejects_metadata_collision_before_cursor_error() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(RUN_ID_COLUMN, DataType::Utf8, false),
        Field::new("flag", DataType::Boolean, false),
    ]));
    let (source, _schema_calls, extract_called) = SpyStaticSource::new(Arc::clone(&schema));
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("orders").with_cursor_column("missing_col"),
        ..Default::default()
    };

    let err = config
        .validate_source(&source)
        .await
        .expect_err("metadata collision must fail validation");
    assert!(
        matches!(err, Error::SchemaCollision { ref column } if column == RUN_ID_COLUMN),
        "expected Error::SchemaCollision for '{RUN_ID_COLUMN}', got {err:?}"
    );
    assert!(!extract_called.load(Ordering::SeqCst));

    // Also verify missing and unsupported cursor columns fail when metadata is clean.
    let clean_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("flag", DataType::Boolean, false),
    ]));
    let missing_cfg = PipelineConfig {
        state: StateConfig::enabled("orders").with_cursor_column("missing_col"),
        ..Default::default()
    };
    assert!(matches!(
        missing_cfg.check_schema(clean_schema.as_ref()),
        Err(Error::Config(msg)) if msg.contains("missing_col")
    ));

    let unsupported_cfg = PipelineConfig {
        state: StateConfig::enabled("orders").with_cursor_column("flag"),
        ..Default::default()
    };
    assert!(matches!(
        unsupported_cfg.check_schema(clean_schema.as_ref()),
        Err(Error::Config(msg)) if msg.contains("unsupported data type")
    ));
}

#[tokio::test]
async fn validate_dynamic_source_skips_schema_and_still_checks_static_config() {
    let (source, extract_called) = DynamicPanickingSchemaSource::new();
    let config = PipelineConfig {
        extraction_metadata: ExtractionMetadataConfig::standard(),
        state: StateConfig::enabled("dynamic_orders").with_cursor_column("missing_for_now"),
        ..Default::default()
    };

    let summary = config
        .validate_source(&source)
        .await
        .expect("dynamic source validation should skip schema()");
    assert_eq!(summary.schema, None);
    assert_eq!(summary.columns(), None);
    assert!(!extract_called.load(Ordering::SeqCst));

    // Static config errors still fail before touching the dynamic source.
    let invalid_config = PipelineConfig {
        batch_size: 0,
        ..config
    };
    let err = invalid_config
        .validate_source(&source)
        .await
        .expect_err("invalid static config must fail even for dynamic source");
    assert!(matches!(err, Error::Config(msg) if msg.contains("batch_size")));
    assert!(!extract_called.load(Ordering::SeqCst));

    // Pipeline::validate behaves identically for dynamic sources.
    let (pipe_source, pipe_extract_called) = DynamicPanickingSchemaSource::new();
    let (sink, sink_state) = FakeSink::new();
    let pipe_summary = Pipeline::new(
        Box::new(pipe_source),
        Box::new(sink),
        PipelineConfig::default(),
    )
    .validate()
    .await
    .expect("Pipeline::validate should succeed for dynamic source");
    assert_eq!(pipe_summary.columns(), None);
    assert!(!pipe_extract_called.load(Ordering::SeqCst));
    assert!(!sink_state.finished.load(Ordering::SeqCst));
}
