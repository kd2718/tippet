use thiserror::Error;

/// Errors produced by the PostgreSQL connector (`tippet-postgres`).
#[derive(Debug, Error)]
pub enum PostgresError {
    #[error("unsupported PostgreSQL type '{type_name}' (OID {oid}) for column '{column}'")]
    UnsupportedType {
        column: String,
        oid: u32,
        type_name: String,
    },

    #[error(
        "numeric value for column '{column}' cannot be represented as Decimal128({precision}, {scale}): {reason}"
    )]
    NumericConversion {
        column: String,
        precision: u8,
        scale: i8,
        reason: String,
    },

    #[error("date value {date} is out of Arrow Date32 range")]
    DateOutOfRange { date: String },

    #[error("failed to decode column '{column}' (index {index}): {source}")]
    RowDecode {
        column: String,
        index: usize,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("failed to convert cursor value for column '{column}': {reason}")]
    CursorBinding { column: String, reason: String },

    #[error("invalid PostgreSQL configuration: {0}")]
    Config(String),

    #[error("PostgreSQL pool error: {0}")]
    Pool(#[from] deadpool_postgres::PoolError),

    #[error("PostgreSQL pool build error: {0}")]
    PoolBuild(#[from] deadpool_postgres::BuildError),

    #[error("PostgreSQL driver error: {0}")]
    Driver(#[from] tokio_postgres::Error),

    #[error("Arrow error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
}

impl From<PostgresError> for tippet_core::Error {
    fn from(err: PostgresError) -> Self {
        match err {
            PostgresError::Config(msg) => tippet_core::Error::config(msg),
            other => tippet_core::Error::source(other),
        }
    }
}
