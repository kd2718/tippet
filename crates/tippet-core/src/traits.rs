use std::pin::Pin;

use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use async_trait::async_trait;
use futures_core::Stream;

use crate::cursor::Cursor;
use crate::error::Result;

/// Async stream of Apache Arrow `RecordBatch`es produced by a `Source`.
pub type RecordBatchStream = Pin<Box<dyn Stream<Item = Result<RecordBatch>> + Send + 'static>>;

/// Parameters passed to `Source::extract`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractOptions {
    pub batch_size: usize,
    pub cursor: Option<Cursor>,
}

/// Read-side role of a `Connector` that extracts columnar data as Arrow `RecordBatch`es.
#[async_trait]
pub trait Source: Send + Sync {
    /// Whether this `Source` can report its Arrow schema upfront via `schema()`
    /// before `extract()` is called.
    ///
    /// Defaults to `true` for static-schema `Source`s. Dynamic-schema `Source`s
    /// return `false` so `Pipeline` defers Extraction Metadata collision checks
    /// and `Cursor` validation until the first received `RecordBatch`.
    fn has_static_schema(&self) -> bool {
        true
    }

    /// Discover the Arrow schema of the data to be extracted.
    async fn schema(&self) -> Result<SchemaRef>;

    /// Begin streaming Arrow `RecordBatch`es from the external system.
    async fn extract(&self, options: ExtractOptions) -> Result<RecordBatchStream>;
}

/// Write-side role of a `Connector` that writes Arrow `RecordBatch`es into an external system.
#[async_trait]
pub trait Sink: Send {
    /// Write a single `RecordBatch` to the sink.
    async fn write_batch(&mut self, batch: RecordBatch) -> Result<()>;

    /// Finalize the sink (flush buffers, commit staged artifacts, etc.).
    ///
    /// Called by `Pipeline` only when the `Source` stream completes without error.
    async fn finish(&mut self) -> Result<()>;
}

/// Pluggable backend that persists per-`Pipeline` `Cursor` state between runs.
#[async_trait]
pub trait StateStore: Send + Sync {
    /// Load the last persisted `Cursor` for a pipeline, if any.
    async fn get(&self, pipeline_id: &str) -> Result<Option<Cursor>>;

    /// Persist an updated `Cursor` for a pipeline.
    async fn set(&self, cursor: &Cursor) -> Result<()>;
}

/// An integration for an external system that exposes a `Source`, a `Sink`, or both.
#[async_trait]
pub trait Connector: Send + Sync {
    /// Identifier for this connector type (e.g. `"postgres"`, `"parquet"`).
    fn name(&self) -> &str;

    /// Construct a `Source` for this connector, if supported.
    async fn source(&self) -> Result<Option<Box<dyn Source>>> {
        Ok(None)
    }

    /// Construct a `Sink` for this connector, if supported.
    async fn sink(&self) -> Result<Option<Box<dyn Sink>>> {
        Ok(None)
    }
}
