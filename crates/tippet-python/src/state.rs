use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Timelike, Utc};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyList};
use serde_json::Value as JsonValue;
use tippet_core::{
    Cursor, DEFAULT_STATE_FILE_PATH, FileStateStore, StateBackend, StateConfig, StateStore,
};

use crate::error::{ConfigError, core_err_to_py_err};
use crate::parquet::extract_path;
use crate::pipeline::runtime;
use crate::postgres::PyPostgresStateStore;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateBackendKind {
    File,
    None,
    Postgres,
}

enum ExtractedStore {
    File {
        path: PathBuf,
        store: Arc<dyn StateStore>,
    },
    Postgres(Arc<dyn StateStore>),
}

impl ExtractedStore {
    fn from_py(obj: &Bound<'_, PyAny>) -> Option<Self> {
        if let Ok(file_store) = obj.extract::<PyRef<'_, PyFileStateStore>>() {
            return Some(Self::File {
                path: file_store.store.path().to_path_buf(),
                store: file_store.as_state_store(),
            });
        }
        if let Ok(pg_store) = obj.extract::<PyRef<'_, PyPostgresStateStore>>() {
            return Some(Self::Postgres(pg_store.as_state_store()));
        }
        None
    }

    fn into_state_store(self) -> Arc<dyn StateStore> {
        match self {
            Self::File { store, .. } | Self::Postgres(store) => store,
        }
    }
}

struct ParsedBackend {
    backend: StateBackend,
    kind: StateBackendKind,
    store: Option<Arc<dyn StateStore>>,
}

impl ParsedBackend {
    fn default_file() -> Self {
        Self {
            backend: StateBackend::default(),
            kind: StateBackendKind::File,
            store: None,
        }
    }

    fn none() -> Self {
        Self {
            backend: StateBackend::None,
            kind: StateBackendKind::None,
            store: None,
        }
    }

    fn postgres(store: Arc<dyn StateStore>) -> Self {
        Self {
            // Keep `StateConfig::is_active()` true; `CorePipeline::with_state_store`
            // overrides the backend with the injected `PostgresStateStore`.
            backend: StateBackend::default(),
            kind: StateBackendKind::Postgres,
            store: Some(store),
        }
    }

    fn from_store(extracted: ExtractedStore) -> Self {
        match extracted {
            ExtractedStore::File { path, store } => Self {
                backend: StateBackend::File { path },
                kind: StateBackendKind::File,
                store: Some(store),
            },
            ExtractedStore::Postgres(store) => Self::postgres(store),
        }
    }

    fn from_py_arg(obj: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let Some(obj) = obj else {
            return Ok(Self::default_file());
        };
        if obj.is_none() {
            return Ok(Self::none());
        }

        if let Ok(value) = obj.extract::<String>() {
            return match value.to_ascii_lowercase().as_str() {
                "file" => Ok(Self::default_file()),
                "none" => Ok(Self::none()),
                "postgres" => Err(ConfigError::new_err(
                    "backend='postgres' requires a PostgresStateStore instance from PostgresConnection.state_store(...)",
                )),
                other => Err(ConfigError::new_err(format!(
                    "invalid state backend '{other}'; expected 'file', 'none', None, FileStateStore, or PostgresStateStore"
                ))),
            };
        }

        ExtractedStore::from_py(obj)
            .map(Self::from_store)
            .ok_or_else(|| {
                ConfigError::new_err(
                    "invalid state backend; expected 'file', 'none', None, FileStateStore, or PostgresStateStore",
                )
            })
    }
}

pub(crate) fn extract_state_store(
    obj: Option<&Bound<'_, PyAny>>,
) -> PyResult<Option<Arc<dyn StateStore>>> {
    let Some(obj) = obj else {
        return Ok(None);
    };
    if obj.is_none() {
        return Ok(None);
    }
    ExtractedStore::from_py(obj)
        .map(|extracted| Some(extracted.into_state_store()))
        .ok_or_else(|| {
            ConfigError::new_err(
                "state_store must be a FileStateStore or PostgresStateStore instance",
            )
        })
}

pub(crate) fn load_cursor(
    py: Python<'_>,
    store: &Arc<dyn StateStore>,
    pipeline_id: &str,
) -> PyResult<Option<PyCursor>> {
    let rt = runtime()?;
    let store = Arc::clone(store);
    let pipeline_id = pipeline_id.to_owned();
    let res = py.detach(move || rt.block_on(store.get(&pipeline_id)));
    match res {
        Ok(Some(cursor)) => Ok(Some(PyCursor::from_core(cursor))),
        Ok(None) => Ok(None),
        Err(err) => Err(core_err_to_py_err(py, err)),
    }
}

/// Opt-in **State Store** and **Cursor** tracking configuration for a `Pipeline`.
///
/// `backend` defaults to `'file'` and accepts `'file'`, `'none'`, `None` (alias
/// for `'none'` disabling persistence), `FileStateStore`, or `PostgresStateStore`.
#[pyclass(name = "StateConfig", frozen)]
#[derive(Clone)]
pub struct PyStateConfig {
    pub(crate) config: StateConfig,
    backend_kind: StateBackendKind,
    store: Option<Arc<dyn StateStore>>,
}

impl PyStateConfig {
    pub(crate) fn as_state_store(&self) -> Option<Arc<dyn StateStore>> {
        self.store.clone()
    }
}

#[pymethods]
impl PyStateConfig {
    #[new]
    #[pyo3(signature = (
        pipeline_id=None,
        *,
        enabled=true,
        cursor_column=None,
        **kwargs,
    ))]
    #[pyo3(
        text_signature = "(pipeline_id=None, *, enabled=True, cursor_column=None, backend='file')"
    )]
    fn new(
        py: Python<'_>,
        pipeline_id: Option<String>,
        enabled: bool,
        cursor_column: Option<String>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let mut backend_arg: Option<Bound<'_, PyAny>> = None;
        if let Some(kw) = kwargs {
            for (k, v) in kw.iter() {
                let key: String = k.extract()?;
                if key == "backend" {
                    backend_arg = Some(v);
                } else {
                    return Err(PyTypeError::new_err(format!(
                        "StateConfig.__new__() got an unexpected keyword argument '{key}'"
                    )));
                }
            }
        }
        let parsed = ParsedBackend::from_py_arg(backend_arg.as_ref())?;
        let config = StateConfig {
            enabled,
            pipeline_id,
            cursor_column,
            backend: parsed.backend,
        };
        config
            .validate()
            .map_err(|err| core_err_to_py_err(py, err))?;
        Ok(Self {
            config,
            backend_kind: parsed.kind,
            store: parsed.store,
        })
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
        match self.backend_kind {
            StateBackendKind::File => "file",
            StateBackendKind::None => "none",
            StateBackendKind::Postgres => "postgres",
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
        let store = self.as_state_store();
        load_cursor(py, &store, pipeline_id)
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
