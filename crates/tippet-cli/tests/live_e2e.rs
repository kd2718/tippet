use std::fs::{self, File};
use std::path::Path;
use std::process::Command;

use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde_json::Value;
use tempfile::TempDir;
use tippet_core::{EXTRACTED_AT_COLUMN, RUN_ID_COLUMN};
use uuid::Uuid;

fn test_postgres_url() -> Option<String> {
    std::env::var("TIPPET_TEST_POSTGRES_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn tippet_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tippet"))
}

fn parse_json_logs(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSON log '{l}': {e}")))
        .collect()
}

fn read_parquet_batches(dir: &Path) -> Vec<arrow_array::RecordBatch> {
    let mut batches = Vec::new();
    for entry in fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
            let file = File::open(&path).expect("open parquet");
            let reader = ParquetRecordBatchReaderBuilder::try_new(file)
                .expect("parquet builder")
                .build()
                .expect("parquet reader");
            for batch in reader {
                batches.push(batch.expect("read batch"));
            }
        }
    }
    batches
}

fn quote_ident(ident: &str) -> String {
    format!(r#""{}""#, ident.replace('"', "\"\""))
}

async fn drop_test_table(url: &str, table: &str) {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("connect postgres for cleanup");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
        .execute(&format!("DROP TABLE IF EXISTS {}", quote_ident(table)), &[])
        .await
        .expect("drop test state table");
}

#[test]
fn live_cli_full_refresh_multi_table_with_metadata_and_json_logs() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("warehouse");
    let cfg_path = tmp.path().join("config.toml");

    fs::write(
        &cfg_path,
        format!(
            r#"
concurrency = 2

[extraction_metadata]
enabled = true

[connections.pagila]
type = "postgres"
url = "${{TIPPET_TEST_POSTGRES_URL}}"
max_pool_size = 4

[[pipelines]]
name = "pagila"
tables = ["actor", "language"]
[pipelines.source]
connection = "pagila"
schema = "public"
[pipelines.sink]
type = "parquet"
path = "{}"
compression = "zstd"
"#,
            out_dir.display()
        ),
    )
    .expect("write config");

    let output = tippet_bin()
        .args(["run", cfg_path.to_str().unwrap(), "--log-format", "json"])
        .env("TIPPET_TEST_POSTGRES_URL", &url)
        .output()
        .expect("run tippet");

    assert!(
        output.status.success(),
        "tippet failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let logs = parse_json_logs(&output.stdout);
    let summary_log = logs
        .iter()
        .find(|v| v["fields"]["message"] == "run complete")
        .expect("expected 'run complete' JSON log");
    for key in ["rows_extracted", "files_written", "bytes_written"] {
        let val = summary_log["fields"]
            .get(key)
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| panic!("expected numeric '{key}' in summary log: {summary_log}"));
        assert!(
            val > 0,
            "expected '{key}' > 0 in summary log: {summary_log}"
        );
    }
    assert!(
        summary_log["fields"]
            .get("elapsed_ms")
            .and_then(|v| v.as_u64())
            .is_some(),
        "expected numeric 'elapsed_ms' in summary log: {summary_log}"
    );

    let actor_batches = read_parquet_batches(&out_dir.join("actor"));
    let actor_rows: usize = actor_batches.iter().map(|b| b.num_rows()).sum();
    assert!(
        actor_rows >= 10,
        "expected >= 10 actor rows, got {actor_rows}"
    );
    let actor_schema = actor_batches[0].schema();
    assert!(actor_schema.index_of(EXTRACTED_AT_COLUMN).is_ok());
    assert!(actor_schema.index_of(RUN_ID_COLUMN).is_ok());

    let lang_batches = read_parquet_batches(&out_dir.join("language"));
    let lang_rows: usize = lang_batches.iter().map(|b| b.num_rows()).sum();
    assert!(
        lang_rows >= 6,
        "expected >= 6 language rows, got {lang_rows}"
    );
}

#[test]
fn live_cli_incremental_run_with_file_state_store() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("actors");
    let state_path = tmp.path().join("state.json");
    let cfg_path = tmp.path().join("config.toml");

    fs::write(
        &cfg_path,
        format!(
            r#"
[state]
enabled = true
backend = "file"
path = "{}"

[connections.pagila]
type = "postgres"
url = "${{TIPPET_TEST_POSTGRES_URL}}"

[[pipelines]]
name = "actors"
[pipelines.source]
connection = "pagila"
schema = "public"
table = "actor"
cursor_column = "actor_id"
[pipelines.sink]
type = "parquet"
path = "{}"
write_mode = "append"
"#,
            state_path.display(),
            out_dir.display()
        ),
    )
    .expect("write config");

    // Run 1: extracts all actors and persists cursor
    let run1 = tippet_bin()
        .args(["run", cfg_path.to_str().unwrap(), "--log-format", "json"])
        .env("TIPPET_TEST_POSTGRES_URL", &url)
        .output()
        .expect("run 1");
    assert!(
        run1.status.success(),
        "run 1 failed: {}",
        String::from_utf8_lossy(&run1.stdout)
    );
    let rows1: usize = read_parquet_batches(&out_dir)
        .iter()
        .map(|b| b.num_rows())
        .sum();
    assert!(rows1 >= 10);

    let state1: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).expect("read state")).expect("json");
    let cursor1 = state1["actors"]["cursor_value"].clone();
    assert!(
        !cursor1.is_null(),
        "expected non-null cursor_value in {state1}"
    );

    // Run 2: extracts 0 new rows and preserves cursor
    let run2 = tippet_bin()
        .args(["run", cfg_path.to_str().unwrap(), "--log-format", "json"])
        .env("TIPPET_TEST_POSTGRES_URL", &url)
        .output()
        .expect("run 2");
    assert!(
        run2.status.success(),
        "run 2 failed: {}",
        String::from_utf8_lossy(&run2.stdout)
    );
    let logs2 = parse_json_logs(&run2.stdout);
    let pipeline_log2 = logs2
        .iter()
        .find(|v| v["fields"]["message"] == "pipeline succeeded")
        .expect("expected 'pipeline succeeded' log");
    assert_eq!(pipeline_log2["fields"]["rows_extracted"], 0);

    let state2: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).expect("read state")).expect("json");
    assert_eq!(state2["actors"]["cursor_value"], cursor1);
}

