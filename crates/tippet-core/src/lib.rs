//! Core traits and streaming `Pipeline` engine for Tippet.

pub mod cursor;
pub mod error;
pub mod metadata;
pub mod pipeline;
pub mod state;
pub mod traits;

pub use arrow_array::RecordBatch;
pub use arrow_schema::SchemaRef;
pub use async_trait::async_trait;

pub use cursor::{Cursor, validate_cursor_column};
pub use error::{Error, Result};
pub use metadata::{EXTRACTED_AT_COLUMN, ExtractionMetadataConfig, RUN_ID_COLUMN};
pub use pipeline::{
    DEFAULT_BATCH_SIZE, DEFAULT_BUFFER_SIZE, Pipeline, PipelineConfig, RunSummary,
    ValidationSummary,
};
pub use state::{
    DEFAULT_STATE_FILE_PATH, FileStateStore, NoopStateStore, StateBackend, StateConfig,
};
pub use traits::{Connector, ExtractOptions, RecordBatchStream, Sink, Source, StateStore};
