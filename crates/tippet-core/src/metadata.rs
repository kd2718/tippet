use std::collections::BTreeMap;
use std::sync::Arc;

use arrow_array::{ArrayRef, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};

/// Column name for the UTC extraction timestamp stamped at `Pipeline` run start.
pub const EXTRACTED_AT_COLUMN: &str = "_tippet_extracted_at";

/// Column name for the per-run UUID stamped on every batch in a `Pipeline` run.
pub const RUN_ID_COLUMN: &str = "_tippet_run_id";

fn default_true() -> bool {
    true
}

/// Configuration for the opt-in **Extraction Metadata** stage on a `Pipeline`.
///
/// Disabled by default (`enabled: false`). When enabled, appends configured
/// standard metadata columns (`_tippet_extracted_at`, `_tippet_run_id`) and any
/// static key/value string tags to every extracted `RecordBatch` without
/// mutating or reordering source columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionMetadataConfig {
    /// Whether Extraction Metadata decoration is active for this `Pipeline`.
    #[serde(default)]
    pub enabled: bool,
    /// Whether to append `_tippet_extracted_at` when enabled. Defaults to `true`.
    #[serde(default = "default_true")]
    pub include_extracted_at: bool,
    /// Whether to append `_tippet_run_id` when enabled. Defaults to `true`.
    #[serde(default = "default_true")]
    pub include_run_id: bool,
    /// Optional static string tags appended as non-null UTF-8 columns in sorted key order.
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
}

impl Default for ExtractionMetadataConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            include_extracted_at: true,
            include_run_id: true,
            tags: BTreeMap::new(),
        }
    }
}

impl ExtractionMetadataConfig {
    /// Construct an enabled configuration with both standard columns (`_tippet_extracted_at`
    /// and `_tippet_run_id`) and no static tags.
    pub fn standard() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Validate static Extraction Metadata configuration rules (non-empty tag keys and
    /// no collisions with enabled standard metadata columns).
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        for key in self.tags.keys() {
            if key.is_empty() {
                return Err(Error::config(
                    "extraction metadata tag key must not be empty",
                ));
            }
            if (self.include_extracted_at && key == EXTRACTED_AT_COLUMN)
                || (self.include_run_id && key == RUN_ID_COLUMN)
            {
                return Err(Error::config(format!(
                    "extraction metadata tag '{key}' collides with standard metadata column"
                )));
            }
        }
        Ok(())
    }

    /// Check that none of the configured Extraction Metadata columns collide with
    /// columns already present in `source_schema`.
    pub fn check_schema(&self, source_schema: &Schema) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.include_extracted_at && source_schema.index_of(EXTRACTED_AT_COLUMN).is_ok() {
            return Err(Error::SchemaCollision {
                column: EXTRACTED_AT_COLUMN.to_string(),
            });
        }
        if self.include_run_id && source_schema.index_of(RUN_ID_COLUMN).is_ok() {
            return Err(Error::SchemaCollision {
                column: RUN_ID_COLUMN.to_string(),
            });
        }
        for key in self.tags.keys() {
            if source_schema.index_of(key).is_ok() {
                return Err(Error::SchemaCollision {
                    column: key.clone(),
                });
            }
        }
        Ok(())
    }
}

/// Per-run batch decorator that stamps configured Extraction Metadata columns
/// onto every `RecordBatch`.
pub(crate) struct MetadataDecorator {
    extracted_at_micros: Option<i64>,
    run_id: Option<String>,
    tags: Vec<(String, String)>,
    metadata_fields: Vec<Arc<Field>>,
}

impl MetadataDecorator {
    /// Build a decorator for a single `Pipeline` run, returning `Ok(None)` when
    /// Extraction Metadata is disabled or configures no columns.
    pub(crate) fn for_run(config: &ExtractionMetadataConfig) -> Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }
        config.validate()?;

        let mut metadata_fields = Vec::new();
        let extracted_at_micros = if config.include_extracted_at {
            metadata_fields.push(Arc::new(Field::new(
                EXTRACTED_AT_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            )));
            Some(Utc::now().timestamp_micros())
        } else {
            None
        };

        let run_id = if config.include_run_id {
            metadata_fields.push(Arc::new(Field::new(RUN_ID_COLUMN, DataType::Utf8, false)));
            Some(Uuid::new_v4().to_string())
        } else {
            None
        };

        let mut tags = Vec::with_capacity(config.tags.len());
        for (key, value) in &config.tags {
            metadata_fields.push(Arc::new(Field::new(key, DataType::Utf8, false)));
            tags.push((key.clone(), value.clone()));
        }

        if metadata_fields.is_empty() {
            return Ok(None);
        }

        Ok(Some(Self {
            extracted_at_micros,
            run_id,
            tags,
            metadata_fields,
        }))
    }

    pub(crate) fn check_schema(&self, source_schema: &Schema) -> Result<()> {
        for field in &self.metadata_fields {
            if source_schema.index_of(field.name()).is_ok() {
                return Err(Error::SchemaCollision {
                    column: field.name().clone(),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn decorate_schema(&self, source_schema: &Schema) -> Result<SchemaRef> {
        self.check_schema(source_schema)?;
        let mut fields =
            Vec::with_capacity(source_schema.fields().len() + self.metadata_fields.len());
        fields.extend(source_schema.fields().iter().cloned());
        fields.extend(self.metadata_fields.iter().cloned());
        Ok(Arc::new(Schema::new_with_metadata(
            fields,
            source_schema.metadata().clone(),
        )))
    }

    pub(crate) fn decorate_batch(&self, batch: RecordBatch) -> Result<RecordBatch> {
        let num_rows = batch.num_rows();
        let output_schema = self.decorate_schema(batch.schema().as_ref())?;

        let mut columns: Vec<ArrayRef> =
            Vec::with_capacity(batch.num_columns() + self.metadata_fields.len());
        columns.extend_from_slice(batch.columns());

        if let Some(ts_micros) = self.extracted_at_micros {
            let array =
                TimestampMicrosecondArray::from(vec![ts_micros; num_rows]).with_timezone("UTC");
            columns.push(Arc::new(array));
        }

        if let Some(ref run_id) = self.run_id {
            let array = StringArray::from(vec![run_id.as_str(); num_rows]);
            columns.push(Arc::new(array));
        }

        for (_, value) in &self.tags {
            let array = StringArray::from(vec![value.as_str(); num_rows]);
            columns.push(Arc::new(array));
        }

        RecordBatch::try_new(output_schema, columns)
            .map_err(|err| Error::config(format!("failed to decorate batch with metadata: {err}")))
    }
}
