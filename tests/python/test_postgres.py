from datetime import datetime, timezone
import os
from pathlib import Path
import threading
import time
import uuid

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
import tippet

TEST_URL = "postgres://tippet:secret_pw@127.0.0.1:59999/pagila"


def _live_postgres_url() -> str | None:
    url = os.environ.get("TIPPET_TEST_POSTGRES_URL", "").strip()
    return url or None


def _require_live_postgres_url() -> str:
    url = _live_postgres_url()
    if url is None:
        pytest.skip("TIPPET_TEST_POSTGRES_URL is not set")
    return url


def _drop_pg_table(url: str, table: str) -> None:
    # Best-effort cleanup when psycopg is installed; otherwise rely on unique table names.
    try:
        import psycopg  # type: ignore[import-not-found]
    except ImportError:
        return
    quoted = '"' + table.replace('"', '""') + '"'
    with psycopg.connect(url, autocommit=True) as conn:
        conn.execute(f"DROP TABLE IF EXISTS {quoted}")


# ---------------------------------------------------------------------------
# Offline API surface & configuration validation tests
# ---------------------------------------------------------------------------


def test_postgres_types_are_exported() -> None:
    for name in ("PostgresConnection", "PostgresSource", "PostgresStateStore"):
        assert name in tippet.__all__
        assert hasattr(tippet, name)


def test_postgres_connection_defaults_and_repr_hides_credentials() -> None:
    conn = tippet.PostgresConnection(TEST_URL)
    assert conn.max_pool_size == 16
    assert "secret_pw" not in repr(conn)
    assert "16" in repr(conn)

    custom = tippet.PostgresConnection(url=TEST_URL, max_pool_size=4)
    assert custom.max_pool_size == 4
    assert "secret_pw" not in repr(custom)
    assert "4" in repr(custom)


@pytest.mark.parametrize(
    ("url", "max_pool_size"),
    [
        ("", 16),
        ("   ", 16),
        ("\t\n", 16),
        ("not-a-valid-url://[::1", 16),
        (TEST_URL, 0),
    ],
)
def test_invalid_postgres_connection_raises_config_error(
    url: str, max_pool_size: int
) -> None:
    with pytest.raises(tippet.ConfigError):
        tippet.PostgresConnection(url, max_pool_size=max_pool_size)


def test_postgres_source_defaults_and_configuration() -> None:
    conn = tippet.PostgresConnection(TEST_URL)

    table_src = conn.source(table="actor")
    assert isinstance(table_src, tippet.PostgresSource)
    assert table_src.table == "actor"
    assert table_src.query is None
    assert table_src.schema is None
    assert table_src.cursor_column is None
    assert table_src.unknown_types == "fail"
    assert "actor" in repr(table_src)

    full_src = conn.source(
        table="film",
        schema="public",
        cursor_column="last_update",
        unknown_types="TEXT",
    )
    assert full_src.table == "film"
    assert full_src.query is None
    assert full_src.schema == "public"
    assert full_src.cursor_column == "last_update"
    assert full_src.unknown_types == "text"

    query_src = conn.source(
        query="SELECT actor_id FROM public.actor WHERE actor_id > $1",
        cursor_column="actor_id",
        unknown_types="FAIL",
    )
    assert query_src.table is None
    assert query_src.query == "SELECT actor_id FROM public.actor WHERE actor_id > $1"
    assert query_src.schema is None
    assert query_src.cursor_column == "actor_id"
    assert query_src.unknown_types == "fail"

    direct_src = tippet.PostgresSource(
        conn,
        table="language",
        schema="public",
        cursor_column="language_id",
        unknown_types="text",
    )
    assert direct_src.table == "language"
    assert direct_src.schema == "public"
    assert direct_src.cursor_column == "language_id"
    assert direct_src.unknown_types == "text"


@pytest.mark.parametrize(
    "kwargs",
    [
        {},
        {"table": "actor", "query": "SELECT 1"},
        {"table": ""},
        {"table": "   "},
        {"table": "actor", "schema": ""},
        {"table": "actor", "schema": "   "},
        {"query": ""},
        {"query": "   ;  "},
        {"query": "SELECT 1", "schema": "public"},
        {"table": "actor", "cursor_column": ""},
        {"table": "actor", "cursor_column": "   "},
        {"table": "actor", "unknown_types": "ignore"},
        {"table": "actor", "unknown_types": ""},
    ],
)
def test_invalid_postgres_source_raises_config_error(kwargs: dict[str, str]) -> None:
    conn = tippet.PostgresConnection(TEST_URL)

    with pytest.raises(tippet.ConfigError):
        conn.source(**kwargs)

    with pytest.raises(tippet.ConfigError):
        tippet.PostgresSource(conn, **kwargs)


