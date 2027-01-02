use std::collections::HashMap;
use std::path::PathBuf;

use tippet_cli::config::{ResolvedStateBackend, filter_pipelines, load_config_from_str};
use tippet_cli::error::CliError;
use tippet_core::{DEFAULT_BATCH_SIZE, DEFAULT_BUFFER_SIZE, DEFAULT_STATE_FILE_PATH};
use tippet_postgres::{DEFAULT_STATE_TABLE, UnknownTypePolicy};

fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    move |key: &str| map.get(key).cloned()
}

#[test]
fn parses_single_table_and_custom_query_with_env_interpolation_and_escapes() {
    let raw = r#"
[connections.pagila]
type = "postgres"
url = "postgres://app:${PG_PASS}@localhost:5432/pagila"
max_pool_size = 8

[[pipelines]]
name = "actors"
[pipelines.source]
connection = "pagila"
schema = "public"
table = "actor"
cursor_column = "actor_id"
unknown_types = "text"
[pipelines.sink]
type = "parquet"
path = "/tmp/out/actors"
compression = "snappy"
write_mode = "append"
[pipelines.state]
enabled = true

[[pipelines]]
name = "active_films"
[pipelines.source]
connection = "pagila"
query = "SELECT '$${LITERAL_ENV}' AS tag, film_id FROM public.film WHERE film_id > $1"
[pipelines.sink]
type = "parquet"
path = "/tmp/out/active_films.parquet"
"#;

    let env = lookup_from(&[("PG_PASS", r#"s3cr"et\pw"#)]);
    let cfg = load_config_from_str(raw, &env).expect("config should parse");
    assert_eq!(cfg.concurrency, 4);
    assert_eq!(cfg.batch_size, DEFAULT_BATCH_SIZE);
    assert_eq!(cfg.buffer_size, DEFAULT_BUFFER_SIZE);

    let pg_url = cfg.connections["pagila"]
        .settings
        .get("url")
        .and_then(|v| v.as_str())
        .expect("url string");
    assert_eq!(pg_url, r#"postgres://app:s3cr"et\pw@localhost:5432/pagila"#);

    let pipelines = cfg.expand().expect("expand should succeed");
    assert_eq!(pipelines.len(), 2);

    let p0 = &pipelines[0];
    assert_eq!(p0.name, "actors");
    assert_eq!(p0.source.connector_type, "postgres");
    assert_eq!(p0.source.connection.as_deref(), Some("pagila"));
    assert_eq!(p0.source.schema.as_deref(), Some("public"));
    assert_eq!(p0.source.table.as_deref(), Some("actor"));
    assert_eq!(p0.source.cursor_column.as_deref(), Some("actor_id"));
    assert_eq!(p0.source.unknown_types, Some(UnknownTypePolicy::Text));
    assert_eq!(p0.sink.connector_type, "parquet");
    assert_eq!(
        p0.state.backend,
        ResolvedStateBackend::File {
            path: PathBuf::from(DEFAULT_STATE_FILE_PATH)
        }
    );
    assert_eq!(p0.state.pipeline_id.as_deref(), Some("actors"));
    assert_eq!(p0.state.cursor_column.as_deref(), Some("actor_id"));

    let p1 = &pipelines[1];
    assert_eq!(p1.name, "active_films");
    assert_eq!(
        p1.source.query.as_deref(),
        Some("SELECT '${LITERAL_ENV}' AS tag, film_id FROM public.film WHERE film_id > $1")
    );
    assert_eq!(p1.state.backend, ResolvedStateBackend::None);
}

#[test]
fn env_interpolation_fails_clearly_on_missing_or_invalid_placeholders() {
    let base = |url: &str| {
        format!(
            r#"
# Comment with ${{IGNORED_COMMENT_VAR}} should not fail
[connections.pg]
type = "postgres"
url = "{url}"

[[pipelines]]
name = "t"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#
        )
    };

    let empty = lookup_from(&[]);
    let err = load_config_from_str(&base("${MISSING_DB_URL}"), &empty)
        .expect_err("missing env var must fail");
    assert!(matches!(err, CliError::Config(_)));
    let msg = err.to_string();
    assert!(msg.contains("MISSING_DB_URL"), "got: {msg}");
    assert!(msg.contains("connections.pg.url"), "got: {msg}");

    let err = load_config_from_str(&base("${}"), &empty).expect_err("empty placeholder must fail");
    assert!(matches!(err, CliError::Config(_)));

    let err = load_config_from_str(&base("${UNCLOSED"), &empty)
        .expect_err("unclosed placeholder must fail");
    assert!(matches!(err, CliError::Config(_)));
}

#[test]
fn multi_table_expansion_supports_prefix_schema_and_postgres_state_store() {
    let raw = r#"
concurrency = 2
batch_size = 1024
buffer_size = 8

[state]
enabled = true
backend = "postgres"
connection = "state_pg"
schema = "ops"

[connections.src_pg]
type = "postgres"
url = "postgres://u:p@localhost/src"

[connections.state_pg]
type = "postgres"
url = "postgres://u:p@localhost/state"

[[pipelines]]
name = "pagila"
tables = ["actor", "analytics.rental"]
[pipelines.source]
connection = "src_pg"
schema = "public"
[pipelines.sink]
type = "parquet"
path = "/tmp/warehouse"
"#;

    let env = lookup_from(&[]);
    let cfg = load_config_from_str(raw, &env).expect("config should parse");
    let pipelines = cfg.expand().expect("expand should succeed");
    assert_eq!(pipelines.len(), 2);

    assert_eq!(pipelines[0].name, "pagila.actor");
    assert_eq!(pipelines[0].batch_size, 1024);
    assert_eq!(pipelines[0].buffer_size, 8);
    assert_eq!(pipelines[0].source.table.as_deref(), Some("actor"));
    assert_eq!(pipelines[0].source.schema.as_deref(), Some("public"));
    assert_eq!(
        pipelines[0]
            .sink
            .settings
            .get("path")
            .and_then(|v| v.as_str()),
        Some("/tmp/warehouse/actor")
    );
    assert_eq!(
        pipelines[0].state.backend,
        ResolvedStateBackend::Postgres {
            connection: "state_pg".into(),
            schema: Some("ops".into()),
            table: DEFAULT_STATE_TABLE.into(),
        }
    );
    assert_eq!(
        pipelines[0].state.pipeline_id.as_deref(),
        Some("pagila.actor")
    );

    assert_eq!(pipelines[1].name, "pagila.analytics.rental");
    assert_eq!(pipelines[1].source.schema.as_deref(), Some("analytics"));
    assert_eq!(pipelines[1].source.table.as_deref(), Some("rental"));
    assert_eq!(
        pipelines[1]
            .sink
            .settings
            .get("path")
            .and_then(|v| v.as_str()),
        Some("/tmp/warehouse/rental")
    );

    // Filter with --only
    let filtered = filter_pipelines(pipelines.clone(), &["pagila.analytics.rental".into()])
        .expect("filter should succeed");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "pagila.analytics.rental");

    // Unknown --only fails clearly
    let err = filter_pipelines(pipelines, &["does_not_exist".into()])
        .expect_err("unknown --only must fail");
    assert!(matches!(err, CliError::Config(_)));
    assert!(err.to_string().contains("does_not_exist"));
}

#[test]
fn rejects_invalid_config_combinations_and_duplicates() {
    let env = lookup_from(&[]);

    // Both tables and query
    let both = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
tables = ["actor"]
[pipelines.source]
connection = "pg"
query = "SELECT 1"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#;
    assert!(load_config_from_str(both, &env).unwrap().expand().is_err());

    // Multi-table with single .parquet file path
    let single_file = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
tables = ["actor", "film"]
[pipelines.source]
connection = "pg"
[pipelines.sink]
type = "parquet"
path = "/tmp/out.parquet"
"#;
    assert!(
        load_config_from_str(single_file, &env)
            .unwrap()
            .expand()
            .is_err()
    );

    // Multi-table with explicit state.pipeline_id
    let explicit_pid = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
tables = ["actor"]
[pipelines.source]
connection = "pg"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
[pipelines.state]
enabled = true
pipeline_id = "shared"
"#;
    assert!(
        load_config_from_str(explicit_pid, &env)
            .unwrap()
            .expand()
            .is_err()
    );

    // Conflicting source.cursor_column and state.cursor_column
    let conflicting_cursor = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
name = "a"
[pipelines.source]
connection = "pg"
table = "actor"
cursor_column = "actor_id"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
[pipelines.state]
enabled = true
cursor_column = "last_update"
"#;
    assert!(
        load_config_from_str(conflicting_cursor, &env)
            .unwrap()
            .expand()
            .is_err()
    );

    // Duplicate expanded pipeline names
    let dup = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
name = "actor"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out1"
[[pipelines]]
tables = ["actor"]
[pipelines.source]
connection = "pg"
[pipelines.sink]
type = "parquet"
path = "/tmp/out2"
"#;
    assert!(load_config_from_str(dup, &env).unwrap().expand().is_err());

    // Postgres state backend referencing non-postgres connection
    let bad_state_conn = r#"
[connections.not_pg]
type = "parquet"
[state]
enabled = true
backend = "postgres"
connection = "not_pg"
[[pipelines]]
name = "a"
[pipelines.source]
type = "fake"
table = "t"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#;
    assert!(
        load_config_from_str(bad_state_conn, &env)
            .unwrap()
            .expand()
            .is_err()
    );

    // Pipeline with source.type disagreeing with connection.type
    let type_mismatch = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
name = "a"
[pipelines.source]
type = "fake"
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#;
    assert!(
        load_config_from_str(type_mismatch, &env)
            .unwrap()
            .expand()
            .is_err()
    );

    // State backend = "none" disables state even when enabled = true
    let disabled_state = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[state]
enabled = true
backend = "none"
[[pipelines]]
name = "a"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#;
    let expanded = load_config_from_str(disabled_state, &env)
        .unwrap()
        .expand()
        .expect("none backend should succeed");
    assert_eq!(expanded[0].state.backend, ResolvedStateBackend::None);

    // Duplicate Parquet leaf paths across schemas in multi-table expansion
    let leaf_collision = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
tables = ["public.actor", "archive.actor"]
[pipelines.source]
connection = "pg"
[pipelines.sink]
type = "parquet"
path = "/tmp/warehouse"
"#;
    let err = load_config_from_str(leaf_collision, &env)
        .unwrap()
        .expand()
        .expect_err("colliding parquet leaf paths must fail");
    assert!(err.to_string().contains("same parquet path"), "got: {err}");

    // Invalid multi-dot or empty schema table identifier
    for bad_table in ["a.b.c", ".actor", "public."] {
        let raw = format!(
            r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
tables = ["{bad_table}"]
[pipelines.source]
connection = "pg"
[pipelines.sink]
type = "parquet"
path = "/tmp/warehouse"
"#
        );
        assert!(
            load_config_from_str(&raw, &env).unwrap().expand().is_err(),
            "expected invalid table '{bad_table}' to fail"
        );
    }

    // Explicit empty/whitespace state.pipeline_id must fail instead of falling back
    let empty_pid = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
name = "actors"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
[pipelines.state]
enabled = true
pipeline_id = "   "
"#;
    assert!(
        load_config_from_str(empty_pid, &env)
            .unwrap()
            .expand()
            .is_err()
    );

    // Triple-dollar interpolation `$$${VAR}` emits literal `$` + interpolated value
    let triple_dollar = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost/db"
[[pipelines]]
name = "t"
[pipelines.source]
connection = "pg"
query = "SELECT '$$${TAG}' AS tag"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#;
    let td_cfg = load_config_from_str(triple_dollar, &lookup_from(&[("TAG", "ok")]))
        .expect("triple dollar should parse");
    assert_eq!(
        td_cfg.expand().unwrap()[0].source.query.as_deref(),
        Some("SELECT '$ok' AS tag")
    );
}

// --- Slice 4: ConnectorRegistry & runner integration tests ---

use std::any::Any;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow_array::{Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use futures_util::stream;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use tempfile::TempDir;
use tippet_cli::config::{ResolvedSink, ResolvedSource};
use tippet_cli::registry::{ConnectorFactory, ConnectorRegistry};
use tippet_cli::runner::{RunOptions, execute_run};
use tippet_core::{
    Error as CoreError, ExtractOptions, FileStateStore, RecordBatchStream, Source, StateStore,
    async_trait,
};

fn fake_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]))
}

