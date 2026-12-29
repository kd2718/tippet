use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{pid}-{seq}")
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

/// Parquet `Sink` supporting rolled directory output, single-file output,
/// configurable compression and row-group sizing, and atomic staging.
pub struct ParquetSink {
    config: ParquetSinkConfig,
    single_file: bool,
    epoch: u64,
    staging_path: PathBuf,
    writer: Option<ArrowWriter<File>>,
    part_index: usize,
    rows_in_current_file: usize,
    committed: bool,
}

impl ParquetSink {
    pub fn new(config: ParquetSinkConfig) -> Result<Self> {
        let single_file = config.is_single_file();

        if config.row_group_size == 0 {
            return Err(Error::config("row_group_size must be greater than 0"));
        }
        if config.max_file_size == 0 {
            return Err(Error::config("max_file_size must be greater than 0"));
        }
        if config.max_rows_per_file == Some(0) {
            return Err(Error::config("max_rows_per_file must be greater than 0"));
        }
        if single_file && config.write_mode == WriteMode::Append {
            return Err(Error::config(
                "append write_mode is not supported for single-file .parquet output",
            ));
        }

        let epoch = current_unix_epoch();
        let parent = parent_dir(&config.path);
        fs::create_dir_all(parent).map_err(Error::sink)?;

        let base_name = config.part_name();
        let staging_path = if single_file {
            parent.join(format!(".tippet-tmp-{base_name}-{}", unique_suffix()))
        } else {
            let dir = parent.join(format!(".tippet-tmp-{base_name}-{}", unique_suffix()));
            fs::create_dir_all(&dir).map_err(Error::sink)?;
            dir
        };

        Ok(Self {
            config,
            single_file,
            epoch,
            staging_path,
            writer: None,
            part_index: 0,
            rows_in_current_file: 0,
            committed: false,
        })
    }

    fn writer_properties(&self) -> WriterProperties {
        WriterProperties::builder()
            .set_compression(self.config.compression.to_parquet())
            .set_max_row_group_size(self.config.row_group_size)
            .build()
    }

    fn open_writer(&mut self, schema: SchemaRef) -> Result<()> {
        let path = if self.single_file {
            self.staging_path.clone()
        } else {
            let filename = format!(
                "{}-{}-{:05}.parquet",
                self.config.part_name(),
                self.epoch,
                self.part_index
            );
            self.part_index += 1;
            self.staging_path.join(filename)
        };
        let file = File::create(path).map_err(Error::sink)?;
        let writer = ArrowWriter::try_new(file, schema, Some(self.writer_properties()))
            .map_err(Error::sink)?;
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
        if self.single_file || self.rows_in_current_file == 0 {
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

    fn commit_replace_dir(&mut self) -> Result<()> {
        let target = &self.config.path;
        if target.symlink_metadata().is_ok() {
            let parent = parent_dir(target);
            let backup = parent.join(format!(
                ".tippet-bak-{}-{}",
                self.config.part_name(),
                unique_suffix()
            ));

            // Step 1: move existing target aside.
            fs::rename(target, &backup).map_err(Error::sink)?;

            // Step 2: move staged directory into target; roll back if this fails.
            if let Err(err) = fs::rename(&self.staging_path, target) {
                let _ = fs::rename(&backup, target);
                return Err(Error::sink(err));
            }
            self.committed = true;

            // Step 3: remove backup directory.
            if backup.is_dir() {
                fs::remove_dir_all(&backup).map_err(Error::sink)?;
            } else if backup.symlink_metadata().is_ok() {
                fs::remove_file(&backup).map_err(Error::sink)?;
            }
        } else {
            fs::rename(&self.staging_path, target).map_err(Error::sink)?;
            self.committed = true;
        }
        Ok(())
    }

    fn commit_append_dir(&mut self) -> Result<()> {
        let target = &self.config.path;
        fs::create_dir_all(target).map_err(Error::sink)?;

        let mut staged_files: Vec<PathBuf> = fs::read_dir(&self.staging_path)
            .map_err(Error::sink)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(Error::sink)?;
        staged_files.sort();

        let part_name = self.config.part_name();
        let mut next_index: usize = 0;
        let mut committed_files: Vec<PathBuf> = Vec::with_capacity(staged_files.len());

        for src in &staged_files {
            loop {
                let filename = format!("{part_name}-{}-{next_index:05}.parquet", self.epoch);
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
                        return Err(Error::sink(err));
                    }
                }
            }
        }

        self.committed = true;
        fs::remove_dir_all(&self.staging_path).map_err(Error::sink)?;
        Ok(())
    }

    fn cleanup_staging(&mut self) {
        self.writer = None;
        if !self.committed && self.staging_path.exists() {
            if self.single_file {
                let _ = fs::remove_file(&self.staging_path);
            } else {
                let _ = fs::remove_dir_all(&self.staging_path);
            }
        }
    }
}

impl Drop for ParquetSink {
    fn drop(&mut self) {
        self.cleanup_staging();
    }
}

#[async_trait]
impl Sink for ParquetSink {
    async fn write_batch(&mut self, batch: RecordBatch) -> Result<()> {
        if self.single_file {
            if self.writer.is_none() {
                self.open_writer(batch.schema())?;
            }
            self.writer
                .as_mut()
                .expect("writer initialized")
                .write(&batch)
                .map_err(Error::sink)?;
            self.rows_in_current_file += batch.num_rows();
            return Ok(());
        }

        if batch.num_rows() == 0 {
            if self.writer.is_none() && self.part_index == 0 {
                self.open_writer(batch.schema())?;
                self.writer
                    .as_mut()
                    .expect("writer initialized")
                    .write(&batch)
                    .map_err(Error::sink)?;
            }
            return Ok(());
        }

        let total_rows = batch.num_rows();
        let mut offset = 0;

        while offset < total_rows {
            if self.writer.is_none() {
                self.open_writer(batch.schema())?;
            }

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

            self.writer
                .as_mut()
                .expect("writer initialized")
                .write(&slice)
                .map_err(Error::sink)?;
            self.rows_in_current_file += take;
            offset += take;

            if self.should_roll() {
                self.close_current_writer()?;
            }
        }

        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.close_current_writer()?;
        if self.single_file {
            if self.staging_path.exists() {
                fs::rename(&self.staging_path, &self.config.path).map_err(Error::sink)?;
            }
            self.committed = true;
            return Ok(());
        }
        match self.config.write_mode {
            WriteMode::Replace => self.commit_replace_dir(),
            WriteMode::Append => self.commit_append_dir(),
        }
    }
}
