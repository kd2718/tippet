use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinSet;
use tippet_core::{
    Cursor, FileStateStore, Pipeline, PipelineConfig, StateStore, validate_cursor_column,
};

use crate::config::{ResolvedPipeline, ResolvedStateBackend, TippetConfig, filter_pipelines};
use crate::error::CliError;
use crate::registry::{ConnectionHandle, ConnectorRegistry};

/// Runtime flags controlling a `tippet run` execution.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub only: Vec<String>,
    pub dry_run: bool,
    pub fail_fast: bool,
}

/// Outcome recorded for a single executed (or dry-run validated) **Pipeline**.
#[derive(Debug, Clone)]
pub struct PipelineOutcome {
    pub name: String,
    pub succeeded: bool,
    pub rows_extracted: u64,
    pub batches_processed: u64,
    pub files_written: u64,
    pub bytes_written: u64,
    pub elapsed: Duration,
    pub cursor: Option<Cursor>,
    pub columns: Option<usize>,
    pub error: Option<String>,
}

/// Aggregate result across all **Pipelines** in a `tippet run` invocation.
#[derive(Debug, Clone)]
pub struct RunReport {
    pub outcomes: Vec<PipelineOutcome>,
    pub elapsed: Duration,
}

impl RunReport {
    /// Returns `true` if any **Pipeline** in this run failed.
    pub fn any_failed(&self) -> bool {
        self.outcomes.iter().any(|o| !o.succeeded)
    }
}

/// Expand config, construct shared **Connections**, and run (or dry-run) selected **Pipelines**.
pub async fn execute_run(
    config: &TippetConfig,
    registry: &ConnectorRegistry,
    options: &RunOptions,
) -> Result<RunReport, CliError> {
    let run_start = Instant::now();
    let all_pipelines = config.expand()?;
    let pipelines = filter_pipelines(all_pipelines, &options.only)?;
    let connections = build_needed_connections(config, registry, &pipelines)?;
    validate_pipelines(registry, &connections, &pipelines)?;

    if options.dry_run {
        return execute_dry_run(config, registry, &connections, pipelines, options, run_start)
            .await;
    }

    let state_stores = build_state_stores(config, registry, &connections, &pipelines).await?;

    let (outcomes, aborted) = run_bounded(
        pipelines,
        config.concurrency,
        options.fail_fast,
        |pipeline| {
            let name = pipeline.name.clone();
            match build_prepared_pipeline(registry, &connections, &state_stores, pipeline) {
                Ok(prepared) => Box::pin(run_single_pipeline(prepared)),
                Err(err) => {
                    let msg = err.to_string();
                    tracing::error!(pipeline = %name, error = %msg, "pipeline setup failed");
                    Box::pin(std::future::ready(failed_outcome(name, Duration::ZERO, msg)))
                }
            }
        },
    )
    .await;

    let elapsed = run_start.elapsed();
    let succeeded_count = outcomes.iter().filter(|o| o.succeeded).count();
    let failed_count = outcomes.len() - succeeded_count;
    let total_rows: u64 = outcomes.iter().map(|o| o.rows_extracted).sum();
    let total_files: u64 = outcomes.iter().map(|o| o.files_written).sum();
    let total_bytes: u64 = outcomes.iter().map(|o| o.bytes_written).sum();

    tracing::info!(
        pipelines_succeeded = succeeded_count,
        pipelines_failed = failed_count,
        rows_extracted = total_rows,
        files_written = total_files,
        bytes_written = total_bytes,
        elapsed_ms = elapsed.as_millis() as u64,
        fail_fast_aborted = aborted,
        "run complete"
    );

    Ok(RunReport { outcomes, elapsed })
}

struct PreparedPipeline {
    name: String,
    source: Box<dyn tippet_core::Source>,
    built_sink: crate::registry::BuiltSink,
    config: PipelineConfig,
    state_store: Option<Arc<dyn StateStore>>,
}

/// Validate all static connector, sink, source, and Extraction Metadata configuration
/// upfront before any state store is initialized or any **Pipeline** runs.
fn validate_pipelines(
    registry: &ConnectorRegistry,
    connections: &HashMap<String, ConnectionHandle>,
    pipelines: &[ResolvedPipeline],
) -> Result<(), CliError> {
    for pipeline in pipelines {
        let name = &pipeline.name;
        pipeline
            .extraction_metadata
            .validate()
            .map_err(|err| map_pipeline_error(name, CliError::config(err.to_string())))?;
        let sink_factory = registry.get(&pipeline.sink.connector_type)?;
        sink_factory
            .validate_sink(&pipeline.sink)
            .map_err(|err| map_pipeline_error(name, err))?;
        let (source_factory, source_conn) = source_factory_and_conn(registry, connections, pipeline)?;
        source_factory
            .validate_source(source_conn, &pipeline.source)
            .map_err(|err| map_pipeline_error(name, err))?;
    }
    Ok(())
}

