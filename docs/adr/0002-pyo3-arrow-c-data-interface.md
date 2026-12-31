# PyO3 and Arrow C Data Interface for Python Custom Connectors

Custom Python **Connectors** integrate with the Rust engine through a PyO3 Python package (`tippet`) that exchanges columnar batches zero-copy via the Arrow C Data Interface (PyCapsule), while keeping a standalone Rust CLI for pure-Rust **Pipelines**.

## Considered Options

- **Rust CLI embedding CPython**: Running `.py` connectors inside an embedded interpreter from the Rust binary creates fragile virtualenv, `pip` dependency, and C-extension ABI problems, especially inside Docker containers.
- **Out-of-process IPC / Arrow Flight plugins**: Isolates Python environments cleanly, but introduces subprocess lifecycle management and serialization/IPC overhead on every batch.
- **PyO3 + Arrow C Data Interface (chosen)**: Lets Python developers work inside their own virtualenvs and Docker images (dlt-style) while passing Arrow batches zero-copy into Rust **Sinks** and **Sources**, and running Rust-to-Rust **Pipelines** entirely in native Rust.

## Phase 2 Architecture Decisions

- **Python 3.12+ ABI3 packaging**: Build a single `abi3-py312` wheel targeting Python 3.12+ via PyO3.
- **Arrow PyCapsule-first with zero mandatory runtime Python dependencies**: Accept any Arrow PyCapsule-compatible producer (`__arrow_c_stream__`, `__arrow_c_array__`, `__arrow_c_schema__` — such as `pyarrow`, `polars`, `duckdb`, or `arro3`) with zero mandatory runtime Python dependencies.
- **Pydantic model conversion deferred**: Defer row-oriented Pydantic model-to-Arrow conversion as a potential future optional additive layer rather than bundling it into the core Python package.
- **Sync and async custom Python Sources behind synchronous execution**: Support both synchronous (`Iterator`) and asynchronous (`AsyncIterator`) custom Python **Sources** while keeping **Pipeline** execution (`pipeline.run()`, `run_pipelines(...)`) synchronous in Python, releasing the GIL while Tokio runs and driving async Python **Sources** on a dedicated background `asyncio` event loop thread with bounded-channel backpressure.

## Consequences

- The Rust core engine must keep its **Source** and **Sink** trait boundaries clean and decoupled from CLI concerns so PyO3 bindings can wrap them without rework.
- `tippet-core` exposes a backwards-compatible `Source::has_static_schema(&self) -> bool` default method (defaulting to `true`) so dynamic-schema **Sources** can defer **Extraction Metadata** collision checks and **Cursor** validation until the first received `RecordBatch`, while preserving any prior **Cursor** value on zero-batch runs.
- Python **Connector** authors never interact with raw Arrow C Data Interface pointers; the Python layer consumes any Arrow PyCapsule-compatible object directly with zero mandatory runtime Python dependencies.
