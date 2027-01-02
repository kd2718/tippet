from datetime import datetime, timezone
from pathlib import Path
import time

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import tippet


def test_file_state_store_persists_cursor_and_passes_to_next_run(tmp_path: Path) -> None:
    state_path = tmp_path / "nested" / "state.json"
    store = tippet.FileStateStore(state_path)
    assert store.path == str(state_path)
    assert store.get("orders") is None
    assert not state_path.exists()

    seen_cursors: list[tippet.Cursor | None] = []
    batches_to_yield: list[pa.RecordBatch] = [
        pa.record_batch({"id": pa.array([10, 42, 7], type=pa.int64())}),
        pa.record_batch({"id": pa.array([15, 3], type=pa.int64())}),
    ]

    @tippet.source
    def orders_source(options: tippet.ExtractOptions):
        seen_cursors.append(options.cursor)
        yield from batches_to_yield

    state_cfg = tippet.StateConfig(pipeline_id="orders", cursor_column="id")

    before1 = datetime.now(timezone.utc)
    out1 = tmp_path / "run1.parquet"
    summary1 = tippet.Pipeline(
        orders_source,
        tippet.ParquetSink(out1),
        state=state_cfg,
        state_store=store,
    ).run()
    after1 = datetime.now(timezone.utc)

    assert seen_cursors == [None]
    assert summary1.cursor is not None
    assert summary1.cursor.pipeline_id == "orders"
    assert summary1.cursor.cursor_value == 42
    assert summary1.cursor.last_extracted_at.tzinfo == timezone.utc
    assert before1 <= summary1.cursor.last_extracted_at <= after1
    assert store.get("orders") == summary1.cursor
    assert state_path.exists()
    assert pq.read_table(out1).to_pydict() == {"id": [10, 42, 7, 15, 3]}

    time.sleep(0.005)
    batches_to_yield = [
        pa.record_batch({"id": pa.array([50, 105], type=pa.int64())}),
        pa.record_batch({"id": pa.array([99], type=pa.int64())}),
    ]

    before2 = datetime.now(timezone.utc)
    out2 = tmp_path / "run2.parquet"
    summary2 = tippet.Pipeline(
        orders_source,
        tippet.ParquetSink(out2),
        state=state_cfg,
        state_store=store,
    ).run()
    after2 = datetime.now(timezone.utc)

    assert seen_cursors == [None, summary1.cursor]
    assert summary2.cursor is not None
    assert summary2.cursor.pipeline_id == "orders"
    assert summary2.cursor.cursor_value == 105
    assert before2 <= summary2.cursor.last_extracted_at <= after2
    assert summary2.cursor.last_extracted_at > summary1.cursor.last_extracted_at
    assert store.get("orders") == summary2.cursor


