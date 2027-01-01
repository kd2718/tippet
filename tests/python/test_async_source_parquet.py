"""Tests for async custom Python Sources streaming into Rust Sinks."""

from __future__ import annotations

import asyncio
from pathlib import Path
import subprocess
import sys
import threading
import time

import polars as pl
import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import tippet


def test_async_class_source_streams_record_batches_to_parquet(tmp_path: Path) -> None:
    seen_options: list[tippet.ExtractOptions] = []

    class AsyncUsersSource(tippet.Source):
        async def extract(self, options: tippet.ExtractOptions):
            seen_options.append(options)
            await asyncio.sleep(0)
            yield pa.record_batch(
                {"id": pa.array([1, 2], type=pa.int64()), "name": ["alice", "bob"]}
            )
            await asyncio.sleep(0)
            yield pa.record_batch(
                {"id": pa.array([3], type=pa.int64()), "name": ["carol"]}
            )

    out_file = tmp_path / "async_users.parquet"
    pipeline = tippet.Pipeline(
        AsyncUsersSource(),
        tippet.ParquetSink(out_file),
        batch_size=2,
    )

    summary = pipeline.run()

    assert seen_options == [tippet.ExtractOptions(batch_size=2, cursor=None)]
    assert summary.rows_transferred == 3
    assert summary.batches_processed == 2
    assert summary.files_written == 1
    assert summary.bytes_written > 0

    table = pq.read_table(out_file)
    assert table.to_pydict() == {"id": [1, 2, 3], "name": ["alice", "bob", "carol"]}


def test_async_decorated_source_bare_called_options_schema_and_pycapsule_types(
    tmp_path: Path,
) -> None:
    schema = pa.schema([("id", pa.int64()), ("label", pa.string())])
    seen_opts: list[int] = []

    @tippet.source(schema=schema)
    async def bare_async_table_source(options: tippet.ExtractOptions):
        seen_opts.append(options.batch_size)
        await asyncio.sleep(0)
        yield pa.table({"id": [1, 2], "label": ["a", "b"]}, schema=schema)
        await asyncio.sleep(0)
        yield pa.RecordBatchReader.from_batches(
            schema,
            [pa.record_batch({"id": [3], "label": ["c"]}, schema=schema)],
        )

    out1 = tmp_path / "bare_async.parquet"
    p1 = tippet.Pipeline(bare_async_table_source, tippet.ParquetSink(out1), batch_size=16)
    assert p1.validate() == 2
    summary1 = p1.run()
    assert seen_opts == [16]
    assert summary1.rows_transferred == 3
    assert pq.read_table(out1).to_pydict() == {
        "id": [1, 2, 3],
        "label": ["a", "b", "c"],
    }

    @tippet.source
    async def called_async_polars_source(opts: tippet.ExtractOptions, count: int):
        assert opts.batch_size == 8
        for i in range(count):
            await asyncio.sleep(0)
            yield pl.DataFrame({"x": [i], "tag": [f"row-{i}"]})

    out2 = tmp_path / "called_async_polars.parquet"
    summary2 = tippet.Pipeline(
        called_async_polars_source(3),
        tippet.ParquetSink(out2),
        batch_size=8,
    ).run()
    assert summary2.rows_transferred == 3
    assert summary2.batches_processed == 3
    assert pl.read_parquet(out2).to_dict(as_series=False) == {
        "x": [0, 1, 2],
        "tag": ["row-0", "row-1", "row-2"],
    }


def test_empty_async_source_creates_no_parquet_file(tmp_path: Path) -> None:
    @tippet.source
    async def empty_async():
        await asyncio.sleep(0)
        if False:
            yield

    out = tmp_path / "empty_async.parquet"
    summary = tippet.Pipeline(empty_async, tippet.ParquetSink(out)).run()
    assert summary.rows_transferred == 0
    assert summary.batches_processed == 0
    assert summary.files_written == 0
    assert not out.exists()


def test_plain_coroutine_source_rejected_with_type_error(tmp_path: Path) -> None:
    with pytest.raises(TypeError, match="async generator"):

        @tippet.source
        async def bad_coro():
            return pa.record_batch({"a": [1]})

    class BadCoroSource(tippet.Source):
        async def extract(self, options: tippet.ExtractOptions):
            return pa.record_batch({"a": [1]})

    with pytest.raises(TypeError, match="coroutine"):
        tippet.Pipeline(
            BadCoroSource(), tippet.ParquetSink(tmp_path / "bad_coro.parquet")
        ).run()