fn fake_batch(ids: &[i64], names: &[&str]) -> RecordBatch {
    RecordBatch::try_new(
        fake_schema(),
        vec![
            Arc::new(Int64Array::from(ids.to_vec())),
            Arc::new(StringArray::from(names.to_vec())),
        ],
    )
    .expect("valid batch")
}

#[derive(Debug)]
struct FakeErr(&'static str);
impl std::fmt::Display for FakeErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for FakeErr {}

struct FakeTableSource {
    batches: Vec<RecordBatch>,
    fail_table: bool,
    dynamic_schema: bool,
    delay: Duration,
    schema_calls: Arc<AtomicUsize>,
    extract_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Source for FakeTableSource {
    fn has_static_schema(&self) -> bool {
        !self.dynamic_schema
    }

    async fn schema(&self) -> tippet_core::Result<SchemaRef> {
        self.schema_calls.fetch_add(1, Ordering::SeqCst);
        if self.dynamic_schema {
            panic!("schema() must not be called for dynamic-schema Source");
        }
        Ok(self
            .batches
            .first()
            .map(|b| b.schema())
            .unwrap_or_else(fake_schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> tippet_core::Result<RecordBatchStream> {
        self.extract_calls.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay;
        let fail = self.fail_table;
        let batches = self.batches.clone();
        Ok(Box::pin(stream::unfold(
            (batches.into_iter(), fail, delay, false),
            |(mut iter, fail, delay, done)| async move {
                if done {
                    return None;
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                match iter.next() {
                    Some(b) => Some((Ok(b), (iter, fail, delay, false))),
                    None if fail => Some((
                        Err(CoreError::source(FakeErr("simulated source failure"))),
                        (iter, fail, delay, true),
                    )),
                    None => None,
                }
            },
        )))
    }
}

struct FakeSourceFactory {
    tables: HashMap<String, Vec<RecordBatch>>,
    fail_tables: Vec<String>,
    dynamic_tables: Vec<String>,
    delays: HashMap<String, Duration>,
    schema_calls: Arc<AtomicUsize>,
    extract_calls: Arc<AtomicUsize>,
    started: Arc<Mutex<Vec<String>>>,
}

impl FakeSourceFactory {
    fn new(tables: HashMap<String, Vec<RecordBatch>>) -> Self {
        Self {
            tables,
            fail_tables: Vec::new(),
            dynamic_tables: Vec::new(),
            delays: HashMap::new(),
            schema_calls: Arc::new(AtomicUsize::new(0)),
            extract_calls: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl ConnectorFactory for FakeSourceFactory {
    fn connector_type(&self) -> &'static str {
        "fake"
    }

    fn build_source(
        &self,
        _conn: Option<&Arc<dyn Any + Send + Sync>>,
        source: &ResolvedSource,
    ) -> Result<Box<dyn Source>, CliError> {
        let table = source
            .table
            .clone()
            .ok_or_else(|| CliError::config("fake source requires table"))?;
        self.started.lock().unwrap().push(table.clone());
        let batches = self.tables.get(&table).cloned().unwrap_or_default();
        let fail_table = self.fail_tables.contains(&table);
        let dynamic_schema = self.dynamic_tables.contains(&table);
        let delay = self.delays.get(&table).copied().unwrap_or(Duration::ZERO);
        Ok(Box::new(FakeTableSource {
            batches,
            fail_table,
            dynamic_schema,
            delay,
            schema_calls: Arc::clone(&self.schema_calls),
            extract_calls: Arc::clone(&self.extract_calls),
        }))
    }

    fn build_sink(
        &self,
        _conn: Option<&Arc<dyn Any + Send + Sync>>,
        _sink: &ResolvedSink,
    ) -> Result<tippet_cli::registry::BuiltSink, CliError> {
        Err(CliError::config("fake connector does not provide a sink"))
    }
}

fn read_parquet_row_count(dir: &Path) -> u64 {
    let mut rows = 0u64;
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
            let file = File::open(&path).expect("open parquet");
            let reader = ParquetRecordBatchReaderBuilder::try_new(file)
                .expect("builder")
                .build()
                .expect("reader");
            for batch in reader {
                rows += batch.expect("batch").num_rows() as u64;
            }
        }
    }
    rows
}

#[tokio::test]
async fn runner_executes_expanded_multi_table_pipelines_with_stats_and_state() {
    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("warehouse");
    let state_file = tmp.path().join("state.json");

    let raw = format!(
        r#"
concurrency = 2
[state]
enabled = true
backend = "file"
path = "{}"

[[pipelines]]
name = "demo"
tables = ["orders", "users"]
[pipelines.source]
type = "fake"
cursor_column = "id"
[pipelines.sink]
type = "parquet"
path = "{}"
max_rows_per_file = 2
"#,
        state_file.display(),
        out_dir.display()
    );

    let cfg = load_config_from_str(&raw, &lookup_from(&[])).expect("parse");
    let mut tables = HashMap::new();
    tables.insert(
        "orders".into(),
        vec![fake_batch(&[1, 2, 3, 4, 5], &["a", "b", "c", "d", "e"])],
    );
    tables.insert("users".into(), vec![fake_batch(&[10, 20], &["u1", "u2"])]);

    let mut registry = ConnectorRegistry::with_builtins();
    registry.register(Arc::new(FakeSourceFactory::new(tables)));

    let report = execute_run(&cfg, &registry, &RunOptions::default())
        .await
        .expect("run should succeed");
    assert!(!report.any_failed());
    assert_eq!(report.outcomes.len(), 2);

    let orders = report
        .outcomes
        .iter()
        .find(|o| o.name == "demo.orders")
        .unwrap();
    assert!(orders.succeeded);
    assert_eq!(orders.rows_extracted, 5);
    assert_eq!(orders.files_written, 3);
    assert!(orders.bytes_written > 0);
    assert_eq!(
        orders.cursor.as_ref().and_then(|c| c.cursor_value.as_ref()),
        Some(&serde_json::json!(5))
    );
    assert_eq!(read_parquet_row_count(&out_dir.join("orders")), 5);

    let users = report
        .outcomes
        .iter()
        .find(|o| o.name == "demo.users")
        .unwrap();
    assert!(users.succeeded);
    assert_eq!(users.rows_extracted, 2);
    assert_eq!(users.files_written, 1);
    assert!(users.bytes_written > 0);
    assert_eq!(read_parquet_row_count(&out_dir.join("users")), 2);

    let store = FileStateStore::new(&state_file);
    assert_eq!(
        store
            .get("demo.orders")
            .await
            .unwrap()
            .unwrap()
            .cursor_value,
        Some(serde_json::json!(5))
    );
    assert_eq!(
        store.get("demo.users").await.unwrap().unwrap().cursor_value,
        Some(serde_json::json!(20))
    );
}

#[tokio::test]
async fn runner_isolates_failures_by_default_and_supports_fail_fast_only_and_dry_run() {
    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("warehouse");
    let state_file = tmp.path().join("state.json");

    let raw = format!(
        r#"
concurrency = 1
[state]
enabled = true
backend = "file"
path = "{}"

[[pipelines]]
tables = ["good1", "bad", "good2"]
[pipelines.source]
type = "fake"
cursor_column = "id"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
        state_file.display(),
        out_dir.display()
    );
    let cfg = load_config_from_str(&raw, &lookup_from(&[])).expect("parse");

    let mut tables = HashMap::new();
    tables.insert("good1".into(), vec![fake_batch(&[1, 2], &["a", "b"])]);
    tables.insert("bad".into(), vec![fake_batch(&[99], &["x"])]);
    tables.insert("good2".into(), vec![fake_batch(&[3], &["c"])]);

    // 1. --dry-run validates schemas without writing files or state
    let mut dry_factory = FakeSourceFactory::new(tables.clone());
    let dry_schema_calls = Arc::clone(&dry_factory.schema_calls);
    let dry_extract_calls = Arc::clone(&dry_factory.extract_calls);
    dry_factory.fail_tables.push("bad".into());
    let mut dry_reg = ConnectorRegistry::with_builtins();
    dry_reg.register(Arc::new(dry_factory));

    let dry_report = execute_run(
        &cfg,
        &dry_reg,
        &RunOptions {
            dry_run: true,
            ..RunOptions::default()
        },
    )
    .await
    .expect("dry run should succeed");
    assert!(!dry_report.any_failed());
    assert_eq!(dry_schema_calls.load(Ordering::SeqCst), 3);
    assert_eq!(dry_extract_calls.load(Ordering::SeqCst), 0);
    assert!(!out_dir.exists());
    assert!(!state_file.exists());

    // 2. Default failure isolation: good1 & good2 succeed while bad fails
    let mut iso_factory = FakeSourceFactory::new(tables.clone());
    iso_factory.fail_tables.push("bad".into());
    let mut iso_reg = ConnectorRegistry::with_builtins();
    iso_reg.register(Arc::new(iso_factory));

    let iso_report = execute_run(&cfg, &iso_reg, &RunOptions::default())
        .await
        .expect("runner returns report with per-pipeline outcomes");
    assert!(iso_report.any_failed());
    assert_eq!(iso_report.outcomes.len(), 3);
    assert!(
        iso_report
            .outcomes
            .iter()
            .find(|o| o.name == "good1")
            .unwrap()
            .succeeded
    );
    assert!(
        !iso_report
            .outcomes
            .iter()
            .find(|o| o.name == "bad")
            .unwrap()
            .succeeded
    );
    assert!(
        iso_report
            .outcomes
            .iter()
            .find(|o| o.name == "good2")
            .unwrap()
            .succeeded
    );
    assert_eq!(read_parquet_row_count(&out_dir.join("good1")), 2);
    assert_eq!(read_parquet_row_count(&out_dir.join("good2")), 1);
    assert!(!out_dir.join("bad").exists());
    let store = FileStateStore::new(&state_file);
    assert!(store.get("good1").await.unwrap().is_some());
    assert!(store.get("good2").await.unwrap().is_some());
    assert!(store.get("bad").await.unwrap().is_none());

    // 3. --fail-fast with concurrency=1 stops before starting good2
    let ff_out = tmp.path().join("ff_warehouse");
    let ff_raw = format!(
        r#"
concurrency = 1
[[pipelines]]
tables = ["good1", "bad", "good2"]
[pipelines.source]
type = "fake"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
        ff_out.display()
    );
    let ff_cfg = load_config_from_str(&ff_raw, &lookup_from(&[])).expect("parse");
    let mut ff_factory = FakeSourceFactory::new(tables.clone());
    ff_factory.fail_tables.push("bad".into());
    let ff_started = Arc::clone(&ff_factory.started);
    let mut ff_reg = ConnectorRegistry::with_builtins();
    ff_reg.register(Arc::new(ff_factory));

    let ff_report = execute_run(
        &ff_cfg,
        &ff_reg,
        &RunOptions {
            fail_fast: true,
            ..RunOptions::default()
        },
    )
    .await
    .expect("fail-fast returns report");
    assert!(ff_report.any_failed());
    assert!(
        !ff_started.lock().unwrap().contains(&"good2".to_string()),
        "fail-fast must not launch remaining pipeline after failure"
    );

    // 4. --only executes only the named pipeline
    let only_out = tmp.path().join("only_warehouse");
    let only_raw = format!(
        r#"
[[pipelines]]
tables = ["good1", "bad", "good2"]
[pipelines.source]
type = "fake"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
        only_out.display()
    );
    let only_cfg = load_config_from_str(&only_raw, &lookup_from(&[])).expect("parse");
    let mut only_factory = FakeSourceFactory::new(tables);
    only_factory.fail_tables.push("bad".into());
    let mut only_reg = ConnectorRegistry::with_builtins();
    only_reg.register(Arc::new(only_factory));

    let only_report = execute_run(
        &only_cfg,
        &only_reg,
        &RunOptions {
            only: vec!["good2".into()],
            ..RunOptions::default()
        },
    )
    .await
    .expect("only run should succeed");
    assert!(!only_report.any_failed());
    assert_eq!(only_report.outcomes.len(), 1);
    assert_eq!(only_report.outcomes[0].name, "good2");
    assert_eq!(read_parquet_row_count(&only_out.join("good2")), 1);
}

// --- Slice 5: `tippet` CLI binary tests ---

use std::process::Command;

fn tippet_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tippet"))
}

#[test]
fn cli_help_lists_expected_flags() {
    let top = tippet_bin().arg("--help").output().expect("run --help");
    assert!(top.status.success());
    let top_out = String::from_utf8_lossy(&top.stdout);
    assert!(
        top_out.contains("run"),
        "expected 'run' subcommand in: {top_out}"
    );

    let run = tippet_bin()
        .args(["run", "--help"])
        .output()
        .expect("run run --help");
    assert!(run.status.success());
    let run_out = String::from_utf8_lossy(&run.stdout);
    for flag in ["--only", "--dry-run", "--fail-fast", "--log-format"] {
        assert!(run_out.contains(flag), "missing {flag} in: {run_out}");
    }
}

#[test]
fn cli_exits_with_code_2_on_missing_config_missing_env_var_and_unknown_only() {
    let tmp = TempDir::new().expect("temp dir");

    // Missing config file
    let missing = tippet_bin()
        .args(["run", tmp.path().join("nope.toml").to_str().unwrap()])
        .output()
        .expect("run missing config");
    assert_eq!(missing.status.code(), Some(2));

    // Missing env var + JSON log format
    let missing_env_cfg = tmp.path().join("missing_env.toml");
    std::fs::write(
        &missing_env_cfg,
        r#"
[connections.pg]
type = "postgres"
url = "${TIPPET_DEFINITELY_MISSING_ENV_VAR_XYZ}"
[[pipelines]]
name = "a"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#,
    )
    .unwrap();

    let missing_env = tippet_bin()
        .args([
            "run",
            missing_env_cfg.to_str().unwrap(),
            "--log-format",
            "json",
        ])
        .env_remove("TIPPET_DEFINITELY_MISSING_ENV_VAR_XYZ")
        .output()
        .expect("run missing env");
    assert_eq!(missing_env.status.code(), Some(2));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&missing_env.stdout),
        String::from_utf8_lossy(&missing_env.stderr)
    );
    assert!(
        combined.contains("TIPPET_DEFINITELY_MISSING_ENV_VAR_XYZ"),
        "expected missing env var name in output: {combined}"
    );
    // Verify JSON log lines are valid JSON
    let json_lines: Vec<serde_json::Value> = String::from_utf8_lossy(&missing_env.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&missing_env.stderr).lines())
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSON log line '{l}': {e}"))
        })
        .collect();
    assert!(
        !json_lines.is_empty(),
        "expected at least one JSON log line"
    );

    // Unknown --only pipeline
    let valid_cfg = tmp.path().join("valid.toml");
    std::fs::write(
        &valid_cfg,
        r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost:5432/db"
[[pipelines]]
name = "actors"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#,
    )
    .unwrap();

    let bad_only = tippet_bin()
        .args(["run", valid_cfg.to_str().unwrap(), "--only", "nonexistent"])
        .output()
        .expect("run unknown --only");
    assert_eq!(bad_only.status.code(), Some(2));
    let only_out = format!(
        "{}{}",
        String::from_utf8_lossy(&bad_only.stdout),
        String::from_utf8_lossy(&bad_only.stderr)
    );
    assert!(
        only_out.contains("nonexistent"),
        "expected unknown pipeline name in output: {only_out}"
    );
}