#[tokio::test]
async fn live_cli_incremental_run_with_postgres_state_store() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("actors");
    let cfg_path = tmp.path().join("config.toml");
    let state_table = format!("_tippet_cli_state_{}", Uuid::new_v4().simple());

    fs::write(
        &cfg_path,
        format!(
            r#"
[state]
enabled = true
backend = "postgres"
connection = "pagila"
table = "{state_table}"

[connections.pagila]
type = "postgres"
url = "${{TIPPET_TEST_POSTGRES_URL}}"

[[pipelines]]
name = "actors_pg"
[pipelines.source]
connection = "pagila"
schema = "public"
table = "actor"
cursor_column = "actor_id"
[pipelines.sink]
type = "parquet"
path = "{}"
write_mode = "append"
"#,
            out_dir.display()
        ),
    )
    .expect("write config");

    // Run 1: extracts all actors and persists cursor in PostgresStateStore
    let run1 = tippet_bin()
        .args(["run", cfg_path.to_str().unwrap(), "--log-format", "json"])
        .env("TIPPET_TEST_POSTGRES_URL", &url)
        .output()
        .expect("run 1");

    let result: Result<(), String> = async {
        if !run1.status.success() {
            return Err(format!(
                "run 1 failed: {}",
                String::from_utf8_lossy(&run1.stdout)
            ));
        }
        let rows1: usize = read_parquet_batches(&out_dir)
            .iter()
            .map(|b| b.num_rows())
            .sum();
        if rows1 < 10 {
            return Err(format!("expected >= 10 rows, got {rows1}"));
        }

        // Verify persisted cursor row directly in PostgreSQL state table
        let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .map_err(|e| format!("connect postgres for state check: {e}"))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let row = client
            .query_one(
                &format!(
                    "SELECT cursor::text FROM {} WHERE pipeline_id = $1",
                    quote_ident(&state_table)
                ),
                &[&"actors_pg"],
            )
            .await
            .map_err(|e| format!("query state table: {e}"))?;
        let cursor_text: String = row.get(0);
        let cursor_json: Value =
            serde_json::from_str(&cursor_text).map_err(|e| format!("parse cursor JSON: {e}"))?;
        if cursor_json["cursor_value"].is_null() {
            return Err(format!(
                "expected non-null cursor_value in Postgres state table, got {cursor_json:?}"
            ));
        }

        // Run 2: extracts 0 new rows
        let run2 = tippet_bin()
            .args(["run", cfg_path.to_str().unwrap(), "--log-format", "json"])
            .env("TIPPET_TEST_POSTGRES_URL", &url)
            .output()
            .expect("run 2");
        if !run2.status.success() {
            return Err(format!(
                "run 2 failed: {}",
                String::from_utf8_lossy(&run2.stdout)
            ));
        }
        let logs2 = parse_json_logs(&run2.stdout);
        let pipeline_log2 = logs2
            .iter()
            .find(|v| v["fields"]["message"] == "pipeline succeeded")
            .ok_or_else(|| "expected 'pipeline succeeded' log".to_string())?;
        if pipeline_log2["fields"]["rows_extracted"] != 0 {
            return Err(format!(
                "expected rows_extracted == 0 on run 2, got {}",
                pipeline_log2["fields"]["rows_extracted"]
            ));
        }
        Ok(())
    }
    .await;

    drop_test_table(&url, &state_table).await;
    if let Err(msg) = result {
        panic!("{msg}");
    }
}

#[test]
fn live_cli_dry_run_validates_without_writing_files_or_state() {
    let Some(url) = test_postgres_url() else {
        return;
    };

    let tmp = TempDir::new().expect("temp dir");
    let out_dir = tmp.path().join("warehouse");
    let state_path = tmp.path().join("state.json");
    let cfg_path = tmp.path().join("config.toml");

    fs::write(
        &cfg_path,
        format!(
            r#"
[state]
enabled = true
backend = "file"
path = "{}"

[connections.pagila]
type = "postgres"
url = "${{TIPPET_TEST_POSTGRES_URL}}"

[[pipelines]]
name = "pagila"
tables = ["actor", "language"]
[pipelines.source]
connection = "pagila"
schema = "public"
[pipelines.sink]
type = "parquet"
path = "{}"
"#,
            state_path.display(),
            out_dir.display()
        ),
    )
    .expect("write config");

    let output = tippet_bin()
        .args([
            "run",
            cfg_path.to_str().unwrap(),
            "--dry-run",
            "--log-format",
            "json",
        ])
        .env("TIPPET_TEST_POSTGRES_URL", &url)
        .output()
        .expect("dry run");

    assert!(
        output.status.success(),
        "dry run failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!out_dir.exists(), "dry run must not create output dir");
    assert!(!state_path.exists(), "dry run must not create state file");
}
