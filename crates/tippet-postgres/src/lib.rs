//! PostgreSQL connector (`Source` and `Connection`) for Tippet.

mod config;
mod connection;
mod convert;
mod error;
mod numeric;
mod query;
mod source;
mod types;

pub use config::{
    DEFAULT_POOL_MAX_SIZE, PostgresConnectionConfig, PostgresSourceConfig, SourceMode,
    UnknownTypePolicy,
};
pub use connection::PostgresConnection;
pub use error::PostgresError;
pub use source::PostgresSource;
pub use types::{DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE};

#[cfg(test)]
mod tests;
