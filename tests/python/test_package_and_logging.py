import importlib.metadata
import json
import os
import subprocess
import sys

import pytest
import tippet


def test_package_has_zero_mandatory_runtime_dependencies() -> None:
    reqs = importlib.metadata.requires("tippet") or []
    mandatory = [r for r in reqs if "extra ==" not in r]
    assert mandatory == []


def test_error_hierarchy() -> None:
    for exc_cls in (
        tippet.ConfigError,
        tippet.SourceError,
        tippet.SinkError,
        tippet.StateStoreError,
        tippet.SchemaError,
    ):
        assert issubclass(exc_cls, tippet.TippetError)
        assert issubclass(tippet.TippetError, Exception)


def test_import_emits_no_rust_logs_by_default() -> None:
    result = subprocess.run(
        [sys.executable, "-c", "import tippet"],
        capture_output=True,
        text=True,
        check=True,
        env={k: v for k, v in __import__("os").environ.items() if k != "TIPPET_LOG"},
    )
    assert result.stdout == ""
    assert result.stderr == ""


def test_configure_logging_is_idempotent_and_validates_args() -> None:
    tippet.configure_logging(level="info", format="text")
    tippet.configure_logging(level="debug", format="json")

    with pytest.raises(tippet.ConfigError):
        tippet.configure_logging(level="info", format="yaml")

    with pytest.raises(tippet.ConfigError):
        tippet.configure_logging(level="[invalid-filter", format="text")


def test_configure_logging_switches_format_after_initial_setup(tmp_path) -> None:
    script = f"""
import json
import pyarrow as pa
import tippet

@tippet.source
def src():
    yield pa.record_batch({{"a": [1]}})

tippet.configure_logging(level="info", format="text")
tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'one.parquet')!r})).run()

tippet.configure_logging(level="info", format="json")
tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'two.parquet')!r})).run()

tippet.configure_logging(level="info", format="text")
tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'three.parquet')!r})).run()
"""
    env = {k: v for k, v in os.environ.items() if k != "TIPPET_LOG"}
    result = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
        env=env,
    )
    lines = [line for line in result.stderr.splitlines() if line.strip()]
    assert len(lines) == 3

    assert not lines[0].lstrip().startswith("{")
    assert "pipeline succeeded" in lines[0]

    parsed = json.loads(lines[1])
    assert parsed["fields"]["message"] == "pipeline succeeded"

    assert not lines[2].lstrip().startswith("{")
    assert "pipeline succeeded" in lines[2]


def test_configure_logging_switches_format_after_tippet_log_env_init(tmp_path) -> None:
    script = f"""
import pyarrow as pa
import tippet

@tippet.source
def src():
    yield pa.record_batch({{"a": [1]}})

tippet.configure_logging(level="info", format="json")
tippet.Pipeline(src, tippet.ParquetSink({str(tmp_path / 'env_json.parquet')!r})).run()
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
    lines = [line for line in result.stderr.splitlines() if line.strip()]
    assert len(lines) >= 1
    parsed = json.loads(lines[-1])
    assert parsed["fields"]["message"] == "pipeline succeeded"
