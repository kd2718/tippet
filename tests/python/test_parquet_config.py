from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import tippet


def test_directory_mode_rolling_by_max_rows_per_file_and_name(tmp_path: Path) -> None:
    batch = pa.record_batch({"id": pa.array(list(range(10)), type=pa.int64())})

    @tippet.source
    def src():
        yield batch

    out_dir = tmp_path / "events_out"
    sink = tippet.ParquetSink(out_dir, name="events", max_rows_per_file=4)
    summary = tippet.Pipeline(src, sink).run()

    assert summary.rows_transferred == 10
    assert summary.files_written == 3
    assert summary.bytes_written > 0

    parts = sorted(out_dir.glob("*.parquet"))
    assert len(parts) == 3
    assert all(p.name.startswith("events-") for p in parts)
    assert [pq.read_metadata(p).num_rows for p in parts] == [4, 4, 2]
    assert sorted(pq.read_table(out_dir).to_pydict()["id"]) == list(range(10))


def test_directory_mode_rolling_by_max_file_size(tmp_path: Path) -> None:
    @tippet.source
    def src():
        for i in range(4):
            yield pa.record_batch(
                {
                    "id": pa.array(range(i * 100, (i + 1) * 100), type=pa.int64()),
                    "payload": [f"row-{j}-" + ("x" * 200) for j in range(i * 100, (i + 1) * 100)],
                }
            )

    out_dir = tmp_path / "sized_out"
    sink = tippet.ParquetSink(
        out_dir,
        max_file_size=1024,
        row_group_size=50,
        compression="uncompressed",
    )
    summary = tippet.Pipeline(src, sink).run()

    assert summary.rows_transferred == 400
    assert summary.files_written > 1
    assert len(list(out_dir.glob("*.parquet"))) == summary.files_written
    assert pq.read_table(out_dir).num_rows == 400


@pytest.mark.parametrize(
    ("compression", "expected_codec"),
    [
        ("zstd", "ZSTD"),
        ("snappy", "SNAPPY"),
        ("gzip", "GZIP"),
        ("uncompressed", "UNCOMPRESSED"),
    ],
)
def test_compression_codecs_and_row_group_size(
    tmp_path: Path, compression: str, expected_codec: str
) -> None:
    @tippet.source
    def src():
        yield pa.record_batch(
            {
                "id": pa.array(list(range(25)), type=pa.int64()),
                "text": [f"val-{i}" for i in range(25)],
            }
        )

    out_file = tmp_path / f"out_{compression}.parquet"
    sink = tippet.ParquetSink(
        out_file,
        compression=compression,
        row_group_size=10,
    )
    summary = tippet.Pipeline(src, sink).run()

    assert summary.rows_transferred == 25
    assert summary.files_written == 1

    meta = pq.read_metadata(out_file)
    assert meta.num_row_groups == 3
    assert meta.row_group(0).num_rows == 10
    assert meta.row_group(1).num_rows == 10
    assert meta.row_group(2).num_rows == 5
    assert meta.row_group(0).column(0).compression == expected_codec


def test_write_mode_replace_and_append(tmp_path: Path) -> None:
    out_dir = tmp_path / "mode_out"

    @tippet.source
    def batch_source(values: list[int]):
        yield pa.record_batch({"id": pa.array(values, type=pa.int64())})

    # Initial write
    tippet.Pipeline(batch_source([1, 2]), tippet.ParquetSink(out_dir, write_mode="replace")).run()
    assert sorted(pq.read_table(out_dir).to_pydict()["id"]) == [1, 2]

    # Append keeps previous rows
    tippet.Pipeline(batch_source([3, 4]), tippet.ParquetSink(out_dir, write_mode="append")).run()
    assert sorted(pq.read_table(out_dir).to_pydict()["id"]) == [1, 2, 3, 4]

    # Replace overwrites previous rows
    tippet.Pipeline(batch_source([10]), tippet.ParquetSink(out_dir, write_mode="replace")).run()
    assert sorted(pq.read_table(out_dir).to_pydict()["id"]) == [10]
