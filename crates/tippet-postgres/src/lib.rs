//! PostgreSQL connector (`Source`, `Connection`, and `StateStore`) for Tippet.

mod config;
mod connection;
mod convert;
mod error;
mod numeric;
mod query;
mod source;
mod state_store;
mod types;

pub use config::{
    DEFAULT_POOL_MAX_SIZE, DEFAULT_STATE_TABLE, PostgresConnectionConfig, PostgresSourceConfig,
    PostgresStateStoreConfig, SourceMode, UnknownTypePolicy,
};
pub use connection::PostgresConnection;
pub use error::PostgresError;
pub use source::PostgresSource;
pub use state_store::PostgresStateStore;
pub use types::{DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE};

#[cfg(test)]
mod tests;
