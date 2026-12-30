use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use futures_util::stream;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::basic::Compression as ParquetCompression;
use tempfile::TempDir;
use tippet_core::{
    Error, ExtractOptions, Pipeline, PipelineConfig, RecordBatchStream, Result, Source, async_trait,
};
use tippet_parquet::{
    Compression, DEFAULT_MAX_FILE_SIZE, DEFAULT_ROW_GROUP_SIZE, ParquetSink, ParquetSinkConfig,
    ParquetWriteStats, WriteMode,
};

fn test_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]))
}

fn make_batch(ids: &[i64], names: &[Option<&str>]) -> RecordBatch {
    let id_array = Int64Array::from(ids.to_vec());
    let name_array = StringArray::from(names.to_vec());
    RecordBatch::try_new(
        test_schema(),
        vec![Arc::new(id_array), Arc::new(name_array)],
    )
    .expect("valid test batch")
}

struct FakeSource {
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
}

impl FakeSource {
    fn new(batches: Vec<RecordBatch>) -> Self {
        Self {
            schema: test_schema(),
            batches,
        }
    }
}

#[async_trait]
impl Source for FakeSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(Arc::clone(&self.schema))
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let items: Vec<Result<RecordBatch>> = self.batches.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(items)))
    }
}

fn list_sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    paths.sort();
    paths
}

fn read_parquet_batches(path: &Path) -> Vec<RecordBatch> {
    let file = File::open(path).expect("open parquet file");
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).expect("parquet reader builder");
    builder
        .build()
        .expect("build reader")
        .map(|b| b.expect("read batch"))
        .collect()
}

fn parse_part_filename(filename: &str) -> (&str, u64, usize) {
    let stem = filename
        .strip_suffix(".parquet")
        .expect("filename should end with .parquet");
    let mut parts = stem.rsplitn(3, '-');
    let index_str = parts.next().expect("index segment");
    let epoch_str = parts.next().expect("epoch segment");
    let name = parts.next().expect("name segment");
    assert_eq!(index_str.len(), 5, "index must be 5 zero-padded digits");
    let index: usize = index_str.parse().expect("numeric index");
    let epoch: u64 = epoch_str.parse().expect("numeric unix epoch");
    (name, epoch, index)
}

#[tokio::test]
async fn writes_directory_part_file_with_epoch_naming_and_reads_back_with_arrow() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("orders");

    let b1 = make_batch(&[1, 2], &[Some("alice"), None]);
    let b2 = make_batch(&[3], &[Some("carol")]);

    let source = FakeSource::new(vec![b1, b2]);
    let sink = ParquetSink::new(ParquetSinkConfig::new(&target_dir)).expect("create sink");

    let summary = Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect("pipeline should succeed");

    assert_eq!(summary.rows_transferred, 3);
    assert_eq!(summary.batches_processed, 2);

    // No hidden staging directories left in parent
    let parent_entries = list_sorted_entries(tmp.path());
    assert_eq!(parent_entries, vec![target_dir.clone()]);

    // Single part file named orders-<epoch>-00000.parquet
    let files = list_sorted_entries(&target_dir);
    assert_eq!(files.len(), 1);
    let fname = files[0].file_name().unwrap().to_str().unwrap();
    let (name, epoch, index) = parse_part_filename(fname);
    assert_eq!(name, "orders");
    assert!(
        epoch > 1_700_000_000,
        "epoch should be a recent unix timestamp"
    );
    assert_eq!(index, 0);

    // Read back with Arrow and verify schema and values
    let batches = read_parquet_batches(&files[0]);
    let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, 3);
    assert_eq!(batches[0].schema(), test_schema());

    let mut ids = Vec::new();
    let mut names = Vec::new();
    for batch in &batches {
        let id_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id column");
        let name_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("name column");
        for i in 0..batch.num_rows() {
            ids.push(id_col.value(i));
            names.push((!name_col.is_null(i)).then(|| name_col.value(i).to_string()));
        }
    }
    assert_eq!(ids, vec![1, 2, 3]);
    assert_eq!(
        names,
        vec![Some("alice".to_string()), None, Some("carol".to_string())]
    );
}

