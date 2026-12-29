use deadpool_postgres::{Manager, ManagerConfig, Object, Pool, RecyclingMethod, Runtime};
use tokio_postgres::NoTls;

use crate::config::{PostgresConnectionConfig, PostgresSourceConfig};
use crate::error::PostgresError;
use crate::source::PostgresSource;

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

    /// Access the underlying `deadpool_postgres::Pool`.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Construct a `PostgresSource` bound to this shared `PostgresConnection`.
    pub fn source(&self, config: PostgresSourceConfig) -> Result<PostgresSource, PostgresError> {
        PostgresSource::new(self.clone(), config)
    }

    pub(crate) async fn get(&self) -> Result<Object, PostgresError> {
        Ok(self.pool.get().await?)
    }
}