def test_async_source_concurrent_n_plus_1_io_faster_than_sequential(
    tmp_path: Path,
) -> None:
    item_count = 20
    per_item_delay = 0.05  # Sequential would take >= 1.0s

    async def fetch_detail(item_id: int) -> tuple[int, str]:
        await asyncio.sleep(per_item_delay)
        return item_id, f"detail-{item_id}"

    @tippet.source
    async def n_plus_1_source():
        # Page 1: list IDs, then fan out N detail requests concurrently
        for page_start in (0, 10):
            ids = list(range(page_start, page_start + 10))
            details = await asyncio.gather(*(fetch_detail(i) for i in ids))
            yield pa.record_batch(
                {
                    "id": pa.array([d[0] for d in details], type=pa.int64()),
                    "detail": [d[1] for d in details],
                }
            )

    out_file = tmp_path / "n_plus_1.parquet"
    start = time.perf_counter()
    summary = tippet.Pipeline(n_plus_1_source, tippet.ParquetSink(out_file)).run()
    elapsed = time.perf_counter() - start

    assert summary.rows_transferred == item_count
    assert summary.batches_processed == 2
    # 2 concurrent pages of 0.05s each should finish well under half of sequential (1.0s)
    assert elapsed < 0.5, f"expected concurrent fan-out < 0.5s, took {elapsed:.3f}s"

    table = pq.read_table(out_file)
    assert table.to_pydict() == {
        "id": list(range(item_count)),
        "detail": [f"detail-{i}" for i in range(item_count)],
    }


def test_async_source_honors_backpressure_without_blocking_background_loop(
    tmp_path: Path,
) -> None:
    # Build moderately heavy batches so gzip ParquetSink takes measurable time per batch
    # and exercises buffer_size=1 backpressure while a concurrent task runs on the loop.
    rows_per_batch = 40_000
    batch_count = 5
    base_ids = pa.array(range(rows_per_batch), type=pa.int64())
    base_payload = pa.array([f"payload-{i % 997}-{i}" for i in range(rows_per_batch)])
    sample_batch = pa.record_batch({"id": base_ids, "payload": base_payload})

    heartbeat_ticks = 0
    yield_timestamps: list[float] = []

    @tippet.source
    async def backpressured_source():
        nonlocal heartbeat_ticks
        stop_heartbeat = asyncio.Event()

        async def heartbeat() -> None:
            nonlocal heartbeat_ticks
            while not stop_heartbeat.is_set():
                heartbeat_ticks += 1
                await asyncio.sleep(0.005)

        hb_task = asyncio.create_task(heartbeat())
        try:
            for _ in range(batch_count):
                yield_timestamps.append(time.perf_counter())
                yield sample_batch
        finally:
            stop_heartbeat.set()
            await hb_task

    out_file = tmp_path / "backpressure.parquet"
    sink = tippet.ParquetSink(out_file, compression="gzip")
    summary = tippet.Pipeline(
        backpressured_source,
        sink,
        buffer_size=1,
    ).run()

    assert summary.rows_transferred == rows_per_batch * batch_count
    assert summary.batches_processed == batch_count
    # Because backpressure pauses the async generator between yields without blocking
    # the background event loop, the concurrent heartbeat task must have ticked multiple times.
    assert heartbeat_ticks >= 3
    assert len(yield_timestamps) == batch_count


def test_async_source_runs_from_inside_running_asyncio_event_loop(
    tmp_path: Path,
) -> None:
    caller_loop_id: int | None = None
    source_loop_id: int | None = None

    @tippet.source
    async def nested_source():
        nonlocal source_loop_id
        source_loop_id = id(asyncio.get_running_loop())
        await asyncio.sleep(0.01)
        yield pa.record_batch({"v": pa.array([10, 20], type=pa.int64())})

    async def main() -> tippet.RunSummary:
        nonlocal caller_loop_id
        caller_loop_id = id(asyncio.get_running_loop())
        out_file = tmp_path / "nested_loop.parquet"
        return tippet.Pipeline(nested_source, tippet.ParquetSink(out_file)).run()

    summary = asyncio.run(main())

    assert summary.rows_transferred == 2
    assert caller_loop_id is not None
    assert source_loop_id is not None
    assert source_loop_id != caller_loop_id
    assert pq.read_table(tmp_path / "nested_loop.parquet").to_pydict() == {
        "v": [10, 20]
    }