fn read_all_ids_from_files(files: &[PathBuf]) -> Vec<i64> {
    let mut ids = Vec::new();
    for file in files {
        for batch in read_parquet_batches(file) {
            let id_col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("id column");
            for i in 0..batch.num_rows() {
                ids.push(id_col.value(i));
            }
        }
    }
    ids
}

#[tokio::test]
async fn rolls_part_files_when_max_rows_per_file_is_reached() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("events_out");

    // 5 rows in one batch + 2 rows in second batch = 7 rows total; max_rows_per_file = 3 => [3, 3, 1]
    let b1 = make_batch(
        &[1, 2, 3, 4, 5],
        &[Some("a"), Some("b"), Some("c"), Some("d"), Some("e")],
    );
    let b2 = make_batch(&[6, 7], &[Some("f"), Some("g")]);

    let mut config = ParquetSinkConfig::new(&target_dir);
    config.name = Some("events".to_string());
    config.max_rows_per_file = Some(3);

    let source = FakeSource::new(vec![b1, b2]);
    let sink = ParquetSink::new(config).expect("create sink");

    let summary = Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect("pipeline should succeed");
    assert_eq!(summary.rows_transferred, 7);

    let files = list_sorted_entries(&target_dir);
    assert_eq!(files.len(), 3, "expected 3 rolled part files");

    let mut shared_epoch = None;
    let mut per_file_rows = Vec::new();
    for (expected_idx, path) in files.iter().enumerate() {
        let fname = path.file_name().unwrap().to_str().unwrap();
        let (name, epoch, index) = parse_part_filename(fname);
        assert_eq!(name, "events");
        assert_eq!(index, expected_idx);
        match shared_epoch {
            None => shared_epoch = Some(epoch),
            Some(first_epoch) => {
                assert_eq!(epoch, first_epoch, "all part files must share one epoch")
            }
        }
        let rows: usize = read_parquet_batches(path)
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        per_file_rows.push(rows);
    }

    assert_eq!(per_file_rows, vec![3, 3, 1]);
    assert_eq!(read_all_ids_from_files(&files), vec![1, 2, 3, 4, 5, 6, 7]);
}

#[tokio::test]
async fn rolls_part_files_when_max_file_size_is_exceeded() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("sized_out");

    // Create 6 batches each with distinct incompressible-ish payload strings so size exceeds 1 KiB quickly.
    let mut batches = Vec::new();
    let mut expected_ids = Vec::new();
    for b in 0..6_i64 {
        let ids: Vec<i64> = (0..50).map(|i| b * 50 + i).collect();
        let owned_strings: Vec<String> = ids
            .iter()
            .map(|id| format!("row-{id:06}-payload-{}", id * 7919 % 100_003))
            .collect();
        let name_refs: Vec<Option<&str>> = owned_strings.iter().map(|s| Some(s.as_str())).collect();
        expected_ids.extend_from_slice(&ids);
        batches.push(make_batch(&ids, &name_refs));
    }

    let mut config = ParquetSinkConfig::new(&target_dir);
    config.max_file_size = 1_024;
    config.row_group_size = 50;

    let source = FakeSource::new(batches);
    let sink = ParquetSink::new(config).expect("create sink");

    Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect("pipeline should succeed");

    let files = list_sorted_entries(&target_dir);
    assert!(
        files.len() > 1,
        "expected rolling into multiple files when max_file_size=1024, got {} file(s)",
        files.len()
    );

    let mut shared_epoch = None;
    for (expected_idx, path) in files.iter().enumerate() {
        let fname = path.file_name().unwrap().to_str().unwrap();
        let (name, epoch, index) = parse_part_filename(fname);
        assert_eq!(name, "sized_out");
        assert_eq!(index, expected_idx);
        match shared_epoch {
            None => shared_epoch = Some(epoch),
            Some(first_epoch) => assert_eq!(epoch, first_epoch),
        }
    }

    assert_eq!(read_all_ids_from_files(&files), expected_ids);
}

