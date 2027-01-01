use std::sync::{Arc, Mutex};

use arrow_array::RecordBatch;
use arrow_array::ffi_stream::ArrowArrayStreamReader;
use futures_util::stream;
use pyo3::prelude::*;
use tippet_core::{Error as CoreError, RecordBatchStream, Result};
use tokio::sync::oneshot;

use crate::arrow_bridge::{ImportedArrow, import_arrow_from_py};
use crate::source::{pull_next_from_stream, wrap_py_err};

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

fn schedule_driver_op(
    driver: &Py<PyAny>,
    method: &str,
) -> PyResult<oneshot::Receiver<AsyncOutcome>> {
    let (tx, rx) = oneshot::channel();
    Python::attach(|py| -> PyResult<()> {
        let completer = Py::new(py, AsyncCompleter::new(tx))?;
        driver.bind(py).call_method1(method, (completer,))?;
        Ok(())
    })?;
    Ok(rx)
}

/// Shared handle that allows `PyPipeline::run()` to await clean shutdown
/// (`cancel` + `aclose`) of an async Python **Source** even after early
/// cancellation or **Sink** failure.
#[derive(Clone, Default)]
pub struct AsyncCleanupHandle {
    driver: Arc<Mutex<Option<Py<PyAny>>>>,
}

impl AsyncCleanupHandle {
    pub(crate) fn register(&self, driver: Py<PyAny>) {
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

        let rx = match schedule_driver_op(&driver, "schedule_close") {
            Ok(rx) => rx,
            Err(err) => {
                tracing::warn!(error = %err, "failed to schedule async source cleanup");
                Python::attach(|_| drop(driver));
                return;
            }
        };

        if let Ok(AsyncOutcome::Err(err)) = rx.await {
            tracing::warn!(error = %err, "async source aclose() raised an error during cleanup");
        }
        Python::attach(|_| drop(driver));
    }
}

struct AsyncStreamState {
    driver: Py<PyAny>,
    cleanup: AsyncCleanupHandle,
    active_stream: Option<ArrowArrayStreamReader>,
    done: bool,
}

pub(crate) fn async_driver_stream(
    driver: Py<PyAny>,
    cleanup: AsyncCleanupHandle,
) -> RecordBatchStream {
    let state = AsyncStreamState {
        driver,
        cleanup,
        active_stream: None,
        done: false,
    };
    let batch_stream = stream::unfold(state, |mut state| async move {
        poll_async_next(&mut state).await.map(|item| (item, state))
    });
    Box::pin(batch_stream)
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

        let rx = match schedule_driver_op(&state.driver, "schedule_next") {
            Ok(rx) => rx,
            Err(err) => {
                state.done = true;
                return Some(Err(wrap_py_err(err)));
            }
        };

        match rx.await {
            Ok(AsyncOutcome::Item(py_item)) => {
                let imported = Python::attach(|py| {
                    import_arrow_from_py(&py_item.into_bound(py)).map_err(wrap_py_err)
                });
                match imported {
                    Ok(ImportedArrow::Batch(batch)) => return Some(Ok(batch)),
                    Ok(ImportedArrow::Stream(reader)) => {
                        state.active_stream = Some(reader);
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
                return Some(Err(CoreError::source(std::io::Error::other(
                    "async source task terminated unexpectedly without producing a result",
                ))));
            }
        }
    }
}