fn source_factory_and_conn<'a>(
    registry: &ConnectorRegistry,
    connections: &'a HashMap<String, ConnectionHandle>,
    pipeline: &ResolvedPipeline,
) -> Result<(Arc<dyn crate::registry::ConnectorFactory>, Option<&'a ConnectionHandle>), CliError> {
    let factory = registry.get(&pipeline.source.connector_type)?;
    let conn = pipeline
        .source
        .connection
        .as_deref()
        .and_then(|c| connections.get(c));
    Ok((factory, conn))
}

fn build_source_for_pipeline(
    registry: &ConnectorRegistry,
    connections: &HashMap<String, ConnectionHandle>,
    pipeline: &ResolvedPipeline,
) -> Result<Box<dyn tippet_core::Source>, CliError> {
    let (factory, conn) = source_factory_and_conn(registry, connections, pipeline)?;
    factory.build_source(conn, &pipeline.source)
}

fn map_pipeline_error(name: &str, err: CliError) -> CliError {
    match err {
        CliError::Config(msg) => CliError::Config(format!("pipeline '{name}': {msg}")),
        CliError::Runtime(msg) => CliError::Runtime(format!("pipeline '{name}': {msg}")),
    }
}

fn build_prepared_pipeline(
    registry: &ConnectorRegistry,
    connections: &HashMap<String, ConnectionHandle>,
    state_stores: &HashMap<ResolvedStateBackend, Arc<dyn StateStore>>,
    pipeline: ResolvedPipeline,
) -> Result<PreparedPipeline, CliError> {
    let name = pipeline.name.clone();
    let source = build_source_for_pipeline(registry, connections, &pipeline)
        .map_err(|err| map_pipeline_error(&name, err))?;
    let sink_factory = registry.get(&pipeline.sink.connector_type)?;
    let sink_conn = pipeline
        .sink
        .connection
        .as_deref()
        .and_then(|c| connections.get(c));
    let built_sink = sink_factory
        .build_sink(sink_conn, &pipeline.sink)
        .map_err(|err| map_pipeline_error(&name, err))?;

    let state_store = if pipeline.state.is_active() {
        state_stores.get(&pipeline.state.backend).cloned()
    } else {
        None
    };

    let config = PipelineConfig {
        batch_size: pipeline.batch_size,
        buffer_size: pipeline.buffer_size,
        extraction_metadata: pipeline.extraction_metadata,
        state: pipeline.state.to_core_config(),
    };

    Ok(PreparedPipeline {
        name,
        source,
        built_sink,
        config,
        state_store,
    })
}

async fn run_single_pipeline(prepared: PreparedPipeline) -> PipelineOutcome {
    let start = Instant::now();
    let stats_fn = Arc::clone(&prepared.built_sink.stats);
    let mut runner = Pipeline::new(prepared.source, prepared.built_sink.sink, prepared.config);
    if let Some(store) = prepared.state_store {
        runner = runner.with_state_store(store);
    }

    match runner.run().await {
        Ok(summary) => {
            let sink_stats = stats_fn();
            let cursor_value = summary
                .cursor
                .as_ref()
                .and_then(|c| c.cursor_value.as_ref())
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                });
            let last_extracted_at = summary
                .cursor
                .as_ref()
                .map(|c| c.last_extracted_at.to_rfc3339());

            tracing::info!(
                pipeline = %prepared.name,
                rows_extracted = summary.rows_transferred,
                batches_processed = summary.batches_processed,
                files_written = sink_stats.files_written,
                bytes_written = sink_stats.bytes_written,
                elapsed_ms = summary.elapsed.as_millis() as u64,
                cursor_value = cursor_value.as_deref(),
                last_extracted_at = last_extracted_at.as_deref(),
                "pipeline succeeded"
            );

            PipelineOutcome {
                name: prepared.name,
                succeeded: true,
                rows_extracted: summary.rows_transferred,
                batches_processed: summary.batches_processed,
                files_written: sink_stats.files_written,
                bytes_written: sink_stats.bytes_written,
                elapsed: summary.elapsed,
                cursor: summary.cursor,
                columns: None,
                error: None,
            }
        }
        Err(err) => {
            let elapsed = start.elapsed();
            let msg = err.to_string();
            tracing::error!(
                pipeline = %prepared.name,
                elapsed_ms = elapsed.as_millis() as u64,
                error = %msg,
                "pipeline failed"
            );
            failed_outcome(prepared.name, elapsed, msg)
        }
    }
}

