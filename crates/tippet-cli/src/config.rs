use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tippet_core::{
    DEFAULT_BATCH_SIZE, DEFAULT_BUFFER_SIZE, DEFAULT_STATE_FILE_PATH, ExtractionMetadataConfig,
    PipelineConfig, StateBackend, StateConfig,
};
use tippet_postgres::{DEFAULT_STATE_TABLE, PostgresStateStoreConfig, UnknownTypePolicy};

use crate::error::CliError;

/// Default maximum number of `Pipeline`s executed concurrently.
pub const DEFAULT_CONCURRENCY: usize = 4;

fn default_concurrency() -> usize {
    DEFAULT_CONCURRENCY
}

fn default_batch_size() -> usize {
    DEFAULT_BATCH_SIZE
}

fn default_buffer_size() -> usize {
    DEFAULT_BUFFER_SIZE
}

/// Top-level TOML configuration for `tippet`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TippetConfig {
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_buffer_size")]
    pub buffer_size: usize,
    #[serde(default)]
    pub state: GlobalStateConfig,
    #[serde(default)]
    pub extraction_metadata: ExtractionMetadataConfig,
    #[serde(default)]
    pub connections: BTreeMap<String, ConnectionConfig>,
    #[serde(default)]
    pub pipelines: Vec<PipelineEntryConfig>,
}

/// Named, reusable **Connection** configuration for a **Connector**.
#[derive(Debug, Clone, Deserialize)]
pub struct ConnectionConfig {
    #[serde(rename = "type")]
    pub connector_type: String,
    #[serde(flatten)]
    pub settings: toml::Table,
}

/// Supported **State Store** backend identifiers in TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateBackendKind {
    None,
    File,
    Postgres,
}

/// Global `[state]` defaults shared across **Pipelines**.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalStateConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub backend: Option<StateBackendKind>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub table: Option<String>,
}

/// Per-**Pipeline** `[pipelines.state]` overrides.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineStateConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub backend: Option<StateBackendKind>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub pipeline_id: Option<String>,
    #[serde(default)]
    pub cursor_column: Option<String>,
}

/// Per-**Pipeline** `[pipelines.extraction_metadata]` overrides.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineExtractionMetadataConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub include_extracted_at: Option<bool>,
    #[serde(default)]
    pub include_run_id: Option<bool>,
    #[serde(default)]
    pub tags: Option<BTreeMap<String, String>>,
}

/// A `[[pipelines]]` entry representing either a single 1:1 **Pipeline** or a
/// `tables = [...]` multi-table shorthand.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineEntryConfig {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tables: Option<Vec<String>>,
    #[serde(default)]
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub buffer_size: Option<usize>,
    pub source: SourceEntryConfig,
    pub sink: SinkEntryConfig,
    #[serde(default)]
    pub state: Option<PipelineStateConfig>,
    #[serde(default)]
    pub extraction_metadata: Option<PipelineExtractionMetadataConfig>,
}

/// Source block inside a `[[pipelines]]` entry.
#[derive(Debug, Clone, Deserialize)]
pub struct SourceEntryConfig {
    #[serde(rename = "type", default)]
    pub connector_type: Option<String>,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub tables: Option<Vec<String>>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub cursor_column: Option<String>,
    #[serde(default)]
    pub unknown_types: Option<UnknownTypePolicy>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// Sink block inside a `[[pipelines]]` entry.
#[derive(Debug, Clone, Deserialize)]
pub struct SinkEntryConfig {
    #[serde(rename = "type")]
    pub connector_type: String,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(flatten)]
    pub settings: toml::Table,
}

/// Resolved source specification for a single 1:1 **Pipeline**.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSource {
    pub connector_type: String,
    pub connection: Option<String>,
    pub schema: Option<String>,
    pub table: Option<String>,
    pub query: Option<String>,
    pub cursor_column: Option<String>,
    pub unknown_types: Option<UnknownTypePolicy>,
    pub extra: toml::Table,
}

/// Resolved sink specification for a single 1:1 **Pipeline**.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSink {
    pub connector_type: String,
    pub connection: Option<String>,
    pub settings: toml::Table,
}

/// Resolved **State Store** backend for a single 1:1 **Pipeline**.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ResolvedStateBackend {
    None,
    File {
        path: PathBuf,
    },
    Postgres {
        connection: String,
        schema: Option<String>,
        table: String,
    },
}