def test_table_sources_expands_qualified_and_unqualified_names() -> None:
    conn = tippet.PostgresConnection(TEST_URL)
    sources = conn.table_sources(
        ["actor", "analytics.events", "  film  "],
        schema="public",
        cursor_column="updated_at",
        unknown_types="text",
    )
    assert len(sources) == 3

    assert sources[0].schema == "public"
    assert sources[0].table == "actor"
    assert sources[0].cursor_column == "updated_at"
    assert sources[0].unknown_types == "text"

    assert sources[1].schema == "analytics"
    assert sources[1].table == "events"
    assert sources[1].cursor_column == "updated_at"
    assert sources[1].unknown_types == "text"

    assert sources[2].schema == "public"
    assert sources[2].table == "film"


@pytest.mark.parametrize(
    ("tables", "kwargs"),
    [
        ([], {}),
        ([""], {}),
        (["   "], {}),
        (["public."], {}),
        ([".actor"], {}),
        (["a.b.c"], {}),
        (["actor"], {"schema": ""}),
        (["actor"], {"schema": "   "}),
        (["public.actor"], {"schema": ""}),
        (["public.actor"], {"schema": "   "}),
        (["actor"], {"cursor_column": ""}),
        (["actor"], {"unknown_types": "drop"}),
    ],
)
def test_invalid_table_sources_raises_config_error(
    tables: list[str], kwargs: dict[str, str]
) -> None:
    conn = tippet.PostgresConnection(TEST_URL)
    with pytest.raises(tippet.ConfigError):
        conn.table_sources(tables, **kwargs)


def test_table_sources_rejects_bare_string() -> None:
    conn = tippet.PostgresConnection(TEST_URL)
    with pytest.raises(TypeError):
        conn.table_sources("actor")  # type: ignore[arg-type]


@pytest.mark.parametrize(
    "kwargs",
    [
        {"table": ""},
        {"table": "   "},
        {"schema": ""},
        {"schema": "   "},
        {"table": "_tippet_state", "schema": ""},
    ],
)
def test_invalid_postgres_state_store_raises_config_error(
    kwargs: dict[str, str],
) -> None:
    conn = tippet.PostgresConnection(TEST_URL)

    with pytest.raises(tippet.ConfigError):
        conn.state_store(**kwargs)

    with pytest.raises(tippet.ConfigError):
        tippet.PostgresStateStore(conn, **kwargs)


def test_state_config_rejects_string_postgres_backend_without_store() -> None:
    with pytest.raises(tippet.ConfigError, match="PostgresStateStore"):
        tippet.StateConfig(pipeline_id="orders", backend="postgres")


def test_state_config_default_and_explicit_none_backend() -> None:
    import inspect

    sig = inspect.signature(tippet.StateConfig)
    assert sig.parameters["backend"].default == "file"

    default_cfg = tippet.StateConfig(pipeline_id="orders")
    assert default_cfg.backend == "file"

    none_cfg = tippet.StateConfig(pipeline_id="orders", backend=None)
    assert none_cfg.backend == "none"

    with pytest.raises(tippet.ConfigError, match="None.*FileStateStore"):
        tippet.StateConfig(pipeline_id="orders", backend="invalid")

    with pytest.raises(tippet.ConfigError, match="None.*FileStateStore"):
        tippet.StateConfig(pipeline_id="orders", backend=123)

    with pytest.raises(TypeError, match="unexpected keyword argument"):
        tippet.StateConfig(pipeline_id="orders", unknown_opt=True)  # type: ignore[call-arg]


def test_state_config_accepts_state_store_object_directly(tmp_path: Path) -> None:
    state_path = tmp_path / "via_state_config.json"
    store = tippet.FileStateStore(state_path)
    state_cfg = tippet.StateConfig(
        pipeline_id="orders",
        cursor_column="id",
        backend=store,
    )
    assert state_cfg.backend == "file"

    @tippet.source
    def src():
        yield pa.record_batch({"id": pa.array([10, 25, 7], type=pa.int64())})

    out = tmp_path / "orders.parquet"
    summary = tippet.Pipeline(src, tippet.ParquetSink(out), state=state_cfg).run()
    assert summary.cursor is not None
    assert summary.cursor.cursor_value == 25
    assert store.get("orders") == summary.cursor

    with pytest.raises(tippet.ConfigError):
        tippet.Pipeline(
            src,
            tippet.ParquetSink(tmp_path / "dup.parquet"),
            state=state_cfg,
            state_store=store,
        )


