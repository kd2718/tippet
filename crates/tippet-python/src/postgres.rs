use std::sync::Arc;

use pyo3::prelude::*;
use tippet_core::StateStore;
use tippet_postgres::{
    DEFAULT_POOL_MAX_SIZE, DEFAULT_STATE_TABLE, PostgresConnection, PostgresConnectionConfig,
    PostgresError, PostgresSource, PostgresSourceConfig, PostgresStateStore,
    PostgresStateStoreConfig, SourceMode, UnknownTypePolicy,
};

use crate::error::{ConfigError, StateStoreError, core_err_to_py_err};
use crate::pipeline::runtime;
use crate::state::{PyCursor, load_cursor};

fn pg_err_to_py_err(py: Python<'_>, err: PostgresError) -> PyErr {
    core_err_to_py_err(py, err.into())
}

fn pg_state_store_err_to_py_err(err: PostgresError) -> PyErr {
    match err {
        PostgresError::Config(msg) => ConfigError::new_err(msg),
        other => StateStoreError::new_err(format!("state store error: {other}")),
    }
}

fn parse_unknown_types(value: &str) -> PyResult<UnknownTypePolicy> {
    match value.to_ascii_lowercase().as_str() {
        "fail" => Ok(UnknownTypePolicy::Fail),
        "text" => Ok(UnknownTypePolicy::Text),
        other => Err(ConfigError::new_err(format!(
            "invalid unknown_types '{other}'; expected 'fail' or 'text'"
        ))),
    }
}

fn unknown_types_str(policy: UnknownTypePolicy) -> &'static str {
    match policy {
        UnknownTypePolicy::Fail => "fail",
        UnknownTypePolicy::Text => "text",
    }
}

fn split_qualified_table(raw: &str) -> PyResult<(Option<&str>, &str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::new_err("table entries must not be empty"));
    }
    let mut parts = trimmed.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(table), None, None) => Ok((None, table)),
        (Some(schema), Some(table), None)
            if !schema.trim().is_empty() && !table.trim().is_empty() =>
        {
            Ok((Some(schema.trim()), table.trim()))
        }
        _ => Err(ConfigError::new_err(format!(
            "invalid table identifier '{trimmed}'"
        ))),
    }
}

fn build_source_config(
    table: Option<String>,
    query: Option<String>,
    schema: Option<String>,
    cursor_column: Option<String>,
    policy: UnknownTypePolicy,
) -> PyResult<PostgresSourceConfig> {
    let mut config = match (table, query) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::new_err(
                "specify either 'table' or 'query', not both",
            ));
        }
        (None, None) => {
            return Err(ConfigError::new_err("specify either 'table' or 'query'"));
        }
        (Some(table), None) => {
            let mut cfg = PostgresSourceConfig::table(table);
            if let Some(s) = schema {
                cfg = cfg.with_schema(s);
            }
            cfg
        }
        (None, Some(sql)) => {
            if schema.is_some() {
                return Err(ConfigError::new_err(
                    "'schema' cannot be combined with 'query'",
                ));
            }
            PostgresSourceConfig::query(sql)
        }
    };

    if let Some(col) = cursor_column {
        config = config.with_cursor_column(col);
    }
    Ok(config.with_unknown_types(policy))
}

fn build_source(
    py: Python<'_>,
    connection: &PostgresConnection,
    config: PostgresSourceConfig,
) -> PyResult<PyPostgresSource> {
    let source = connection
        .source(config.clone())
        .map_err(|err| pg_err_to_py_err(py, err))?;
    Ok(PyPostgresSource { source, config })
}

fn build_state_store_config(
    schema: Option<String>,
    table: String,
) -> PyResult<PostgresStateStoreConfig> {
    let mut config = PostgresStateStoreConfig::new(table);
    if let Some(s) = schema {
        config = config.with_schema(s);
    }
    config.validate().map_err(pg_state_store_err_to_py_err)?;
    Ok(config)
}

