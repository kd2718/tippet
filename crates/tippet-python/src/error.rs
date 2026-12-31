use std::error::Error as StdError;
use std::fmt;
use std::sync::Mutex;

use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use tippet_core::Error as CoreError;

create_exception!(tippet, TippetError, PyException);
create_exception!(tippet, ConfigError, TippetError);
create_exception!(tippet, SourceError, TippetError);
create_exception!(tippet, SinkError, TippetError);
create_exception!(tippet, StateStoreError, TippetError);
create_exception!(tippet, SchemaError, TippetError);

/// Wraps a Python exception inside `tippet_core::Error::Source` so it can cross
/// async Rust boundaries and be re-raised in Python with its exact original type
/// and message intact.
pub struct PythonSourceError {
    err: Mutex<Option<PyErr>>,
    summary: String,
}

impl PythonSourceError {
    pub fn new(py: Python<'_>, err: PyErr) -> Self {
        let summary = err.to_string();
        let _ = py;
        Self {
            err: Mutex::new(Some(err)),
            summary,
        }
    }

    pub fn take(&self, py: Python<'_>) -> Option<PyErr> {
        self.err
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|err| err.clone_ref(py))
    }
}

impl fmt::Debug for PythonSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PythonSourceError")
            .field("summary", &self.summary)
            .finish()
    }
}

impl fmt::Display for PythonSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

impl StdError for PythonSourceError {}

/// Convert a `tippet_core::Error` into the corresponding Python exception.
///
/// If the error wraps a `PythonSourceError`, the original Python exception is
/// returned untouched.
pub fn core_err_to_py_err(py: Python<'_>, err: CoreError) -> PyErr {
    match err {
        CoreError::Config(msg) => ConfigError::new_err(msg),
        CoreError::SchemaCollision { .. } => SchemaError::new_err(err.to_string()),
        CoreError::Sink(_) => SinkError::new_err(err.to_string()),
        CoreError::StateStore(_) => StateStoreError::new_err(err.to_string()),
        CoreError::Source(inner) => {
            if let Some(py_src_err) = inner.downcast_ref::<PythonSourceError>()
                && let Some(py_err) = py_src_err.take(py)
            {
                return py_err;
            }
            SourceError::new_err(format!("source error: {inner}"))
        }
        CoreError::TaskJoin(_) => TippetError::new_err(err.to_string()),
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("TippetError", m.py().get_type::<TippetError>())?;
    m.add("ConfigError", m.py().get_type::<ConfigError>())?;
    m.add("SourceError", m.py().get_type::<SourceError>())?;
    m.add("SinkError", m.py().get_type::<SinkError>())?;
    m.add("StateStoreError", m.py().get_type::<StateStoreError>())?;
    m.add("SchemaError", m.py().get_type::<SchemaError>())?;
    Ok(())
}
