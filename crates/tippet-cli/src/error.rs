use thiserror::Error;

/// Errors produced by `tippet-cli`.
#[derive(Debug, Error)]
pub enum CliError {
    /// Configuration, interpolation, validation, or CLI argument error (exit code 2).
    #[error("configuration error: {0}")]
    Config(String),

    /// Runtime execution error (exit code 1).
    #[error("{0}")]
    Runtime(String),
}

impl CliError {
    pub fn config(msg: impl Into<String>) -> Self {
        Self::Config(msg.into())
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }
}
