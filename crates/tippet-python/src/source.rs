use std::sync::{Arc, Mutex};

use arrow_array::RecordBatch;
use arrow_array::ffi_stream::ArrowArrayStreamReader;
use arrow_schema::SchemaRef;
use futures_util::stream;
use pyo3::exceptions::{PyStopIteration, PyTypeError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::PyDict;
use tippet_core::{Error as CoreError, ExtractOptions, RecordBatchStream, Result, Source, async_trait};
use tokio::sync::{mpsc, oneshot};

use crate::arrow_bridge::{ImportedArrow, import_arrow_from_py, import_schema_from_py};
use crate::error::PythonSourceError;

enum AsyncOutcome {
    Item(Py<PyAny>),
    Done,
    Err(PyErr),
}

/// Internal bridge allowing the background `asyncio` event loop to resolve a
/// Tokio `oneshot` without blocking the event loop thread.
#[pyclass]
struct AsyncCompleter {
    tx: Mutex<Option<oneshot::Sender<AsyncOutcome>>>,
}

impl AsyncCompleter {
    fn new(tx: oneshot::Sender<AsyncOutcome>) -> Self {
        Self {
            tx: Mutex::new(Some(tx)),
        }
    }

    fn complete(&self, outcome: AsyncOutcome) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(outcome);
        }
    }
}

#[pymethods]
impl AsyncCompleter {
    fn set_item(&self, item: Py<PyAny>) {
        self.complete(AsyncOutcome::Item(item));
    }

    fn set_done(&self) {
        self.complete(AsyncOutcome::Done);
    }

    fn set_error(&self, exc: &Bound<'_, PyAny>) {
        let err = PyErr::from_value(exc.clone());
        self.complete(AsyncOutcome::Err(err));
    }
}

/// Shared handle that allows `PyPipeline::run()` to await clean shutdown
/// (`cancel` + `aclose`) of an async Python **Source** even after early
/// cancellation or **Sink** failure.
#[derive(Clone, Default)]
pub struct AsyncCleanupHandle {
    driver: Arc<Mutex<Option<Py<PyAny>>>>,
}

impl AsyncCleanupHandle {
    fn register(&self, driver: Py<PyAny>) {
        *self.driver.lock().unwrap_or_else(|e| e.into_inner()) = Some(driver);
    }

    fn mark_exhausted(&self) {
        let driver = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(driver) = driver {
            Python::attach(|_| drop(driver));
        }
    }

    /// Cancel any in-flight `__anext__` task and await `aclose()` on the
    /// background `asyncio` event loop if the async generator was not already
    /// cleanly exhausted.
    pub async fn close_async(&self) {
        let Some(driver) = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };

        let (tx, rx) = oneshot::channel();
        let schedule_res = Python::attach(|py| -> PyResult<()> {
            let completer = Py::new(py, AsyncCompleter::new(tx))?;
            driver.bind(py).call_method1("schedule_close", (completer,))?;
            Ok(())
        });

        if let Err(err) = schedule_res {
            tracing::warn!(error = %err, "failed to schedule async source cleanup");
            Python::attach(|_| drop(driver));
            return;
        }

        if let Ok(AsyncOutcome::Err(err)) = rx.await {
            tracing::warn!(error = %err, "async source aclose() raised an error during cleanup");
        }
        Python::attach(|_| drop(driver));
    }
}

/// Wraps a synchronous or asynchronous Python **Source** object as a `tippet_core::Source`.
pub struct PySourceAdapter {
    source_obj: Py<PyAny>,
    cached_schema: Option<SchemaRef>,
    cleanup: AsyncCleanupHandle,
}

impl PySourceAdapter {
    /// Validate that `source` implements `extract()` and eagerly resolve its
    /// optional `schema()` once (so `has_static_schema()` is accurate without
    /// calling `schema()` twice).
    pub fn prepare(py: Python<'_>, source: &Bound<'_, PyAny>) -> PyResult<Self> {
        if !source.hasattr("extract")? {
            return Err(PyTypeError::new_err(
                "source must define an extract(options) method returning an iterator or async iterator of Arrow objects",
            ));
        }

        let cached_schema = resolve_static_schema(py, source)?;
        Ok(Self {
            source_obj: source.clone().unbind(),
            cached_schema,
            cleanup: AsyncCleanupHandle::default(),
        })
    }

    pub fn static_schema(&self) -> Option<&SchemaRef> {
        self.cached_schema.as_ref()
    }

    pub fn cleanup_handle(&self) -> AsyncCleanupHandle {
        self.cleanup.clone()
    }
}

static DEFAULT_SOURCE_SCHEMA: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static EXTRACT_OPTIONS_CLS: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static CREATE_ASYNC_DRIVER: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

fn is_default_source_schema(py: Python<'_>, schema_attr: &Bound<'_, PyAny>) -> bool {
    let Ok(func) = schema_attr.getattr("__func__") else {
        return false;
    };
    let Ok(default_schema) = DEFAULT_SOURCE_SCHEMA.get_or_try_init(py, || {
        let mod_source = py.import("tippet.source")?;
        let source_cls = mod_source.getattr("Source")?;
        Ok::<_, PyErr>(source_cls.getattr("schema")?.unbind())
    }) else {
        return false;
    };
    func.is(default_schema.bind(py))
}

