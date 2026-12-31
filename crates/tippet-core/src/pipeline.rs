use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::StreamExt;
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
        let Some((pipeline_id, cursor_column)) = self.config.state.validate_active()? else {
            return Ok(None);
        };

        let store = match &self.state_store {
            Some(injected) => Arc::clone(injected),
            None => self.config.state.default_store(),
        };

        Ok(Some(StateContext {
            pipeline_id,
            cursor_column,
            store,
        }))
    }

    pub async fn run(mut self) -> Result<RunSummary> {
        if self.config.batch_size == 0 {
            return Err(Error::config("batch_size must be greater than 0"));
        }
        if self.config.buffer_size == 0 {
            return Err(Error::config("buffer_size must be greater than 0"));
        }

        let state_ctx = self.resolve_state_context()?;
        let start = Instant::now();
        let run_started_at = Utc::now();
        let decorator = MetadataDecorator::for_run(&self.config.extraction_metadata)?;
        let cursor_column = state_ctx.as_ref().and_then(|ctx| ctx.cursor_column.clone());

        let mut cursor_tracker = if self.source.has_static_schema() {
            if decorator.is_some() || cursor_column.is_some() {
                let schema = self.source.schema().await?;
                if let Some(ref dec) = decorator {
                    dec.check_schema(schema.as_ref())?;
                }
                match cursor_column {
                    Some(col) => Some(CursorTracker::new(col, schema.as_ref())?),
                    None => None,
                }
            } else {
                None
            }
        } else {
            cursor_column.map(CursorTracker::lazy)
        };

        let prior_cursor = match &state_ctx {
            Some(ctx) => ctx.store.get(&ctx.pipeline_id).await?,
            None => None,
        };

        if let Some(ref mut tracker) = cursor_tracker {
            tracker.seed_prior(prior_cursor.as_ref().and_then(|c| c.cursor_value.clone()))?;
        }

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
            if batches_processed == 0
                && let Some(ref dec) = decorator
                && let Err(err) = dec.check_schema(batch.schema().as_ref())
            {
                drop(rx);
                producer.abort_and_join().await;
                return Err(err);
            }
            if let Some(ref mut tracker) = cursor_tracker
                && let Err(err) = tracker.observe_batch(&batch)
            {
                drop(rx);
                producer.abort_and_join().await;
                return Err(err);
            }
            let write_result = match &decorator {
                Some(dec) => match dec.decorate_batch(batch) {
                    Ok(decorated) => self.sink.write_batch(decorated).await,
                    Err(err) => Err(err),
                },
                None => self.sink.write_batch(batch).await,
            };
            if let Err(err) = write_result {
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
                let cursor_value = match cursor_tracker {
                    Some(tracker) => tracker.finish()?,
                    None => None,
                };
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
