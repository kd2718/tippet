//! Parquet `Sink` connector for Tippet.

mod config;
mod sink;

pub use config::{
    Compression, DEFAULT_MAX_FILE_SIZE, DEFAULT_ROW_GROUP_SIZE, ParquetSinkConfig, WriteMode,
};
pub use sink::{ParquetSink, ParquetWriteStats, ParquetWriteStatsHandle};