#[test]
fn cli_rejects_unknown_postgres_source_field_and_exits_code_1_on_runtime_failure() {
    let tmp = TempDir::new().expect("temp dir");

    // Unknown field in postgres source (typo) fails validation
    let typo_cfg = tmp.path().join("typo.toml");
    std::fs::write(
        &typo_cfg,
        r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@127.0.0.1:1/db"
[[pipelines]]
name = "actors"
[pipelines.source]
connection = "pg"
table = "actor"
curser_column = "actor_id"
[pipelines.sink]
type = "parquet"
path = "/tmp/out"
"#,
    )
    .unwrap();

    let typo_out = tippet_bin()
        .args(["run", typo_cfg.to_str().unwrap(), "--dry-run"])
        .output()
        .expect("run typo config");
    assert_eq!(typo_out.status.code(), Some(2));
    let typo_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&typo_out.stdout),
        String::from_utf8_lossy(&typo_out.stderr)
    );
    assert!(
        typo_combined.contains("curser_column"),
        "expected unknown field name in output: {typo_combined}"
    );

    // Valid config pointing at unreachable Postgres port -> exit code 1
    let unreachable_cfg = tmp.path().join("unreachable.toml");
    std::fs::write(
        &unreachable_cfg,
        format!(
            r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@127.0.0.1:1/db"
[[pipelines]]
name = "actors"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
            tmp.path().join("out").display()
        ),
    )
    .unwrap();

    let unreachable = tippet_bin()
        .args(["run", unreachable_cfg.to_str().unwrap()])
        .output()
        .expect("run unreachable postgres");
    assert_eq!(unreachable.status.code(), Some(1));
}