def test_pipeline_rejects_invalid_state_store_type(tmp_path: Path) -> None:
    @tippet.source
    def src():
        yield pa.record_batch({"id": [1]})

    with pytest.raises(tippet.ConfigError):
        tippet.Pipeline(
            src,
            tippet.ParquetSink(tmp_path / "out.parquet"),
            state_store="not-a-store",  # type: ignore[arg-type]
        )


# ---------------------------------------------------------------------------
# Opt-in live PostgreSQL integration tests (TIPPET_TEST_POSTGRES_URL)
# ---------------------------------------------------------------------------


def test_live_postgres_check_connection() -> None:
    url = _require_live_postgres_url()
    conn = tippet.PostgresConnection(url, max_pool_size=4)
    conn.check()


def test_live_postgres_table_and_query_source_to_parquet(tmp_path: Path) -> None:
    url = _require_live_postgres_url()
    conn = tippet.PostgresConnection(url, max_pool_size=4)

    actor_src = conn.source(table="actor", schema="public")
    actor_out = tmp_path / "actor.parquet"
    actor_summary = tippet.Pipeline(
        actor_src,
        tippet.ParquetSink(actor_out),
        batch_size=5,
    ).run()
    assert actor_summary.rows_transferred >= 10
    assert actor_summary.batches_processed >= 2
    assert actor_summary.files_written == 1
    assert pq.read_table(actor_out).num_rows == actor_summary.rows_transferred

    query_src = conn.source(
        query="SELECT actor_id, first_name FROM public.actor WHERE actor_id <= 5 ORDER BY actor_id"
    )
    query_out = tmp_path / "actor_subset.parquet"
    query_summary = tippet.Pipeline(
        query_src,
        tippet.ParquetSink(query_out),
    ).run()
    assert query_summary.rows_transferred == 5
    table = pq.read_table(query_out)
    assert table.column_names == ["actor_id", "first_name"]
    assert table.column("actor_id").to_pylist() == [1, 2, 3, 4, 5]


def test_live_postgres_table_sources_share_pool(tmp_path: Path) -> None:
    url = _require_live_postgres_url()
    conn = tippet.PostgresConnection(url, max_pool_size=4)

    sources = conn.table_sources(["public.actor", "language"], schema="public")
    assert len(sources) == 2

    totals = {}
    for src in sources:
        out = tmp_path / f"{src.table}.parquet"
        summary = tippet.Pipeline(src, tippet.ParquetSink(out)).run()
        totals[src.table] = summary.rows_transferred
        assert pq.read_table(out).num_rows == summary.rows_transferred

    assert totals["actor"] >= 10
    assert totals["language"] >= 6


def test_live_postgres_incremental_cursor_with_postgres_state_store(
    tmp_path: Path,
) -> None:
    url = _require_live_postgres_url()
    state_table = f"_tippet_py_state_{uuid.uuid4().hex}"
    conn = tippet.PostgresConnection(url, max_pool_size=4)
    try:
        store = conn.state_store(schema="public", table=state_table)
        assert isinstance(store, tippet.PostgresStateStore)
        assert store.schema == "public"
        assert store.table == state_table

        pipeline_id = f"py_actors_{uuid.uuid4().hex}"
        assert store.get(pipeline_id) is None

        actor_src = conn.source(
            table="actor",
            schema="public",
            cursor_column="actor_id",
        )
        state_cfg = tippet.StateConfig(
            pipeline_id=pipeline_id,
            cursor_column="actor_id",
            backend=store,
        )
        assert state_cfg.backend == "postgres"

        # Run 1: extracts all actors and commits cursor to PostgreSQL state store.
        out1 = tmp_path / "run1.parquet"
        summary1 = tippet.Pipeline(
            actor_src,
            tippet.ParquetSink(out1),
            batch_size=4,
            state=state_cfg,
        ).run()
        assert summary1.rows_transferred >= 10
        assert summary1.cursor is not None
        assert summary1.cursor.pipeline_id == pipeline_id
        assert summary1.cursor.cursor_value is not None
        assert store.get(pipeline_id) == summary1.cursor

        # Run 2: loads persisted cursor from PostgreSQL and extracts 0 new rows.
        out2 = tmp_path / "run2.parquet"
        summary2 = tippet.Pipeline(
            actor_src,
            tippet.ParquetSink(out2),
            batch_size=4,
            state=state_cfg,
        ).run()
        assert summary2.rows_transferred == 0
        assert summary2.cursor is not None
        assert summary2.cursor.cursor_value == summary1.cursor.cursor_value

        # Also works when passed via Pipeline(..., state_store=store)
        query_src = conn.source(
            query="SELECT actor_id FROM public.actor WHERE actor_id > $1 ORDER BY actor_id",
            cursor_column="actor_id",
        )
        out3 = tmp_path / "run3.parquet"
        summary3 = tippet.Pipeline(
            query_src,
            tippet.ParquetSink(out3),
            state=tippet.StateConfig(pipeline_id=pipeline_id, cursor_column="actor_id"),
            state_store=store,
        ).run()
        assert summary3.rows_transferred == 0
        assert summary3.cursor is not None
        assert summary3.cursor.cursor_value == summary1.cursor.cursor_value
    finally:
        _drop_pg_table(url, state_table)