fn resolve_static_schema(py: Python<'_>, source: &Bound<'_, PyAny>) -> PyResult<Option<SchemaRef>> {
    if !source.hasattr("schema")? {
        return Ok(None);
    }
    let schema_attr = source.getattr("schema")?;
    if schema_attr.is_none() || is_default_source_schema(py, &schema_attr) {
        return Ok(None);
    }

    let result = if schema_attr.is_callable() && !schema_attr.hasattr("__arrow_c_schema__")? {
        schema_attr.call0()?
    } else {
        schema_attr
    };

    if result.is_none() {
        return Ok(None);
    }

    import_schema_from_py(&result).map(Some)
}

fn wrap_py_err(err: PyErr) -> CoreError {
    CoreError::source(PythonSourceError::new(err))
}

fn build_py_extract_options(py: Python<'_>, options: &ExtractOptions) -> PyResult<Py<PyAny>> {
    let cls = EXTRACT_OPTIONS_CLS.get_or_try_init(py, || {
        let mod_source = py.import("tippet.source")?;
        Ok::<_, PyErr>(mod_source.getattr("ExtractOptions")?.unbind())
    })?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("batch_size", options.batch_size)?;
    kwargs.set_item("cursor", py.None())?;
    let obj = cls.bind(py).call((), Some(&kwargs))?;
    Ok(obj.unbind())
}

enum ExtractedIter {
    Sync(Py<PyAny>),
    Async(Py<PyAny>),
}

fn call_extract_iter(
    py: Python<'_>,
    source_obj: &Py<PyAny>,
    options: &ExtractOptions,
) -> std::result::Result<ExtractedIter, CoreError> {
    let py_options = build_py_extract_options(py, options).map_err(wrap_py_err)?;
    let source_bound = source_obj.bind(py);
    let iterable = source_bound
        .call_method1("extract", (py_options,))
        .map_err(wrap_py_err)?;

    if iterable.hasattr("__aiter__").map_err(wrap_py_err)? {
        let aiter = iterable.call_method0("__aiter__").map_err(wrap_py_err)?;
        let create_driver = CREATE_ASYNC_DRIVER
            .get_or_try_init(py, || {
                let mod_rt = py.import("tippet._async_runtime")?;
                Ok::<_, PyErr>(mod_rt.getattr("create_driver")?.unbind())
            })
            .map_err(wrap_py_err)?;
        let driver = create_driver
            .bind(py)
            .call1((aiter,))
            .map_err(wrap_py_err)?;
        return Ok(ExtractedIter::Async(driver.unbind()));
    }

    // Detect plain coroutine functions (async def without yield) and close the
    // coroutine cleanly to avoid RuntimeWarning before raising TypeError.
    if !iterable.hasattr("__iter__").map_err(wrap_py_err)?
        && iterable.hasattr("__await__").map_err(wrap_py_err)?
    {
        if let Ok(close_fn) = iterable.getattr("close") {
            let _ = close_fn.call0();
        }
        return Err(wrap_py_err(PyTypeError::new_err(
            "extract() returned a coroutine; async sources must be async generators (use 'yield') or return an AsyncIterator",
        )));
    }

    let iter = iterable.try_iter().map_err(wrap_py_err)?;
    Ok(ExtractedIter::Sync(iter.into_any().unbind()))
}

enum NextItem {
    Batch(RecordBatch),
    Stream(ArrowArrayStreamReader),
    Done,
}

fn pull_next_item(py: Python<'_>, iter_obj: &Py<PyAny>) -> std::result::Result<NextItem, CoreError> {
    let iter = iter_obj.bind(py);
    let item = match iter.call_method0("__next__") {
        Ok(val) => val,
        Err(err) if err.is_instance_of::<PyStopIteration>(py) => return Ok(NextItem::Done),
        Err(err) => return Err(wrap_py_err(err)),
    };

    import_item(item)
}

fn import_item(item: Bound<'_, PyAny>) -> std::result::Result<NextItem, CoreError> {
    match import_arrow_from_py(&item) {
        Ok(ImportedArrow::Batch(batch)) => Ok(NextItem::Batch(batch)),
        Ok(ImportedArrow::Stream(reader)) => Ok(NextItem::Stream(reader)),
        Err(err) => Err(wrap_py_err(err)),
    }
}

fn pull_next_from_stream(
    reader: &mut ArrowArrayStreamReader,
) -> Option<std::result::Result<RecordBatch, CoreError>> {
    reader.next().map(|res| res.map_err(CoreError::source))
}

struct AsyncStreamState {
    driver: Py<PyAny>,
    cleanup: AsyncCleanupHandle,
    active_stream: Option<ArrowArrayStreamReader>,
    done: bool,
}

