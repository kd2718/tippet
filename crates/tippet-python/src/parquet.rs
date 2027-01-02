use std::path::PathBuf;

use pyo3::prelude::*;
use tippet_parquet::{
    Compression, DEFAULT_MAX_FILE_SIZE, DEFAULT_ROW_GROUP_SIZE, ParquetSinkConfig, WriteMode,
};

use crate::error::{ConfigError, core_err_to_py_err};

fn parse_compression(value: &str) -> PyResult<Compression> {
    match value.to_ascii_lowercase().as_str() {
        "zstd" => Ok(Compression::Zstd),
        "snappy" => Ok(Compression::Snappy),
        "gzip" => Ok(Compression::Gzip),
        "uncompressed" => Ok(Compression::Uncompressed),
        other => Err(ConfigError::new_err(format!(
            "invalid compression '{other}'; expected one of 'zstd', 'snappy', 'gzip', 'uncompressed'"
        ))),
    }
}

fn parse_write_mode(value: &str) -> PyResult<WriteMode> {
    match value.to_ascii_lowercase().as_str() {
        "replace" => Ok(WriteMode::Replace),
        "append" => Ok(WriteMode::Append),
        other => Err(ConfigError::new_err(format!(
            "invalid write_mode '{other}'; expected 'replace' or 'append'"
        ))),
    }
}

pub(crate) fn extract_path(py: Python<'_>, path: &Bound<'_, PyAny>) -> PyResult<PathBuf> {
    let fspath = py.import("os")?.getattr("fspath")?.call1((path,))?;
    let path_str: String = fspath.extract()?;
    Ok(PathBuf::from(path_str))
}

/// Native Rust Parquet **Sink** configuration handle.
#[pyclass(name = "ParquetSink", frozen)]
#[derive(Debug, Clone)]
pub struct PyParquetSink {
    pub(crate) config: ParquetSinkConfig,
}

#[pymethods]
impl PyParquetSink {
    #[new]
    #[pyo3(signature = (
        path,
        *,
        name=None,
        max_file_size=DEFAULT_MAX_FILE_SIZE,
        max_rows_per_file=None,
        compression="zstd",
        row_group_size=DEFAULT_ROW_GROUP_SIZE,
        write_mode="replace",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        path: &Bound<'_, PyAny>,
        name: Option<String>,
        max_file_size: u64,
        max_rows_per_file: Option<usize>,
        compression: &str,
        row_group_size: usize,
        write_mode: &str,
    ) -> PyResult<Self> {
        let mut config = ParquetSinkConfig::new(extract_path(py, path)?);
        config.name = name;
        config.max_file_size = max_file_size;
        config.max_rows_per_file = max_rows_per_file;
        config.compression = parse_compression(compression)?;
        config.row_group_size = row_group_size;
        config.write_mode = parse_write_mode(write_mode)?;
        config
            .validate()
            .map_err(|err| core_err_to_py_err(py, err))?;

        Ok(Self { config })
    }

    #[getter]
    fn path(&self) -> String {
        self.config.path.to_string_lossy().into_owned()
    }

    fn __repr__(&self) -> String {
        format!("ParquetSink(path={:?})", self.config.path)
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyParquetSink>()?;
    Ok(())
}
