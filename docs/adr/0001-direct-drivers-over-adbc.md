# Direct Native Drivers Over ADBC

Built-in Rust **Connectors** talk directly to external systems using native drivers (such as `tokio-postgres`) and translate rows to Apache Arrow `RecordBatch`es explicitly, rather than going through ADBC wrapper layers.

## Considered Options

- **ADBC drivers**: Standardized Arrow-native interface, but for row-oriented wire protocols like PostgreSQL it acts as a thin wrapper that obscures control over server-side portals, batch sizing, memory allocation, runtime OID discovery, and unknown-type fallback policies.
- **Native Rust drivers (chosen)**: Gives direct control over async streaming (`prepare` + `query_portal`), exact OID-to-Arrow mapping, backpressure, and explicit error handling without an extra FFI or wrapper layer.

## Consequences

- Each built-in **Connector** owns its own type-mapping and Arrow builder code, which is more upfront work than plugging in an ADBC driver, but keeps performance and failure behavior completely transparent and tunable.
