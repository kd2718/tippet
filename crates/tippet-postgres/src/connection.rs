use deadpool_postgres::{Manager, ManagerConfig, Object, Pool, RecyclingMethod, Runtime};
use tokio_postgres::NoTls;

use crate::config::{PostgresConnectionConfig, PostgresSourceConfig, PostgresStateStoreConfig};
use crate::error::PostgresError;
use crate::source::PostgresSource;
use crate::state_store::PostgresStateStore;

/// Reusable, cloneable async PostgreSQL connection pool shared across `Pipeline`s.
#[derive(Debug, Clone)]
pub struct PostgresConnection {
    pool: Pool,
}

impl PostgresConnection {
    /// Build a new shared PostgreSQL connection pool from `config`.
    ///
    /// Connections are established lazily on first checkout.
    pub fn new(config: PostgresConnectionConfig) -> Result<Self, PostgresError> {
        config.validate()?;

        let pg_config: tokio_postgres::Config = config
            .url
            .parse()
            .map_err(|err: tokio_postgres::Error| {
                PostgresError::Config(format!("invalid PostgreSQL connection URL: {err}"))
            })?;

        let manager = Manager::from_config(
            pg_config,
            NoTls,
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );

        let pool = Pool::builder(manager)
            .max_size(config.max_pool_size)
            .runtime(Runtime::Tokio1)
            .build()?;

        Ok(Self { pool })
    }

    /// Construct a `PostgresSource` bound to this shared `PostgresConnection`.
    pub fn source(&self, config: PostgresSourceConfig) -> Result<PostgresSource, PostgresError> {
        PostgresSource::new(self.clone(), config)
    }

    /// Construct a `PostgresStateStore` bound to this shared `PostgresConnection`,
    /// auto-creating the configured state table if it does not exist.
    pub async fn state_store(
        &self,
        config: PostgresStateStoreConfig,
    ) -> Result<PostgresStateStore, PostgresError> {
        PostgresStateStore::new(self.clone(), config).await
    }

    /// Verify that a connection can be checked out from the pool and responds to a simple query.
    pub async fn check_connection(&self) -> Result<(), PostgresError> {
        let client = self.get().await?;
        client.simple_query("SELECT 1").await?;
        Ok(())
    }

    pub(crate) async fn get(&self) -> Result<Object, PostgresError> {
        Ok(self.pool.get().await?)
    }
}
