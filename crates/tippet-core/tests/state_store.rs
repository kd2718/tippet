use std::sync::Arc;

use arrow_schema::{DataType, Field, Schema};
use chrono::{TimeZone, Utc};
use serde_json::json;
use tempfile::TempDir;
use tippet_core::{
    Cursor, Error, FileStateStore, NoopStateStore, StateBackend, StateConfig, StateStore,
};

fn sample_cursor(pipeline_id: &str, secs: i64, value: Option<serde_json::Value>) -> Cursor {
    Cursor {
        pipeline_id: pipeline_id.to_string(),
        last_extracted_at: Utc.timestamp_opt(secs, 0).single().unwrap(),
        cursor_value: value,
    }
}

#[tokio::test]
async fn noop_state_store_never_persists_and_always_returns_none() {
    let store = NoopStateStore;
    assert_eq!(store.get("orders").await.unwrap(), None);

    let cursor = sample_cursor("orders", 1_700_000_000, Some(json!(42)));
    store.set(&cursor).await.unwrap();

    assert_eq!(store.get("orders").await.unwrap(), None);
}

#[tokio::test]
async fn file_state_store_returns_none_when_file_missing_without_creating_it() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("nested").join("state.json");
    let store = FileStateStore::new(&state_path);

    assert_eq!(store.path(), state_path.as_path());
    assert_eq!(store.get("orders").await.unwrap(), None);
    assert!(
        !state_path.exists(),
        "get() must not create a missing state file"
    );
}

#[tokio::test]
async fn file_state_store_persists_and_round_trips_cursors_as_json() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("nested").join("state.json");
    let store = FileStateStore::new(&state_path);

    let orders = sample_cursor("orders", 1_700_000_100, Some(json!(100)));
    let events = sample_cursor("events", 1_700_000_200, None);

    store.set(&orders).await.unwrap();
    store.set(&events).await.unwrap();

    assert_eq!(store.get("orders").await.unwrap(), Some(orders.clone()));
    assert_eq!(store.get("events").await.unwrap(), Some(events.clone()));
    assert_eq!(store.get("unknown").await.unwrap(), None);

    // Verify JSON on disk has expected cursor fields and no stray temp files remain.
    let raw = std::fs::read_to_string(&state_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["orders"]["pipeline_id"], "orders");
    assert_eq!(parsed["orders"]["cursor_value"], 100);
    assert!(parsed["orders"]["last_extracted_at"].is_string());
    assert_eq!(parsed["events"]["pipeline_id"], "events");
    assert!(parsed["events"]["cursor_value"].is_null());

    let entries: Vec<_> = std::fs::read_dir(state_path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "no temporary files should remain after atomic write"
    );

    // Overwriting one pipeline preserves all other pipelines.
    let orders_v2 = sample_cursor("orders", 1_700_000_300, Some(json!(250)));
    store.set(&orders_v2).await.unwrap();
    assert_eq!(store.get("orders").await.unwrap(), Some(orders_v2));
    assert_eq!(store.get("events").await.unwrap(), Some(events));
}

#[tokio::test]
async fn file_state_store_returns_state_store_error_on_corrupt_json() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    std::fs::write(&state_path, "{ not valid json").unwrap();

    let store = FileStateStore::new(&state_path);
    let err = store
        .get("orders")
        .await
        .expect_err("corrupt JSON should fail");
    assert!(
        matches!(err, Error::StateStore(_)),
        "expected Error::StateStore, got {err:?}"
    );
}

