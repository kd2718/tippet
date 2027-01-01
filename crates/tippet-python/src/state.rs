use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Timelike, Utc};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyList};
use serde_json::Value as JsonValue;
use tippet_core::{
    Cursor, DEFAULT_STATE_FILE_PATH, Error as CoreError, FileStateStore, StateBackend, StateConfig,
    StateStore,
};

use crate::error::{ConfigError, core_err_to_py_err};
use crate::parquet::extract_path;
use crate::pipeline::runtime;

fn datetime_to_py(py: Python<'_>, dt: DateTime<Utc>) -> PyResult<Py<PyAny>> {
    static DATETIME_UTC: PyOnceLock<(Py<PyAny>, Py<PyAny>)> = PyOnceLock::new();
    let (datetime_cls, utc_tz) = DATETIME_UTC.get_or_try_init(py, || {
        let mod_dt = py.import("datetime")?;
        let cls = mod_dt.getattr("datetime")?;
        let utc = mod_dt.getattr("timezone")?.getattr("utc")?;
        Ok::<_, PyErr>((cls.unbind(), utc.unbind()))
    })?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("tzinfo", utc_tz.bind(py))?;
    let obj = datetime_cls.bind(py).call(
        (
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            dt.timestamp_subsec_micros().min(999_999),
        ),
        Some(&kwargs),
    )?;
    Ok(obj.unbind())
}

fn json_value_to_py(py: Python<'_>, value: &JsonValue) -> PyResult<Py<PyAny>> {
    match value {
        JsonValue::Null => Ok(py.None()),
        JsonValue::Bool(b) => Ok(b.into_pyobject(py)?.to_owned().into_any().unbind()),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any().unbind())
            } else if let Some(u) = n.as_u64() {
                Ok(u.into_pyobject(py)?.into_any().unbind())
            } else if let Some(f) = n.as_f64() {
                Ok(f.into_pyobject(py)?.into_any().unbind())
            } else {
                Err(PyValueError::new_err(format!(
                    "unsupported JSON number: {n}"
                )))
            }
        }
        JsonValue::String(s) => Ok(s.into_pyobject(py)?.into_any().unbind()),
        JsonValue::Array(items) => {
            let py_items = items
                .iter()
                .map(|item| json_value_to_py(py, item))
                .collect::<PyResult<Vec<_>>>()?;
            Ok(PyList::new(py, py_items)?.into_any().unbind())
        }
        JsonValue::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_value_to_py(py, v)?)?;
            }
            Ok(dict.into_any().unbind())
        }
    }
}

/// Persisted high-water mark for an incremental **Pipeline**.
#[pyclass(name = "Cursor", frozen)]
#[derive(Debug, Clone)]
pub struct PyCursor {
    pub(crate) inner: Cursor,
}

impl PyCursor {
    pub(crate) fn from_core(inner: Cursor) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyCursor {
    #[getter]
    fn pipeline_id(&self) -> &str {
        &self.inner.pipeline_id
    }

    #[getter]
    fn last_extracted_at(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        datetime_to_py(py, self.inner.last_extracted_at)
    }

    #[getter]
    fn cursor_value(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match &self.inner.cursor_value {
            Some(v) => json_value_to_py(py, v),
            None => Ok(py.None()),
        }
    }

    fn __eq__(&self, py: Python<'_>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if let Ok(other_cursor) = other.extract::<PyRef<'_, PyCursor>>() {
            let eq = self.inner == other_cursor.inner;
            Ok(eq.into_pyobject(py)?.to_owned().into_any().unbind())
        } else {
            Ok(py.NotImplemented())
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "Cursor(pipeline_id={:?}, last_extracted_at={:?}, cursor_value={:?})",
            self.inner.pipeline_id,
            self.inner.last_extracted_at.to_rfc3339(),
            self.inner.cursor_value
        )
    }
}

fn parse_backend(value: &str) -> PyResult<StateBackend> {
    match value.to_ascii_lowercase().as_str() {
        "file" => Ok(StateBackend::File {
            path: PathBuf::from(DEFAULT_STATE_FILE_PATH),
        }),
        "none" => Ok(StateBackend::None),
        other => Err(ConfigError::new_err(format!(
            "invalid state backend '{other}'; expected 'file' or 'none'"
        ))),
    }
}

/// Opt-in **State Store** and **Cursor** tracking configuration for a `Pipeline`.
#[pyclass(name = "StateConfig", frozen)]
#[derive(Debug, Clone)]
pub struct PyStateConfig {
    pub(crate) config: StateConfig,
}

#[pymethods]
impl PyStateConfig {
    #[new]
    #[pyo3(signature = (
        pipeline_id=None,
        *,
        enabled=true,
        cursor_column=None,
        backend="file",
    ))]
    fn new(
        py: Python<'_>,
        pipeline_id: Option<String>,
        enabled: bool,
        cursor_column: Option<String>,
        backend: &str,
    ) -> PyResult<Self> {
        let backend = parse_backend(backend)?;
        let config = StateConfig {
            enabled,
            pipeline_id,
            cursor_column,
            backend,
        };
        validate_state_config(py, &config)?;
        Ok(Self { config })
    }

    #[getter]
    fn enabled(&self) -> bool {
        self.config.enabled
    }

    #[getter]
    fn pipeline_id(&self) -> Option<&str> {
        self.config.pipeline_id.as_deref()
    }

    #[getter]
    fn cursor_column(&self) -> Option<&str> {
        self.config.cursor_column.as_deref()
    }

    #[getter]
    fn backend(&self) -> &'static str {
        match self.config.backend {
            StateBackend::File { .. } => "file",
            StateBackend::None => "none",
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "StateConfig(pipeline_id={:?}, enabled={}, cursor_column={:?}, backend={:?})",
            self.config.pipeline_id,
            self.config.enabled,
            self.config.cursor_column,
            self.backend()
        )
    }
}