def test_live_custom_python_source_persists_state_in_postgres_state_store(
    tmp_path: Path,
) -> None:
    url = _require_live_postgres_url()
    state_table = f"_tippet_py_custom_state_{uuid.uuid4().hex}"
    conn = tippet.PostgresConnection(url, max_pool_size=4)
    try:
        store = conn.state_store(table=state_table)
        pipeline_id = f"custom_orders_{uuid.uuid4().hex}"
        seen_cursors: list[tippet.Cursor | None] = []
        batches = [
            pa.record_batch(
                {
                    "id": pa.array([1, 5, 3], type=pa.int64()),
                    "updated_at": pa.array(
                        [
                            datetime(2026, 1, 1, tzinfo=timezone.utc),
                            datetime(2026, 1, 2, tzinfo=timezone.utc),
                            datetime(2026, 1, 3, tzinfo=timezone.utc),
                        ],
                        type=pa.timestamp("us", tz="UTC"),
                    ),
                }
            )
        ]

        @tippet.source
        def custom_orders(options: tippet.ExtractOptions):
            seen_cursors.append(options.cursor)
            yield from batches

        state_cfg = tippet.StateConfig(
            pipeline_id=pipeline_id,
            cursor_column="id",
            backend=store,
        )

        summary1 = tippet.Pipeline(
            custom_orders,
            tippet.ParquetSink(tmp_path / "custom1.parquet"),
            state=state_cfg,
        ).run()
        assert summary1.cursor is not None
        assert summary1.cursor.cursor_value == 5
        assert store.get(pipeline_id) == summary1.cursor

        batches = [
            pa.record_batch(
                {
                    "id": pa.array([6, 9], type=pa.int64()),
                    "updated_at": pa.array(
                        [
                            datetime(2026, 1, 4, tzinfo=timezone.utc),
                            datetime(2026, 1, 5, tzinfo=timezone.utc),
                        ],
                        type=pa.timestamp("us", tz="UTC"),
                    ),
                }
            )
        ]
        summary2 = tippet.Pipeline(
            custom_orders,
            tippet.ParquetSink(tmp_path / "custom2.parquet"),
            state=state_cfg,
        ).run()
        assert seen_cursors == [None, summary1.cursor]
        assert summary2.cursor is not None
        assert summary2.cursor.cursor_value == 9
        assert store.get(pipeline_id) == summary2.cursor
    finally:
        _drop_pg_table(url, state_table)


def test_live_postgres_unknown_types_and_gil_release(tmp_path: Path) -> None:
    url = _require_live_postgres_url()
    conn = tippet.PostgresConnection(url, max_pool_size=4)

    fail_src = conn.source(table="film", schema="public")
    with pytest.raises(tippet.SourceError, match="OID"):
        tippet.Pipeline(fail_src, tippet.ParquetSink(tmp_path / "fail.parquet")).validate()

    text_src = conn.source(table="film", schema="public", unknown_types="text")
    ticks = 0
    stop = threading.Event()

    def ticker() -> None:
        nonlocal ticks
        while not stop.is_set():
            ticks += 1
            time.sleep(0.001)

    t = threading.Thread(target=ticker)
    t.start()
    try:
        summary = tippet.Pipeline(
            text_src,
            tippet.ParquetSink(tmp_path / "film.parquet"),
            batch_size=50,
        ).run()
    finally:
        stop.set()
        t.join(timeout=2)

    assert summary.rows_transferred >= 5
    assert ticks >= 1
