use std::path::{Component, Path, PathBuf};

use parquet::basic::{Compression as ParquetCompression, GzipLevel, ZstdLevel};
use serde::{Deserialize, Serialize};
use tippet_core::{Error, Result};

/// Default maximum target file size in bytes before rolling to a new part file (128 MiB).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 128 * 1024 * 1024;

/// Default maximum number of rows per Parquet row group.
pub const DEFAULT_ROW_GROUP_SIZE: usize = 65_536;

/// Compression codec for Parquet files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    #[default]
    Zstd,
    Snappy,
    Gzip,
    Uncompressed,
}

impl Compression {
    pub(crate) fn to_parquet(self) -> ParquetCompression {
        match self {
            Self::Zstd => ParquetCompression::ZSTD(ZstdLevel::default()),
            Self::Snappy => ParquetCompression::SNAPPY,
            Self::Gzip => ParquetCompression::GZIP(GzipLevel::default()),
            Self::Uncompressed => ParquetCompression::UNCOMPRESSED,
        }
    }
}

/// Strategy when committing Parquet files to an existing target path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteMode {
    #[default]
    Replace,
    Append,
}

fn default_max_file_size() -> u64 {
    DEFAULT_MAX_FILE_SIZE
}

fn default_row_group_size() -> usize {
    DEFAULT_ROW_GROUP_SIZE
}

/// Configuration for `ParquetSink`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParquetSinkConfig {
    /// Target directory path, or a single `.parquet` file path.
    pub path: PathBuf,
    /// Optional filename prefix `<name>` for directory part files.
    /// Defaults to the target directory's final path component (or `"part"`).
    #[serde(default)]
    pub name: Option<String>,
    /// Target maximum file size in bytes before rolling to a new part file in directory mode.
    #[serde(default = "default_max_file_size")]
    pub max_file_size: u64,
    /// Optional maximum number of rows per part file in directory mode.
    #[serde(default)]
    pub max_rows_per_file: Option<usize>,
    /// Parquet compression codec.
    #[serde(default)]
    pub compression: Compression,
    /// Maximum number of rows per Parquet row group.
    #[serde(default = "default_row_group_size")]
    pub row_group_size: usize,
    /// Write mode when committing to the target path.
    #[serde(default)]
    pub write_mode: WriteMode,
}

impl ParquetSinkConfig {
    /// Construct a configuration for `path` with default rolling, compression, and write-mode settings.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            name: None,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            max_rows_per_file: None,
            compression: Compression::default(),
            row_group_size: DEFAULT_ROW_GROUP_SIZE,
            write_mode: WriteMode::default(),
        }
    }

    /// Validate all configuration invariants before touching the filesystem.
    pub fn validate(&self) -> Result<()> {
        if self.row_group_size == 0 {
            return Err(Error::config("row_group_size must be greater than 0"));
        }
        if self.max_file_size == 0 {
            return Err(Error::config("max_file_size must be greater than 0"));
        }
        if self.max_rows_per_file == Some(0) {
            return Err(Error::config("max_rows_per_file must be greater than 0"));
        }
        if self.is_single_file() && self.write_mode == WriteMode::Append {
            return Err(Error::config(
                "append write_mode is not supported for single-file .parquet targets",
            ));
        }
        if let Some(ref name) = self.name {
            let mut components = Path::new(name).components();
            let valid_single_normal = matches!(components.next(), Some(Component::Normal(_)))
                && components.next().is_none()
                && !name.contains('/')
                && !name.contains('\\');
            if !valid_single_normal {
                return Err(Error::config(
                    "name must be a non-empty single filename segment without path separators",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn is_single_file(&self) -> bool {
        self.path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("parquet"))
    }

    pub(crate) fn part_name(&self) -> String {
        if let Some(ref name) = self.name {
            return name.clone();
        }
        self.path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("part")
            .to_string()
    }
}
