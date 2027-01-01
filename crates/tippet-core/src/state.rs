use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use arrow_schema::Schema;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::Mutex;

use crate::cursor::{Cursor, validate_cursor_column};
use crate::error::{Error, Result};
use crate::traits::StateStore;

/// Default local file path used when state tracking is enabled with the `file` backend.
pub const DEFAULT_STATE_FILE_PATH: &str = ".tippet/state.json";

fn default_state_file_path() -> PathBuf {
    PathBuf::from(DEFAULT_STATE_FILE_PATH)
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Process-wide per-path lock registry so separate `FileStateStore` instances
/// targeting the same file synchronize read-modify-write updates.
fn lock_for_path(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = normalize_lock_key(path);
    let registry = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

/// Canonicalize the deepest existing ancestor of `path` and re-attach any
/// not-yet-created trailing components lexically. This produces the same key
/// before and after parent directories or the state file are created, even
/// across symlinks (e.g. macOS `/tmp` -> `/private/tmp`) or `.`/`..` segments.
fn normalize_lock_key(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let lexical = lexical_clean(&abs);
    if let Ok(canon) = fs::canonicalize(&lexical) {
        return canon;
    }

    let mut tail = Vec::new();
    let mut cur = lexical.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let parent = parent_dir(cur);
        if parent == cur {
            break;
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut result = canon_parent;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        cur = parent;
    }

    lexical
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Configured **State Store** backend for a `Pipeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateBackend {
    /// Explicitly disables state persistence (`none`).
    None,
    /// Local JSON file backend (`file`), the default when state tracking is enabled.
    File {
        #[serde(default = "default_state_file_path")]
        path: PathBuf,
    },
}

impl Default for StateBackend {
    fn default() -> Self {
        Self::File {
            path: default_state_file_path(),
        }
    }
}

/// Borrowed validated parameters for an active **State Store** configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveStateConfig<'a> {
    pub(crate) pipeline_id: &'a str,
    pub(crate) cursor_column: Option<&'a str>,
}

/// Opt-in **State Store** and **Cursor** tracking configuration for a `Pipeline`.
///
/// Disabled by default (`enabled: false`). When `enabled` is `true` and no
/// explicit backend is set, defaults to the local JSON `file` backend.
/// Setting `backend: StateBackend::None` explicitly disables state tracking
/// even if `enabled` is `true`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateConfig {
    /// Whether state tracking is enabled for this `Pipeline`. Defaults to `false`.
    #[serde(default)]
    pub enabled: bool,
    /// Unique identifier for this `Pipeline` in the `StateStore`.
    #[serde(default)]
    pub pipeline_id: Option<String>,
    /// Optional source column whose maximum value is tracked as `cursor_value`.
    #[serde(default)]
    pub cursor_column: Option<String>,
    /// Backend selection when no explicit `StateStore` instance is injected.
    #[serde(default)]
    pub backend: StateBackend,
}

impl StateConfig {
    /// Construct an enabled state configuration for `pipeline_id` using the
    /// default local `file` backend.
    pub fn enabled(pipeline_id: impl Into<String>) -> Self {
        Self {
            enabled: true,
            pipeline_id: Some(pipeline_id.into()),
            cursor_column: None,
            backend: StateBackend::default(),
        }
    }

    /// Construct an explicitly disabled (`none`) state configuration.
    pub fn none() -> Self {
        Self {
            enabled: false,
            pipeline_id: None,
            cursor_column: None,
            backend: StateBackend::None,
        }
    }

    /// Set the `cursor_column` tracked across extracted batches.
    pub fn with_cursor_column(mut self, column: impl Into<String>) -> Self {
        self.cursor_column = Some(column.into());
        self
    }

    /// Set a local JSON file path for the `file` backend.
    pub fn with_file_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.backend = StateBackend::File { path: path.into() };
        self
    }

    /// Returns `true` when state tracking is active for this `Pipeline`.
    pub fn is_active(&self) -> bool {
        self.enabled && !matches!(self.backend, StateBackend::None)
    }

    /// Validate static state configuration rules (non-empty `pipeline_id` and
    /// non-empty `cursor_column` when active).
    pub fn validate(&self) -> Result<()> {
        self.validate_active().map(|_| ())
    }

    /// Validate `cursor_column` against `schema` when state tracking is active
    /// and a `cursor_column` is configured.
    pub fn check_schema(&self, schema: &Schema) -> Result<()> {
        if let Some(cursor_column) = self.active_cursor_column()? {
            validate_cursor_column(cursor_column, schema)?;
        }
        Ok(())
    }

    fn active_cursor_column(&self) -> Result<Option<&str>> {
        if !self.is_active() {
            return Ok(None);
        }
        match self.cursor_column.as_deref() {
            Some(col) if col.trim().is_empty() => Err(Error::config(
                "state.cursor_column must not be empty when specified",
            )),
            other => Ok(other),
        }
    }

    /// Validate active state configuration and return its borrowed parameters.
    pub(crate) fn validate_active(&self) -> Result<Option<ActiveStateConfig<'_>>> {
        if !self.is_active() {
            return Ok(None);
        }

        let pipeline_id = match self.pipeline_id.as_deref() {
            Some(id) if !id.trim().is_empty() => id,
            _ => {
                return Err(Error::config(
                    "state.pipeline_id must be set and non-empty when state tracking is enabled",
                ));
            }
        };

        let cursor_column = self.active_cursor_column()?;

        Ok(Some(ActiveStateConfig {
            pipeline_id,
            cursor_column,
        }))
    }

    /// Construct the default `StateStore` for this configuration's backend.
    pub(crate) fn default_store(&self) -> Arc<dyn StateStore> {
        match &self.backend {
            StateBackend::File { path } => Arc::new(FileStateStore::new(path)),
            StateBackend::None => Arc::new(NoopStateStore),
        }
    }
}

/// No-op `StateStore` backend (`none`) that never reads or persists state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NoopStateStore;

#[async_trait]
impl StateStore for NoopStateStore {
    async fn get(&self, _pipeline_id: &str) -> Result<Option<Cursor>> {
        Ok(None)
    }

    async fn set(&self, _cursor: &Cursor) -> Result<()> {
        Ok(())
    }
}

/// Local JSON file `StateStore` backend (`file`) with atomic read/write updates.
///
/// Stores a JSON object mapping `pipeline_id` to its `Cursor` record and writes
/// updates via a sibling temporary file + atomic rename so concurrent readers
/// never observe partial or corrupted state.
#[derive(Debug)]
pub struct FileStateStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl FileStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let lock = lock_for_path(&path);
        Self { path, lock }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_all_sync(&self) -> Result<BTreeMap<String, Cursor>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(err) => return Err(Error::state_store(err)),
        };

        serde_json::from_slice(&bytes).map_err(Error::state_store)
    }

    fn write_all_sync(&self, entries: &BTreeMap<String, Cursor>) -> Result<()> {
        let parent = parent_dir(&self.path);
        fs::create_dir_all(parent).map_err(Error::state_store)?;

        let bytes = serde_json::to_vec_pretty(entries).map_err(Error::state_store)?;

        let mut tmp = NamedTempFile::new_in(parent).map_err(Error::state_store)?;
        tmp.as_file_mut()
            .write_all(&bytes)
            .map_err(Error::state_store)?;
        tmp.as_file().sync_all().map_err(Error::state_store)?;
        tmp.persist(&self.path)
            .map_err(|err| Error::state_store(err.error))?;

        Ok(())
    }
}

#[async_trait]
impl StateStore for FileStateStore {
    async fn get(&self, pipeline_id: &str) -> Result<Option<Cursor>> {
        let _guard = self.lock.lock().await;
        let entries = self.read_all_sync()?;
        Ok(entries.get(pipeline_id).cloned())
    }

    async fn set(&self, cursor: &Cursor) -> Result<()> {
        let _guard = self.lock.lock().await;
        let mut entries = self.read_all_sync()?;
        entries.insert(cursor.pipeline_id.clone(), cursor.clone());
        self.write_all_sync(&entries)
    }
}
