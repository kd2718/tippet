import os
from pathlib import Path
import subprocess
import sys
import threading
import time

import pyarrow as pa
import pytest
import tippet


class CustomUpstreamError(Exception):
    """Domain-specific exception raised by a custom Python Source."""


def test_non_arrow_yield_raises_type_error_and_cleans_staging(tmp_path: Path) -> None:
    @tippet.source
    def bad_source():
        yield pa.record_batch({"id": [1, 2]})
        yield {"not": "arrow"}

    out_dir = tmp_path / "bad_out"
    with pytest.raises(TypeError, match="non-Arrow"):
        tippet.Pipeline(bad_source, tippet.ParquetSink(out_dir)).run()

    assert not out_dir.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []


def test_none_and_non_struct_arrow_array_raise_type_error(tmp_path: Path) -> None:
    @tippet.source
    def yields_none():
        yield None

    with pytest.raises(TypeError):
        tippet.Pipeline(yields_none, tippet.ParquetSink(tmp_path / "a.parquet")).run()

    @tippet.source
    def yields_flat_array():
        yield pa.array([1, 2, 3])

    with pytest.raises(TypeError, match="struct array"):
        tippet.Pipeline(yields_flat_array, tippet.ParquetSink(tmp_path / "b.parquet")).run()


def test_custom_python_exception_propagates_untouched_and_cleans_staging(
    tmp_path: Path,
) -> None:
    @tippet.source
    def failing_source():
        yield pa.record_batch({"id": pa.array([1, 2], type=pa.int64())})
        raise CustomUpstreamError("upstream API returned 503")

    out_file = tmp_path / "partial.parquet"
    with pytest.raises(CustomUpstreamError, match="upstream API returned 503"):
        tippet.Pipeline(failing_source, tippet.ParquetSink(out_file)).run()

    assert not out_file.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []

    out_dir = tmp_path / "partial_dir"
    with pytest.raises(CustomUpstreamError, match="upstream API returned 503"):
        tippet.Pipeline(failing_source, tippet.ParquetSink(out_dir)).run()

    assert not out_dir.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []


def test_config_errors_surface_as_config_error(tmp_path: Path) -> None:
    @tippet.source
    def src():
        yield pa.record_batch({"id": [1]})

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out.parquet", compression="lz4")

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out.parquet", write_mode="overwrite")

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out.parquet", write_mode="append")

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out", row_group_size=0)

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out", max_file_size=0)

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out", max_rows_per_file=0)

    with pytest.raises(tippet.ConfigError):
        tippet.ParquetSink(tmp_path / "out", name="bad/name")

    good_sink = tippet.ParquetSink(tmp_path / "ok.parquet")
    with pytest.raises(tippet.ConfigError):
        tippet.Pipeline(src, good_sink, batch_size=0).validate()

    with pytest.raises(tippet.ConfigError):
        tippet.Pipeline(src, good_sink, buffer_size=0).validate()


def test_schema_collision_raises_schema_error(tmp_path: Path) -> None:
    schema = pa.schema([("id", pa.int64()), ("_tippet_run_id", pa.string())])

    @tippet.source(schema=schema)
    def colliding_static():
        yield pa.record_batch({"id": [1], "_tippet_run_id": ["x"]}, schema=schema)

    meta = tippet.ExtractionMetadata()
    out = tmp_path / "collision_static.parquet"
    pipeline = tippet.Pipeline(
        colliding_static,
        tippet.ParquetSink(out),
        extraction_metadata=meta,
    )

    with pytest.raises(tippet.SchemaError, match="_tippet_run_id"):
        pipeline.validate()
    assert not out.exists()

    with pytest.raises(tippet.SchemaError, match="_tippet_run_id"):
        pipeline.run()
    assert not out.exists()

    @tippet.source
    def colliding_dynamic():
        yield pa.record_batch({"id": [1], "_tippet_extracted_at": ["x"]})

    out_dyn = tmp_path / "collision_dynamic.parquet"
    with pytest.raises(tippet.SchemaError, match="_tippet_extracted_at"):
        tippet.Pipeline(
            colliding_dynamic,
            tippet.ParquetSink(out_dyn),
            extraction_metadata=meta,
        ).run()
    assert not out_dyn.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []


