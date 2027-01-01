from datetime import datetime, timezone
from pathlib import Path
import time
import uuid

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import tippet


def test_standard_extraction_metadata_appends_consistent_columns(tmp_path: Path) -> None:
    schema = pa.schema([("id", pa.int64()), ("name", pa.string())])

    @tippet.source(schema=schema)
    def delayed_source():
        yield pa.record_batch({"id": [1, 2], "name": ["alice", None]}, schema=schema)
        time.sleep(0.015)
        yield pa.record_batch({"id": [3], "name": ["carol"]}, schema=schema)

    meta = tippet.ExtractionMetadata()
    out1 = tmp_path / "run1.parquet"
    before = datetime.now(timezone.utc)
    summary1 = tippet.Pipeline(
        delayed_source, tippet.ParquetSink(out1), extraction_metadata=meta
    ).run()
    after = datetime.now(timezone.utc)

    assert summary1.rows_transferred == 3
    table1 = pq.read_table(out1)
    assert table1.column_names == ["id", "name", "_tippet_extracted_at", "_tippet_run_id"]
    assert table1.column("id").to_pylist() == [1, 2, 3]
    assert table1.column("name").to_pylist() == ["alice", None, "carol"]

    ts_field = table1.schema.field("_tippet_extracted_at")
    assert ts_field.type == pa.timestamp("us", tz="UTC")
    assert not ts_field.nullable
    ts_values = table1.column("_tippet_extracted_at").to_pylist()
    assert len(set(ts_values)) == 1
    assert before <= ts_values[0] <= after

    rid_field = table1.schema.field("_tippet_run_id")
    assert rid_field.type == pa.string()
    assert not rid_field.nullable
    rid_values = table1.column("_tippet_run_id").to_pylist()
    assert len(set(rid_values)) == 1
    parsed = uuid.UUID(rid_values[0])
    assert parsed.version == 4

    out2 = tmp_path / "run2.parquet"
    tippet.Pipeline(
        delayed_source, tippet.ParquetSink(out2), extraction_metadata=meta
    ).run()
    run2_id = pq.read_table(out2).column("_tippet_run_id").to_pylist()[0]
    assert run2_id != rid_values[0]


def test_static_tags_appended_in_sorted_order_and_tags_only_mode(tmp_path: Path) -> None:
    @tippet.source
    def dynamic_source():
        yield pa.record_batch({"id": pa.array([10, 20], type=pa.int64())})

    meta = tippet.ExtractionMetadata(tags={"source_system": "erp", "env": "prod"})
    out = tmp_path / "tagged.parquet"
    tippet.Pipeline(dynamic_source, tippet.ParquetSink(out), extraction_metadata=meta).run()

    table = pq.read_table(out)
    assert table.column_names == [
        "id",
        "_tippet_extracted_at",
        "_tippet_run_id",
        "env",
        "source_system",
    ]
    assert table.column("id").to_pylist() == [10, 20]
    assert table.column("env").to_pylist() == ["prod", "prod"]
    assert table.column("source_system").to_pylist() == ["erp", "erp"]
    assert not table.schema.field("env").nullable
    assert not table.schema.field("source_system").nullable

    tags_only = tippet.ExtractionMetadata(
        include_extracted_at=False,
        include_run_id=False,
        tags={"region": "us-west"},
    )
    out_tags_only = tmp_path / "tags_only.parquet"
    tippet.Pipeline(
        dynamic_source, tippet.ParquetSink(out_tags_only), extraction_metadata=tags_only
    ).run()
    tags_only_table = pq.read_table(out_tags_only)
    assert tags_only_table.column_names == ["id", "region"]
    assert tags_only_table.column("region").to_pylist() == ["us-west", "us-west"]


def test_disabled_extraction_metadata_leaves_schema_unchanged(tmp_path: Path) -> None:
    @tippet.source
    def src():
        yield pa.record_batch({"id": pa.array([1, 2], type=pa.int64())})

    meta = tippet.ExtractionMetadata(enabled=False, tags={"env": "prod"})
    out = tmp_path / "disabled.parquet"
    tippet.Pipeline(src, tippet.ParquetSink(out), extraction_metadata=meta).run()
    assert pq.read_table(out).column_names == ["id"]


def test_invalid_extraction_metadata_config_raises_config_error() -> None:
    with pytest.raises(tippet.ConfigError):
        tippet.ExtractionMetadata(tags={"": "value"})

    with pytest.raises(tippet.ConfigError):
        tippet.ExtractionMetadata(tags={"_tippet_extracted_at": "override"})

    with pytest.raises(tippet.ConfigError):
        tippet.ExtractionMetadata(tags={"_tippet_run_id": "override"})


def test_static_tag_collision_raises_schema_error_for_static_and_dynamic_sources(
    tmp_path: Path,
) -> None:
    schema = pa.schema([("id", pa.int64()), ("env", pa.string())])

    @tippet.source(schema=schema)
    def static_src():
        yield pa.record_batch({"id": [1], "env": ["dev"]}, schema=schema)

    meta = tippet.ExtractionMetadata(tags={"env": "prod"})
    out_static = tmp_path / "tag_static.parquet"
    pipeline = tippet.Pipeline(
        static_src, tippet.ParquetSink(out_static), extraction_metadata=meta
    )
    with pytest.raises(tippet.SchemaError, match="env"):
        pipeline.validate()
    assert not out_static.exists()
    with pytest.raises(tippet.SchemaError, match="env"):
        pipeline.run()
    assert not out_static.exists()

    @tippet.source
    def dynamic_src():
        yield pa.record_batch({"id": [1], "env": ["dev"]})

    out_dyn = tmp_path / "tag_dynamic.parquet"
    with pytest.raises(tippet.SchemaError, match="env"):
        tippet.Pipeline(
            dynamic_src, tippet.ParquetSink(out_dyn), extraction_metadata=meta
        ).run()
    assert not out_dyn.exists()
    assert list(tmp_path.glob(".tippet-tmp-*")) == []
