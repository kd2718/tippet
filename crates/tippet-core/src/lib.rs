//! Core traits and streaming `Pipeline` engine for Tippet.

pub mod cursor;
pub mod error;
pub mod pipeline;
pub mod traits;

pub use arrow_array::RecordBatch;
pub use arrow_schema::SchemaRef;
pub use async_trait::async_trait;

pub use cursor::Cursor;
pub use error::{Error, Result};
pub use pipeline::{DEFAULT_BATCH_SIZE, DEFAULT_BUFFER_SIZE, Pipeline, PipelineConfig, RunSummary};
pub use traits::{Connector, ExtractOptions, RecordBatchStream, Sink, Source, StateStore};
