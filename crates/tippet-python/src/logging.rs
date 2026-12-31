use std::sync::OnceLock;

use pyo3::prelude::*;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::Registry;
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload;

use crate::error::ConfigError;

const ENV_FILTER_VAR: &str = "TIPPET_LOG";

type FilteredRegistry =
    tracing_subscriber::layer::Layered<reload::Layer<EnvFilter, Registry>, Registry>;
type BoxedFmtLayer = Box<dyn Layer<FilteredRegistry> + Send + Sync>;

struct LogHandles {
    filter: reload::Handle<EnvFilter, Registry>,
    fmt: reload::Handle<BoxedFmtLayer, FilteredRegistry>,
}

static LOG_HANDLES: OnceLock<LogHandles> = OnceLock::new();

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

fn read_env_filter() -> Option<String> {
    let spec = std::env::var(ENV_FILTER_VAR).ok()?;
    if spec.trim().is_empty() {
        return None;
    }
    Some(spec)
}

fn parse_filter(level: Option<&str>) -> PyResult<EnvFilter> {
    match level {
        Some(spec) => EnvFilter::try_new(spec).map_err(|err| {
            ConfigError::new_err(format!("invalid log level/filter '{spec}': {err}"))
        }),
        None => match read_env_filter() {
            Some(env_spec) => EnvFilter::try_new(&env_spec).map_err(|err| {
                ConfigError::new_err(format!(
                    "invalid {ENV_FILTER_VAR} filter '{env_spec}': {err}"
                ))
            }),
            None => Ok(EnvFilter::new("info")),
        },
    }
}

fn build_fmt_layer(format: LogFormat) -> BoxedFmtLayer {
    match format {
        LogFormat::Text => tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .compact()
            .boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .json()
            .boxed(),
    }
}

/// Initialize Rust tracing only when `TIPPET_LOG` is explicitly set and non-empty.
pub fn maybe_init_from_env() {
    if LOG_HANDLES.get().is_some() {
        return;
    }
    let Some(spec) = read_env_filter() else {
        return;
    };
    let Ok(filter) = EnvFilter::try_new(spec) else {
        return;
    };
    install_subscriber(filter, LogFormat::Text);
}

fn install_subscriber(filter: EnvFilter, format: LogFormat) {
    let (filter_layer, filter_handle) = reload::Layer::new(filter);
    let (fmt_layer, fmt_handle) = reload::Layer::new(build_fmt_layer(format));
    let installed = tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .try_init()
        .is_ok();

    if installed {
        let _ = LOG_HANDLES.set(LogHandles {
            filter: filter_handle,
            fmt: fmt_handle,
        });
    }
}

/// Enable or update structured Rust logging safely and idempotently.
#[pyfunction]
#[pyo3(signature = (level=None, *, format="text"))]
pub fn configure_logging(level: Option<&str>, format: &str) -> PyResult<()> {
    let parsed_format = LogFormat::parse(format)?;
    let filter = parse_filter(level)?;

    if let Some(handles) = LOG_HANDLES.get() {
        let _ = handles.filter.reload(filter);
        let _ = handles.fmt.reload(build_fmt_layer(parsed_format));
        return Ok(());
    }

    install_subscriber(filter, parsed_format);
    Ok(())
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(configure_logging, m)?)?;
    Ok(())
}
