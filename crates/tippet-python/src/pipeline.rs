use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use pyo3::prelude::*;
use tippet_core::{
    DEFAULT_BATCH_SIZE, DEFAULT_BUFFER_SIZE, Error as CoreError, ExtractionMetadataConfig,
    Pipeline as CorePipeline, PipelineConfig, StateStore, validate_cursor_column,
};
use tippet_parquet::ParquetSink;
use tokio::runtime::Runtime;

use crate::error::core_err_to_py_err;
use crate::parquet::PyParquetSink;
use crate::source::PySourceAdapter;
use crate::state::{PyCursor, PyFileStateStore, PyStateConfig};

pub(crate) fn runtime() -> PyResult<&'static Runtime> {
    static RT: OnceLock<std::result::Result<Runtime, String>> = OnceLock::new();
    match RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|err| err.to_string())
    }) {
        Ok(rt) => Ok(rt),
        Err(msg) => Err(crate::error::TippetError::new_err(format!(
            "failed to initialize Tippet async runtime: {msg}"
        ))),
    }
}

/// Configuration for opt-in **Extraction Metadata** columns appended by `Pipeline`.
#[pyclass(name = "ExtractionMetadata", frozen)]
#[derive(Debug, Clone)]
pub struct PyExtractionMetadata {
    pub(crate) config: ExtractionMetadataConfig,
}

#[pymethods]
impl PyExtractionMetadata {
    #[new]
    #[pyo3(signature = (
        *,
        enabled=true,
        include_extracted_at=true,
        include_run_id=true,
        tags=None,
    ))]
    fn new(
        py: Python<'_>,
        enabled: bool,
        include_extracted_at: bool,
        include_run_id: bool,
        tags: Option<BTreeMap<String, String>>,
    ) -> PyResult<Self> {
        let config = ExtractionMetadataConfig {
            enabled,
            include_extracted_at,
            include_run_id,
            tags: tags.unwrap_or_default(),
        };
        config.validate().map_err(|err| core_err_to_py_err(py, err))?;
        Ok(Self { config })
    }
}

/// Summary statistics returned by `Pipeline.run()`.
#[pyclass(name = "RunSummary", frozen)]
#[derive(Debug, Clone)]
pub struct PyRunSummary {
    #[pyo3(get)]
    pub rows_transferred: u64,
    #[pyo3(get)]
    pub batches_processed: u64,
    #[pyo3(get)]
    pub files_written: u64,
    #[pyo3(get)]
    pub bytes_written: u64,
    #[pyo3(get)]
    pub elapsed_seconds: f64,
    #[pyo3(get)]
    pub cursor: Option<PyCursor>,
}

#[pymethods]
impl PyRunSummary {
    fn __repr__(&self) -> String {
        format!(
            "RunSummary(rows_transferred={}, batches_processed={}, files_written={}, bytes_written={}, elapsed_seconds={:.6}, cursor={:?})",
            self.rows_transferred,
            self.batches_processed,
            self.files_written,
            self.bytes_written,
            self.elapsed_seconds,
            self.cursor
        )
    }
}

/// Synchronous handle for validating and running a Tippet **Pipeline**.
#[pyclass(name = "Pipeline", frozen)]
pub struct PyPipeline {
    source: Py<PyAny>,
    sink: PyParquetSink,
    config: PipelineConfig,
    state_store: Option<Arc<dyn StateStore>>,
}