async fn execute_dry_run(
    config: &TippetConfig,
    registry: &ConnectorRegistry,
    connections: &HashMap<String, ConnectionHandle>,
    pipelines: Vec<ResolvedPipeline>,
    options: &RunOptions,
    run_start: Instant,
) -> Result<RunReport, CliError> {
    // Validate referenced state-store and sink connections without mutating state or writing files.
    // (Source connections are exercised directly via `source.schema().await` below.)
    let mut checked_conns = HashSet::new();
    for pipeline in &pipelines {
        let state_conn = match &pipeline.state.backend {
            ResolvedStateBackend::Postgres { connection, .. } => Some(connection.as_str()),
            _ => None,
        };
        let sink_conn = pipeline.sink.connection.as_deref();
        for connection in [state_conn, sink_conn].into_iter().flatten() {
            if checked_conns.insert(connection.to_string()) {
                let conn_cfg = config.connections.get(connection).ok_or_else(|| {
                    CliError::config(format!("unknown connection '{connection}'"))
                })?;
                let factory = registry.get(&conn_cfg.connector_type)?;
                let conn = connections.get(connection).ok_or_else(|| {
                    CliError::config(format!("unknown connection '{connection}'"))
                })?;
                factory.check_connection(conn).await?;
            }
        }
    }

    let (outcomes, aborted) = run_bounded(
        pipelines,
        config.concurrency,
        options.fail_fast,
        |pipeline| {
            let name = pipeline.name.clone();
            let source_result = build_source_for_pipeline(registry, connections, &pipeline);
            let source = match source_result {
                Ok(s) => s,
                Err(err) => {
                    let msg = err.to_string();
                    tracing::error!(pipeline = %name, dry_run = true, error = %msg, "pipeline validation failed");
                    return Box::pin(std::future::ready(failed_outcome(name, Duration::ZERO, msg)));
                }
            };
            let meta = pipeline.extraction_metadata;
            let cursor_col = pipeline.state.cursor_column;
            Box::pin(async move {
                let start = Instant::now();
                match source.schema().await {
                    Ok(schema) => {
                        if let Some(ref col) = cursor_col
                            && let Err(err) = validate_cursor_column(col, schema.as_ref())
                        {
                            let msg = err.to_string();
                            let elapsed = start.elapsed();
                            tracing::error!(pipeline = %name, dry_run = true, error = %msg, "pipeline validation failed");
                            return failed_outcome(name, elapsed, msg);
                        }
                        if let Err(err) = meta.check_schema(schema.as_ref()) {
                            let msg = err.to_string();
                            let elapsed = start.elapsed();
                            tracing::error!(pipeline = %name, dry_run = true, error = %msg, "pipeline validation failed");
                            return failed_outcome(name, elapsed, msg);
                        }
                        let columns = schema.fields().len();
                        let elapsed = start.elapsed();
                        tracing::info!(
                            pipeline = %name,
                            dry_run = true,
                            columns,
                            elapsed_ms = elapsed.as_millis() as u64,
                            "pipeline validated"
                        );
                        PipelineOutcome {
                            name,
                            succeeded: true,
                            rows_extracted: 0,
                            batches_processed: 0,
                            files_written: 0,
                            bytes_written: 0,
                            elapsed,
                            cursor: None,
                            columns: Some(columns),
                            error: None,
                        }
                    }
                    Err(err) => {
                        let elapsed = start.elapsed();
                        let msg = err.to_string();
                        tracing::error!(pipeline = %name, dry_run = true, error = %msg, "pipeline validation failed");
                        failed_outcome(name, elapsed, msg)
                    }
                }
            })
        },
    )
    .await;

    let elapsed = run_start.elapsed();
    let succeeded_count = outcomes.iter().filter(|o| o.succeeded).count();
    let failed_count = outcomes.len() - succeeded_count;
    tracing::info!(
        dry_run = true,
        pipelines_succeeded = succeeded_count,
        pipelines_failed = failed_count,
        elapsed_ms = elapsed.as_millis() as u64,
        fail_fast_aborted = aborted,
        "dry run complete"
    );

    Ok(RunReport { outcomes, elapsed })
}

type PipelineFuture = Pin<Box<dyn Future<Output = PipelineOutcome> + Send>>;