#[tokio::test]
async fn file_state_store_handles_concurrent_writes_without_losing_updates() {
    let dir = TempDir::new().unwrap();
    let state_path = dir.path().join("state.json");
    let store = Arc::new(FileStateStore::new(&state_path));

    let mut handles = Vec::new();
    for i in 0..16i64 {
        let store = Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            let cursor = sample_cursor(&format!("pipeline_{i}"), 1_700_000_000 + i, Some(json!(i)));
            store.set(&cursor).await.unwrap();
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    for i in 0..16i64 {
        let loaded = store
            .get(&format!("pipeline_{i}"))
            .await
            .unwrap()
            .expect("pipeline cursor should be persisted");
        assert_eq!(loaded.cursor_value, Some(json!(i)));
    }
}

#[tokio::test]
async fn separate_file_state_store_instances_on_same_path_synchronize_writes() {
    let dir = TempDir::new().unwrap();
    // Use a nested path whose parent does not exist yet to verify lock-key
    // stability before and after parent directory creation.
    let state_path = dir.path().join("nested").join("shared.json");

    // Pre-create one instance before the directory exists, and another after
    // the first write creates the directory.
    let pre_existing_store = FileStateStore::new(&state_path);
    pre_existing_store
        .set(&sample_cursor("pipe_pre", 1_700_000_000, Some(json!(0))))
        .await
        .unwrap();

    let mut handles = Vec::new();
    let pre = Arc::new(pre_existing_store);
    for i in 0..16i64 {
        let path = state_path.clone();
        let pre = Arc::clone(&pre);
        handles.push(tokio::spawn(async move {
            let cursor = sample_cursor(&format!("pipe_{i}"), 1_700_000_001 + i, Some(json!(i)));
            if i % 2 == 0 {
                pre.set(&cursor).await.unwrap();
            } else {
                FileStateStore::new(path).set(&cursor).await.unwrap();
            }
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    let verifier = FileStateStore::new(&state_path);
    assert_eq!(
        verifier
            .get("pipe_pre")
            .await
            .unwrap()
            .expect("initial cursor should be preserved")
            .cursor_value,
        Some(json!(0))
    );
    for i in 0..16i64 {
        let loaded = verifier
            .get(&format!("pipe_{i}"))
            .await
            .unwrap()
            .expect("pipeline cursor from separate store instance should be preserved");
        assert_eq!(loaded.cursor_value, Some(json!(i)));
    }
}

#[test]
fn state_config_serializes_clean_backend_tag() {
    let cfg = StateConfig::enabled("orders")
        .with_cursor_column("id")
        .with_file_path("/tmp/state.json");
    let json_val = serde_json::to_value(&cfg).unwrap();
    assert_eq!(json_val["backend"]["type"], "file");
    assert_eq!(json_val["backend"]["path"], "/tmp/state.json");
    assert_eq!(
        serde_json::from_value::<StateConfig>(json_val).unwrap(),
        cfg
    );

    let none_cfg = StateConfig::none();
    let none_val = serde_json::to_value(&none_cfg).unwrap();
    assert_eq!(none_val["backend"]["type"], "none");
    assert_eq!(
        serde_json::from_value::<StateConfig>(none_val).unwrap(),
        StateConfig {
            enabled: false,
            pipeline_id: None,
            cursor_column: None,
            backend: StateBackend::None,
        }
    );
}

#[test]
fn state_config_validate_checks_enabled_configs() {
    let inactive_configs = [
        StateConfig::default(),
        StateConfig::none(),
        StateConfig {
            enabled: true,
            pipeline_id: Some("   ".to_string()),
            cursor_column: Some("".to_string()),
            backend: StateBackend::None,
        },
    ];
    for cfg in &inactive_configs {
        assert!(cfg.validate().is_ok());
    }

    let missing_id = StateConfig {
        enabled: true,
        pipeline_id: None,
        cursor_column: None,
        backend: StateBackend::default(),
    };
    assert!(matches!(missing_id.validate(), Err(Error::Config(_))));

    let blank_id = StateConfig::enabled("   ");
    assert!(matches!(blank_id.validate(), Err(Error::Config(_))));

    let blank_cursor = StateConfig::enabled("orders").with_cursor_column("   ");
    assert!(matches!(blank_cursor.validate(), Err(Error::Config(_))));

    let orders = StateConfig::enabled("orders");
    assert!(orders.validate().is_ok());

    let orders_cursor = StateConfig::enabled("orders").with_cursor_column("updated_at");
    assert!(orders_cursor.validate().is_ok());
}

#[test]
fn state_config_check_schema_validates_active_cursor_column() {
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("active", DataType::Boolean, false),
    ]);

    // Inactive configs are ignored even when cursor_column is missing or unsupported.
    let inactive_configs = [
        StateConfig::default().with_cursor_column("missing"),
        StateConfig::none().with_cursor_column("active"),
        StateConfig {
            enabled: true,
            pipeline_id: Some("orders".to_string()),
            cursor_column: Some("missing".to_string()),
            backend: StateBackend::None,
        },
    ];
    for cfg in &inactive_configs {
        assert!(cfg.check_schema(&schema).is_ok());
    }

    // Active config without cursor_column is ignored.
    assert!(StateConfig::enabled("orders").check_schema(&schema).is_ok());

    // Active config with valid cursor_column succeeds.
    assert!(
        StateConfig::enabled("orders")
            .with_cursor_column("id")
            .check_schema(&schema)
            .is_ok()
    );

    // Active config with missing cursor_column fails.
    assert!(matches!(
        StateConfig::enabled("orders")
            .with_cursor_column("missing")
            .check_schema(&schema),
        Err(Error::Config(_))
    ));

    // Active config with unsupported cursor_column type fails.
    assert!(matches!(
        StateConfig::enabled("orders")
            .with_cursor_column("active")
            .check_schema(&schema),
        Err(Error::Config(_))
    ));

    // Active config with blank cursor_column fails with the config validation message.
    let blank_err = StateConfig::enabled("orders")
        .with_cursor_column("   ")
        .check_schema(&schema)
        .expect_err("blank cursor_column should fail");
    assert!(
        matches!(blank_err, Error::Config(ref msg) if msg.contains("state.cursor_column must not be empty when specified")),
        "unexpected error: {blank_err:?}"
    );
}