def test_default_file_state_store_path_used_when_omitted(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.chdir(tmp_path)

    @tippet.source
    def src():
        yield pa.record_batch({"id": pa.array([1, 5, 3], type=pa.int64())})

    default_store = tippet.FileStateStore()
    assert default_store.path == ".tippet/state.json"

    summary = tippet.Pipeline(
        src,
        tippet.ParquetSink(tmp_path / "out.parquet"),
        state=tippet.StateConfig(pipeline_id="items", cursor_column="id"),
    ).run()

    assert summary.cursor is not None
    assert summary.cursor.cursor_value == 5
    assert (tmp_path / ".tippet" / "state.json").exists()
    assert default_store.get("items") == summary.cursor


def test_disabled_state_and_none_backend_perform_no_persistence(tmp_path: Path) -> None:
    state_path = tmp_path / "should_not_exist.json"
    store = tippet.FileStateStore(state_path)
    seen: list[tippet.Cursor | None] = []

    @tippet.source
    def src(options: tippet.ExtractOptions):
        seen.append(options.cursor)
        yield pa.record_batch({"id": pa.array([1, 2], type=pa.int64())})

    for state_cfg in (
        None,
        tippet.StateConfig(enabled=False, pipeline_id="p", cursor_column="id"),
        tippet.StateConfig(pipeline_id="p", cursor_column="id", backend="none"),
    ):
        summary = tippet.Pipeline(
            src,
            tippet.ParquetSink(tmp_path / "out.parquet"),
            state=state_cfg,
            state_store=store,
        ).run()
        assert summary.cursor is None
        assert not state_path.exists()

    assert seen == [None, None, None]


def test_invalid_state_config_raises_config_error() -> None:
    with pytest.raises(tippet.ConfigError):
        tippet.StateConfig()

    with pytest.raises(tippet.ConfigError):
        tippet.StateConfig(pipeline_id="   ")

    with pytest.raises(tippet.ConfigError):
        tippet.StateConfig(pipeline_id="orders", cursor_column="")

    with pytest.raises(tippet.ConfigError):
        tippet.StateConfig(pipeline_id="orders", backend="redis")


@pytest.mark.parametrize("bad_path", ["", "   ", "\t\n", Path("   ")])
def test_invalid_file_state_store_path_raises_config_error(bad_path: str | Path) -> None:
    with pytest.raises(tippet.ConfigError):
        tippet.FileStateStore(bad_path)


def test_cursor_monotonicity_empty_run_and_all_null_batches(tmp_path: Path) -> None:
    state_path = tmp_path / "state.json"
    store = tippet.FileStateStore(state_path)
    schema = pa.schema([("id", pa.int64())])
    batches: list[pa.RecordBatch] = [
        pa.record_batch({"id": pa.array([None, 100, None], type=pa.int64())}, schema=schema)
    ]

    @tippet.source(schema=schema)
    def src(options: tippet.ExtractOptions):
        yield from batches

    cfg = tippet.StateConfig(pipeline_id="orders", cursor_column="id")
    c1 = tippet.Pipeline(
        src, tippet.ParquetSink(tmp_path / "r1.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert c1 is not None
    assert c1.cursor_value == 100

    # Empty run preserves prior cursor_value and advances last_extracted_at
    time.sleep(0.005)
    batches = []
    c2 = tippet.Pipeline(
        src, tippet.ParquetSink(tmp_path / "r2.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert c2 is not None
    assert c2.cursor_value == 100
    assert c2.last_extracted_at > c1.last_extracted_at

    # All-null batch preserves prior cursor_value
    time.sleep(0.005)
    batches = [pa.record_batch({"id": pa.array([None, None], type=pa.int64())}, schema=schema)]
    c3 = tippet.Pipeline(
        src, tippet.ParquetSink(tmp_path / "r3.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert c3 is not None
    assert c3.cursor_value == 100
    assert c3.last_extracted_at > c2.last_extracted_at

    # Lower values do not regress prior cursor_value (numeric comparison: 100 > 9)
    time.sleep(0.005)
    batches = [pa.record_batch({"id": pa.array([9, 50], type=pa.int64())}, schema=schema)]
    c4 = tippet.Pipeline(
        src, tippet.ParquetSink(tmp_path / "r4.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert c4 is not None
    assert c4.cursor_value == 100
    assert c4.last_extracted_at > c3.last_extracted_at


def test_cursorless_stateful_run_and_non_integer_cursor_types(tmp_path: Path) -> None:
    store = tippet.FileStateStore(tmp_path / "state.json")

    @tippet.source
    def ts_src():
        yield pa.record_batch(
            {
                "updated_at": pa.array(
                    [
                        datetime(2026, 1, 1, 0, 0, 1, tzinfo=timezone.utc),
                        None,
                        datetime(2026, 1, 1, 0, 0, 2, 500_000, tzinfo=timezone.utc),
                    ],
                    type=pa.timestamp("us", tz="UTC"),
                )
            }
        )

    c_ts = tippet.Pipeline(
        ts_src,
        tippet.ParquetSink(tmp_path / "ts.parquet"),
        state=tippet.StateConfig(pipeline_id="events_ts", cursor_column="updated_at"),
        state_store=store,
    ).run().cursor
    assert c_ts is not None
    assert c_ts.cursor_value == "2026-01-01T00:00:02.500000Z"

    @tippet.source
    def str_src():
        yield pa.record_batch({"key": ["2026-01-02", None, "2026-01-10"]})

    c_str = tippet.Pipeline(
        str_src,
        tippet.ParquetSink(tmp_path / "str.parquet"),
        state=tippet.StateConfig(pipeline_id="events_str", cursor_column="key"),
        state_store=store,
    ).run().cursor
    assert c_str is not None
    assert c_str.cursor_value == "2026-01-10"

    c_none = tippet.Pipeline(
        str_src,
        tippet.ParquetSink(tmp_path / "cursorless.parquet"),
        state=tippet.StateConfig(pipeline_id="cursorless"),
        state_store=store,
    ).run().cursor
    assert c_none is not None
    assert c_none.cursor_value is None
    assert store.get("cursorless") == c_none


def test_async_source_receives_cursor_and_commits_state(tmp_path: Path) -> None:
    store = tippet.FileStateStore(tmp_path / "async_state.json")
    seen: list[tippet.Cursor | None] = []
    values = [10, 25]

    @tippet.source
    async def async_src(options: tippet.ExtractOptions):
        seen.append(options.cursor)
        for v in values:
            yield pa.record_batch({"id": pa.array([v], type=pa.int64())})

    cfg = tippet.StateConfig(pipeline_id="async_orders", cursor_column="id")
    c1 = tippet.Pipeline(
        async_src, tippet.ParquetSink(tmp_path / "a1.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert c1 is not None
    assert c1.cursor_value == 25

    values = [30, 12]
    c2 = tippet.Pipeline(
        async_src, tippet.ParquetSink(tmp_path / "a2.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert c2 is not None
    assert c2.cursor_value == 30
    assert seen == [None, c1]


def test_incompatible_prior_cursor_fails_without_mutating_state(tmp_path: Path) -> None:
    state_path = tmp_path / "state.json"
    state_path.write_text(
        '{"orders":{"pipeline_id":"orders","last_extracted_at":"2026-01-01T00:00:00Z","cursor_value":"not-an-int"}}'
    )
    original_text = state_path.read_text()
    store = tippet.FileStateStore(state_path)
    extract_called = False

    @tippet.source(schema=pa.schema([("id", pa.int64())]))
    def src():
        nonlocal extract_called
        extract_called = True
        yield pa.record_batch({"id": pa.array([1], type=pa.int64())})

    with pytest.raises(tippet.ConfigError, match="incompatible"):
        tippet.Pipeline(
            src,
            tippet.ParquetSink(tmp_path / "out.parquet"),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="id"),
            state_store=store,
        ).run()

    assert not extract_called
    assert state_path.read_text() == original_text


class _MidStreamFailure(RuntimeError):
    pass


def test_source_and_sink_failures_do_not_commit_state(tmp_path: Path) -> None:
    store = tippet.FileStateStore(tmp_path / "state.json")
    cfg = tippet.StateConfig(pipeline_id="orders", cursor_column="id")

    @tippet.source
    def seed_src():
        yield pa.record_batch({"id": pa.array([42], type=pa.int64())})

    initial = tippet.Pipeline(
        seed_src, tippet.ParquetSink(tmp_path / "seed.parquet"), state=cfg, state_store=store
    ).run().cursor
    assert initial is not None
    assert initial.cursor_value == 42

    # 1. Mid-stream sync source error after yielding higher value 100
    @tippet.source
    def failing_sync():
        yield pa.record_batch({"id": pa.array([100], type=pa.int64())})
        raise _MidStreamFailure("sync boom")

    with pytest.raises(_MidStreamFailure, match="sync boom"):
        tippet.Pipeline(
            failing_sync,
            tippet.ParquetSink(tmp_path / "fail_sync.parquet"),
            state=cfg,
            state_store=store,
        ).run()
    assert store.get("orders") == initial

    # 2. Mid-stream async source error after yielding higher value 200
    @tippet.source
    async def failing_async():
        yield pa.record_batch({"id": pa.array([200], type=pa.int64())})
        raise _MidStreamFailure("async boom")

    with pytest.raises(_MidStreamFailure, match="async boom"):
        tippet.Pipeline(
            failing_async,
            tippet.ParquetSink(tmp_path / "fail_async.parquet"),
            state=cfg,
            state_store=store,
        ).run()
    assert store.get("orders") == initial

    # 3. Sink failure after yielding higher value 300
    blocker = tmp_path / "not_a_dir"
    blocker.write_text("file")

    @tippet.source
    def high_src():
        yield pa.record_batch({"id": pa.array([300], type=pa.int64())})

    with pytest.raises(tippet.SinkError):
        tippet.Pipeline(
            high_src,
            tippet.ParquetSink(blocker / "child.parquet"),
            state=cfg,
            state_store=store,
        ).run()
    assert store.get("orders") == initial


def test_corrupt_state_file_raises_state_store_error(tmp_path: Path) -> None:
    state_path = tmp_path / "corrupt.json"
    state_path.write_text("{ not valid json")
    store = tippet.FileStateStore(state_path)

    with pytest.raises(tippet.StateStoreError):
        store.get("orders")


def test_validate_checks_cursor_column_without_mutating_state_file(tmp_path: Path) -> None:
    state_path = tmp_path / "nested" / "state.json"
    store = tippet.FileStateStore(state_path)
    out_path = tmp_path / "out.parquet"
    schema = pa.schema([("id", pa.int64()), ("flag", pa.bool_())])
    extract_called = False

    @tippet.source(schema=schema)
    def static_src():
        nonlocal extract_called
        extract_called = True
        yield pa.record_batch({"id": [1], "flag": [True]}, schema=schema)

    # Missing cursor column fails validate()
    with pytest.raises(tippet.ConfigError, match="missing"):
        tippet.Pipeline(
            static_src,
            tippet.ParquetSink(out_path),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="missing"),
            state_store=store,
        ).validate()

    # Unsupported cursor column type fails validate()
    with pytest.raises(tippet.ConfigError, match="unsupported"):
        tippet.Pipeline(
            static_src,
            tippet.ParquetSink(out_path),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="flag"),
            state_store=store,
        ).validate()

    # Valid static schema + cursor column succeeds without creating files or calling extract()
    col_count = tippet.Pipeline(
        static_src,
        tippet.ParquetSink(out_path),
        state=tippet.StateConfig(pipeline_id="orders", cursor_column="id"),
        state_store=store,
    ).validate()
    assert col_count == 2
    assert not extract_called
    assert not state_path.exists()
    assert not out_path.exists()

    # Dynamic schema source defers cursor column check until first batch
    @tippet.source
    def dynamic_src():
        nonlocal extract_called
        extract_called = True
        yield pa.record_batch({"id": [1]})

    assert (
        tippet.Pipeline(
            dynamic_src,
            tippet.ParquetSink(out_path),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="deferred_col"),
            state_store=store,
        ).validate()
        is None
    )
    assert not extract_called
    assert not state_path.exists()
    assert not out_path.exists()

    # Metadata collision takes precedence over missing cursor column on validate()
    colliding_schema = pa.schema([("id", pa.int64()), ("_tippet_run_id", pa.string())])

    @tippet.source(schema=colliding_schema)
    def colliding_src():
        nonlocal extract_called
        extract_called = True
        yield pa.record_batch({"id": [1], "_tippet_run_id": ["x"]}, schema=colliding_schema)

    with pytest.raises(tippet.SchemaError, match="_tippet_run_id"):
        tippet.Pipeline(
            colliding_src,
            tippet.ParquetSink(out_path),
            extraction_metadata=tippet.ExtractionMetadata(),
            state=tippet.StateConfig(pipeline_id="orders", cursor_column="missing"),
            state_store=store,
        ).validate()
    assert not extract_called
    assert not state_path.exists()
    assert not out_path.exists()


