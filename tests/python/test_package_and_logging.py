import importlib.metadata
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