fn record_joined_outcome(
    joined: Result<PipelineOutcome, tokio::task::JoinError>,
    outcomes: &mut Vec<PipelineOutcome>,
    fail_fast: bool,
) -> bool {
    let outcome = unwrap_join(joined);
    let failed = !outcome.succeeded;
    outcomes.push(outcome);
    failed && fail_fast
}

async fn run_bounded<F>(
    pipelines: Vec<ResolvedPipeline>,
    concurrency: usize,
    fail_fast: bool,
    mut spawn_one: F,
) -> (Vec<PipelineOutcome>, bool)
where
    F: FnMut(ResolvedPipeline) -> PipelineFuture,
{
    let mut join_set = JoinSet::new();
    let mut outcomes = Vec::with_capacity(pipelines.len());
    let mut aborted = false;

    for pipeline in pipelines {
        while join_set.len() >= concurrency {
            if let Some(joined) = join_set.join_next().await
                && record_joined_outcome(joined, &mut outcomes, fail_fast)
            {
                aborted = true;
                join_set.abort_all();
                break;
            }
        }
        if aborted {
            break;
        }

        join_set.spawn(spawn_one(pipeline));
    }

    if !aborted {
        while let Some(joined) = join_set.join_next().await {
            if record_joined_outcome(joined, &mut outcomes, fail_fast) {
                aborted = true;
                join_set.abort_all();
                break;
            }
        }
    }

    // Drain any aborted tasks so they unwind and run Drop cleanup (e.g. Parquet staging dirs)
    // before `execute_run` returns.
    if aborted {
        while join_set.join_next().await.is_some() {}
    }

    (outcomes, aborted)
}

fn build_needed_connections(
    config: &TippetConfig,
    registry: &ConnectorRegistry,
    pipelines: &[ResolvedPipeline],
) -> Result<HashMap<String, ConnectionHandle>, CliError> {
    let mut needed = HashSet::new();
    for p in pipelines {
        if let Some(ref c) = p.source.connection {
            needed.insert(c.as_str());
        }
        if let Some(ref c) = p.sink.connection {
            needed.insert(c.as_str());
        }
        if let ResolvedStateBackend::Postgres { ref connection, .. } = p.state.backend {
            needed.insert(connection.as_str());
        }
    }

    let mut built = HashMap::new();
    for name in needed {
        let conn_cfg = config.connections.get(name).ok_or_else(|| {
            CliError::config(format!("unknown connection '{name}'"))
        })?;
        let factory = registry.get(&conn_cfg.connector_type)?;
        let conn = factory.build_connection(name, &conn_cfg.settings)?;
        built.insert(name.to_string(), conn);
    }
    Ok(built)
}

async fn build_state_stores(
    config: &TippetConfig,
    registry: &ConnectorRegistry,
    connections: &HashMap<String, ConnectionHandle>,
    pipelines: &[ResolvedPipeline],
) -> Result<HashMap<ResolvedStateBackend, Arc<dyn StateStore>>, CliError> {
    let mut stores: HashMap<ResolvedStateBackend, Arc<dyn StateStore>> = HashMap::new();
    for p in pipelines {
        let backend = &p.state.backend;
        if matches!(backend, ResolvedStateBackend::None) || stores.contains_key(backend) {
            continue;
        }
        let store: Arc<dyn StateStore> = match backend {
            ResolvedStateBackend::None => continue,
            ResolvedStateBackend::File { path } => Arc::new(FileStateStore::new(path)),
            ResolvedStateBackend::Postgres {
                connection,
                schema,
                table,
            } => {
                let conn_cfg = config.connections.get(connection).ok_or_else(|| {
                    CliError::config(format!("unknown state connection '{connection}'"))
                })?;
                let conn = connections.get(connection).ok_or_else(|| {
                    CliError::config(format!("unknown state connection '{connection}'"))
                })?;
                let factory = registry.get(&conn_cfg.connector_type)?;
                factory
                    .build_state_store(conn, schema.clone(), table.clone())
                    .await?
            }
        };
        stores.insert(backend.clone(), store);
    }
    Ok(stores)
}

fn unwrap_join(joined: Result<PipelineOutcome, tokio::task::JoinError>) -> PipelineOutcome {
    match joined {
        Ok(outcome) => outcome,
        Err(err) => failed_outcome("<unknown>".to_string(), Duration::ZERO, err.to_string()),
    }
}

fn failed_outcome(name: String, elapsed: Duration, error: String) -> PipelineOutcome {
    PipelineOutcome {
        name,
        succeeded: false,
        rows_extracted: 0,
        batches_processed: 0,
        files_written: 0,
        bytes_written: 0,
        elapsed,
        cursor: None,
        columns: None,
        error: Some(error),
    }
}