def test_async_source_releases_gil_during_pipeline_run(tmp_path: Path) -> None:
    ticks = 0
    stop = threading.Event()

    def ticker() -> None:
        nonlocal ticks
        while not stop.is_set():
            ticks += 1
            time.sleep(0.01)

    @tippet.source
    async def slow_async_source():
        for i in range(3):
            await asyncio.sleep(0.05)
            yield pa.record_batch({"i": [i]})

    t = threading.Thread(target=ticker)
    t.start()
    try:
        out = tmp_path / "async_gil.parquet"
        summary = tippet.Pipeline(slow_async_source, tippet.ParquetSink(out)).run()
    finally:
        stop.set()
        t.join(timeout=2)

    assert summary.rows_transferred == 3
    assert ticks >= 2


def test_sync_source_does_not_start_background_asyncio_thread(tmp_path: Path) -> None:
    script = f"""
import threading
import pyarrow as pa
import tippet

@tippet.source
def sync_src():
    yield pa.record_batch({{"a": [1, 2]}})

tippet.Pipeline(sync_src, tippet.ParquetSink({str(tmp_path / 'sync_only.parquet')!r})).run()
names = [t.name for t in threading.enumerate()]
assert "tippet-asyncio-loop" not in names, f"unexpected thread in {{names}}"
"""
    subprocess.run([sys.executable, "-c", script], check=True)


class AsyncUpstreamError(Exception):
    """Domain-specific exception raised by an async Python Source."""


def _pending_background_tasks(loop: asyncio.AbstractEventLoop) -> list[asyncio.Task[object]]:
    async def _list() -> list[asyncio.Task[object]]:
        current = asyncio.current_task()
        return [t for t in asyncio.all_tasks() if t is not current and not t.done()]

    return asyncio.run_coroutine_threadsafe(_list(), loop).result(timeout=2.0)


def test_async_source_exception_propagates_untouched_and_cleans_staging(
    tmp_path: Path,
) -> None:
    finally_ran = False
    bg_loop: asyncio.AbstractEventLoop | None = None

    @tippet.source
    async def failing_async_source():
        nonlocal finally_ran, bg_loop
        bg_loop = asyncio.get_running_loop()
        try:
            await asyncio.sleep(0)
            yield pa.record_batch({"id": pa.array([1, 2], type=pa.int64())})
            await asyncio.sleep(0)
            raise AsyncUpstreamError("upstream async API 503")
        finally:
            finally_ran = True

    out_file = tmp_path / "async_fail.parquet"
    with pytest.raises(AsyncUpstreamError, match="upstream async API 503"):
        tippet.Pipeline(failing_async_source, tippet.ParquetSink(out_file)).run()

    assert finally_ran is True
    assert not out_file.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []
    assert bg_loop is not None
    assert _pending_background_tasks(bg_loop) == []


def test_async_source_cancelled_error_propagates_untouched_and_cleans_staging(
    tmp_path: Path,
) -> None:
    finally_ran = False
    bg_loop: asyncio.AbstractEventLoop | None = None

    @tippet.source
    async def cancelling_async_source():
        nonlocal finally_ran, bg_loop
        bg_loop = asyncio.get_running_loop()
        try:
            await asyncio.sleep(0)
            yield pa.record_batch({"id": pa.array([1, 2], type=pa.int64())})
            await asyncio.sleep(0)
            raise asyncio.CancelledError("inner async operation cancelled")
        finally:
            finally_ran = True

    out_file = tmp_path / "async_cancelled.parquet"
    with pytest.raises(asyncio.CancelledError, match="inner async operation cancelled"):
        tippet.Pipeline(cancelling_async_source, tippet.ParquetSink(out_file)).run()

    assert finally_ran is True
    assert not out_file.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []
    assert bg_loop is not None
    assert _pending_background_tasks(bg_loop) == []


def test_async_source_non_arrow_yield_closes_generator_and_cleans_staging(
    tmp_path: Path,
) -> None:
    finally_ran = False
    bg_loop: asyncio.AbstractEventLoop | None = None

    @tippet.source
    async def bad_async_source():
        nonlocal finally_ran, bg_loop
        bg_loop = asyncio.get_running_loop()
        try:
            yield pa.record_batch({"id": [1]})
            yield {"not": "arrow"}
            yield pa.record_batch({"id": [2]})
        finally:
            finally_ran = True

    out_dir = tmp_path / "async_non_arrow"
    with pytest.raises(TypeError, match="non-Arrow"):
        tippet.Pipeline(bad_async_source, tippet.ParquetSink(out_dir)).run()

    assert finally_ran is True
    assert not out_dir.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []
    assert bg_loop is not None
    assert _pending_background_tasks(bg_loop) == []


