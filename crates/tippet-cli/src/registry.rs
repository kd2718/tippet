use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tippet_core::{Sink, Source, StateStore};
use tippet_parquet::{ParquetSink, ParquetSinkConfig};
use tippet_postgres::{
    PostgresConnection, PostgresConnectionConfig, PostgresSourceConfig, PostgresStateStoreConfig,
};

use crate::config::{ResolvedSink, ResolvedSource};
use crate::error::CliError;

/// Type-erased handle to a reusable **Connection** instance owned by a **Connector**.
pub type ConnectionHandle = Arc<dyn Any + Send + Sync>;

/// Write statistics reported by a **Sink** after a **Pipeline** completes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SinkStats {
    pub files_written: u64,
    pub bytes_written: u64,
}

/// Constructed **Sink** paired with a closure for reading committed write statistics.
pub struct BuiltSink {
    pub sink: Box<dyn Sink>,
    pub stats: Arc<dyn Fn() -> SinkStats + Send + Sync>,
}

/// Factory for a compile-time registered **Connector**.
#[async_trait]
pub trait ConnectorFactory: Send + Sync {
    /// Canonical connector type identifier (e.g. `"postgres"`, `"parquet"`).
    fn connector_type(&self) -> &'static str;

    /// Build a reusable **Connection** handle from `[connections.<name>]` settings.
    fn build_connection(
        &self,
        name: &str,
        _settings: &toml::Table,
    ) -> Result<ConnectionHandle, CliError> {
        Err(CliError::config(format!(
            "connector '{}' does not support named connections (connection '{name}')",
            self.connector_type()
        )))
    }

    /// Perform a non-mutating health check on a **Connection** during `--dry-run`.
    async fn check_connection(&self, _conn: &ConnectionHandle) -> Result<(), CliError> {
        Ok(())
    }

    /// Validate **Source** configuration without starting extraction or allocating runtime handles.
    fn validate_source(
        &self,
        _conn: Option<&ConnectionHandle>,
        _source: &ResolvedSource,
    ) -> Result<(), CliError> {
        Ok(())
    }

    /// Build a **Source** for a single resolved **Pipeline**.
    fn build_source(
        &self,
        _conn: Option<&ConnectionHandle>,
        _source: &ResolvedSource,
    ) -> Result<Box<dyn Source>, CliError> {
        Err(CliError::config(format!(
            "connector '{}' does not provide a source",
            self.connector_type()
        )))
    }

    /// Validate **Sink** configuration without creating directories or writing files.
    fn validate_sink(&self, _sink: &ResolvedSink) -> Result<(), CliError> {
        Ok(())
    }

    /// Build a **Sink** for a single resolved **Pipeline**.
    fn build_sink(
        &self,
        _conn: Option<&ConnectionHandle>,
        _sink: &ResolvedSink,
    ) -> Result<BuiltSink, CliError> {
        Err(CliError::config(format!(
            "connector '{}' does not provide a sink",
            self.connector_type()
        )))
    }

    /// Build a **State Store** backed by this **Connector**'s **Connection**.
    async fn build_state_store(
        &self,
        _conn: &ConnectionHandle,
        _schema: Option<String>,
        _table: String,
    ) -> Result<Arc<dyn StateStore>, CliError> {
        Err(CliError::config(format!(
            "connector '{}' does not provide a state store",
            self.connector_type()
        )))
    }
}

/// Single-point compile-time registry of built-in (and test) **Connector** factories.
#[derive(Default)]
pub struct ConnectorRegistry {
    factories: HashMap<&'static str, Arc<dyn ConnectorFactory>>,
}

impl ConnectorRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register all built-in Milestone 1 **Connectors** (PostgreSQL and Parquet).
    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(PostgresConnectorFactory));
        registry.register(Arc::new(ParquetConnectorFactory));
        registry
    }

    /// Register a **Connector** factory, replacing any prior factory with the same type.
    pub fn register(&mut self, factory: Arc<dyn ConnectorFactory>) {
        self.factories.insert(factory.connector_type(), factory);
    }

    /// Look up a registered **Connector** factory by type name.
    pub fn get(&self, connector_type: &str) -> Result<Arc<dyn ConnectorFactory>, CliError> {
        self.factories
            .get(connector_type)
            .cloned()
            .ok_or_else(|| CliError::config(format!("unknown connector type '{connector_type}'")))
    }
}

struct PostgresConnectorFactory;

fn downcast_pg_conn<'a>(
    conn: Option<&'a ConnectionHandle>,
    context: &str,
) -> Result<&'a PostgresConnection, CliError> {
    let conn = conn.ok_or_else(|| {
        CliError::config(format!("postgres {context} requires a named connection"))
    })?;
    conn.downcast_ref::<PostgresConnection>().ok_or_else(|| {
        CliError::config(format!(
            "invalid connection type for postgres {context}; expected a postgres connection"
        ))
    })
}