#[test]
fn state_backend_implies_enabled_unless_explicitly_disabled_and_extraction_metadata_overrides_merge()
 {
    let raw = r#"
[state]
backend = "file"
path = "/tmp/state.json"

[extraction_metadata]
enabled = true
include_extracted_at = true
include_run_id = false
tags = { env = "prod", team = "data" }

[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost:5432/db"

[[pipelines]]
name = "a"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out/a"
[pipelines.extraction_metadata]
tags = { env = "staging" }

[[pipelines]]
name = "b"
[pipelines.source]
connection = "pg"
table = "film"
[pipelines.sink]
type = "parquet"
path = "/tmp/out/b"
[pipelines.state]
enabled = false
[pipelines.extraction_metadata]
enabled = false
"#;

    let cfg = load_config_from_str(raw, &lookup_from(&[])).expect("parse");
    let expanded = cfg.expand().expect("expand");
    assert_eq!(expanded.len(), 2);

    // Pipeline "a" inherits enabled=true from explicit backend="file" and merges metadata overrides
    assert!(expanded[0].state.is_active());
    assert_eq!(
        expanded[0].state.backend,
        ResolvedStateBackend::File {
            path: PathBuf::from("/tmp/state.json")
        }
    );
    assert!(expanded[0].extraction_metadata.enabled);
    assert!(expanded[0].extraction_metadata.include_extracted_at);
    assert!(!expanded[0].extraction_metadata.include_run_id);
    assert_eq!(
        expanded[0]
            .extraction_metadata
            .tags
            .get("env")
            .map(String::as_str),
        Some("staging")
    );
    assert_eq!(
        expanded[0]
            .extraction_metadata
            .tags
            .get("team")
            .map(String::as_str),
        Some("data")
    );

    // Pipeline "b" explicitly disables both state and extraction_metadata
    assert!(!expanded[1].state.is_active());
    assert!(!expanded[1].extraction_metadata.enabled);

    // Per-pipeline explicit state.backend overrides global state.enabled = false
    let override_raw = r#"
[state]
enabled = false

[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost:5432/db"

[[pipelines]]
name = "opt_in"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
path = "/tmp/out/opt_in"
[pipelines.state]
backend = "file"
path = "/tmp/opt_in_state.json"
"#;
    let override_expanded = load_config_from_str(override_raw, &lookup_from(&[]))
        .expect("parse")
        .expand()
        .expect("expand");
    assert!(override_expanded[0].state.is_active());
    assert_eq!(
        override_expanded[0].state.backend,
        ResolvedStateBackend::File {
            path: PathBuf::from("/tmp/opt_in_state.json")
        }
    );
}

#[test]
fn rejects_sink_connection_type_mismatch() {
    let raw = r#"
[connections.pg]
type = "postgres"
url = "postgres://u:p@localhost:5432/db"

[[pipelines]]
name = "a"
[pipelines.source]
connection = "pg"
table = "actor"
[pipelines.sink]
type = "parquet"
connection = "pg"
path = "/tmp/out"
"#;
    let cfg = load_config_from_str(raw, &lookup_from(&[])).expect("parse");
    let err = cfg
        .expand()
        .expect_err("must reject mismatched sink connection");
    assert!(err.to_string().contains("does not match connection 'pg'"));
}

#[tokio::test]
async fn static_config_error_in_later_pipeline_fails_upfront_before_running_earlier_pipeline() {
    let tmp = TempDir::new().expect("temp dir");
    let out1 = tmp.path().join("p1");
    let out2 = tmp.path().join("p2");

    let raw = format!(
        r#"
[[pipelines]]
name = "good"
[pipelines.source]
type = "fake"
table = "good"
[pipelines.sink]
type = "parquet"
path = "{}"

[[pipelines]]
name = "bad_sink_cfg"
[pipelines.source]
type = "fake"
table = "good"
[pipelines.sink]
type = "parquet"
path = "{}"
compression = "not_a_codec"
"#,
        out1.display(),
        out2.display()
    );

    let cfg = load_config_from_str(&raw, &lookup_from(&[])).expect("parse");
    let mut tables = HashMap::new();
    tables.insert("good".into(), vec![fake_batch(&[1], &["a"])]);
    let factory = FakeSourceFactory::new(tables);
    let extract_calls = Arc::clone(&factory.extract_calls);
    let mut reg = ConnectorRegistry::with_builtins();
    reg.register(Arc::new(factory));

    let err = execute_run(&cfg, &reg, &RunOptions::default())
        .await
        .expect_err("static sink config error must fail upfront");
    assert!(
        matches!(err, tippet_cli::error::CliError::Config(_)),
        "expected CliError::Config (exit code 2), got: {err:?}"
    );
    assert_eq!(
        extract_calls.load(Ordering::SeqCst),
        0,
        "earlier pipeline must not execute when a later pipeline has a static config error"
    );
    assert!(!out1.exists());
}

#[tokio::test]
async fn dry_run_rejects_unsupported_cursor_column_data_type() {
    let tmp = TempDir::new().expect("temp dir");
    let raw = format!(
        r#"
[state]
backend = "file"
path = "{}"

[[pipelines]]
name = "bool_cursor"
[pipelines.source]
type = "fake"
table = "flags"
cursor_column = "flag"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
        tmp.path().join("state.json").display(),
        tmp.path().join("out").display()
    );

    let cfg = load_config_from_str(&raw, &lookup_from(&[])).expect("parse");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "flag",
        DataType::Boolean,
        false,
    )]));
    let batch = RecordBatch::try_new(
        schema,
        vec![Arc::new(arrow_array::BooleanArray::from(vec![true]))],
    )
    .unwrap();
    let mut tables = HashMap::new();
    tables.insert("flags".into(), vec![batch]);
    let mut reg = ConnectorRegistry::with_builtins();
    reg.register(Arc::new(FakeSourceFactory::new(tables)));

    let report = execute_run(
        &cfg,
        &reg,
        &RunOptions {
            dry_run: true,
            ..RunOptions::default()
        },
    )
    .await
    .expect("dry run returns report");
    assert!(report.any_failed());
    let err = report.outcomes[0].error.as_deref().unwrap_or("");
    assert!(
        err.contains("unsupported data type"),
        "expected unsupported data type error, got: {err}"
    );
}

