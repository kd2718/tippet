# PyO3 and Arrow C Data Interface for Python Custom Connectors

Custom Python **Connectors** integrate with the Rust engine through a PyO3 Python package (`tippet`) that exchanges columnar batches zero-copy via the Arrow C Data Interface (PyCapsule), while keeping a standalone Rust CLI for pure-Rust **Pipelines**.

## Considered Options

- **Rust CLI embedding CPython**: Running `.py` connectors inside an embedded interpreter from the Rust binary creates fragile virtualenv, `pip` dependency, and C-extension ABI problems, especially inside Docker containers.
- **Out-of-process IPC / Arrow Flight plugins**: Isolates Python environments cleanly, but introduces subprocess lifecycle management and serialization/IPC overhead on every batch.
- **PyO3 + Arrow C Data Interface (chosen)**: Lets Python developers work inside their own virtualenvs and Docker images (dlt-style) while passing Arrow batches zero-copy into Rust **Sinks** and **Sources**, and running Rust-to-Rust **Pipelines** entirely in native Rust.

## Consequences

- The Rust core engine must keep its **Source** and **Sink** trait boundaries clean and decoupled from CLI concerns so PyO3 bindings can wrap them without rework.
- Python connector authors should never interact with raw Arrow C Data Interface pointers; the Python layer handles schema extraction and Arrow conversion (supporting Arrow-native objects as well as typed Pydantic models).
