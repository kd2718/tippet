use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::RecordBatch;
use arrow_schema::{Schema, SchemaRef};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::cursor::{Cursor, CursorTracker};
use crate::error::{Error, Result};
use crate::metadata::{ExtractionMetadataConfig, MetadataDecorator};
use crate::state::StateConfig;
use crate::traits::{ExtractOptions, Sink, Source, StateStore};

/// Default number of rows per `RecordBatch` requested from a `Source`.
pub const DEFAULT_BATCH_SIZE: usize = 65_536;

/// Default maximum number of in-flight `RecordBatch`es buffered between `Source` and `Sink`.
pub const DEFAULT_BUFFER_SIZE: usize = 4;

/// Runtime configuration for a `Pipeline` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineConfig {
    pub batch_size: usize,
    pub buffer_size: usize,
    pub extraction_metadata: ExtractionMetadataConfig,
    pub state: StateConfig,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            buffer_size: DEFAULT_BUFFER_SIZE,
            extraction_metadata: ExtractionMetadataConfig::default(),
            state: StateConfig::default(),
        }
    }
}

/// Result of pre-flight validation for a `Pipeline` without executing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationSummary {
    /// Discovered static schema of the `Source`, or `None` when
    /// `Source::has_static_schema()` is `false`.
    pub schema: Option<SchemaRef>,
}

impl ValidationSummary {
    /// Number of columns in the discovered static source schema, if available.
    pub fn columns(&self) -> Option<usize> {
        self.schema.as_ref().map(|s| s.fields().len())
    }
}

impl PipelineConfig {
    /// Validate static `Pipeline` configuration rules without contacting any
    /// `Source`, `Sink`, or `StateStore`.
    pub fn validate(&self) -> Result<()> {
        if self.batch_size == 0 {
            return Err(Error::config("batch_size must be greater than 0"));
        }
        if self.buffer_size == 0 {
            return Err(Error::config("buffer_size must be greater than 0"));
        }
        self.extraction_metadata.validate()?;
        self.state.validate()?;
        Ok(())
    }

    /// Validate **Extraction Metadata** collisions and active `cursor_column`
    /// compatibility against `schema`.
    ///
    /// Extraction Metadata collisions are checked before `Cursor` errors.
    pub fn check_schema(&self, schema: &Schema) -> Result<()> {
        self.extraction_metadata.check_schema(schema)?;
        self.state.check_schema(schema)?;
        Ok(())
    }

    /// Validate static config and, when `source.has_static_schema()` is `true`,
    /// discover and verify the `Source`'s upfront schema without calling
    /// `extract()`.
    pub async fn validate_source(&self, source: &dyn Source) -> Result<ValidationSummary> {
        self.validate()?;
        if !source.has_static_schema() {
            return Ok(ValidationSummary { schema: None });
        }
        let schema = source.schema().await?;
        self.check_schema(schema.as_ref())?;
        Ok(ValidationSummary {
            schema: Some(schema),
        })
    }
}

/// Structured summary returned upon successful `Pipeline` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub rows_transferred: u64,
    pub batches_processed: u64,
    pub elapsed: Duration,
    pub cursor: Option<Cursor>,
}