#[pymethods]
impl PyPipeline {
    #[new]
    #[pyo3(signature = (
        source,
        sink,
        *,
        batch_size=DEFAULT_BATCH_SIZE,
        buffer_size=DEFAULT_BUFFER_SIZE,
        extraction_metadata=None,
        state=None,
        state_store=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        source: Py<PyAny>,
        sink: &PyParquetSink,
        batch_size: usize,
        buffer_size: usize,
        extraction_metadata: Option<&PyExtractionMetadata>,
        state: Option<&PyStateConfig>,
        state_store: Option<&PyFileStateStore>,
    ) -> Self {
        let config = PipelineConfig {
            batch_size,
            buffer_size,
            extraction_metadata: extraction_metadata
                .map(|m| m.config.clone())
                .unwrap_or_default(),
            state: state.map(|s| s.config.clone()).unwrap_or_default(),
        };
        Self {
            source,
            sink: sink.clone(),
            config,
            state_store: state_store.map(PyFileStateStore::as_state_store),
        }
    }

    /// Validate static configuration (and upfront schema when provided by the
    /// **Source**) without creating files or mutating state.
    ///
    /// Returns the number of source columns when a static schema is available,
    /// or `None` for dynamic-schema sources.
    fn validate(&self, py: Python<'_>) -> PyResult<Option<usize>> {
        self.validate_static_config(py)?;
        let cursor_column = self
            .config
            .state
            .validate_active()
            .map_err(|err| core_err_to_py_err(py, err))?
            .and_then(|active| active.cursor_column);
        let source_bound = self.source.bind(py);
        let adapter = PySourceAdapter::prepare(py, source_bound)?;

        if let Some(schema) = adapter.static_schema() {
            self.config
                .extraction_metadata
                .check_schema(schema.as_ref())
                .map_err(|err| core_err_to_py_err(py, err))?;
            if let Some(cursor_column) = cursor_column {
                validate_cursor_column(cursor_column, schema.as_ref())
                    .map_err(|err| core_err_to_py_err(py, err))?;
            }
            Ok(Some(schema.fields().len()))
        } else {
            Ok(None)
        }
    }

    /// Run the **Pipeline** synchronously while releasing the GIL for Rust execution.
    fn run(&self, py: Python<'_>) -> PyResult<PyRunSummary> {
        let start = Instant::now();
        self.validate_static_config(py)?;

        let source_bound = self.source.bind(py);
        let adapter = PySourceAdapter::prepare(py, source_bound)?;
        let cleanup = adapter.cleanup_handle();
        let sink = ParquetSink::new(self.sink.config.clone())
            .map_err(|err| core_err_to_py_err(py, err))?;
        let stats_handle = sink.stats_handle();
        let config = self.config.clone();
        let state_store = self.state_store.clone();
        let rt = runtime()?;

        let result = py.detach(move || {
            let mut pipeline = CorePipeline::new(Box::new(adapter), Box::new(sink), config);
            if let Some(store) = state_store {
                pipeline = pipeline.with_state_store(store);
            }
            rt.block_on(async move {
                let res = pipeline.run().await;
                cleanup.close_async().await;
                res
            })
        });

        match result {
            Ok(summary) => {
                let stats = stats_handle.snapshot();
                tracing::info!(
                    rows_transferred = summary.rows_transferred,
                    batches_processed = summary.batches_processed,
                    files_written = stats.files_written,
                    bytes_written = stats.bytes_written,
                    elapsed_ms = summary.elapsed.as_millis() as u64,
                    "pipeline succeeded"
                );
                Ok(PyRunSummary {
                    rows_transferred: summary.rows_transferred,
                    batches_processed: summary.batches_processed,
                    files_written: stats.files_written,
                    bytes_written: stats.bytes_written,
                    elapsed_seconds: summary.elapsed.as_secs_f64(),
                    cursor: summary.cursor.map(PyCursor::from_core),
                })
            }
            Err(err) => {
                tracing::error!(
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    error = %err,
                    "pipeline failed"
                );
                Err(core_err_to_py_err(py, err))
            }
        }
    }
}

impl PyPipeline {
    fn validate_static_config(&self, py: Python<'_>) -> PyResult<()> {
        if self.config.batch_size == 0 {
            return Err(core_err_to_py_err(
                py,
                CoreError::config("batch_size must be greater than 0"),
            ));
        }
        if self.config.buffer_size == 0 {
            return Err(core_err_to_py_err(
                py,
                CoreError::config("buffer_size must be greater than 0"),
            ));
        }
        self.config
            .extraction_metadata
            .validate()
            .map_err(|err| core_err_to_py_err(py, err))?;
        self.config
            .state
            .validate()
            .map_err(|err| core_err_to_py_err(py, err))?;
        self.sink
            .config
            .validate()
            .map_err(|err| core_err_to_py_err(py, err))?;
        Ok(())
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyExtractionMetadata>()?;
    m.add_class::<PyRunSummary>()?;
    m.add_class::<PyPipeline>()?;
    Ok(())
}