#[tokio::test]
async fn writes_single_file_when_target_ends_with_parquet() {
    let tmp = TempDir::new().expect("temp dir");
    let target_file = tmp.path().join("orders.parquet");

    let b1 = make_batch(&[10, 20, 30], &[Some("a"), Some("b"), Some("c")]);
    let b2 = make_batch(&[40, 50], &[Some("d"), Some("e")]);

    let mut config = ParquetSinkConfig::new(&target_file);
    // Rolling settings should be ignored in single-file mode.
    config.max_rows_per_file = Some(2);

    let source = FakeSource::new(vec![b1, b2]);
    let sink = ParquetSink::new(config).expect("create sink");

    Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect("pipeline should succeed");

    assert!(
        target_file.is_file(),
        "target should be a single Parquet file"
    );
    assert_eq!(
        list_sorted_entries(tmp.path()),
        vec![target_file.clone()],
        "no hidden staging files should remain"
    );
    assert_eq!(
        read_all_ids_from_files(&[target_file]),
        vec![10, 20, 30, 40, 50]
    );
}

#[tokio::test]
async fn single_file_replace_atomically_overwrites_existing_file() {
    let tmp = TempDir::new().expect("temp dir");
    let target_file = tmp.path().join("snapshot.parquet");

    // First run
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("old1"), Some("old2")])]);
    let sink1 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("first run should succeed");

    // Second run replaces it
    let s2 = FakeSource::new(vec![make_batch(&[99], &[Some("new")])]);
    let sink2 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 2");
    Pipeline::new(Box::new(s2), Box::new(sink2), PipelineConfig::default())
        .run()
        .await
        .expect("second run should succeed");

    assert_eq!(list_sorted_entries(tmp.path()), vec![target_file.clone()]);
    assert_eq!(read_all_ids_from_files(&[target_file]), vec![99]);
}

#[tokio::test]
async fn supports_all_compression_codecs_and_defaults_to_zstd() {
    let tmp = TempDir::new().expect("temp dir");

    let default_cfg = ParquetSinkConfig::new(tmp.path().join("default.parquet"));
    assert_eq!(default_cfg.compression, Compression::Zstd);
    assert_eq!(default_cfg.row_group_size, 65_536);
    assert_eq!(DEFAULT_ROW_GROUP_SIZE, 65_536);
    assert_eq!(default_cfg.max_file_size, 128 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_FILE_SIZE, 128 * 1024 * 1024);
    assert_eq!(default_cfg.write_mode, WriteMode::Replace);

    let cases = [
        ("zstd", Compression::Zstd),
        ("snappy", Compression::Snappy),
        ("gzip", Compression::Gzip),
        ("uncompressed", Compression::Uncompressed),
    ];

    for (label, codec) in cases {
        let target_file = tmp.path().join(format!("{label}.parquet"));
        let mut config = ParquetSinkConfig::new(&target_file);
        config.compression = codec;

        let source = FakeSource::new(vec![make_batch(
            &[1, 2, 3],
            &[Some("x"), Some("y"), Some("z")],
        )]);
        let sink = ParquetSink::new(config).expect("create sink");

        Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
            .run()
            .await
            .expect("pipeline should succeed");

        let file = File::open(&target_file).expect("open parquet");
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).expect("builder");
        let metadata = builder.metadata();
        assert_eq!(metadata.num_row_groups(), 1);
        let actual_codec = metadata.row_group(0).column(0).compression();
        match codec {
            Compression::Zstd => assert!(matches!(actual_codec, ParquetCompression::ZSTD(_))),
            Compression::Snappy => assert_eq!(actual_codec, ParquetCompression::SNAPPY),
            Compression::Gzip => assert!(matches!(actual_codec, ParquetCompression::GZIP(_))),
            Compression::Uncompressed => assert_eq!(actual_codec, ParquetCompression::UNCOMPRESSED),
        }
        assert_eq!(read_all_ids_from_files(&[target_file]), vec![1, 2, 3]);
    }
}

#[tokio::test]
async fn configures_row_group_size() {
    let tmp = TempDir::new().expect("temp dir");
    let target_file = tmp.path().join("row_groups.parquet");

    let ids: Vec<i64> = (1..=10).collect();
    let names: Vec<Option<&str>> = vec![Some("v"); 10];
    let mut config = ParquetSinkConfig::new(&target_file);
    config.row_group_size = 4;

    let source = FakeSource::new(vec![make_batch(&ids, &names)]);
    let sink = ParquetSink::new(config).expect("create sink");

    Pipeline::new(Box::new(source), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect("pipeline should succeed");

    let file = File::open(&target_file).expect("open parquet");
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).expect("builder");
    let metadata = builder.metadata();
    let rg_rows: Vec<i64> = (0..metadata.num_row_groups())
        .map(|i| metadata.row_group(i).num_rows())
        .collect();
    assert_eq!(rg_rows, vec![4, 4, 2]);
    assert_eq!(read_all_ids_from_files(&[target_file]), ids);
}

