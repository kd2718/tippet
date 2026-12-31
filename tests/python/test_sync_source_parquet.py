import json
from pathlib import Path
import subprocess
import sys

import polars as pl
import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import tippet


def test_sync_class_source_record_batch_to_single_parquet_file(tmp_path: Path) -> None:
    batch1 = pa.record_batch(
        {"id": pa.array([1, 2], type=pa.int64()), "name": ["alice", "bob"]}
    )
    batch2 = pa.record_batch(
        {"id": pa.array([3], type=pa.int64()), "name": ["carol"]}
    )
    seen_options: list[tippet.ExtractOptions] = []

    class UsersSource(tippet.Source):
        def extract(self, options: tippet.ExtractOptions):
            seen_options.append(options)
            yield batch1
            yield batch2

    out_file = tmp_path / "users.parquet"
    sink = tippet.ParquetSink(out_file)
    pipeline = tippet.Pipeline(UsersSource(), sink, batch_size=2)

    summary = pipeline.run()

    assert seen_options == [tippet.ExtractOptions(batch_size=2, cursor=None)]
    assert summary.rows_transferred == 3
    assert summary.batches_processed == 2
    assert summary.files_written == 1
    assert summary.bytes_written > 0
    assert summary.elapsed_seconds >= 0.0

    table = pq.read_table(out_file)
    assert table.to_pydict() == {"id": [1, 2, 3], "name": ["alice", "bob", "carol"]}


def test_sync_source_yields_pyarrow_table(tmp_path: Path) -> None:
    table = pa.table(
        {
            "id": pa.array([10, 20, 30], type=pa.int64()),
            "score": pa.array([1.5, 2.5, None], type=pa.float64()),
        }
    )

    @tippet.source
    def table_source():
        yield table

    out_file = tmp_path / "table.parquet"
    summary = tippet.Pipeline(table_source, tippet.ParquetSink(out_file)).run()

    assert summary.rows_transferred == 3
    assert summary.batches_processed >= 1
    assert summary.files_written == 1
    assert pq.read_table(out_file).to_pydict() == table.to_pydict()


def test_sync_source_yields_pyarrow_record_batch_reader(tmp_path: Path) -> None:
    schema = pa.schema([("k", pa.int32()), ("v", pa.string())])

    def gen():
        yield pa.record_batch({"k": [1, 2], "v": ["a", "b"]}, schema=schema)
        yield pa.record_batch({"k": [3], "v": ["c"]}, schema=schema)

    @tippet.source(schema=schema)
    def reader_source(options: tippet.ExtractOptions):
        assert options.batch_size == 10
        yield pa.RecordBatchReader.from_batches(schema, gen())

    out_file = tmp_path / "reader.parquet"
    summary = tippet.Pipeline(
        reader_source, tippet.ParquetSink(out_file), batch_size=10
    ).run()

    assert summary.rows_transferred == 3
    assert summary.batches_processed == 2
    assert summary.files_written == 1
    assert pq.read_table(out_file).to_pydict() == {"k": [1, 2, 3], "v": ["a", "b", "c"]}


def test_sync_source_yields_polars_dataframe(tmp_path: Path) -> None:
    df1 = pl.DataFrame({"x": [1, 2], "label": ["foo", "bar"]})
    df2 = pl.DataFrame({"x": [3], "label": ["baz"]})

    @tippet.source
    def polars_source(count: int):
        for df in (df1, df2)[:count]:
            yield df

    out_file = tmp_path / "polars.parquet"
    summary = tippet.Pipeline(polars_source(2), tippet.ParquetSink(out_file)).run()

    assert summary.rows_transferred == 3
    assert summary.batches_processed == 2
    assert summary.files_written == 1
    result = pl.read_parquet(out_file)
    assert result.to_dict(as_series=False) == {
        "x": [1, 2, 3],
        "label": ["foo", "bar", "baz"],
    }


def test_class_source_with_explicit_schema_and_none_schema(tmp_path: Path) -> None:
    schema = pa.schema([("id", pa.int64())])
    schema_calls = 0

    class StaticSchemaSource(tippet.Source):
        def schema(self):
            nonlocal schema_calls
            schema_calls += 1
            return schema

        def extract(self, options: tippet.ExtractOptions):
            yield pa.record_batch({"id": [1, 2]}, schema=schema)

    out_static = tmp_path / "static.parquet"
    p_static = tippet.Pipeline(StaticSchemaSource(), tippet.ParquetSink(out_static))
    summary = p_static.run()
    assert schema_calls == 1
    assert summary.rows_transferred == 2
    assert pq.read_table(out_static).to_pydict() == {"id": [1, 2]}

    class DynamicNoneSchemaSource(tippet.Source):
        def schema(self):
            return None

        def extract(self, options: tippet.ExtractOptions):
            yield pa.record_batch({"id": [42]}, schema=schema)

    out_dyn = tmp_path / "dynamic.parquet"
    p_dyn = tippet.Pipeline(DynamicNoneSchemaSource(), tippet.ParquetSink(out_dyn))
    assert p_dyn.validate() is None
    assert not out_dyn.exists()
    summary = p_dyn.run()
    assert summary.rows_transferred == 1
    assert pq.read_table(out_dyn).to_pydict() == {"id": [42]}


def test_decorated_source_supports_both_bare_and_called_forms(tmp_path: Path) -> None:
    batch = pa.record_batch({"a": [1, 2]})

    @tippet.source
    def bare_source():
        yield batch

    out1 = tmp_path / "bare1.parquet"
    out2 = tmp_path / "bare2.parquet"
    assert tippet.Pipeline(bare_source, tippet.ParquetSink(out1)).run().rows_transferred == 2
    assert tippet.Pipeline(bare_source(), tippet.ParquetSink(out2)).run().rows_transferred == 2


