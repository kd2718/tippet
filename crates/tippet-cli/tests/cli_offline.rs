use std::collections::HashMap;
use std::path::PathBuf;

use tippet_cli::config::{
    ResolvedStateBackend, filter_pipelines, load_config_from_str,
};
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
        pipelines[0].sink.settings.get("path").and_then(|v| v.as_str()),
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
    assert_eq!(pipelines[0].state.pipeline_id.as_deref(), Some("pagila.actor"));

    assert_eq!(pipelines[1].name, "pagila.analytics.rental");
    assert_eq!(pipelines[1].source.table.as_deref(), Some("analytics.rental"));
    assert_eq!(
        pipelines[1].sink.settings.get("path").and_then(|v| v.as_str()),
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
    assert!(load_config_from_str(single_file, &env).unwrap().expand().is_err());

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
    assert!(load_config_from_str(explicit_pid, &env).unwrap().expand().is_err());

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
}