#[tokio::test]
async fn directory_replace_swaps_existing_non_empty_directory_and_cleans_backup() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("orders");

    // Run 1 creates non-empty directory
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("old1"), Some("old2")])]);
    let sink1 = ParquetSink::new(ParquetSinkConfig::new(&target_dir)).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("run 1 should succeed");
    let files_after_run1 = list_sorted_entries(&target_dir);
    assert_eq!(files_after_run1.len(), 1);

    // Run 2 replaces existing non-empty directory
    let s2 = FakeSource::new(vec![make_batch(
        &[10, 20, 30],
        &[Some("n1"), Some("n2"), Some("n3")],
    )]);
    let mut cfg2 = ParquetSinkConfig::new(&target_dir);
    cfg2.write_mode = WriteMode::Replace;
    let sink2 = ParquetSink::new(cfg2).expect("sink 2");
    Pipeline::new(Box::new(s2), Box::new(sink2), PipelineConfig::default())
        .run()
        .await
        .expect("run 2 replace should succeed");

    // Parent must have only target_dir (no temp or backup dirs remaining)
    assert_eq!(list_sorted_entries(tmp.path()), vec![target_dir.clone()]);

    let files_after_run2 = list_sorted_entries(&target_dir);
    assert_eq!(files_after_run2.len(), 1);
    assert_eq!(read_all_ids_from_files(&files_after_run2), vec![10, 20, 30]);
}

#[tokio::test]
async fn directory_append_adds_new_part_files_without_overwriting_existing() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("events");

    // Run 1 (creates directory)
    let mut cfg1 = ParquetSinkConfig::new(&target_dir);
    cfg1.write_mode = WriteMode::Append;
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("a"), Some("b")])]);
    let sink1 = ParquetSink::new(cfg1).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("run 1 append should succeed");

    let files_after_run1 = list_sorted_entries(&target_dir);
    assert_eq!(files_after_run1.len(), 1);
    let run1_bytes = std::fs::read(&files_after_run1[0]).expect("read run 1 file");

    // Run 2 immediately (likely same unix epoch second!) must not overwrite run 1's file
    let mut cfg2 = ParquetSinkConfig::new(&target_dir);
    cfg2.write_mode = WriteMode::Append;
    let s2 = FakeSource::new(vec![make_batch(&[3, 4], &[Some("c"), Some("d")])]);
    let sink2 = ParquetSink::new(cfg2).expect("sink 2");
    Pipeline::new(Box::new(s2), Box::new(sink2), PipelineConfig::default())
        .run()
        .await
        .expect("run 2 append should succeed");

    assert_eq!(list_sorted_entries(tmp.path()), vec![target_dir.clone()]);

    let files_after_run2 = list_sorted_entries(&target_dir);
    assert_eq!(files_after_run2.len(), 2, "expected both runs' part files");
    assert_eq!(
        std::fs::read(&files_after_run1[0]).expect("run 1 file intact"),
        run1_bytes,
        "append mode must not overwrite existing part files"
    );

    for path in &files_after_run2 {
        let fname = path.file_name().unwrap().to_str().unwrap();
        let (name, _epoch, _idx) = parse_part_filename(fname);
        assert_eq!(name, "events");
    }

    let mut all_ids = read_all_ids_from_files(&files_after_run2);
    all_ids.sort();
    assert_eq!(all_ids, vec![1, 2, 3, 4]);
}