fn init_state_store(
    py: Python<'_>,
    connection: &PostgresConnection,
    schema: Option<String>,
    table: String,
) -> PyResult<PyPostgresStateStore> {
    let config = build_state_store_config(schema, table)?;
    let rt = runtime()?;
    let conn = connection.clone();
    let store = py
        .detach(move || rt.block_on(conn.state_store(config)))
        .map_err(pg_state_store_err_to_py_err)?;
    Ok(PyPostgresStateStore {
        store: Arc::new(store),
    })
}

/// Reusable, thread-safe PostgreSQL connection pool shared across **Pipelines**.
#[pyclass(name = "PostgresConnection", frozen)]
#[derive(Debug, Clone)]
pub struct PyPostgresConnection {
    inner: PostgresConnection,
    max_pool_size: usize,
}

#[pymethods]
impl PyPostgresConnection {
    #[new]
    #[pyo3(signature = (url, *, max_pool_size=DEFAULT_POOL_MAX_SIZE))]
    fn new(py: Python<'_>, url: String, max_pool_size: usize) -> PyResult<Self> {
        let config = PostgresConnectionConfig::new(url).with_max_pool_size(max_pool_size);
        let inner = PostgresConnection::new(config).map_err(|err| pg_err_to_py_err(py, err))?;
        Ok(Self {
            inner,
            max_pool_size,
        })
    }

    #[getter]
    fn max_pool_size(&self) -> usize {
        self.max_pool_size
    }

    /// Verify connectivity by checking out a pooled connection and running `SELECT 1`.
    fn check(&self, py: Python<'_>) -> PyResult<()> {
        let rt = runtime()?;
        let conn = self.inner.clone();
        py.detach(move || rt.block_on(conn.check_connection()))
            .map_err(|err| pg_err_to_py_err(py, err))
    }

    /// Build a single-table or custom-SQL `PostgresSource` bound to this pool.
    #[pyo3(signature = (
        *,
        table=None,
        query=None,
        schema=None,
        cursor_column=None,
        unknown_types="fail",
    ))]
    fn source(
        &self,
        py: Python<'_>,
        table: Option<String>,
        query: Option<String>,
        schema: Option<String>,
        cursor_column: Option<String>,
        unknown_types: &str,
    ) -> PyResult<PyPostgresSource> {
        let policy = parse_unknown_types(unknown_types)?;
        let config = build_source_config(table, query, schema, cursor_column, policy)?;
        build_source(py, &self.inner, config)
    }

    /// Expand a list of table identifiers (`"table"` or `"schema.table"`) into
    /// `PostgresSource` instances sharing this connection pool.
    #[pyo3(signature = (
        tables,
        *,
        schema=None,
        cursor_column=None,
        unknown_types="fail",
    ))]
    fn table_sources(
        &self,
        py: Python<'_>,
        tables: Vec<String>,
        schema: Option<String>,
        cursor_column: Option<String>,
        unknown_types: &str,
    ) -> PyResult<Vec<PyPostgresSource>> {
        if tables.is_empty() {
            return Err(ConfigError::new_err("tables must not be empty"));
        }
        if let Some(ref s) = schema
            && s.trim().is_empty()
        {
            return Err(ConfigError::new_err(
                "schema name must not be empty when specified",
            ));
        }
        let policy = parse_unknown_types(unknown_types)?;

        let mut sources = Vec::with_capacity(tables.len());
        for raw_table in &tables {
            let (qualified_schema, table_name) = split_qualified_table(raw_table)?;
            let effective_schema = qualified_schema
                .map(str::to_string)
                .or_else(|| schema.clone());
            let config = build_source_config(
                Some(table_name.to_string()),
                None,
                effective_schema,
                cursor_column.clone(),
                policy,
            )?;
            sources.push(build_source(py, &self.inner, config)?);
        }

        Ok(sources)
    }

    /// Initialize a `PostgresStateStore` sharing this connection pool,
    /// auto-creating the state table if it does not already exist.
    #[pyo3(signature = (*, schema=None, table=DEFAULT_STATE_TABLE.to_string()))]
    fn state_store(
        &self,
        py: Python<'_>,
        schema: Option<String>,
        table: String,
    ) -> PyResult<PyPostgresStateStore> {
        init_state_store(py, &self.inner, schema, table)
    }

    fn __repr__(&self) -> String {
        format!("PostgresConnection(max_pool_size={})", self.max_pool_size)
    }
}