def test_decorated_source_with_options_called_zero_args(tmp_path: Path) -> None:
    seen: list[int] = []

    @tippet.source
    def with_opts(options: tippet.ExtractOptions):
        seen.append(options.batch_size)
        yield pa.record_batch({"a": [1]})

    out = tmp_path / "opts.parquet"
    summary = tippet.Pipeline(with_opts(), tippet.ParquetSink(out), batch_size=7).run()
    assert seen == [7]
    assert summary.rows_transferred == 1


def test_decorated_source_options_injection_consistent_between_bare_and_called(
    tmp_path: Path,
) -> None:
    seen_annotated: list[int] = []

    @tippet.source
    def with_opts_annotated(opts: tippet.ExtractOptions):
        seen_annotated.append(opts.batch_size)
        yield pa.record_batch({"a": [1]})

    out_bare = tmp_path / "annotated_bare.parquet"
    out_called = tmp_path / "annotated_called.parquet"
    assert (
        tippet.Pipeline(
            with_opts_annotated, tippet.ParquetSink(out_bare), batch_size=5
        )
        .run()
        .rows_transferred
        == 1
    )
    assert (
        tippet.Pipeline(
            with_opts_annotated(), tippet.ParquetSink(out_called), batch_size=9
        )
        .run()
        .rows_transferred
        == 1
    )
    assert seen_annotated == [5, 9]

    seen_with_arg: list[tuple[int, int]] = []

    @tippet.source
    def with_opts_and_arg(opts: tippet.ExtractOptions, count: int):
        seen_with_arg.append((opts.batch_size, count))
        yield pa.record_batch({"a": list(range(count))})

    out_with_arg = tmp_path / "annotated_with_arg.parquet"
    assert (
        tippet.Pipeline(
            with_opts_and_arg(3), tippet.ParquetSink(out_with_arg), batch_size=11
        )
        .run()
        .rows_transferred
        == 3
    )
    assert seen_with_arg == [(11, 3)]

    @tippet.source
    def parameterized_source(table: str):
        assert isinstance(table, str)
        yield pa.record_batch({"t": [table]})

    out_bad = tmp_path / "param_bare.parquet"
    with pytest.raises(TypeError, match="missing 1 required positional argument: 'table'"):
        tippet.Pipeline(parameterized_source, tippet.ParquetSink(out_bad)).run()


def test_callable_arrow_schema_attribute_is_not_invoked(tmp_path: Path) -> None:
    inner_schema = pa.schema([("id", pa.int64())])

    class CallableSchemaObject:
        def __init__(self) -> None:
            self.called = False

        def __call__(self):
            self.called = True
            raise AssertionError("callable __arrow_c_schema__ object must not be called")

        def __arrow_c_schema__(self):
            return inner_schema.__arrow_c_schema__()

    schema_obj = CallableSchemaObject()

    class CallableSchemaAttrSource:
        schema = schema_obj

        def extract(self, options: tippet.ExtractOptions):
            yield pa.record_batch({"id": [1, 2]}, schema=inner_schema)

    out = tmp_path / "callable_schema.parquet"
    pipeline = tippet.Pipeline(CallableSchemaAttrSource(), tippet.ParquetSink(out))
    assert pipeline.validate() == 1
    assert not schema_obj.called
    summary = pipeline.run()
    assert summary.rows_transferred == 2
    assert not schema_obj.called


def test_duck_typed_source_without_base_class(tmp_path: Path) -> None:
    class DuckSource:
        def extract(self, options: tippet.ExtractOptions):
            yield pa.record_batch({"v": [99]})

    out = tmp_path / "duck.parquet"
    summary = tippet.Pipeline(DuckSource(), tippet.ParquetSink(out)).run()
    assert summary.rows_transferred == 1
    assert pq.read_table(out).to_pydict() == {"v": [99]}


def test_empty_source_succeeds_without_creating_parquet_file(tmp_path: Path) -> None:
    @tippet.source
    def empty_source():
        if False:
            yield

    out = tmp_path / "empty.parquet"
    summary = tippet.Pipeline(empty_source, tippet.ParquetSink(out)).run()
    assert summary.rows_transferred == 0
    assert summary.batches_processed == 0
    assert summary.files_written == 0
    assert summary.bytes_written == 0
    assert not out.exists()


def test_rust_logging_silent_by_default_and_enabled_by_configure_logging(tmp_path: Path) -> None:
    script = f"""
import pyarrow as pa
import tippet

@tippet.source
def src():
    yield pa.record_batch({{"a": [1, 2]}})

tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'silent.parquet')!r})).run()
"""
    env = {k: v for k, v in __import__("os").environ.items() if k != "TIPPET_LOG"}
    silent = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
        env=env,
    )
    assert silent.stdout == ""
    assert silent.stderr == ""

    logged_script = f"""
import pyarrow as pa
import tippet

tippet.configure_logging(level="info", format="json")

@tippet.source
def src():
    yield pa.record_batch({{"a": [1, 2]}})

tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'logged.parquet')!r})).run()
"""
    logged = subprocess.run(
        [sys.executable, "-c", logged_script],
        capture_output=True,
        text=True,
        check=True,
        env=env,
    )
    assert logged.stdout == ""
    lines = [line for line in logged.stderr.splitlines() if line.strip()]
    assert len(lines) >= 1
    parsed = json.loads(lines[-1])
    assert parsed["fields"]["message"] == "pipeline succeeded"
    assert parsed["fields"]["rows_transferred"] == 2

