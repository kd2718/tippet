use std::sync::OnceLock;

use pyo3::prelude::*;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Registry;
use tracing_subscriber::reload;
use tracing_subscriber::prelude::*;

use crate::error::ConfigError;

const ENV_FILTER_VAR: &str = "TIPPET_LOG";

static FILTER_HANDLE: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    fn parse(value: &str) -> PyResult<Self> {
        match value.to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(ConfigError::new_err(format!(
                "invalid log format '{other}'; expected 'text' or 'json'"
            ))),
        }
    }
}

fn parse_filter(level: Option<&str>) -> PyResult<EnvFilter> {
    match level {
        Some(spec) => EnvFilter::try_new(spec).map_err(|err| {
            ConfigError::new_err(format!("invalid log level/filter '{spec}': {err}"))
        }),
        None => {
            if let Ok(env_spec) = std::env::var(ENV_FILTER_VAR)
                && !env_spec.trim().is_empty()
            {
                return EnvFilter::try_new(&env_spec).map_err(|err| {
                    ConfigError::new_err(format!(
                        "invalid {ENV_FILTER_VAR} filter '{env_spec}': {err}"
                    ))
                });
            }
            Ok(EnvFilter::new("info"))
        }
    }
}

/// Initialize Rust tracing only when `TIPPET_LOG` is explicitly set and non-empty.
pub fn maybe_init_from_env() {
    if FILTER_HANDLE.get().is_some() {
        return;
    }
    let Ok(spec) = std::env::var(ENV_FILTER_VAR) else {
        return;
    };
    if spec.trim().is_empty() {
        return;
    }
    let Ok(filter) = EnvFilter::try_new(spec) else {
        return;
    };
    install_subscriber(filter, LogFormat::Text);
}

fn install_subscriber(filter: EnvFilter, format: LogFormat) {
    let (filter_layer, handle) = reload::Layer::new(filter);
    let installed = match format {
        LogFormat::Text => tracing_subscriber::registry()
            .with(filter_layer)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .compact(),
            )
            .try_init()
            .is_ok(),
        LogFormat::Json => tracing_subscriber::registry()
            .with(filter_layer)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .json(),
            )
            .try_init()
            .is_ok(),
    };

    if installed {
        let _ = FILTER_HANDLE.set(handle);
    }
}

/// Enable or update structured Rust logging safely and idempotently.
#[pyfunction]
#[pyo3(signature = (level=None, *, format="text"))]
pub fn configure_logging(level: Option<&str>, format: &str) -> PyResult<()> {
    let parsed_format = LogFormat::parse(format)?;
    let filter = parse_filter(level)?;

    if let Some(handle) = FILTER_HANDLE.get() {
        let _ = handle.reload(filter);
        return Ok(());
    }

    install_subscriber(filter, parsed_format);
    Ok(())
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(configure_logging, m)?)?;
    Ok(())
}