/// Resolved state configuration for a single 1:1 **Pipeline**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStateConfig {
    pub pipeline_id: Option<String>,
    pub cursor_column: Option<String>,
    pub backend: ResolvedStateBackend,
}

impl ResolvedStateConfig {
    pub fn is_active(&self) -> bool {
        !matches!(self.backend, ResolvedStateBackend::None)
    }

    /// Convert to the `tippet_core::StateConfig` passed into `Pipeline::new`.
    pub fn to_core_config(&self) -> StateConfig {
        match &self.backend {
            ResolvedStateBackend::None => StateConfig::none(),
            ResolvedStateBackend::File { path } => StateConfig {
                enabled: true,
                pipeline_id: self.pipeline_id.clone(),
                cursor_column: self.cursor_column.clone(),
                backend: StateBackend::File { path: path.clone() },
            },
            ResolvedStateBackend::Postgres { .. } => StateConfig {
                enabled: true,
                pipeline_id: self.pipeline_id.clone(),
                cursor_column: self.cursor_column.clone(),
                backend: StateBackend::default(),
            },
        }
    }
}

/// Fully validated, expanded 1:1 **Pipeline** ready for execution.
#[derive(Debug, Clone)]
pub struct ResolvedPipeline {
    pub name: String,
    pub batch_size: usize,
    pub buffer_size: usize,
    pub source: ResolvedSource,
    pub sink: ResolvedSink,
    pub state: ResolvedStateConfig,
    pub extraction_metadata: ExtractionMetadataConfig,
}

impl ResolvedPipeline {
    /// Convert to the `tippet_core::PipelineConfig` passed into `Pipeline::new`
    /// and `PipelineConfig::validate*`.
    pub fn to_pipeline_config(&self) -> PipelineConfig {
        PipelineConfig {
            batch_size: self.batch_size,
            buffer_size: self.buffer_size,
            extraction_metadata: self.extraction_metadata.clone(),
            state: self.state.to_core_config(),
        }
    }
}

/// Load and interpolate a TOML configuration file using process environment variables.
pub fn load_config_from_path(path: &Path) -> Result<TippetConfig, CliError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        CliError::config(format!(
            "failed to read config file '{}': {err}",
            path.display()
        ))
    })?;
    load_config_from_str(&raw, &|key| std::env::var(key).ok())
}

/// Parse a TOML configuration string and recursively interpolate `${ENV_VAR}` placeholders
/// in string values before deserializing into `TippetConfig`.
pub fn load_config_from_str(
    raw: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<TippetConfig, CliError> {
    let mut value: toml::Value =
        toml::from_str(raw).map_err(|err| CliError::config(format!("invalid TOML: {err}")))?;
    interpolate_value(&mut value, "", lookup)?;
    value
        .try_into()
        .map_err(|err| CliError::config(format!("invalid config schema: {err}")))
}

fn interpolate_value(
    value: &mut toml::Value,
    path: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<(), CliError> {
    match value {
        toml::Value::String(s) => {
            if s.contains('$') {
                *s = interpolate_str(s, path, lookup)?;
            }
            Ok(())
        }
        toml::Value::Array(items) => {
            for (idx, item) in items.iter_mut().enumerate() {
                let child_path = if path.is_empty() {
                    format!("[{idx}]")
                } else {
                    format!("{path}[{idx}]")
                };
                interpolate_value(item, &child_path, lookup)?;
            }
            Ok(())
        }
        toml::Value::Table(table) => {
            for (key, val) in table.iter_mut() {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                interpolate_value(val, &child_path, lookup)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn interpolate_str(
    input: &str,
    path: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String, CliError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if ch != '$' {
            out.push(ch);
            continue;
        }

        let mut dollar_count = 1usize;
        while let Some((_, '$')) = chars.peek().copied() {
            chars.next();
            dollar_count += 1;
        }

        if matches!(chars.peek(), Some((_, '{'))) {
            for _ in 0..(dollar_count / 2) {
                out.push('$');
            }
            if dollar_count % 2 == 1 {
                chars.next(); // consume '{'
                let start = idx + dollar_count + 1;
                let name = read_placeholder_name(input, start, path, &mut chars)?;
                let val = lookup(name).ok_or_else(|| {
                    CliError::config(format!(
                        "missing environment variable '{name}' referenced at '{path}'"
                    ))
                })?;
                out.push_str(&val);
            }
        } else {
            for _ in 0..dollar_count {
                out.push('$');
            }
        }
    }

    Ok(out)
}

fn read_placeholder_name<'a>(
    input: &'a str,
    start: usize,
    path: &str,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> Result<&'a str, CliError> {
    let mut end = None;
    for (i, c) in chars.by_ref() {
        if c == '}' {
            end = Some(i);
            break;
        }
    }
    let Some(end_idx) = end else {
        return Err(CliError::config(format!(
            "unclosed '${{' placeholder at '{path}'"
        )));
    };
    let name = &input[start..end_idx];
    if !is_valid_env_var_name(name) {
        return Err(CliError::config(format!(
            "invalid environment variable placeholder '${{{name}}}' at '{path}'"
        )));
    }
    Ok(name)
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn split_qualified_table<'a>(
    raw: &'a str,
    entry_label: &str,
) -> Result<(Option<&'a str>, &'a str), CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::config(format!(
            "pipeline '{entry_label}': tables entries must not be empty"
        )));
    }
    let mut parts = trimmed.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(table), None, None) if !table.trim().is_empty() => Ok((None, table.trim())),
        (Some(schema), Some(table), None)
            if !schema.trim().is_empty() && !table.trim().is_empty() =>
        {
            Ok((Some(schema.trim()), table.trim()))
        }
        _ => Err(CliError::config(format!(
            "pipeline '{entry_label}': invalid table identifier '{trimmed}'"
        ))),
    }
}

