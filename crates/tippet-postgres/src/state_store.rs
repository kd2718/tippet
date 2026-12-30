use tippet_core::{Cursor, Error, Result as CoreResult, StateStore, async_trait};
use tokio_postgres::error::SqlState;

use crate::config::PostgresStateStoreConfig;
use crate::connection::PostgresConnection;
use crate::error::PostgresError;
use crate::query::quote_ident;

/// Pre-rendered SQL statements for a configured `PostgresStateStore` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StateStoreSql {
    pub(crate) create_table: String,
    pub(crate) get: String,
    pub(crate) upsert: String,
}

impl StateStoreSql {
    pub(crate) fn from_config(config: &PostgresStateStoreConfig) -> Result<Self, PostgresError> {
        config.validate()?;

        let target = match &config.schema {
            Some(schema) => format!("{}.{}", quote_ident(schema), quote_ident(&config.table)),
            None => quote_ident(&config.table),
        };

        Ok(Self {
            create_table: format!(
                "CREATE TABLE IF NOT EXISTS {target} \
                 (pipeline_id TEXT PRIMARY KEY, cursor JSONB NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW())"
            ),
            get: format!("SELECT cursor::text FROM {target} WHERE pipeline_id = $1"),
            upsert: format!(
                "INSERT INTO {target} (pipeline_id, cursor, updated_at) \
                 VALUES ($1, $2::text::jsonb, NOW()) \
                 ON CONFLICT (pipeline_id) DO UPDATE \
                 SET cursor = EXCLUDED.cursor, updated_at = NOW()"
            ),
        })
    }
}

/// PostgreSQL-backed `StateStore` using a shared `PostgresConnection` pool.
///
/// Automatically creates its state table on initialization if absent and stores
/// each `Pipeline`'s `Cursor` as an atomically upserted JSONB record keyed by
/// `pipeline_id`.
#[derive(Debug, Clone)]
pub struct PostgresStateStore {
    connection: PostgresConnection,
    config: PostgresStateStoreConfig,
    sql: StateStoreSql,
}

impl PostgresStateStore {
    /// Initialize a `PostgresStateStore` over `connection`, creating the
    /// configured state table if it does not already exist.
    pub async fn new(
        connection: PostgresConnection,
        config: PostgresStateStoreConfig,
    ) -> Result<Self, PostgresError> {
        let sql = StateStoreSql::from_config(&config)?;
        let client = connection.get().await?;

        match client.execute(&sql.create_table, &[]).await {
            Ok(_) => {}
            Err(err) if err.code() == Some(&SqlState::UNIQUE_VIOLATION) => {
                // Concurrent sessions racing on `CREATE TABLE IF NOT EXISTS` can hit a
                // transient unique violation on `pg_type_typname_nsp_index`; retry once.
                client.execute(&sql.create_table, &[]).await?;
            }
            Err(err) => return Err(err.into()),
        }

        Ok(Self {
            connection,
            config,
            sql,
        })
    }

    /// Return the configuration for this `PostgresStateStore`.
    pub fn config(&self) -> &PostgresStateStoreConfig {
        &self.config
    }
}

#[async_trait]
impl StateStore for PostgresStateStore {
    async fn get(&self, pipeline_id: &str) -> CoreResult<Option<Cursor>> {
        let client = self
            .connection
            .get()
            .await
            .map_err(Error::state_store)?;

        let row = client
            .query_opt(&self.sql.get, &[&pipeline_id])
            .await
            .map_err(|err| Error::state_store(PostgresError::from(err)))?;

        match row {
            Some(row) => {
                let raw: String = row
                    .try_get(0)
                    .map_err(|err| Error::state_store(PostgresError::from(err)))?;
                let cursor: Cursor = serde_json::from_str(&raw).map_err(Error::state_store)?;
                Ok(Some(cursor))
            }
            None => Ok(None),
        }
    }

    async fn set(&self, cursor: &Cursor) -> CoreResult<()> {
        let payload = serde_json::to_string(cursor).map_err(Error::state_store)?;
        let client = self
            .connection
            .get()
            .await
            .map_err(Error::state_store)?;

        client
            .execute(&self.sql.upsert, &[&cursor.pipeline_id, &payload])
            .await
            .map_err(|err| Error::state_store(PostgresError::from(err)))?;

        Ok(())
    }
}
