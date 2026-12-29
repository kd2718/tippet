use std::sync::Arc;

use chrono::{TimeZone, Utc};
use serde_json::json;
use tempfile::TempDir;
use tippet_core::{Cursor, Error, FileStateStore, NoopStateStore, StateStore};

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