/// Ensures a spawned task is aborted if the owning future is dropped early.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(mut self) -> std::result::Result<T, tokio::task::JoinError> {
        self.0.take().expect("join handle already taken").await
    }

    async fn abort_and_join(mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct StateContext {
    pipeline_id: String,
    cursor_column: Option<String>,
    store: Arc<dyn StateStore>,
}

/// Orchestrates per-run **Extraction Metadata** schema caching/decoration and
/// **Cursor** tracking for a single `Pipeline` execution.
struct BatchProcessor {
    decorator: Option<MetadataDecorator>,
    cursor_tracker: Option<CursorTracker>,
}

impl BatchProcessor {
    async fn prepare(
        config: &PipelineConfig,
        source: &dyn Source,
        cursor_column: Option<String>,
        run_started_at: DateTime<Utc>,
    ) -> Result<Self> {
        let mut decorator =
            MetadataDecorator::for_run(&config.extraction_metadata, run_started_at)?;

        let cursor_tracker = if source.has_static_schema() {
            if decorator.is_some() || cursor_column.is_some() {
                let schema = source.schema().await?;
                if let Some(ref mut dec) = decorator {
                    dec.resolve_output_schema(&schema)?;
                }
                cursor_column
                    .map(|col| CursorTracker::new(col, schema.as_ref()))
                    .transpose()?
            } else {
                None
            }
        } else {
            cursor_column.map(CursorTracker::deferred)
        };

        Ok(Self {
            decorator,
            cursor_tracker,
        })
    }

    fn seed_prior(&mut self, prior_value: Option<Value>) -> Result<()> {
        if let Some(ref mut tracker) = self.cursor_tracker {
            tracker.seed_prior(prior_value)?;
        }
        Ok(())
    }

    fn process_batch(&mut self, batch: RecordBatch) -> Result<RecordBatch> {
        let output_schema = match &mut self.decorator {
            Some(dec) => Some(dec.resolve_output_schema(batch.schema_ref())?),
            None => None,
        };
        if let Some(ref mut tracker) = self.cursor_tracker {
            tracker.observe_batch(&batch)?;
        }
        match (&self.decorator, output_schema) {
            (Some(dec), Some(schema)) => dec.decorate_batch_with_schema(batch, schema),
            _ => Ok(batch),
        }
    }

    fn finish_cursor(self) -> Result<Option<Value>> {
        match self.cursor_tracker {
            Some(tracker) => tracker.finish(),
            None => Ok(None),
        }
    }
}

/// Streams Arrow `RecordBatch`es concurrently from one `Source` to one `Sink`
/// over a bounded async channel.
pub struct Pipeline {
    source: Box<dyn Source>,
    sink: Box<dyn Sink>,
    config: PipelineConfig,
    state_store: Option<Arc<dyn StateStore>>,
}

impl Pipeline {
    pub fn new(source: Box<dyn Source>, sink: Box<dyn Sink>, config: PipelineConfig) -> Self {
        Self {
            source,
            sink,
            config,
            state_store: None,
        }
    }

    /// Attach an explicit `StateStore` instance to this `Pipeline`.
    ///
    /// Only used when `config.state` is active (`enabled == true` and backend is not `none`).
    pub fn with_state_store(mut self, state_store: Arc<dyn StateStore>) -> Self {
        self.state_store = Some(state_store);
        self
    }

    fn resolve_state_context(&self) -> Result<Option<StateContext>> {
        let Some(active) = self.config.state.validate_active()? else {
            return Ok(None);
        };

        let store = match &self.state_store {
            Some(injected) => Arc::clone(injected),
            None => self.config.state.default_store(),
        };

        Ok(Some(StateContext {
            pipeline_id: active.pipeline_id.to_owned(),
            cursor_column: active.cursor_column.map(str::to_owned),
            store,
        }))
    }

    /// Validate static configuration and, when the `Source` declares a static
    /// schema, verify schema compatibility without running `extract()`, writing
    /// to the `Sink`, or touching the `StateStore`.
    pub async fn validate(&self) -> Result<ValidationSummary> {
        self.config.validate_source(self.source.as_ref()).await
    }

    pub async fn run(mut self) -> Result<RunSummary> {
        self.config.validate()?;

        let state_ctx = self.resolve_state_context()?;
        let start = Instant::now();
        let run_started_at = Utc::now();
        let cursor_column = state_ctx.as_ref().and_then(|ctx| ctx.cursor_column.clone());
        let mut processor =
            BatchProcessor::prepare(&self.config, self.source.as_ref(), cursor_column, run_started_at)
                .await?;

        let prior_cursor = match &state_ctx {
            Some(ctx) => ctx.store.get(&ctx.pipeline_id).await?,
            None => None,
        };

        processor.seed_prior(prior_cursor.as_ref().and_then(|c| c.cursor_value.clone()))?;

        let options = ExtractOptions {
            batch_size: self.config.batch_size,
            cursor: prior_cursor,
        };
        let mut stream = self.source.extract(options).await?;

        let (tx, mut rx) = mpsc::channel(self.config.buffer_size);

        let producer = AbortOnDrop::new(tokio::spawn(async move {
            loop {
                let Ok(permit) = tx.reserve().await else {
                    break;
                };
                match stream.next().await {
                    Some(Ok(batch)) => permit.send(batch),
                    Some(Err(err)) => return Err(err),
                    None => break,
                }
            }
            Ok::<(), Error>(())
        }));

        let mut rows_transferred: u64 = 0;
        let mut batches_processed: u64 = 0;

        while let Some(batch) = rx.recv().await {
            let batch_rows = batch.num_rows() as u64;
            let result = async {
                let out_batch = processor.process_batch(batch)?;
                self.sink.write_batch(out_batch).await
            }
            .await;
            if let Err(err) = result {
                drop(rx);
                producer.abort_and_join().await;
                return Err(err);
            }
            rows_transferred += batch_rows;
            batches_processed += 1;
        }

        producer
            .join()
            .await
            .map_err(|err| Error::TaskJoin(err.to_string()))??;

        self.sink.finish().await?;

        let committed_cursor = match state_ctx {
            Some(ctx) => {
                let cursor_value = processor.finish_cursor()?;
                let cursor = Cursor {
                    pipeline_id: ctx.pipeline_id,
                    last_extracted_at: run_started_at,
                    cursor_value,
                };
                ctx.store.set(&cursor).await?;
                Some(cursor)
            }
            None => None,
        };

        Ok(RunSummary {
            rows_transferred,
            batches_processed,
            elapsed: start.elapsed(),
            cursor: committed_cursor,
        })
    }
}
