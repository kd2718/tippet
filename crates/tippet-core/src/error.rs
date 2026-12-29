use std::error::Error as StdError;

/// Unified error type for Tippet core operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("source error: {0}")]
    Source(#[source] Box<dyn StdError + Send + Sync>),

    #[error("sink error: {0}")]
    Sink(#[source] Box<dyn StdError + Send + Sync>),

    #[error("state store error: {0}")]
    StateStore(#[source] Box<dyn StdError + Send + Sync>),

    #[error("invalid configuration: {0}")]
    Config(String),

    #[error("extraction metadata column '{column}' collides with existing source column")]
    SchemaCollision { column: String },

    #[error("pipeline task failed: {0}")]
    TaskJoin(String),
}

impl Error {
    pub fn source(err: impl StdError + Send + Sync + 'static) -> Self {
        Self::Source(Box::new(err))
    }

    pub fn sink(err: impl StdError + Send + Sync + 'static) -> Self {
        Self::Sink(Box::new(err))
    }

    pub fn state_store(err: impl StdError + Send + Sync + 'static) -> Self {
        Self::StateStore(Box::new(err))
    }

    pub fn config(msg: impl Into<String>) -> Self {
        Self::Config(msg.into())
    }
}

/// Convenience result alias for Tippet core operations.
pub type Result<T> = std::result::Result<T, Error>;
