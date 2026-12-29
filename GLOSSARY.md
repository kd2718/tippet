# Tippet

High-performance data integration engine for moving columnar data between arbitrary external systems.

## Language

**Connector**:
An integration for a specific external system that owns its connection, authentication, and configuration, and exposes a **Source**, a **Sink**, or both.
_Avoid_: Adapter, driver, integration

**Connection**:
A named, reusable set of endpoint and authentication settings for a **Connector**, shared across one or more **Pipelines**.
_Avoid_: Profile, credential, datasource

**Source**:
The read-side role of a **Connector** that extracts data from an external system as a stream of columnar batches.
_Avoid_: Reader, extractor, input

**Sink**:
The write-side role of a **Connector** that writes a stream of columnar batches into an external system.
_Avoid_: Writer, loader, destination, output

**Pipeline**:
A single configured movement of data from one **Source** to one **Sink**, with its own schema, destination, and optional **Cursor**.
_Avoid_: Job, sync, transfer, flow, DAG

**Extraction Metadata**:
Optional engine-generated columns (such as extraction timestamp and run identifier) appended to extracted data before it reaches the **Sink**, leaving source columns unmodified.
_Avoid_: Audit columns, system fields, enrichment

**State Store**:
An optional, pluggable backend that persists per-**Pipeline** **Cursor** state between runs and commits updates only after the **Sink** succeeds.
_Avoid_: State DB, checkpoint store, metadata DB

**Cursor**:
A persisted high-water mark for an incremental **Pipeline** — either the maximum value observed in a source column or the engine's last successful extraction timestamp.
_Avoid_: Watermark, offset, checkpoint, bookmark