pub(crate) fn validate_state_config(
    py: Python<'_>,
    config: &StateConfig,
) -> PyResult<Option<(String, Option<String>)>> {
    if !config.is_active() {
        return Ok(None);
    }

    let pipeline_id = match config.pipeline_id.as_deref() {
        Some(id) if !id.trim().is_empty() => id.to_string(),
        _ => {
            return Err(core_err_to_py_err(
                py,
                CoreError::config(
                    "state.pipeline_id must be set and non-empty when state tracking is enabled",
                ),
            ));
        }
    };

    let cursor_column = match config.cursor_column.as_deref() {
        Some(col) if col.trim().is_empty() => {
            return Err(core_err_to_py_err(
                py,
                CoreError::config("state.cursor_column must not be empty when specified"),
            ));
        }
        Some(col) => Some(col.to_string()),
        None => None,
    };

    Ok(Some((pipeline_id, cursor_column)))
}

/// Local JSON file **State Store** backend with atomic read/write updates.
#[pyclass(name = "FileStateStore", frozen)]
#[derive(Debug, Clone)]
pub struct PyFileStateStore {
    store: Arc<FileStateStore>,
}

impl PyFileStateStore {
    pub(crate) fn as_state_store(&self) -> Arc<dyn StateStore> {
        Arc::clone(&self.store) as Arc<dyn StateStore>
    }
}

#[pymethods]
impl PyFileStateStore {
    #[new]
    #[pyo3(signature = (path=None))]
    fn new(py: Python<'_>, path: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let path_buf = match path {
            Some(p) => {
                let p = extract_path(py, p)?;
                if p.to_str().is_some_and(|s| s.trim().is_empty()) {
                    return Err(ConfigError::new_err(
                        "FileStateStore path must not be empty or whitespace-only",
                    ));
                }
                p
            }
            None => PathBuf::from(DEFAULT_STATE_FILE_PATH),
        };
        Ok(Self {
            store: Arc::new(FileStateStore::new(path_buf)),
        })
    }

    #[getter]
    fn path(&self) -> String {
        self.store.path().to_string_lossy().into_owned()
    }

    /// Load the last persisted **Cursor** for `pipeline_id`, or `None` if absent.
    fn get(&self, py: Python<'_>, pipeline_id: &str) -> PyResult<Option<PyCursor>> {
        let rt = runtime()?;
        let store = Arc::clone(&self.store);
        let pipeline_id = pipeline_id.to_owned();
        let res = py.detach(move || rt.block_on(store.get(&pipeline_id)));
        match res {
            Ok(Some(cursor)) => Ok(Some(PyCursor::from_core(cursor))),
            Ok(None) => Ok(None),
            Err(err) => Err(core_err_to_py_err(py, err)),
        }
    }

    fn __repr__(&self) -> String {
        format!("FileStateStore(path={:?})", self.store.path())
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyCursor>()?;
    m.add_class::<PyStateConfig>()?;
    m.add_class::<PyFileStateStore>()?;
    Ok(())
}