fn is_single_parquet_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("parquet"))
}

struct EntryContext<'a> {
    label: &'a str,
    source_type: &'a str,
    batch_size: usize,
    buffer_size: usize,
    extraction_metadata: &'a ExtractionMetadataConfig,
}

impl TippetConfig {
    /// Validate and expand all `[[pipelines]]` entries into independent 1:1 `ResolvedPipeline`s.
    pub fn expand(&self) -> Result<Vec<ResolvedPipeline>, CliError> {
        if self.concurrency == 0 {
            return Err(CliError::config("concurrency must be greater than 0"));
        }
        if self.batch_size == 0 {
            return Err(CliError::config("batch_size must be greater than 0"));
        }
        if self.buffer_size == 0 {
            return Err(CliError::config("buffer_size must be greater than 0"));
        }
        if self.pipelines.is_empty() {
            return Err(CliError::config(
                "at least one [[pipelines]] entry is required",
            ));
        }

        let mut resolved = Vec::new();
        let mut seen_names = HashSet::new();

        for (idx, entry) in self.pipelines.iter().enumerate() {
            let entry_label = entry
                .name
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| format!("pipelines[{idx}]"));

            let batch_size = entry.batch_size.unwrap_or(self.batch_size);
            let buffer_size = entry.buffer_size.unwrap_or(self.buffer_size);
            if batch_size == 0 {
                return Err(CliError::config(format!(
                    "pipeline '{entry_label}': batch_size must be greater than 0"
                )));
            }
            if buffer_size == 0 {
                return Err(CliError::config(format!(
                    "pipeline '{entry_label}': buffer_size must be greater than 0"
                )));
            }

            let source_type = self.resolve_source_type(entry, &entry_label)?;
            self.validate_sink_connection(&entry.sink, &entry_label)?;

            let extraction_metadata =
                self.resolve_extraction_metadata(entry.extraction_metadata.as_ref());

            let tables = self.resolve_tables_field(entry, &entry_label)?;
            match tables {
                Some(table_list) => {
                    let ctx = EntryContext {
                        label: &entry_label,
                        source_type: &source_type,
                        batch_size,
                        buffer_size,
                        extraction_metadata: &extraction_metadata,
                    };
                    let expanded =
                        self.expand_multi_table(entry, &ctx, table_list, &mut seen_names)?;
                    resolved.extend(expanded);
                }
                None => {
                    let name = entry
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            CliError::config(format!(
                                "pipeline '{entry_label}': name is required for single-pipeline entries"
                            ))
                        })?
                        .to_string();

                    let has_table = entry.source.table.is_some();
                    let has_query = entry.source.query.is_some();
                    if has_table && has_query {
                        return Err(CliError::config(format!(
                            "pipeline '{name}': source.table and source.query are mutually exclusive"
                        )));
                    }

                    let state = self.resolve_state(
                        &name,
                        entry.state.as_ref(),
                        &entry.source.cursor_column,
                    )?;
                    let source_cursor = entry
                        .source
                        .cursor_column
                        .clone()
                        .or_else(|| state.cursor_column.clone());

                    if !seen_names.insert(name.clone()) {
                        return Err(CliError::config(format!(
                            "duplicate pipeline name '{name}'"
                        )));
                    }

                    resolved.push(ResolvedPipeline {
                        name,
                        batch_size,
                        buffer_size,
                        source: ResolvedSource {
                            connector_type: source_type,
                            connection: entry.source.connection.clone(),
                            schema: entry.source.schema.clone(),
                            table: entry.source.table.clone(),
                            query: entry.source.query.clone(),
                            cursor_column: source_cursor,
                            unknown_types: entry.source.unknown_types,
                            extra: entry.source.extra.clone(),
                        },
                        sink: ResolvedSink {
                            connector_type: entry.sink.connector_type.clone(),
                            connection: entry.sink.connection.clone(),
                            settings: entry.sink.settings.clone(),
                        },
                        state,
                        extraction_metadata,
                    });
                }
            }
        }

        Ok(resolved)
    }

    fn expand_multi_table(
        &self,
        entry: &PipelineEntryConfig,
        ctx: &EntryContext<'_>,
        table_list: &[String],
        seen_names: &mut HashSet<String>,
    ) -> Result<Vec<ResolvedPipeline>, CliError> {
        let entry_label = ctx.label;
        if table_list.is_empty() {
            return Err(CliError::config(format!(
                "pipeline '{entry_label}': tables list must not be empty"
            )));
        }
        if entry.source.table.is_some() {
            return Err(CliError::config(format!(
                "pipeline '{entry_label}': tables and source.table are mutually exclusive"
            )));
        }
        if entry.source.query.is_some() {
            return Err(CliError::config(format!(
                "pipeline '{entry_label}': tables and source.query are mutually exclusive"
            )));
        }
        if entry
            .state
            .as_ref()
            .is_some_and(|s| s.pipeline_id.is_some())
        {
            return Err(CliError::config(format!(
                "pipeline '{entry_label}': state.pipeline_id cannot be set on multi-table entries"
            )));
        }

        let base_parquet_path = if entry.sink.connector_type == "parquet" {
            let raw_path = entry
                .sink
                .settings
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    CliError::config(format!(
                        "pipeline '{entry_label}': parquet sink requires a string 'path'"
                    ))
                })?;
            let path = PathBuf::from(raw_path);
            if is_single_parquet_path(&path) {
                return Err(CliError::config(format!(
                    "pipeline '{entry_label}': multi-table parquet sink path '{}' must be a directory, not a .parquet file",
                    path.display()
                )));
            }
            Some(path)
        } else {
            None
        };

        let prefix = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut seen_sink_paths = HashSet::new();
        let mut expanded = Vec::with_capacity(table_list.len());

        for raw_table in table_list {
            let (qualified_schema, table_name) = split_qualified_table(raw_table, entry_label)?;
            let table = raw_table.trim();

            let name = match prefix {
                Some(p) => format!("{p}.{table}"),
                None => table.to_string(),
            };

            if !seen_names.insert(name.clone()) {
                return Err(CliError::config(format!(
                    "duplicate pipeline name '{name}'"
                )));
            }

            let state =
                self.resolve_state(&name, entry.state.as_ref(), &entry.source.cursor_column)?;
            let source_cursor = entry
                .source
                .cursor_column
                .clone()
                .or_else(|| state.cursor_column.clone());

            let mut sink_settings = entry.sink.settings.clone();
            if let Some(ref base_path) = base_parquet_path {
                let expanded_path = base_path.join(table_name);
                if !seen_sink_paths.insert(expanded_path.clone()) {
                    return Err(CliError::config(format!(
                        "pipeline '{entry_label}': multiple tables expand to the same parquet path '{}'; split them into separate [[pipelines]] entries",
                        expanded_path.display()
                    )));
                }
                sink_settings.insert(
                    "path".to_string(),
                    toml::Value::String(expanded_path.to_string_lossy().into_owned()),
                );
            }

            let schema = qualified_schema
                .map(str::to_string)
                .or_else(|| entry.source.schema.clone());

            expanded.push(ResolvedPipeline {
                name,
                batch_size: ctx.batch_size,
                buffer_size: ctx.buffer_size,
                source: ResolvedSource {
                    connector_type: ctx.source_type.to_string(),
                    connection: entry.source.connection.clone(),
                    schema,
                    table: Some(table_name.to_string()),
                    query: None,
                    cursor_column: source_cursor,
                    unknown_types: entry.source.unknown_types,
                    extra: entry.source.extra.clone(),
                },
                sink: ResolvedSink {
                    connector_type: entry.sink.connector_type.clone(),
                    connection: entry.sink.connection.clone(),
                    settings: sink_settings,
                },
                state,
                extraction_metadata: ctx.extraction_metadata.clone(),
            });
        }

        Ok(expanded)
    }

    fn resolve_tables_field<'a>(
        &self,
        entry: &'a PipelineEntryConfig,
        entry_label: &str,
    ) -> Result<Option<&'a [String]>, CliError> {
        match (&entry.tables, &entry.source.tables) {
            (Some(_), Some(_)) => Err(CliError::config(format!(
                "pipeline '{entry_label}': specify 'tables' either at pipeline level or source level, not both"
            ))),
            (Some(t), None) | (None, Some(t)) => Ok(Some(t.as_slice())),
            (None, None) => Ok(None),
        }
    }

    fn resolve_source_type(
        &self,
        entry: &PipelineEntryConfig,
        entry_label: &str,
    ) -> Result<String, CliError> {
        let conn_type = match entry.source.connection.as_deref() {
            Some(conn_name) => {
                let conn = self.connections.get(conn_name).ok_or_else(|| {
                    CliError::config(format!(
                        "pipeline '{entry_label}': unknown source connection '{conn_name}'"
                    ))
                })?;
                Some(conn.connector_type.as_str())
            }
            None => None,
        };

        match (entry.source.connector_type.as_deref(), conn_type) {
            (Some(explicit), Some(inferred)) if explicit != inferred => Err(CliError::config(
                format!(
                    "pipeline '{entry_label}': source.type '{explicit}' does not match connection '{}' type '{inferred}'",
                    entry.source.connection.as_deref().unwrap_or("")
                ),
            )),
            (Some(explicit), _) => Ok(explicit.to_string()),
            (None, Some(inferred)) => Ok(inferred.to_string()),
            (None, None) => Err(CliError::config(format!(
                "pipeline '{entry_label}': specify source.type or source.connection"
            ))),
        }
    }

    fn resolve_extraction_metadata(
        &self,
        override_cfg: Option<&PipelineExtractionMetadataConfig>,
    ) -> ExtractionMetadataConfig {
        let mut resolved = self.extraction_metadata.clone();
        if let Some(ov) = override_cfg {
            if let Some(enabled) = ov.enabled {
                resolved.enabled = enabled;
            }
            if let Some(include_extracted_at) = ov.include_extracted_at {
                resolved.include_extracted_at = include_extracted_at;
            }
            if let Some(include_run_id) = ov.include_run_id {
                resolved.include_run_id = include_run_id;
            }
            if let Some(ref tags) = ov.tags {
                for (k, v) in tags {
                    resolved.tags.insert(k.clone(), v.clone());
                }
            }
        }
        resolved
    }

    fn validate_sink_connection(
        &self,
        sink: &SinkEntryConfig,
        entry_label: &str,
    ) -> Result<(), CliError> {
        if let Some(ref conn_name) = sink.connection {
            let conn = self.connections.get(conn_name).ok_or_else(|| {
                CliError::config(format!(
                    "pipeline '{entry_label}': unknown sink connection '{conn_name}'"
                ))
            })?;
            if conn.connector_type != sink.connector_type {
                return Err(CliError::config(format!(
                    "pipeline '{entry_label}': sink.type '{}' does not match connection '{conn_name}' type '{}'",
                    sink.connector_type, conn.connector_type
                )));
            }
        }
        Ok(())
    }

    fn resolve_state(
        &self,
        pipeline_name: &str,
        pipeline_state: Option<&PipelineStateConfig>,
        source_cursor_column: &Option<String>,
    ) -> Result<ResolvedStateConfig, CliError> {
        let state_cursor_column = pipeline_state.and_then(|s| s.cursor_column.as_ref());
        if let (Some(src_col), Some(st_col)) = (source_cursor_column, state_cursor_column)
            && src_col != st_col
        {
            return Err(CliError::config(format!(
                "pipeline '{pipeline_name}': source.cursor_column ('{src_col}') conflicts with state.cursor_column ('{st_col}')"
            )));
        }

        let pipeline_enabled = pipeline_state.and_then(|s| s.enabled);
        let pipeline_backend = pipeline_state.and_then(|s| s.backend);
        let backend_kind = pipeline_backend.or(self.state.backend);

        let enabled = match pipeline_enabled {
            Some(v) => v,
            None if matches!(
                pipeline_backend,
                Some(StateBackendKind::File | StateBackendKind::Postgres)
            ) =>
            {
                true
            }
            None => match self.state.enabled {
                Some(v) => v,
                None => matches!(
                    self.state.backend,
                    Some(StateBackendKind::File | StateBackendKind::Postgres)
                ),
            },
        };

        if !enabled || backend_kind == Some(StateBackendKind::None) {
            return Ok(ResolvedStateConfig {
                pipeline_id: None,
                cursor_column: None,
                backend: ResolvedStateBackend::None,
            });
        }

        let pipeline_id = match pipeline_state.and_then(|s| s.pipeline_id.as_deref()) {
            Some(id) => {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    return Err(CliError::config(format!(
                        "pipeline '{pipeline_name}': state.pipeline_id must not be empty"
                    )));
                }
                trimmed.to_string()
            }
            None => pipeline_name.to_string(),
        };

        let cursor_column = source_cursor_column
            .clone()
            .or_else(|| state_cursor_column.cloned());
        if let Some(ref col) = cursor_column
            && col.trim().is_empty()
        {
            return Err(CliError::config(format!(
                "pipeline '{pipeline_name}': cursor_column must not be empty"
            )));
        }

        let backend = match backend_kind.unwrap_or(StateBackendKind::File) {
            StateBackendKind::None => ResolvedStateBackend::None,
            StateBackendKind::File => {
                let path = pipeline_state
                    .and_then(|s| s.path.clone())
                    .or_else(|| self.state.path.clone())
                    .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_FILE_PATH));
                ResolvedStateBackend::File { path }
            }
            StateBackendKind::Postgres => {
                let connection = pipeline_state
                    .and_then(|s| s.connection.clone())
                    .or_else(|| self.state.connection.clone())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        CliError::config(format!(
                            "pipeline '{pipeline_name}': postgres state backend requires 'connection'"
                        ))
                    })?;
                let conn_cfg = self.connections.get(&connection).ok_or_else(|| {
                    CliError::config(format!(
                        "pipeline '{pipeline_name}': unknown state connection '{connection}'"
                    ))
                })?;
                if conn_cfg.connector_type != "postgres" {
                    return Err(CliError::config(format!(
                        "pipeline '{pipeline_name}': state connection '{connection}' has type '{}', expected 'postgres'",
                        conn_cfg.connector_type
                    )));
                }
                let schema = pipeline_state
                    .and_then(|s| s.schema.clone())
                    .or_else(|| self.state.schema.clone());
                let table = pipeline_state
                    .and_then(|s| s.table.clone())
                    .or_else(|| self.state.table.clone())
                    .unwrap_or_else(|| DEFAULT_STATE_TABLE.to_string());
                let pg_state_cfg = PostgresStateStoreConfig {
                    schema: schema.clone(),
                    table: table.clone(),
                };
                pg_state_cfg.validate().map_err(|err| {
                    CliError::config(format!("pipeline '{pipeline_name}': {err}"))
                })?;
                ResolvedStateBackend::Postgres {
                    connection,
                    schema,
                    table,
                }
            }
        };

        Ok(ResolvedStateConfig {
            pipeline_id: Some(pipeline_id),
            cursor_column,
            backend,
        })
    }
}

/// Filter expanded pipelines by `--only` names, failing clearly if any requested name is unknown.
pub fn filter_pipelines(
    pipelines: Vec<ResolvedPipeline>,
    only: &[String],
) -> Result<Vec<ResolvedPipeline>, CliError> {
    if only.is_empty() {
        return Ok(pipelines);
    }

    let known: HashSet<&str> = pipelines.iter().map(|p| p.name.as_str()).collect();
    for requested in only {
        if !known.contains(requested.as_str()) {
            return Err(CliError::config(format!(
                "unknown pipeline '{requested}' specified via --only"
            )));
        }
    }

    let wanted: HashSet<&str> = only.iter().map(String::as_str).collect();
    Ok(pipelines
        .into_iter()
        .filter(|p| wanted.contains(p.name.as_str()))
        .collect())
}
