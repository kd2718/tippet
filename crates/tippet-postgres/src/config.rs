use serde::{Deserialize, Serialize};

use crate::error::PostgresError;

/// Default maximum number of connections in a `PostgresConnection` pool.
pub const DEFAULT_POOL_MAX_SIZE: usize = 16;

/// Default PostgreSQL table name used by `PostgresStateStore`.
pub const DEFAULT_STATE_TABLE: &str = "_tippet_state";

fn default_pool_max_size() -> usize {
    DEFAULT_POOL_MAX_SIZE
}

fn default_state_table() -> String {
    DEFAULT_STATE_TABLE.to_string()
}

/// Reusable connection and pool settings for PostgreSQL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresConnectionConfig {
    /// PostgreSQL connection string / libpq URL (e.g. `postgres://user:pass@localhost:5432/pagila`).
    pub url: String,
    /// Maximum number of concurrent connections in the shared pool.
    #[serde(default = "default_pool_max_size")]
    pub max_pool_size: usize,
}

impl PostgresConnectionConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            max_pool_size: DEFAULT_POOL_MAX_SIZE,
        }
    }

    pub fn with_max_pool_size(mut self, max_pool_size: usize) -> Self {
        self.max_pool_size = max_pool_size;
        self
    }

    pub fn validate(&self) -> Result<(), PostgresError> {
        if self.url.trim().is_empty() {
            return Err(PostgresError::Config(
                "PostgreSQL connection URL must not be empty".to_string(),
            ));
        }
        if self.max_pool_size == 0 {
            return Err(PostgresError::Config(
                "max_pool_size must be greater than 0".to_string(),
            ));
        }
        Ok(())
    }
}

/// Policy for handling unrecognized or custom PostgreSQL OIDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnknownTypePolicy {
    /// Fail fast with an error naming the column and PostgreSQL OID.
    #[default]
    Fail,
    /// Fall back to UTF-8 text by casting the column with `::text` in PostgreSQL.
    Text,
}

/// Extraction mode for `PostgresSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum SourceMode {
    /// Extract all columns from a table, generating `SELECT * FROM ...` and an
    /// optional `WHERE <cursor_column> > $1` filter when a prior `Cursor` exists.
    Table {
        #[serde(default)]
        schema: Option<String>,
        table: String,
    },
    /// Extract rows using an arbitrary SQL `SELECT` query, optionally binding `$1`
    /// to the prior `Cursor` value.
    Query { sql: String },
}

/// Configuration for `PostgresSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresSourceConfig {
    pub mode: SourceMode,
    /// Optional column name used for incremental `Cursor` filtering in table mode
    /// (and for error reporting when binding `$1` in custom query mode).
    #[serde(default)]
    pub cursor_column: Option<String>,
    /// Policy for unrecognized or custom PostgreSQL OIDs.
    #[serde(default)]
    pub unknown_types: UnknownTypePolicy,
}

impl PostgresSourceConfig {
    /// Construct a table-mode source configuration for `table`.
    pub fn table(table: impl Into<String>) -> Self {
        Self {
            mode: SourceMode::Table {
                schema: None,
                table: table.into(),
            },
            cursor_column: None,
            unknown_types: UnknownTypePolicy::default(),
        }
    }

    /// Construct a custom SQL query-mode source configuration.
    pub fn query(sql: impl Into<String>) -> Self {
        Self {
            mode: SourceMode::Query { sql: sql.into() },
            cursor_column: None,
            unknown_types: UnknownTypePolicy::default(),
        }
    }

    /// Set the PostgreSQL schema name for a table-mode source.
    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        if let SourceMode::Table {
            schema: ref mut s, ..
        } = self.mode
        {
            *s = Some(schema.into());
        }
        self
    }

    /// Set the incremental cursor column name.
    pub fn with_cursor_column(mut self, cursor_column: impl Into<String>) -> Self {
        self.cursor_column = Some(cursor_column.into());
        self
    }

    /// Set the policy for unrecognized or custom PostgreSQL OIDs.
    pub fn with_unknown_types(mut self, policy: UnknownTypePolicy) -> Self {
        self.unknown_types = policy;
        self
    }

    /// Validate all source configuration invariants.
    pub fn validate(&self) -> Result<(), PostgresError> {
        match &self.mode {
            SourceMode::Table { schema, table } => {
                if table.trim().is_empty() {
                    return Err(PostgresError::Config(
                        "table name must not be empty".to_string(),
                    ));
                }
                if let Some(s) = schema
                    && s.trim().is_empty()
                {
                    return Err(PostgresError::Config(
                        "schema name must not be empty when specified".to_string(),
                    ));
                }
            }
            SourceMode::Query { sql } => {
                if crate::query::sanitize_sql(sql).is_empty() {
                    return Err(PostgresError::Config(
                        "SQL query must not be empty".to_string(),
                    ));
                }
            }
        }
        if let Some(ref col) = self.cursor_column
            && col.trim().is_empty()
        {
            return Err(PostgresError::Config(
                "cursor_column must not be empty when specified".to_string(),
            ));
        }
        Ok(())
    }
}

/// Configuration for `PostgresStateStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresStateStoreConfig {
    /// Optional PostgreSQL schema containing the state table.
    #[serde(default)]
    pub schema: Option<String>,
    /// Table name for storing per-`Pipeline` `Cursor` records (default: `_tippet_state`).
    #[serde(default = "default_state_table")]
    pub table: String,
}

impl Default for PostgresStateStoreConfig {
    fn default() -> Self {
        Self {
            schema: None,
            table: default_state_table(),
        }
    }
}

impl PostgresStateStoreConfig {
    /// Construct a state store configuration targeting `table`.
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            schema: None,
            table: table.into(),
        }
    }

    /// Set the PostgreSQL schema containing the state table.
    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = Some(schema.into());
        self
    }

    /// Validate state store configuration invariants.
    pub fn validate(&self) -> Result<(), PostgresError> {
        if self.table.trim().is_empty() {
            return Err(PostgresError::Config(
                "state table name must not be empty".to_string(),
            ));
        }
        if let Some(ref schema) = self.schema
            && schema.trim().is_empty()
        {
            return Err(PostgresError::Config(
                "state schema name must not be empty when specified".to_string(),
            ));
        }
        Ok(())
    }
}
