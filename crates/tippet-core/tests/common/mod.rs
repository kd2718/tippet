#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow_array::{Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use tippet_core::{Cursor, Result, Sink, StateStore, async_trait};

#[derive(Default)]
pub struct SinkState {
    pub received: Mutex<Vec<RecordBatch>>,
    pub finished: AtomicBool,
}

pub struct FakeSink {
    pub state: Arc<SinkState>,
}

impl FakeSink {
    pub fn new() -> (Self, Arc<SinkState>) {
        let state = Arc::new(SinkState::default());
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

#[async_trait]
impl Sink for FakeSink {
    async fn write_batch(&mut self, batch: RecordBatch) -> Result<()> {
        self.state.received.lock().unwrap().push(batch);
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.state.finished.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Default)]
pub struct SpyStateStore {
    pub entries: Mutex<HashMap<String, Cursor>>,
    pub get_calls: AtomicUsize,
    pub set_calls: AtomicUsize,
}

#[async_trait]
impl StateStore for SpyStateStore {
    async fn get(&self, pipeline_id: &str) -> Result<Option<Cursor>> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.entries.lock().unwrap().get(pipeline_id).cloned())
    }

    async fn set(&self, cursor: &Cursor) -> Result<()> {
        self.set_calls.fetch_add(1, Ordering::SeqCst);
        self.entries
            .lock()
            .unwrap()
            .insert(cursor.pipeline_id.clone(), cursor.clone());
        Ok(())
    }
}

pub struct DropGuard(pub Arc<AtomicBool>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub struct TestError(pub &'static str);

impl std::fmt::Display for TestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TestError {}

pub fn id_name_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]))
}

pub fn make_id_name_batch(ids: &[i64], names: &[Option<&str>]) -> RecordBatch {
    let id_col = Int64Array::from(ids.to_vec());
    let name_col = StringArray::from(names.to_vec());
    RecordBatch::try_new(id_name_schema(), vec![Arc::new(id_col), Arc::new(name_col)])
        .expect("valid test batch")
}
