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
pub use convert::{
    PgJsonText, date_to_arrow_days, naive_timestamp_to_micros, utc_timestamp_to_micros,
};
pub use error::PostgresError;
pub use numeric::PgNumeric;
pub use query::{PgCursorParam, build_base_sql, wrap_sql_with_text_casts};
pub use source::PostgresSource;
pub use types::{
    ColumnSpec, DEFAULT_NUMERIC_PRECISION, DEFAULT_NUMERIC_SCALE, MappedColumn, SchemaPlan,
    build_arrow_schema, map_pg_type,
};