#[derive(Debug)]
struct TestSourceError(&'static str);

impl std::fmt::Display for TestSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TestSourceError {}

struct FailingSource {
    good_batches: Vec<RecordBatch>,
    error_message: &'static str,
}

#[async_trait]
impl Source for FailingSource {
    async fn schema(&self) -> Result<SchemaRef> {
        Ok(test_schema())
    }

    async fn extract(&self, _options: ExtractOptions) -> Result<RecordBatchStream> {
        let mut items: Vec<Result<RecordBatch>> =
            self.good_batches.iter().cloned().map(Ok).collect();
        items.push(Err(Error::source(TestSourceError(self.error_message))));
        Ok(Box::pin(stream::iter(items)))
    }
}

#[tokio::test]
async fn mid_stream_source_error_cleans_up_staged_directory_and_leaves_existing_target_untouched() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("orders");

    // Seed existing target directory
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("a"), Some("b")])]);
    let sink1 = ParquetSink::new(ParquetSinkConfig::new(&target_dir)).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("initial run should succeed");
    let initial_files = list_sorted_entries(&target_dir);
    assert_eq!(initial_files.len(), 1);
    let initial_bytes = std::fs::read(&initial_files[0]).expect("read initial file");

    // Second run writes multiple rolled batches into staging then fails mid-stream
    let failing = FailingSource {
        good_batches: vec![
            make_batch(&[10, 20], &[Some("x"), Some("y")]),
            make_batch(&[30, 40], &[Some("z"), Some("w")]),
        ],
        error_message: "upstream connection dropped",
    };
    let mut cfg = ParquetSinkConfig::new(&target_dir);
    cfg.max_rows_per_file = Some(2);
    let sink2 = ParquetSink::new(cfg).expect("sink 2");

    let err = Pipeline::new(
        Box::new(failing),
        Box::new(sink2),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect_err("mid-stream error should fail pipeline");
    assert!(matches!(err, Error::Source(_)));

    // No hidden staging directories left in parent
    assert_eq!(list_sorted_entries(tmp.path()), vec![target_dir.clone()]);
    // Existing target is completely untouched
    assert_eq!(list_sorted_entries(&target_dir), initial_files);
    assert_eq!(
        std::fs::read(&initial_files[0]).expect("re-read initial file"),
        initial_bytes
    );
    assert_eq!(read_all_ids_from_files(&initial_files), vec![1, 2]);
}

#[tokio::test]
async fn mid_stream_source_error_cleans_up_staged_single_file_and_leaves_existing_file_untouched() {
    let tmp = TempDir::new().expect("temp dir");
    let target_file = tmp.path().join("orders.parquet");

    // Seed existing single file
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("a"), Some("b")])]);
    let sink1 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("initial run should succeed");
    let initial_bytes = std::fs::read(&target_file).expect("read initial file");

    // Second run fails mid-stream
    let failing = FailingSource {
        good_batches: vec![make_batch(&[99], &[Some("bad")])],
        error_message: "source crashed",
    };
    let sink2 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 2");

    let err = Pipeline::new(
        Box::new(failing),
        Box::new(sink2),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect_err("mid-stream error should fail pipeline");
    assert!(matches!(err, Error::Source(_)));

    // No hidden temp file left behind and existing file untouched
    assert_eq!(list_sorted_entries(tmp.path()), vec![target_file.clone()]);
    assert_eq!(
        std::fs::read(&target_file).expect("re-read file"),
        initial_bytes
    );
    assert_eq!(read_all_ids_from_files(&[target_file]), vec![1, 2]);
}

#[tokio::test]
async fn mid_stream_source_error_leaves_no_target_when_none_existed() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("fresh");

    let failing = FailingSource {
        good_batches: vec![make_batch(&[1, 2], &[Some("a"), Some("b")])],
        error_message: "boom",
    };
    let sink = ParquetSink::new(ParquetSinkConfig::new(&target_dir)).expect("sink");

    let err = Pipeline::new(Box::new(failing), Box::new(sink), PipelineConfig::default())
        .run()
        .await
        .expect_err("should fail");
    assert!(matches!(err, Error::Source(_)));
    assert!(
        list_sorted_entries(tmp.path()).is_empty(),
        "no target or staging directory should remain"
    );
}

