use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use async_trait::async_trait;
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;
use tippet_core::{Error, Result, Sink};

use crate::config::{ParquetSinkConfig, WriteMode};

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{pid}-{nanos}-{seq}")
}

fn current_unix_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn part_filename(part_name: &str, epoch: u64, index: usize) -> String {
    format!("{part_name}-{epoch}-{index:05}.parquet")
}

fn create_exclusive_staging_dir(parent: &Path, base_name: &str) -> std::io::Result<PathBuf> {
    loop {
        let dir = parent.join(format!(".tippet-tmp-{base_name}-{}", unique_suffix()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

enum StagingMode {
    SingleFile {
        staging_file: PathBuf,
    },
    Directory {
        staging_dir: PathBuf,
        part_index: usize,
        staged_files: Vec<PathBuf>,
    },
}

/// Write statistics captured when `ParquetSink::finish()` commits output files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParquetWriteStats {
    pub files_written: u64,
    pub bytes_written: u64,
}

/// Shareable handle for reading `ParquetWriteStats` after a `Pipeline` completes.
#[derive(Debug, Clone, Default)]
pub struct ParquetWriteStatsHandle(Arc<Mutex<ParquetWriteStats>>);

impl ParquetWriteStatsHandle {
    /// Return a snapshot of the committed write statistics.
    pub fn snapshot(&self) -> ParquetWriteStats {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, stats: ParquetWriteStats) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = stats;
    }
}

struct ParquetSinkInner {
    config: ParquetSinkConfig,
    epoch: u64,
    mode: StagingMode,
    writer: Option<ArrowWriter<File>>,
    rows_in_current_file: usize,
    committed: bool,
    stats: ParquetWriteStatsHandle,
}

impl ParquetSinkInner {
    fn new(config: ParquetSinkConfig, stats: ParquetWriteStatsHandle) -> Result<Self> {
        config.validate()?;

        let epoch = current_unix_epoch();
        let parent = parent_dir(&config.path);
        fs::create_dir_all(parent).map_err(Error::sink)?;

        let base_name = config.part_name();
        let mode = if config.is_single_file() {
            StagingMode::SingleFile {
                staging_file: parent.join(format!(".tippet-tmp-{base_name}-{}", unique_suffix())),
            }
        } else {
            let staging_dir =
                create_exclusive_staging_dir(parent, &base_name).map_err(Error::sink)?;
            StagingMode::Directory {
                staging_dir,
                part_index: 0,
                staged_files: Vec::new(),
            }
        };

        Ok(Self {
            config,
            epoch,
            mode,
            writer: None,
            rows_in_current_file: 0,
            committed: false,
            stats,
        })
    }

    fn writer_properties(&self) -> WriterProperties {
        WriterProperties::builder()
            .set_compression(self.config.compression.to_parquet())
            .set_max_row_group_size(self.config.row_group_size)
            .build()
    }

    fn write_to_current(&mut self, batch: &RecordBatch) -> Result<()> {
        if self.writer.is_none() {
            self.open_writer(batch.schema())?;
        }
        self.writer
            .as_mut()
            .expect("writer initialized by open_writer")
            .write(batch)
            .map_err(Error::sink)
    }

    fn open_writer(&mut self, schema: SchemaRef) -> Result<()> {
        let props = self.writer_properties();
        let part_name = self.config.part_name();
        let epoch = self.epoch;

        let path = match &mut self.mode {
            StagingMode::SingleFile { staging_file } => staging_file.clone(),
            StagingMode::Directory {
                staging_dir,
                part_index,
                staged_files,
            } => {
                let filename = part_filename(&part_name, epoch, *part_index);
                *part_index += 1;
                let path = staging_dir.join(filename);
                staged_files.push(path.clone());
                path
            }
        };

        let file = File::create(path).map_err(Error::sink)?;
        let writer = ArrowWriter::try_new(file, schema, Some(props)).map_err(Error::sink)?;
        self.writer = Some(writer);
        self.rows_in_current_file = 0;
        Ok(())
    }

    fn close_current_writer(&mut self) -> Result<()> {
        if let Some(writer) = self.writer.take() {
            writer.close().map_err(Error::sink)?;
            self.rows_in_current_file = 0;
        }
        Ok(())
    }

    fn should_roll(&self) -> bool {
        if matches!(self.mode, StagingMode::SingleFile { .. }) || self.rows_in_current_file == 0 {
            return false;
        }
        let row_limit_reached = self
            .config
            .max_rows_per_file
            .is_some_and(|max_rows| self.rows_in_current_file >= max_rows);
        if row_limit_reached {
            return true;
        }
        if let Some(ref writer) = self.writer {
            let estimated_bytes =
                (writer.bytes_written() as u64).saturating_add(writer.in_progress_size() as u64);
            if estimated_bytes >= self.config.max_file_size {
                return true;
            }
        }
        false
    }

    fn write_batch_sync(&mut self, batch: RecordBatch) -> Result<()> {
        if matches!(self.mode, StagingMode::SingleFile { .. }) {
            self.write_to_current(&batch)?;
            self.rows_in_current_file += batch.num_rows();
            return Ok(());
        }

        if batch.num_rows() == 0 {
            let is_first_part = matches!(self.mode, StagingMode::Directory { part_index: 0, .. });
            if self.writer.is_none() && is_first_part {
                self.write_to_current(&batch)?;
            }
            return Ok(());
        }

        let total_rows = batch.num_rows();
        let mut offset = 0;

        while offset < total_rows {
            let remaining = total_rows - offset;
            let take = match self.config.max_rows_per_file {
                Some(max_rows) => max_rows
                    .saturating_sub(self.rows_in_current_file)
                    .min(remaining),
                None => remaining,
            };

            let slice = if offset == 0 && take == total_rows {
                batch.clone()
            } else {
                batch.slice(offset, take)
            };

            self.write_to_current(&slice)?;
            self.rows_in_current_file += take;
            offset += take;

            if self.should_roll() {
                self.close_current_writer()?;
            }
        }

        Ok(())
    }

    fn finish_sync(&mut self) -> Result<()> {
        self.close_current_writer()?;
        let stats = match &self.mode {
            StagingMode::SingleFile { staging_file } => {
                let staging_file = staging_file.clone();
                let stats = match fs::metadata(&staging_file) {
                    Ok(meta) => ParquetWriteStats {
                        files_written: 1,
                        bytes_written: meta.len(),
                    },
                    Err(err) if err.kind() == ErrorKind::NotFound => ParquetWriteStats::default(),
                    Err(err) => return Err(Error::sink(err)),
                };
                self.commit_single_file(&staging_file)?;
                stats
            }
            StagingMode::Directory {
                staging_dir,
                staged_files,
                ..
            } => {
                let staging_dir = staging_dir.clone();
                let staged_files = staged_files.clone();
                let mut bytes_written = 0u64;
                for file in &staged_files {
                    bytes_written = bytes_written
                        .saturating_add(fs::metadata(file).map_err(Error::sink)?.len());
                }
                let stats = ParquetWriteStats {
                    files_written: staged_files.len() as u64,
                    bytes_written,
                };
                match self.config.write_mode {
                    WriteMode::Replace => self.commit_replace_dir(&staging_dir)?,
                    WriteMode::Append => self.commit_append_dir(&staging_dir, &staged_files)?,
                }
                stats
            }
        };
        self.stats.set(stats);
        Ok(())
    }

    fn commit_single_file(&mut self, staging_file: &Path) -> Result<()> {
        if staging_file.exists() {
            fs::rename(staging_file, &self.config.path).map_err(Error::sink)?;
        } else if self.config.path.symlink_metadata().is_ok() {
            // Empty source in single-file replace mode replaces prior output by removing the stale file.
            fs::remove_file(&self.config.path).map_err(Error::sink)?;
        }
        self.committed = true;
        Ok(())
    }

    fn commit_replace_dir(&mut self, staging_dir: &Path) -> Result<()> {
        let target = &self.config.path;
        if target.symlink_metadata().is_ok() {
            let parent = parent_dir(target);
            let backup = loop {
                let candidate = parent.join(format!(
                    ".tippet-bak-{}-{}",
                    self.config.part_name(),
                    unique_suffix()
                ));
                if candidate.symlink_metadata().is_err() {
                    break candidate;
                }
            };

            // Step 1: move existing target aside.
            fs::rename(target, &backup).map_err(Error::sink)?;

            // Step 2: move staged directory into target; roll back if this fails.
            if let Err(err) = fs::rename(staging_dir, target) {
                let _ = fs::rename(&backup, target);
                return Err(Error::sink(err));
            }
            self.committed = true;

            // Step 3: remove backup directory.
            if let Ok(meta) = backup.symlink_metadata() {
                if meta.is_dir() {
                    fs::remove_dir_all(&backup).map_err(Error::sink)?;
                } else {
                    fs::remove_file(&backup).map_err(Error::sink)?;
                }
            }
        } else {
            fs::rename(staging_dir, target).map_err(Error::sink)?;
            self.committed = true;
        }
        Ok(())
    }

    fn commit_append_dir(&mut self, staging_dir: &Path, staged_files: &[PathBuf]) -> Result<()> {
        let target = &self.config.path;
        let target_existed = target.symlink_metadata().is_ok();
        fs::create_dir_all(target).map_err(Error::sink)?;

        let part_name = self.config.part_name();
        let mut next_index: usize = 0;
        let mut committed_files: Vec<PathBuf> = Vec::with_capacity(staged_files.len());

        for src in staged_files {
            loop {
                let filename = part_filename(&part_name, self.epoch, next_index);
                let dest = target.join(filename);
                next_index += 1;

                match fs::hard_link(src, &dest) {
                    Ok(()) => {
                        committed_files.push(dest);
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        for path in &committed_files {
                            let _ = fs::remove_file(path);
                        }
                        if !target_existed {
                            let _ = fs::remove_dir(target);
                        }
                        return Err(Error::sink(err));
                    }
                }
            }
        }

        self.committed = true;
        fs::remove_dir_all(staging_dir).map_err(Error::sink)?;
        Ok(())
    }

    fn cleanup_staging(&mut self) {
        self.writer = None;
        if self.committed {
            return;
        }
        match &self.mode {
            StagingMode::SingleFile { staging_file } => {
                if staging_file.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(staging_file);
                }
            }
            StagingMode::Directory { staging_dir, .. } => {
                if staging_dir.symlink_metadata().is_ok() {
                    let _ = fs::remove_dir_all(staging_dir);
                }
            }
        }
    }
}

impl Drop for ParquetSinkInner {
    fn drop(&mut self) {
        self.cleanup_staging();
    }
}

/// Parquet `Sink` supporting rolled directory output, single-file output,
/// configurable compression and row-group sizing, and atomic staging.
pub struct ParquetSink {
    inner: Option<ParquetSinkInner>,
    stats: ParquetWriteStatsHandle,
}

impl ParquetSink {
    /// Create a new `ParquetSink` with the given configuration.
    pub fn new(config: ParquetSinkConfig) -> Result<Self> {
        let stats = ParquetWriteStatsHandle::default();
        let inner = ParquetSinkInner::new(config, stats.clone())?;
        Ok(Self {
            inner: Some(inner),
            stats,
        })
    }

    /// Return a handle for reading committed file and byte counts after `finish()`.
    pub fn stats_handle(&self) -> ParquetWriteStatsHandle {
        self.stats.clone()
    }
}

#[async_trait]
impl Sink for ParquetSink {
    async fn write_batch(&mut self, batch: RecordBatch) -> Result<()> {
        let mut inner = self
            .inner
            .take()
            .ok_or_else(|| Error::config("ParquetSink is no longer active"))?;

        let (inner, result) = tokio::task::spawn_blocking(move || {
            let res = inner.write_batch_sync(batch);
            (inner, res)
        })
        .await
        .map_err(|err| Error::TaskJoin(err.to_string()))?;

        self.inner = Some(inner);
        result
    }

    async fn finish(&mut self) -> Result<()> {
        let mut inner = self
            .inner
            .take()
            .ok_or_else(|| Error::config("ParquetSink is no longer active"))?;

        let (inner, result) = tokio::task::spawn_blocking(move || {
            let res = inner.finish_sync();
            (inner, res)
        })
        .await
        .map_err(|err| Error::TaskJoin(err.to_string()))?;

        self.inner = Some(inner);
        result
    }
}