async fn poll_async_next(state: &mut AsyncStreamState) -> Option<Result<RecordBatch>> {
    loop {
        if state.done {
            return None;
        }

        if let Some(mut reader) = state.active_stream.take() {
            let join_res = tokio::task::spawn_blocking(move || {
                let next = Python::attach(|_| pull_next_from_stream(&mut reader));
                (reader, next)
            })
            .await;

            let (reader, next) = match join_res {
                Ok(pair) => pair,
                Err(err) => {
                    state.done = true;
                    return Some(Err(CoreError::TaskJoin(err.to_string())));
                }
            };

            match next {
                Some(Ok(batch)) => {
                    state.active_stream = Some(reader);
                    return Some(Ok(batch));
                }
                Some(Err(err)) => {
                    state.done = true;
                    return Some(Err(err));
                }
                None => {
                    continue;
                }
            }
        }

        let (tx, rx) = oneshot::channel();
        let schedule_res = Python::attach(|py| -> PyResult<()> {
            let completer = Py::new(py, AsyncCompleter::new(tx))?;
            state
                .driver
                .bind(py)
                .call_method1("schedule_next", (completer,))?;
            Ok(())
        });

        if let Err(err) = schedule_res {
            state.done = true;
            return Some(Err(wrap_py_err(err)));
        }

        match rx.await {
            Ok(AsyncOutcome::Item(py_item)) => {
                let imported = Python::attach(|py| import_item(py_item.into_bound(py)));
                match imported {
                    Ok(NextItem::Batch(batch)) => return Some(Ok(batch)),
                    Ok(NextItem::Stream(reader)) => {
                        state.active_stream = Some(reader);
                    }
                    Ok(NextItem::Done) => {
                        state.done = true;
                        state.cleanup.mark_exhausted();
                        return None;
                    }
                    Err(err) => {
                        state.done = true;
                        return Some(Err(err));
                    }
                }
            }
            Ok(AsyncOutcome::Done) => {
                state.done = true;
                state.cleanup.mark_exhausted();
                return None;
            }
            Ok(AsyncOutcome::Err(err)) => {
                state.done = true;
                return Some(Err(wrap_py_err(err)));
            }
            Err(_) => {
                state.done = true;
                return None;
            }
        }
    }
}

#[async_trait]
impl Source for PySourceAdapter {
    fn has_static_schema(&self) -> bool {
        self.cached_schema.is_some()
    }

    async fn schema(&self) -> Result<SchemaRef> {
        self.cached_schema
            .clone()
            .ok_or_else(|| CoreError::config("source does not declare a static schema"))
    }

    async fn extract(&self, options: ExtractOptions) -> Result<RecordBatchStream> {
        let source_obj = Python::attach(|py| self.source_obj.clone_ref(py));
        let extracted = tokio::task::spawn_blocking(move || {
            Python::attach(|py| call_extract_iter(py, &source_obj, &options))
        })
        .await
        .map_err(|err| CoreError::TaskJoin(err.to_string()))??;

        match extracted {
            ExtractedIter::Async(driver) => {
                let driver_for_cleanup = Python::attach(|py| driver.clone_ref(py));
                self.cleanup.register(driver_for_cleanup);

                let state = AsyncStreamState {
                    driver,
                    cleanup: self.cleanup.clone(),
                    active_stream: None,
                    done: false,
                };
                let batch_stream = stream::unfold(state, |mut state| async move {
                    poll_async_next(&mut state).await.map(|item| (item, state))
                });
                Ok(Box::pin(batch_stream))
            }
            ExtractedIter::Sync(iter_obj) => {
                let (tx, rx) = mpsc::channel::<Result<RecordBatch>>(2);

                tokio::task::spawn_blocking(move || {
                    let mut active_stream: Option<ArrowArrayStreamReader> = None;
                    loop {
                        if tx.is_closed() {
                            break;
                        }

                        if let Some(ref mut reader) = active_stream {
                            // Hold the GIL while advancing the C Arrow stream in case it is backed
                            // by a Python generator / RecordBatchReader callback.
                            let next = Python::attach(|_| pull_next_from_stream(reader));
                            match next {
                                Some(Ok(batch)) => {
                                    if tx.blocking_send(Ok(batch)).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                Some(Err(err)) => {
                                    let _ = tx.blocking_send(Err(err));
                                    break;
                                }
                                None => {
                                    active_stream = None;
                                    continue;
                                }
                            }
                        }

                        let next = Python::attach(|py| pull_next_item(py, &iter_obj));
                        match next {
                            Ok(NextItem::Batch(batch)) => {
                                if tx.blocking_send(Ok(batch)).is_err() {
                                    break;
                                }
                            }
                            Ok(NextItem::Stream(reader)) => {
                                active_stream = Some(reader);
                            }
                            Ok(NextItem::Done) => break,
                            Err(err) => {
                                let _ = tx.blocking_send(Err(err));
                                break;
                            }
                        }
                    }
                });

                let batch_stream = stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|item| (item, rx))
                });
                Ok(Box::pin(batch_stream))
            }
        }
    }
}
