use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::{Error, Result};
use crate::metadata::{ExtractionMetadataConfig, MetadataDecorator};
use crate::traits::{ExtractOptions, Sink, Source};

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
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            buffer_size: DEFAULT_BUFFER_SIZE,
            extraction_metadata: ExtractionMetadataConfig::default(),
        }
    }
}

/// Structured summary returned upon successful `Pipeline` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub rows_transferred: u64,
    pub batches_processed: u64,
    pub elapsed: Duration,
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

/// Streams Arrow `RecordBatch`es concurrently from one `Source` to one `Sink`
/// over a bounded async channel.
pub struct Pipeline {
    source: Box<dyn Source>,
    sink: Box<dyn Sink>,
    config: PipelineConfig,
}

impl Pipeline {
    pub fn new(source: Box<dyn Source>, sink: Box<dyn Sink>, config: PipelineConfig) -> Self {
        Self {
            source,
            sink,
            config,
        }
    }

    pub async fn run(mut self) -> Result<RunSummary> {
        if self.config.batch_size == 0 {
            return Err(Error::config("batch_size must be greater than 0"));
        }
        if self.config.buffer_size == 0 {
            return Err(Error::config("buffer_size must be greater than 0"));
        }

        let start = Instant::now();
        let decorator = MetadataDecorator::for_run(&self.config.extraction_metadata)?;
        if let Some(ref dec) = decorator {
            let source_schema = self.source.schema().await?;
            dec.check_schema(source_schema.as_ref())?;
        }

        let options = ExtractOptions {
            batch_size: self.config.batch_size,
            cursor: None,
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
            let batch = match &decorator {
                Some(dec) => match dec.decorate_batch(batch) {
                    Ok(decorated) => decorated,
                    Err(err) => {
                        drop(rx);
                        producer.abort_and_join().await;
                        return Err(err);
                    }
                },
                None => batch,
            };
            let batch_rows = batch.num_rows() as u64;
            if let Err(err) = self.sink.write_batch(batch).await {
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

        Ok(RunSummary {
            rows_transferred,
            batches_processed,
            elapsed: start.elapsed(),
        })
    }
}
