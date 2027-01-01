mod arrow_bridge;
mod async_source;
mod error;
mod logging;
mod parquet;
mod pipeline;
mod source;

use pyo3::prelude::*;

#[pymodule]
fn _tippet(m: &Bound<'_, PyModule>) -> PyResult<()> {
    error::register(m)?;
    logging::register(m)?;
    parquet::register(m)?;
    pipeline::register(m)?;
    logging::maybe_init_from_env();
    Ok(())
}