#[async_trait]
impl ConnectorFactory for PostgresConnectorFactory {
    fn connector_type(&self) -> &'static str {
        "postgres"
    }

    fn build_connection(
        &self,
        name: &str,
        settings: &toml::Table,
    ) -> Result<ConnectionHandle, CliError> {
        let cfg: PostgresConnectionConfig = settings.clone().try_into().map_err(|err| {
            CliError::config(format!("invalid postgres connection '{name}': {err}"))
        })?;
        let conn = PostgresConnection::new(cfg).map_err(|err| {
            CliError::config(format!("invalid postgres connection '{name}': {err}"))
        })?;
        Ok(Arc::new(conn))
    }

    async fn check_connection(&self, conn: &ConnectionHandle) -> Result<(), CliError> {
        let pg_conn = downcast_pg_conn(Some(conn), "check")?;
        pg_conn
            .check_connection()
            .await
            .map_err(|err| CliError::runtime(format!("postgres connection check failed: {err}")))
    }

    fn validate_source(
        &self,
        conn: Option<&ConnectionHandle>,
        source: &ResolvedSource,
    ) -> Result<(), CliError> {
        let _ = self.build_source(conn, source)?;
        Ok(())
    }

    fn build_source(
        &self,
        conn: Option<&ConnectionHandle>,
        source: &ResolvedSource,
    ) -> Result<Box<dyn Source>, CliError> {
        if let Some(unknown) = source.extra.keys().next() {
            let keys: Vec<&str> = source.extra.keys().map(String::as_str).collect();
            return Err(CliError::config(format!(
                "unknown field(s) in postgres source config: {} (first: '{unknown}')",
                keys.join(", ")
            )));
        }
        let pg_conn = downcast_pg_conn(conn, "source")?;

        let mut cfg = match (&source.table, &source.query) {
            (Some(table), None) => {
                let mut c = PostgresSourceConfig::table(table.as_str());
                if let Some(ref schema) = source.schema {
                    c = c.with_schema(schema.as_str());
                }
                c
            }
            (None, Some(query)) => PostgresSourceConfig::query(query.as_str()),
            (Some(_), Some(_)) => {
                return Err(CliError::config(
                    "postgres source cannot specify both 'table' and 'query'",
                ));
            }
            (None, None) => {
                return Err(CliError::config(
                    "postgres source requires either 'table' or 'query'",
                ));
            }
        };

        if let Some(ref col) = source.cursor_column {
            cfg = cfg.with_cursor_column(col.as_str());
        }
        if let Some(policy) = source.unknown_types {
            cfg = cfg.with_unknown_types(policy);
        }

        let pg_source = pg_conn
            .source(cfg)
            .map_err(|err| CliError::config(format!("invalid postgres source: {err}")))?;
        Ok(Box::new(pg_source))
    }

    async fn build_state_store(
        &self,
        conn: &ConnectionHandle,
        schema: Option<String>,
        table: String,
    ) -> Result<Arc<dyn StateStore>, CliError> {
        let pg_conn = downcast_pg_conn(Some(conn), "state store")?;
        let mut cfg = PostgresStateStoreConfig::new(table);
        if let Some(s) = schema {
            cfg = cfg.with_schema(s);
        }
        let store = pg_conn.state_store(cfg).await.map_err(|err| {
            CliError::runtime(format!("failed to initialize postgres state store: {err}"))
        })?;
        Ok(Arc::new(store))
    }
}

struct ParquetConnectorFactory;

fn parse_parquet_config(sink: &ResolvedSink) -> Result<ParquetSinkConfig, CliError> {
    let cfg: ParquetSinkConfig = sink
        .settings
        .clone()
        .try_into()
        .map_err(|err| CliError::config(format!("invalid parquet sink config: {err}")))?;
    cfg.validate()
        .map_err(|err| CliError::config(format!("invalid parquet sink config: {err}")))?;
    Ok(cfg)
}

#[async_trait]
impl ConnectorFactory for ParquetConnectorFactory {
    fn connector_type(&self) -> &'static str {
        "parquet"
    }

    fn validate_sink(&self, sink: &ResolvedSink) -> Result<(), CliError> {
        let _ = parse_parquet_config(sink)?;
        Ok(())
    }

    fn build_sink(
        &self,
        _conn: Option<&ConnectionHandle>,
        sink: &ResolvedSink,
    ) -> Result<BuiltSink, CliError> {
        let cfg = parse_parquet_config(sink)?;
        let parquet_sink = ParquetSink::new(cfg)
            .map_err(|err| CliError::runtime(format!("failed to create parquet sink: {err}")))?;
        let handle = parquet_sink.stats_handle();
        let stats = Arc::new(move || {
            let s = handle.snapshot();
            SinkStats {
                files_written: s.files_written,
                bytes_written: s.bytes_written,
            }
        });
        Ok(BuiltSink {
            sink: Box::new(parquet_sink),
            stats,
        })
    }
}