/// Native Rust PostgreSQL **Source** handle.
#[pyclass(name = "PostgresSource", frozen)]
#[derive(Debug, Clone)]
pub struct PyPostgresSource {
    pub(crate) source: PostgresSource,
    config: PostgresSourceConfig,
}

#[pymethods]
impl PyPostgresSource {
    #[new]
    #[pyo3(signature = (
        connection,
        *,
        table=None,
        query=None,
        schema=None,
        cursor_column=None,
        unknown_types="fail",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        connection: &PyPostgresConnection,
        table: Option<String>,
        query: Option<String>,
        schema: Option<String>,
        cursor_column: Option<String>,
        unknown_types: &str,
    ) -> PyResult<Self> {
        let policy = parse_unknown_types(unknown_types)?;
        let config = build_source_config(table, query, schema, cursor_column, policy)?;
        build_source(py, &connection.inner, config)
    }

    #[getter]
    fn table(&self) -> Option<&str> {
        match &self.config.mode {
            SourceMode::Table { table, .. } => Some(table.as_str()),
            SourceMode::Query { .. } => None,
        }
    }

    #[getter]
    fn query(&self) -> Option<&str> {
        match &self.config.mode {
            SourceMode::Query { sql } => Some(sql.as_str()),
            SourceMode::Table { .. } => None,
        }
    }

    #[getter]
    fn schema(&self) -> Option<&str> {
        match &self.config.mode {
            SourceMode::Table { schema, .. } => schema.as_deref(),
            SourceMode::Query { .. } => None,
        }
    }

    #[getter]
    fn cursor_column(&self) -> Option<&str> {
        self.config.cursor_column.as_deref()
    }

    #[getter]
    fn unknown_types(&self) -> &'static str {
        unknown_types_str(self.config.unknown_types)
    }

    fn __repr__(&self) -> String {
        match &self.config.mode {
            SourceMode::Table { schema, table } => format!(
                "PostgresSource(table={table:?}, schema={schema:?}, cursor_column={:?}, unknown_types={:?})",
                self.config.cursor_column,
                self.unknown_types()
            ),
            SourceMode::Query { sql } => format!(
                "PostgresSource(query={sql:?}, cursor_column={:?}, unknown_types={:?})",
                self.config.cursor_column,
                self.unknown_types()
            ),
        }
    }
}

/// PostgreSQL-backed **State Store** sharing a `PostgresConnection` pool.
#[pyclass(name = "PostgresStateStore", frozen)]
#[derive(Debug, Clone)]
pub struct PyPostgresStateStore {
    store: Arc<PostgresStateStore>,
}

impl PyPostgresStateStore {
    pub(crate) fn as_state_store(&self) -> Arc<dyn StateStore> {
        Arc::clone(&self.store) as Arc<dyn StateStore>
    }
}

#[pymethods]
impl PyPostgresStateStore {
    #[new]
    #[pyo3(signature = (connection, *, schema=None, table=DEFAULT_STATE_TABLE.to_string()))]
    fn new(
        py: Python<'_>,
        connection: &PyPostgresConnection,
        schema: Option<String>,
        table: String,
    ) -> PyResult<Self> {
        init_state_store(py, &connection.inner, schema, table)
    }

    #[getter]
    fn schema(&self) -> Option<&str> {
        self.store.config().schema.as_deref()
    }

    #[getter]
    fn table(&self) -> &str {
        &self.store.config().table
    }

    /// Load the last persisted **Cursor** for `pipeline_id`, or `None` if absent.
    fn get(&self, py: Python<'_>, pipeline_id: &str) -> PyResult<Option<PyCursor>> {
        let store = self.as_state_store();
        load_cursor(py, &store, pipeline_id)
    }

    fn __repr__(&self) -> String {
        format!(
            "PostgresStateStore(schema={:?}, table={:?})",
            self.schema(),
            self.table()
        )
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyPostgresConnection>()?;
    m.add_class::<PyPostgresSource>()?;
    m.add_class::<PyPostgresStateStore>()?;
    Ok(())
}
