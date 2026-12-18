"""Tests for FalkorClient connection, query, and public surface contracts."""

from __future__ import annotations

import asyncio
import contextlib
import gc
import inspect
import logging
import threading
import types
from typing import Any
from unittest.mock import AsyncMock, call

import pytest
import redis.exceptions

from tests import falkordb_fakes
from tests.falkordb_fakes import FakeFalkorDB, FalkorEdge

pytestmark = pytest.mark.unit


def _client(monkeypatch: pytest.MonkeyPatch) -> tuple[Any, FalkorEdge]:
    edge = falkordb_fakes.install(monkeypatch)
    from gobby.memory.falkor_client import FalkorClient

    client = FalkorClient(
        host="127.0.0.1",
        port=16379,
        password="secret",
        graph_name="gobby_kg",
        timeout=9.5,
    )
    return client, edge


async def _connected(monkeypatch: pytest.MonkeyPatch) -> tuple[Any, FakeFalkorDB]:
    """A client whose connection is built, with the query that built it forgotten."""
    client, edge = _client(monkeypatch)
    await client.query("RETURN 1")
    fake_db = edge.last
    fake_db.graph.queries.clear()
    fake_db.graph.timeouts.clear()
    return client, fake_db


async def test_query_reports_midflight_cancellation(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    client, _ = await _connected(monkeypatch)
    client._graph.query = AsyncMock(side_effect=asyncio.CancelledError)
    with caplog.at_level(logging.INFO, logger="gobby.memory.falkor_client"):
        with pytest.raises(asyncio.CancelledError):
            await client.query("RETURN 1")
    assert any(
        "cancelled=True" in record.getMessage() and "opened_connections=0" in record.getMessage()
        for record in caplog.records
    )
    await client.close()


@pytest.mark.parametrize(
    "method,stage",
    [
        ("_connect", "falkor_connect"),
        ("on_connect_check_health", "falkor_auth"),
        ("read_response", "falkor_response"),
    ],
)
async def test_connection_phase_survives_cancellation(
    monkeypatch: pytest.MonkeyPatch, method: str, stage: str
) -> None:
    from redis.asyncio.connection import Connection

    from gobby.memory import falkor_client, stage_timing

    connection_type = getattr(falkor_client, "_TimedConnection", None)
    assert connection_type is not None
    monkeypatch.setattr(Connection, method, AsyncMock(side_effect=asyncio.CancelledError))
    connection = connection_type()
    with stage_timing.recording() as timings:
        with pytest.raises(asyncio.CancelledError):
            await getattr(connection, method)()
    assert timings.calls[stage] == 1
    assert timings.seconds[stage] >= 0


async def test_first_query_builds_the_async_falkordb_client(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The first query selects the configured graph on a client sharing the timed pool."""
    client, edge = _client(monkeypatch)

    await client.query("RETURN 1")

    fake_db = edge.last
    assert fake_db.kwargs == {
        "host": "127.0.0.1",
        "port": 16379,
        "password": "secret",
        "socket_timeout": 9.5,
        "connection_pool": client._pool,
    }
    assert fake_db.graph_name == "gobby_kg"
    assert client.base_url == "redis://127.0.0.1:16379"
    assert fake_db.graph.timeouts == [8500]


async def test_constructor_builds_nothing_and_the_first_query_builds_off_the_loop(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The FalkorDB constructor sends a blocking INFO, so it never runs on the event loop."""
    client, edge = _client(monkeypatch)
    assert edge.build_threads == [], "constructing the client opens nothing"

    await client.query("RETURN 1")
    await client.query("RETURN 1")

    assert len(edge.build_threads) == 1, "later queries reuse the first build"
    assert edge.build_threads[0] != threading.get_ident()
    await client.close()


async def test_concurrent_first_queries_share_one_build(monkeypatch: pytest.MonkeyPatch) -> None:
    client, edge = _client(monkeypatch)
    assert edge.build_threads == [], "constructing the client opens nothing"
    edge.stall()

    # Both queries take their first step before the thread that waits on the build returns.
    queries = asyncio.gather(client.query("RETURN 1"), client.query("RETURN 2"))
    assert await asyncio.to_thread(edge.entered.wait, falkordb_fakes.STALL_BOUND_SECONDS)
    edge.release.set()
    await queries

    assert len(edge.build_threads) == 1
    assert len(edge.last.graph.queries) == 2
    await client.close()


@pytest.mark.parametrize(
    "error,mapped",
    [
        (redis.exceptions.ConnectionError("refused"), "FalkorConnectionError"),
        (redis.exceptions.TimeoutError("Timeout connecting"), "FalkorTimeoutError"),
        (redis.exceptions.ResponseError("WRONGPASS invalid"), "FalkorConnectionError"),
    ],
    ids=["refused", "timeout", "auth"],
)
async def test_a_failed_build_maps_its_error_and_the_next_query_builds_again(
    monkeypatch: pytest.MonkeyPatch, error: Exception, mapped: str
) -> None:
    from gobby.memory import falkor_client

    client, edge = _client(monkeypatch)
    edge.fail_next = error

    with pytest.raises(getattr(falkor_client, mapped)):
        await client.query("RETURN 1")
    assert await client.ping() is True

    assert len(edge.build_threads) == 2
    await client.close()


async def test_ping_is_false_when_the_build_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    client, edge = _client(monkeypatch)
    edge.fail_next = redis.exceptions.ConnectionError("refused")

    assert await client.ping() is False
    await client.close()


async def test_close_waits_for_a_stalled_build_and_closes_what_it_built(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client, edge = _client(monkeypatch)
    edge.stall()
    query = asyncio.create_task(client.query("RETURN 1"))
    assert await asyncio.to_thread(edge.entered.wait, falkordb_fakes.STALL_BOUND_SECONDS)

    query.cancel()
    closing = asyncio.create_task(client.close())
    closed_early, _ = await asyncio.wait({closing}, timeout=0.05)
    edge.release.set()
    async with asyncio.timeout(falkordb_fakes.STALL_BOUND_SECONDS * 2):
        await closing
    with contextlib.suppress(asyncio.CancelledError):
        await query

    assert closed_early == set(), "close waits while the build still runs"
    assert query.cancelled()
    assert edge.last.closed is True


async def test_a_closed_client_builds_nothing(monkeypatch: pytest.MonkeyPatch) -> None:
    from gobby.memory.falkor_client import FalkorConnectionError

    client, edge = _client(monkeypatch)
    await client.close()

    with pytest.raises(FalkorConnectionError):
        await client.query("RETURN 1")
    assert edge.build_threads == []


async def test_a_closed_client_refuses_queries_after_a_build(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.memory.falkor_client import FalkorConnectionError

    client, fake_db = await _connected(monkeypatch)
    await client.close()

    with pytest.raises(FalkorConnectionError):
        await client.query("RETURN 1")
    assert fake_db.graph.queries == []


async def test_a_first_query_still_waiting_when_close_begins_fails_and_sends_nothing(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.memory.falkor_client import FalkorConnectionError

    client, edge = _client(monkeypatch)
    edge.stall()
    query = asyncio.create_task(client.query("RETURN 1"))
    assert await asyncio.to_thread(edge.entered.wait, falkordb_fakes.STALL_BOUND_SECONDS)

    closing = asyncio.create_task(client.close())
    closed_early, _ = await asyncio.wait({closing}, timeout=0.05)
    edge.release.set()
    async with asyncio.timeout(falkordb_fakes.STALL_BOUND_SECONDS * 2):
        await closing

    assert closed_early == set(), "close waits while the build still runs"
    with pytest.raises(FalkorConnectionError):
        await query
    assert edge.last.graph.queries == []
    assert edge.last.closed is True


async def test_a_cancelled_close_still_closes_what_the_build_makes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client, edge = _client(monkeypatch)
    edge.stall()
    query = asyncio.create_task(client.query("RETURN 1"))
    assert await asyncio.to_thread(edge.entered.wait, falkordb_fakes.STALL_BOUND_SECONDS)
    query.cancel()
    closing = asyncio.create_task(client.close())
    closed_early, _ = await asyncio.wait({closing}, timeout=0.05)
    closing.cancel()
    for task in (query, closing):
        with contextlib.suppress(asyncio.CancelledError):
            await task
    build = client._connecting
    assert build is not None, "the build outlives every caller"

    edge.release.set()
    await asyncio.wait({build}, timeout=falkordb_fakes.STALL_BOUND_SECONDS * 2)

    assert closed_early == set()
    assert build.done()
    assert edge.last.closed is True, "no caller is left, so the build closes its own result"


async def test_a_failed_build_that_every_caller_left_is_read_and_the_next_use_retries(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    loop = asyncio.get_running_loop()
    reports: list[dict[str, Any]] = []
    previous = loop.get_exception_handler()
    loop.set_exception_handler(lambda _loop, context: reports.append(context))
    try:
        client, edge = _client(monkeypatch)
        edge.stall()
        edge.fail_next = redis.exceptions.ConnectionError("refused")
        query = asyncio.create_task(client.query("RETURN 1"))
        assert await asyncio.to_thread(edge.entered.wait, falkordb_fakes.STALL_BOUND_SECONDS)
        query.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await query
        build = client._connecting
        assert build is not None
        edge.release.set()
        await asyncio.wait({build}, timeout=falkordb_fakes.STALL_BOUND_SECONDS * 2)
        del build, query
        # A task whose error nobody read reports it to the loop when it is collected.
        gc.collect()
    finally:
        loop.set_exception_handler(previous)

    assert reports == []
    assert await client.ping() is True
    assert len(edge.build_threads) == 2
    await client.close()


@pytest.mark.parametrize("timeout", [1.0, 0.5, 0.0])
def test_constructor_rejects_timeout_without_query_headroom(timeout: float) -> None:
    from gobby.memory.falkor_client import FalkorClient

    with pytest.raises(ValueError, match="greater than 1 second"):
        FalkorClient(host="127.0.0.1", port=16379, timeout=timeout)


def test_public_surface_matches_neo4j_client_contract() -> None:
    """FalkorClient keeps the graph client methods callers already use."""
    from gobby.memory.falkor_client import FalkorClient

    expected_methods = {
        "close",
        "query",
        "ensure_memory_graph_schema",
        "ensure_vector_index",
        "ensure_supporting_index",
        "ensure_unique_constraint",
        "merge_node",
        "merge_relationship",
        "set_node_vector",
        "get_entity_graph",
        "get_entity_neighbors",
        "vector_search",
        "ping",
    }
    missing = {name for name in expected_methods if not hasattr(FalkorClient, name)}
    assert missing == set()

    query_params = inspect.signature(FalkorClient.query).parameters
    assert list(query_params) == ["self", "cypher", "params"]
    assert query_params["params"].default is None

    merge_node_params = inspect.signature(FalkorClient.merge_node).parameters
    assert list(merge_node_params) == [
        "self",
        "entity_key",
        "name",
        "project_id",
        "labels",
        "properties",
    ]


async def test_close_delegates_to_async_falkordb_connection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """close() should release the redis-asyncio connection owned by FalkorDB."""
    client, fake_db = await _connected(monkeypatch)

    await client.close()

    assert fake_db.closed is True


async def test_query_maps_falkordb_result_set_to_flat_dicts(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """query() should hide FalkorDB result_set rows behind dict rows."""
    client, _ = await _connected(monkeypatch)

    rows = await client.query("MATCH (n) RETURN n.name AS name, n.score AS score")

    assert rows == [
        {"name": "Python", "score": 0.95},
        {"name": "FalkorDB", "score": 0.91},
    ]


async def test_query_maps_compact_header_pairs_to_column_aliases(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """FalkorDB compact headers include column type plus alias."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_result = types.SimpleNamespace(
        header=[(1, "name"), (1, b"score")],
        result_set=[["Python", 0.95]],
        statistics={},
    )

    rows = await client.query("MATCH (n) RETURN n.name AS name, n.score AS score")

    assert rows == [{"name": "Python", "score": 0.95}]


async def test_query_maps_redis_response_error_to_falkor_query_error(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Cypher errors should not leak redis.exceptions.ResponseError."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_error = redis.exceptions.ResponseError("Invalid input near ')'")

    from gobby.memory.falkor_client import FalkorQueryError

    with pytest.raises(FalkorQueryError) as exc_info:
        await client.query("MATCH (n:")

    assert "Invalid input" in str(exc_info.value)
    assert exc_info.value.response_body == ("Invalid input near ')'",)


async def test_query_maps_auth_response_error_to_connection_error(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """WRONGPASS and NOAUTH are connectivity/auth failures, not Cypher failures."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_error = redis.exceptions.ResponseError("WRONGPASS invalid username-password")

    from gobby.memory.falkor_client import FalkorConnectionError

    with pytest.raises(FalkorConnectionError):
        await client.query("RETURN 1")


async def test_query_maps_redis_timeout_error_to_falkor_timeout_error(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_error = redis.exceptions.TimeoutError("Timeout reading from 127.0.0.1:16379")

    from gobby.memory.falkor_client import FalkorConnectionError, FalkorTimeoutError

    with pytest.raises(FalkorTimeoutError) as exc_info:
        await client.query("RETURN 1")

    assert "read timed out after" in str(exc_info.value)
    assert isinstance(exc_info.value, FalkorConnectionError)


async def test_query_maps_query_timed_out_response_to_falkor_timeout_error(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_error = redis.exceptions.ResponseError("Query timed out")

    from gobby.memory.falkor_client import FalkorTimeoutError

    with pytest.raises(FalkorTimeoutError) as exc_info:
        await client.query("UNWIND range(1, 2) AS i CREATE (:Probe)")

    assert "FalkorDB query timed out" in str(exc_info.value)


async def test_query_splits_round_trip_into_server_execution_and_wall_time(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Server execution time is reported separately so client-side wait is visible."""
    from gobby.memory import stage_timing

    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_result = types.SimpleNamespace(
        header=[], result_set=[], statistics={}, run_time_ms=12.5
    )

    with stage_timing.recording() as timings:
        await client.query("MATCH (n) RETURN n")

    assert timings.calls == {"falkor_wall": 1, "falkor_server": 1}
    assert timings.seconds["falkor_server"] == pytest.approx(0.0125)


async def test_query_records_wall_time_even_when_the_round_trip_times_out(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.memory import stage_timing
    from gobby.memory.falkor_client import FalkorTimeoutError

    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_error = redis.exceptions.TimeoutError("Timeout reading from 127.0.0.1")

    with stage_timing.recording() as timings:
        with pytest.raises(FalkorTimeoutError):
            await client.query("RETURN 1")

    assert timings.calls == {"falkor_wall": 1}


async def test_ensure_memory_graph_schema_gates_unique_constraints_with_indexes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Each unique constraint must be backed by an exact-match index first."""
    client, _ = _client(monkeypatch)

    client.ensure_supporting_index = AsyncMock()
    client.ensure_unique_constraint = AsyncMock()
    client._ensure_index = AsyncMock()

    await client.ensure_memory_graph_schema()

    assert client.ensure_supporting_index.mock_calls == [
        call("_Entity", "entity_key"),
        call("Memory", "memory_id"),
    ]
    assert client.ensure_unique_constraint.mock_calls == [
        call("_Entity", "entity_key"),
        call("Memory", "memory_id"),
    ]
    client._ensure_index.assert_called_once_with("_Entity", ("project_id", "entity_type"))


async def test_ensure_supporting_index_swallows_existing_index(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """FalkorDB raises when an index already exists; schema creation should stay idempotent."""
    client, _ = _client(monkeypatch)

    from gobby.memory.falkor_client import FalkorQueryError

    client.query = AsyncMock(side_effect=FalkorQueryError("already indexed"))

    await client.ensure_supporting_index("_Entity", "entity_key")

    cypher = client.query.call_args.args[0]
    assert cypher == "CREATE INDEX FOR (n:_Entity) ON (n.entity_key)"


async def test_ensure_unique_constraint_uses_redis_command_and_polls_cypher(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Unique constraints are created out-of-band, then polled via db.constraints()."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_result = types.SimpleNamespace(
        header=["type", "label", "properties", "entitytype", "status"],
        result_set=[["UNIQUE", "_Entity", ["entity_key"], "NODE", "OPERATIONAL"]],
        statistics={},
    )

    await client.ensure_unique_constraint("_Entity", "entity_key")

    assert fake_db.commands == [
        (
            "GRAPH.CONSTRAINT",
            "CREATE",
            "gobby_kg",
            "UNIQUE",
            "NODE",
            "_Entity",
            "PROPERTIES",
            1,
            "entity_key",
        )
    ]
    assert fake_db.graph.queries[-1] == ("CALL db.constraints()", None)


async def test_a_redis_command_as_the_first_use_builds_the_client_off_the_loop(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Unique constraints send an out-of-band command, which may be a fresh client's first use."""
    client, edge = _client(monkeypatch)

    await client._execute_command("GRAPH.LIST")

    assert len(edge.build_threads) == 1
    assert edge.build_threads[0] != threading.get_ident()
    assert edge.last.commands == [("GRAPH.LIST",)]
    await client.close()


async def test_ensure_unique_constraint_raises_on_failed_status(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """FAILED means existing data violates uniqueness and writes must remain gated."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_result = types.SimpleNamespace(
        header=["type", "label", "properties", "entitytype", "status"],
        result_set=[["UNIQUE", "_Entity", ["entity_key"], "NODE", "FAILED"]],
        statistics={},
    )

    from gobby.memory.falkor_client import FalkorQueryError

    with pytest.raises(FalkorQueryError, match="unique constraint failed"):
        await client.ensure_unique_constraint("_Entity", "entity_key")


async def test_ping_returns_false_for_connection_or_query_errors(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """ping() should convert graph backend failures to a boolean status."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.next_error = redis.exceptions.ConnectionError("refused")

    assert await client.ping() is False


def _graph_result(header: list[str], rows: list[list[Any]]) -> Any:
    return types.SimpleNamespace(header=header, result_set=rows, statistics={})


_ENTITY_HEADER = ["entity_key", "name", "entity_type", "project_id", "props"]
_REL_HEADER = ["source_key", "target_key", "rel_type", "props"]


async def test_get_entity_graph_orders_both_result_sets_most_recent_first(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Entities and relationships must sort by updated_at DESC before LIMIT (#19157)."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.results = [
        _graph_result(_ENTITY_HEADER, [["e1", "One", "concept", None, {}]]),
        _graph_result(_REL_HEADER, []),
    ]

    await client.get_entity_graph(limit=10, relationship_limit=40)

    entity_query, entity_params = fake_db.graph.queries[0]
    assert "ORDER BY n.updated_at DESC LIMIT $limit" in entity_query
    assert entity_params is not None and entity_params["limit"] == 10

    rel_query, rel_params = fake_db.graph.queries[1]
    assert "ORDER BY r.updated_at DESC LIMIT $limit" in rel_query
    assert rel_params is not None and rel_params["limit"] == 40


async def test_get_entity_graph_zero_limits_omit_limit_clauses(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A limit of 0 means unlimited: no LIMIT clause on either query (#19157)."""
    client, fake_db = await _connected(monkeypatch)
    fake_db.graph.results = [
        _graph_result(_ENTITY_HEADER, [["e1", "One", "concept", None, {}]]),
        _graph_result(_REL_HEADER, []),
    ]

    await client.get_entity_graph(limit=0, relationship_limit=0)

    entity_query, _ = fake_db.graph.queries[0]
    assert "LIMIT" not in entity_query
    assert entity_query.rstrip().endswith("ORDER BY n.updated_at DESC")

    rel_query, _ = fake_db.graph.queries[1]
    assert "LIMIT" not in rel_query
    assert rel_query.rstrip().endswith("ORDER BY r.updated_at DESC")