def test_sink_error_surfaces_as_sink_error(tmp_path: Path) -> None:
    blocker = tmp_path / "not_a_dir"
    blocker.write_text("file")

    @tippet.source
    def src():
        yield pa.record_batch({"id": [1]})

    sink = tippet.ParquetSink(blocker / "child.parquet")
    with pytest.raises(tippet.SinkError):
        tippet.Pipeline(src, sink).run()


def test_validate_does_not_create_files_or_call_extract(tmp_path: Path) -> None:
    extract_called = False
    schema = pa.schema([("a", pa.int64()), ("b", pa.string())])

    class ValidatedSource(tippet.Source):
        def schema(self):
            return schema

        def extract(self, options: tippet.ExtractOptions):
            nonlocal extract_called
            extract_called = True
            yield pa.record_batch({"a": [1], "b": ["x"]}, schema=schema)

    target = tmp_path / "nested" / "dir" / "out.parquet"
    pipeline = tippet.Pipeline(ValidatedSource(), tippet.ParquetSink(target))

    col_count = pipeline.validate()
    assert col_count == 2
    assert not extract_called
    assert not target.exists()
    assert not (tmp_path / "nested").exists()


def test_non_generator_async_coroutine_source_rejected_with_type_error() -> None:
    with pytest.raises(TypeError, match="async generator"):

        @tippet.source
        async def async_coro_src():
            return pa.record_batch({"a": [1]})


def test_pipeline_run_releases_gil(tmp_path: Path) -> None:
    ticks = 0
    stop = threading.Event()

    def ticker():
        nonlocal ticks
        while not stop.is_set():
            ticks += 1
            time.sleep(0.01)

    @tippet.source
    def slow_source():
        for i in range(3):
            time.sleep(0.05)
            yield pa.record_batch({"i": [i]})

    t = threading.Thread(target=ticker)
    t.start()
    try:
        out = tmp_path / "gil.parquet"
        summary = tippet.Pipeline(slow_source, tippet.ParquetSink(out)).run()
    finally:
        stop.set()
        t.join(timeout=2)

    assert summary.rows_transferred == 3
    assert ticks >= 2


def test_env_filter_tippet_log_enables_rust_logs(tmp_path: Path) -> None:
    script = f"""
import pyarrow as pa
import tippet

@tippet.source
def src():
    yield pa.record_batch({{"a": [1]}})

tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'env.parquet')!r})).run()
"""
    env = dict(os.environ)
    env["TIPPET_LOG"] = "info"
    result = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
        env=env,
    )
    assert "pipeline succeeded" in result.stderr


def test_validate_metadata_collision_precedence_and_dynamic_source_config_checks(
    tmp_path: Path,
) -> None:
    extract_called = False
    colliding_schema = pa.schema([("id", pa.int64()), ("_tippet_run_id", pa.string())])

    @tippet.source(schema=colliding_schema)
    def colliding_static():
        nonlocal extract_called
        extract_called = True
        yield pa.record_batch({"id": [1], "_tippet_run_id": ["x"]}, schema=colliding_schema)

    out = tmp_path / "validate_order.parquet"
    with pytest.raises(tippet.SchemaError, match="_tippet_run_id"):
        tippet.Pipeline(
            colliding_static,
            tippet.ParquetSink(out),
            extraction_metadata=tippet.ExtractionMetadata(),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="missing_col"),
        ).validate()
    assert not extract_called
    assert not out.exists()

    @tippet.source
    def dynamic_src():
        nonlocal extract_called
        extract_called = True
        yield pa.record_batch({"id": [1]})

    with pytest.raises(tippet.ConfigError, match="batch_size"):
        tippet.Pipeline(
            dynamic_src,
            tippet.ParquetSink(out),
            batch_size=0,
        ).validate()
    assert not extract_called

    assert (
        tippet.Pipeline(
            dynamic_src,
            tippet.ParquetSink(out),
            extraction_metadata=tippet.ExtractionMetadata(),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="deferred_col"),
        ).validate()
        is None
    )
    assert not extract_called
    assert not out.exists()
