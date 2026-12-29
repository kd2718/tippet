use std::pin::Pin;
use std::task::{Context, Poll};

use arrow_schema::SchemaRef;
use async_trait::async_trait;
use futures_core::Stream;
use tippet_core::{Error, ExtractOptions, RecordBatch, RecordBatchStream, Result, Source};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_postgres::Statement;

use crate::config::PostgresSourceConfig;
use crate::connection::PostgresConnection;
use crate::convert::rows_to_record_batch;
use crate::error::PostgresError;
use crate::query::{PgCursorParam, build_base_sql, wrap_sql_with_text_casts};
use crate::types::{ColumnSpec, build_arrow_schema};

/// PostgreSQL `Source` that discovers column names and OIDs dynamically via `prepare`
/// and streams bounded Arrow `RecordBatch` chunks via `query_portal` inside a
/// read-only transaction.
#[derive(Debug, Clone)]
pub struct PostgresSource {
    connection: PostgresConnection,
    config: PostgresSourceConfig,
}

impl PostgresSource {
    pub fn new(
        connection: PostgresConnection,
        config: PostgresSourceConfig,
    ) -> std::result::Result<Self, PostgresError> {
        config.validate()?;
        Ok(Self { connection, config })
    }

    pub fn config(&self) -> &PostgresSourceConfig {
        &self.config
    }
}

fn statement_columns(stmt: &Statement) -> Vec<ColumnSpec> {
    stmt.columns()
        .iter()
        .map(|c| ColumnSpec::new(c.name(), c.type_().clone()))
        .collect()
}

/// Stream wrapper that aborts the background portal task if dropped before completion.
struct PortalStream {
    rx: mpsc::Receiver<Result<RecordBatch>>,
    task: Option<JoinHandle<()>>,
}

impl Stream for PortalStream {
    type Item = Result<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for PortalStream {
    fn drop(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

#[async_trait]
impl Source for PostgresSource {
    async fn schema(&self) -> Result<SchemaRef> {
        let base_sql = build_base_sql(&self.config, false)?;
        let mut client = self.connection.get().await.map_err(Error::from)?;
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(PostgresError::from)?;

        let stmt = tx.prepare(&base_sql).await.map_err(PostgresError::from)?;
        let cols = statement_columns(&stmt);
        let plan = build_arrow_schema(&cols, self.config.unknown_types)?;
        if plan.has_text_cast_columns() {
            let _ = wrap_sql_with_text_casts(&base_sql, &plan)?;
        }

        tx.commit().await.map_err(PostgresError::from)?;
        Ok(plan.schema())
    }

    async fn extract(&self, options: ExtractOptions) -> Result<RecordBatchStream> {
        if options.batch_size == 0 {
            return Err(Error::config("batch_size must be greater than 0"));
        }
        let batch_size_i32 = i32::try_from(options.batch_size).map_err(|_| {
            Error::config(format!(
                "batch_size {} exceeds PostgreSQL portal limit ({})",
                options.batch_size,
                i32::MAX
            ))
        })?;

        let prior_cursor_value = options.cursor.and_then(|c| c.cursor_value);
        let has_prior_cursor = prior_cursor_value.is_some();
        let base_sql = build_base_sql(&self.config, has_prior_cursor)?;

        let connection = self.connection.clone();
        let config = self.config.clone();
        let batch_size = options.batch_size;

        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let (batch_tx, batch_rx) = mpsc::channel::<Result<RecordBatch>>(1);

        let task = tokio::spawn(async move {
            let mut client = match connection.get().await {
                Ok(c) => c,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };

            let tx = match client.build_transaction().read_only(true).start().await {
                Ok(t) => t,
                Err(err) => {
                    let _ = ready_tx.send(Err(PostgresError::from(err).into()));
                    return;
                }
            };

            let initial_stmt = match tx.prepare(&base_sql).await {
                Ok(s) => s,
                Err(err) => {
                    let _ = ready_tx.send(Err(PostgresError::from(err).into()));
                    return;
                }
            };

            let cols = statement_columns(&initial_stmt);
            let plan = match build_arrow_schema(&cols, config.unknown_types) {
                Ok(p) => p,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };

            let exec_stmt = if plan.has_text_cast_columns() {
                let wrapped_sql = match wrap_sql_with_text_casts(&base_sql, &plan) {
                    Ok(sql) => sql,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                match tx.prepare(&wrapped_sql).await {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = ready_tx.send(Err(PostgresError::from(err).into()));
                        return;
                    }
                }
            } else {
                initial_stmt
            };

            let portal = match exec_stmt.params() {
                [] => match tx.bind(&exec_stmt, &[]).await {
                    Ok(p) => p,
                    Err(err) => {
                        let _ = ready_tx.send(Err(PostgresError::from(err).into()));
                        return;
                    }
                },
                [param_type] => {
                    let col_label = config.cursor_column.as_deref().unwrap_or("$1");
                    let param = match prior_cursor_value {
                        Some(ref val) => match PgCursorParam::from_json(col_label, val, param_type)
                        {
                            Ok(p) => p,
                            Err(err) => {
                                let _ = ready_tx.send(Err(err.into()));
                                return;
                            }
                        },
                        None => PgCursorParam::Null,
                    };
                    match tx.bind(&exec_stmt, &[&param]).await {
                        Ok(p) => p,
                        Err(err) => {
                            let _ = ready_tx.send(Err(PostgresError::from(err).into()));
                            return;
                        }
                    }
                }
                params => {
                    let err = PostgresError::Config(format!(
                        "query expects {} parameters, but Tippet supports at most 1 cursor parameter ($1)",
                        params.len()
                    ));
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };

            if ready_tx.send(Ok(())).is_err() {
                return;
            }

            let mut completed_cleanly = false;
            loop {
                let Ok(permit) = batch_tx.reserve().await else {
                    break;
                };

                let rows = match tx.query_portal(&portal, batch_size_i32).await {
                    Ok(r) => r,
                    Err(err) => {
                        permit.send(Err(PostgresError::from(err).into()));
                        return;
                    }
                };

                if rows.is_empty() {
                    completed_cleanly = true;
                    break;
                }

                let is_last = rows.len() < batch_size;
                match rows_to_record_batch(&plan, &rows) {
                    Ok(batch) => permit.send(Ok(batch)),
                    Err(err) => {
                        permit.send(Err(err.into()));
                        return;
                    }
                }

                if is_last {
                    completed_cleanly = true;
                    break;
                }
            }

            drop(portal);
            if completed_cleanly {
                let _ = tx.commit().await;
            }
        });

        match ready_rx.await {
            Ok(Ok(())) => Ok(Box::pin(PortalStream {
                rx: batch_rx,
                task: Some(task),
            })),
            Ok(Err(err)) => {
                task.abort();
                Err(err)
            }
            Err(_) => Err(Error::TaskJoin(
                "PostgreSQL extraction task terminated before portal initialization".to_string(),
            )),
        }
    }
}