#[tokio::test]
async fn rejects_invalid_configurations() {
    let tmp = TempDir::new().expect("temp dir");

    let mut zero_rg = ParquetSinkConfig::new(tmp.path().join("a"));
    zero_rg.row_group_size = 0;
    assert!(matches!(ParquetSink::new(zero_rg), Err(Error::Config(_))));

    let mut zero_size = ParquetSinkConfig::new(tmp.path().join("b"));
    zero_size.max_file_size = 0;
    assert!(matches!(ParquetSink::new(zero_size), Err(Error::Config(_))));

    let mut zero_rows = ParquetSinkConfig::new(tmp.path().join("c"));
    zero_rows.max_rows_per_file = Some(0);
    assert!(matches!(ParquetSink::new(zero_rows), Err(Error::Config(_))));

    let mut append_single = ParquetSinkConfig::new(tmp.path().join("single.parquet"));
    append_single.write_mode = WriteMode::Append;
    assert!(matches!(
        ParquetSink::new(append_single),
        Err(Error::Config(_))
    ));

    for bad_name in ["", "../escape", "sub/dir", "a\\b", "."] {
        let mut cfg = ParquetSinkConfig::new(tmp.path().join("bad_name"));
        cfg.name = Some(bad_name.to_string());
        assert!(
            matches!(ParquetSink::new(cfg), Err(Error::Config(_))),
            "expected Config error for name={bad_name:?}"
        );
    }

    // Rejecting config must not leave any staging artifacts behind
    assert!(list_sorted_entries(tmp.path()).is_empty());
}

#[tokio::test]
async fn mid_stream_source_error_in_append_mode_cleans_up_and_preserves_existing_files() {
    let tmp = TempDir::new().expect("temp dir");
    let target_dir = tmp.path().join("events");

    // Seed existing directory via Run 1
    let mut cfg1 = ParquetSinkConfig::new(&target_dir);
    cfg1.write_mode = WriteMode::Append;
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("a"), Some("b")])]);
    let sink1 = ParquetSink::new(cfg1).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("run 1 should succeed");

    let initial_files = list_sorted_entries(&target_dir);
    assert_eq!(initial_files.len(), 1);
    let initial_bytes = std::fs::read(&initial_files[0]).expect("read initial file");

    // Run 2 in append mode writes batches to staging then fails mid-stream
    let failing = FailingSource {
        good_batches: vec![
            make_batch(&[10, 20], &[Some("x"), Some("y")]),
            make_batch(&[30, 40], &[Some("z"), Some("w")]),
        ],
        error_message: "append stream interrupted",
    };
    let mut cfg2 = ParquetSinkConfig::new(&target_dir);
    cfg2.write_mode = WriteMode::Append;
    cfg2.max_rows_per_file = Some(2);
    let sink2 = ParquetSink::new(cfg2).expect("sink 2");

    let err = Pipeline::new(
        Box::new(failing),
        Box::new(sink2),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect_err("mid-stream error should fail pipeline");
    assert!(matches!(err, Error::Source(_)));

    assert_eq!(list_sorted_entries(tmp.path()), vec![target_dir.clone()]);
    assert_eq!(list_sorted_entries(&target_dir), initial_files);
    assert_eq!(
        std::fs::read(&initial_files[0]).expect("re-read initial file"),
        initial_bytes
    );
    assert_eq!(read_all_ids_from_files(&initial_files), vec![1, 2]);
}

#[tokio::test]
async fn empty_source_single_file_replace_removes_stale_existing_file() {
    let tmp = TempDir::new().expect("temp dir");
    let target_file = tmp.path().join("snapshot.parquet");

    // Run 1 creates a non-empty file
    let s1 = FakeSource::new(vec![make_batch(&[1, 2], &[Some("old1"), Some("old2")])]);
    let sink1 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 1");
    Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("run 1 should succeed");
    assert!(target_file.is_file());

    // Run 2 with empty source replaces prior output (must not leave stale file behind)
    let s2 = FakeSource::new(vec![]);
    let sink2 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 2");
    let summary = Pipeline::new(Box::new(s2), Box::new(sink2), PipelineConfig::default())
        .run()
        .await
        .expect("empty replace run should succeed");
    assert_eq!(summary.rows_transferred, 0);
    assert!(
        !target_file.exists(),
        "stale single-file output must not remain after empty replace run"
    );
    assert!(list_sorted_entries(tmp.path()).is_empty());
}