def test_early_cancellation_on_sink_failure_closes_async_generator_without_leaks(
    tmp_path: Path,
) -> None:
    generator_closed = False
    child_task_cancelled = False
    bg_loop: asyncio.AbstractEventLoop | None = None

    @tippet.source
    async def mismatched_schema_source():
        nonlocal generator_closed, child_task_cancelled, bg_loop
        bg_loop = asyncio.get_running_loop()

        async def child_worker() -> None:
            nonlocal child_task_cancelled
            try:
                await asyncio.sleep(60)
            except asyncio.CancelledError:
                child_task_cancelled = True
                raise

        worker = asyncio.create_task(child_worker())
        try:
            # Batch 1 establishes schema (id: int64)
            yield pa.record_batch({"id": pa.array([1, 2], type=pa.int64())})
            # Batch 2 has incompatible schema (id: string) -> triggers SinkError in ParquetSink
            yield pa.record_batch({"id": pa.array(["bad"], type=pa.string())})
            # Batch 3 would block waiting on I/O if pipeline weren't cancelled
            await asyncio.sleep(60)
            yield pa.record_batch({"id": pa.array([3], type=pa.int64())})
        finally:
            worker.cancel()
            try:
                await worker
            except asyncio.CancelledError:
                pass
            generator_closed = True

    out_file = tmp_path / "cancelled_sink.parquet"
    with pytest.raises(tippet.SinkError):
        tippet.Pipeline(
            mismatched_schema_source,
            tippet.ParquetSink(out_file),
            buffer_size=1,
        ).run()

    assert generator_closed is True
    assert child_task_cancelled is True
    assert not out_file.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []
    assert bg_loop is not None
    assert _pending_background_tasks(bg_loop) == []


def test_early_cancellation_on_dynamic_schema_collision_closes_async_generator(
    tmp_path: Path,
) -> None:
    generator_closed = False
    bg_loop: asyncio.AbstractEventLoop | None = None

    @tippet.source
    async def colliding_async_source():
        nonlocal generator_closed, bg_loop
        bg_loop = asyncio.get_running_loop()
        try:
            yield pa.record_batch({"id": [1], "_tippet_run_id": ["collision"]})
            await asyncio.sleep(60)
            yield pa.record_batch({"id": [2], "_tippet_run_id": ["never"]})
        finally:
            generator_closed = True

    out_file = tmp_path / "cancelled_schema.parquet"
    with pytest.raises(tippet.SchemaError, match="_tippet_run_id"):
        tippet.Pipeline(
            colliding_async_source,
            tippet.ParquetSink(out_file),
            extraction_metadata=tippet.ExtractionMetadata(),
            buffer_size=2,
        ).run()

    assert generator_closed is True
    assert not out_file.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []
    assert bg_loop is not None
    assert _pending_background_tasks(bg_loop) == []


def test_concurrent_pipelines_share_background_loop_cleanly(tmp_path: Path) -> None:
    @tippet.source
    async def numbered_source(tag: str):
        for i in range(5):
            await asyncio.sleep(0.01)
            yield pa.record_batch({"tag": [tag], "i": [i]})

    results: dict[str, tippet.RunSummary] = {}
    errors: list[BaseException] = []

    def run_one(tag: str) -> None:
        try:
            out = tmp_path / f"{tag}.parquet"
            results[tag] = tippet.Pipeline(
                numbered_source(tag), tippet.ParquetSink(out)
            ).run()
        except BaseException as exc:
            errors.append(exc)

    threads = [threading.Thread(target=run_one, args=(f"p{n}",)) for n in range(3)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=10)

    assert errors == []
    assert len(results) == 3
    for n in range(3):
        tag = f"p{n}"
        assert results[tag].rows_transferred == 5
        table = pq.read_table(tmp_path / f"{tag}.parquet")
        assert table.to_pydict() == {"tag": [tag] * 5, "i": [0, 1, 2, 3, 4]}


def test_duck_typed_async_iterator_without_aclose(tmp_path: Path) -> None:
    class CustomAsyncIter:
        def __init__(self) -> None:
            self._items = [
                pa.record_batch({"v": [1, 2]}),
                pa.record_batch({"v": [3]}),
            ]
            self._idx = 0

        def __aiter__(self):
            return self

        async def __anext__(self):
            if self._idx >= len(self._items):
                raise StopAsyncIteration
            await asyncio.sleep(0)
            item = self._items[self._idx]
            self._idx += 1
            return item

    class DuckAsyncSource:
        def extract(self, options: tippet.ExtractOptions):
            return CustomAsyncIter()

    out = tmp_path / "duck_async.parquet"
    summary = tippet.Pipeline(DuckAsyncSource(), tippet.ParquetSink(out)).run()
    assert summary.rows_transferred == 3
    assert summary.batches_processed == 2
    assert pq.read_table(out).to_pydict() == {"v": [1, 2, 3]}