#[tokio::test]
async fn dry_run_skips_schema_discovery_for_dynamic_schema_source() {
    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("out");
    let state_file = tmp.path().join("state.json");
    let raw = format!(
        r#"
[state]
backend = "file"
path = "{}"

[extraction_metadata]
enabled = true

[[pipelines]]
name = "dyn_src"
[pipelines.source]
type = "fake"
table = "events"
cursor_column = "id"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
        state_file.display(),
        out_dir.display()
    );

    let cfg = load_config_from_str(&raw, &lookup_from(&[])).expect("parse");
    let mut tables = HashMap::new();
    tables.insert("events".into(), vec![fake_batch(&[1], &["a"])]);
    let mut factory = FakeSourceFactory::new(tables);
    factory.dynamic_tables.push("events".into());
    let schema_calls = Arc::clone(&factory.schema_calls);
    let extract_calls = Arc::clone(&factory.extract_calls);
    let mut reg = ConnectorRegistry::with_builtins();
    reg.register(Arc::new(factory));

    let report = execute_run(
        &cfg,
        &reg,
        &RunOptions {
            dry_run: true,
            ..RunOptions::default()
        },
    )
    .await
    .expect("dry run should succeed for dynamic-schema source");
    assert!(!report.any_failed());
    assert_eq!(report.outcomes.len(), 1);
    assert!(report.outcomes[0].succeeded);
    assert_eq!(report.outcomes[0].columns, None);
    assert_eq!(schema_calls.load(Ordering::SeqCst), 0);
    assert_eq!(extract_calls.load(Ordering::SeqCst), 0);
    assert!(!out_dir.exists());
    assert!(!state_file.exists());
}