#[tokio::test]
async fn empty_source_succeeds_in_directory_and_single_file_modes() {
    let tmp = TempDir::new().expect("temp dir");

    // Directory mode
    let target_dir = tmp.path().join("empty_dir");
    let s1 = FakeSource::new(vec![]);
    let sink1 = ParquetSink::new(ParquetSinkConfig::new(&target_dir)).expect("sink 1");
    let summary1 = Pipeline::new(Box::new(s1), Box::new(sink1), PipelineConfig::default())
        .run()
        .await
        .expect("empty directory run should succeed");
    assert_eq!(summary1.rows_transferred, 0);
    assert!(target_dir.is_dir());
    assert!(list_sorted_entries(&target_dir).is_empty());

    // Single-file mode
    let target_file = tmp.path().join("empty.parquet");
    let s2 = FakeSource::new(vec![]);
    let sink2 = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("sink 2");
    let summary2 = Pipeline::new(Box::new(s2), Box::new(sink2), PipelineConfig::default())
        .run()
        .await
        .expect("empty single-file run should succeed");
    assert_eq!(summary2.rows_transferred, 0);
    assert_eq!(list_sorted_entries(tmp.path()), vec![target_dir]);
}

#[tokio::test]
async fn stats_handle_reports_committed_files_and_bytes_across_modes() {
    let tmp = TempDir::new().expect("temp dir");

    // 1. Single-file mode
    let target_file = tmp.path().join("single.parquet");
    let sink = ParquetSink::new(ParquetSinkConfig::new(&target_file)).expect("single sink");
    let stats = sink.stats_handle();
    assert_eq!(stats.snapshot(), ParquetWriteStats::default());

    Pipeline::new(
        Box::new(FakeSource::new(vec![make_batch(
            &[1, 2, 3],
            &[Some("a"), Some("b"), Some("c")],
        )])),
        Box::new(sink),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect("single-file run should succeed");

    let expected_single_bytes = std::fs::metadata(&target_file).expect("metadata").len();
    assert_eq!(
        stats.snapshot(),
        ParquetWriteStats {
            files_written: 1,
            bytes_written: expected_single_bytes,
        }
    );

    // 2. Rolled multi-part directory mode
    let target_dir = tmp.path().join("rolled");
    let mut cfg = ParquetSinkConfig::new(&target_dir);
    cfg.max_rows_per_file = Some(2);
    let sink = ParquetSink::new(cfg).expect("rolled sink");
    let stats = sink.stats_handle();
    assert_eq!(stats.snapshot(), ParquetWriteStats::default());

    Pipeline::new(
        Box::new(FakeSource::new(vec![make_batch(
            &[1, 2, 3, 4, 5],
            &[Some("a"), Some("b"), Some("c"), Some("d"), Some("e")],
        )])),
        Box::new(sink),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect("rolled run should succeed");

    let files = list_sorted_entries(&target_dir);
    assert_eq!(files.len(), 3);
    let expected_dir_bytes: u64 = files
        .iter()
        .map(|p| std::fs::metadata(p).expect("part metadata").len())
        .sum();
    assert_eq!(
        stats.snapshot(),
        ParquetWriteStats {
            files_written: 3,
            bytes_written: expected_dir_bytes,
        }
    );

    // 3. Empty source
    let empty_dir = tmp.path().join("empty");
    let sink = ParquetSink::new(ParquetSinkConfig::new(&empty_dir)).expect("empty sink");
    let stats = sink.stats_handle();
    Pipeline::new(
        Box::new(FakeSource::new(vec![])),
        Box::new(sink),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect("empty run should succeed");
    assert_eq!(stats.snapshot(), ParquetWriteStats::default());

    // 4. Failed run (dropped without finish) leaves stats at zero
    let failed_dir = tmp.path().join("failed");
    let sink = ParquetSink::new(ParquetSinkConfig::new(&failed_dir)).expect("failed sink");
    let stats = sink.stats_handle();
    let err = Pipeline::new(
        Box::new(FailingSource {
            good_batches: vec![make_batch(&[1, 2], &[Some("a"), Some("b")])],
            error_message: "boom",
        }),
        Box::new(sink),
        PipelineConfig::default(),
    )
    .run()
    .await
    .expect_err("failing source should fail pipeline");
    assert!(matches!(err, Error::Source(_)));
    assert_eq!(stats.snapshot(), ParquetWriteStats::default());
}
