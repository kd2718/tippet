use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Persisted high-water mark for an incremental `Pipeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub pipeline_id: String,
    pub last_extracted_at: DateTime<Utc>,
    pub cursor_value: Option<Value>,
}