#[tokio::test]
async fn dry_run_prefers_extraction_metadata_collision_over_cursor_error() {
    let tmp = TempDir::new().expect("temp dir");
    let raw = format!(
        r#"
[state]
backend = "file"
path = "{}"

[extraction_metadata]
enabled = true

[[pipelines]]
name = "collision"
[pipelines.source]
type = "fake"
table = "colliding"
cursor_column = "missing_col"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
        tmp.path().join("state.json").display(),
        tmp.path().join("out").display()
    );

    let cfg = load_config_from_str(&raw, &lookup_from(&[])).expect("parse");
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(tippet_core::RUN_ID_COLUMN, DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![Some("existing")])),
        ],
    )
    .unwrap();
    let mut tables = HashMap::new();
    tables.insert("colliding".into(), vec![batch]);
    let mut reg = ConnectorRegistry::with_builtins();
    reg.register(Arc::new(FakeSourceFactory::new(tables)));

    let report = execute_run(
        &cfg,
        &reg,
        &RunOptions {
            dry_run: true,
            ..RunOptions::default()
        },
    )
    .await
    .expect("dry run returns report");
    assert!(report.any_failed());
    let err = report.outcomes[0].error.as_deref().unwrap_or("");
    assert!(
        err.contains(tippet_core::RUN_ID_COLUMN) && err.contains("collides"),
        "expected extraction metadata collision error, got: {err}"
    );
}
