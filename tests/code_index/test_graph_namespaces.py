"""The daemon reads the code-index graph's project namespaces itself, for maintenance."""

from __future__ import annotations

import asyncio
import contextlib
import gc
import logging
import re
import threading
import uuid
from pathlib import Path
from typing import Any

import falkordb.asyncio
import pytest
from falkordb import FalkorDB

from gobby.code_index.graph_namespaces import (
    CODE_GRAPH_NAME,
    CODE_GRAPH_NODE_LABELS,
    graph_namespace_lister,
    list_graph_namespaces,
)
from gobby.config.persistence import DatabasesConfig, FalkorConfig
from tests.fixtures.falkor_store import isolated_falkor_or_skip

pytestmark = pytest.mark.unit

_CRATES = Path(__file__).resolve().parents[2] / "crates"
_STALL_BOUND_SECONDS = 2.0


def test_node_labels_match_the_rust_namespace_clear() -> None:
    source = (_CRATES / "gcode/src/graph/code_graph/write/deletion.rs").read_text()
    match = re.search(
        r"pub\(crate\) const NODE_LABELS: \[&str; \d+\] = \[(?P<body>[^\]]*)\];", source
    )
    assert match is not None, "the Rust NODE_LABELS declaration moved"
    rust_labels = tuple(re.findall(r'"([A-Za-z_]+)"', match["body"]))
    assert CODE_GRAPH_NODE_LABELS == rust_labels


def test_graph_name_matches_the_rust_code_graph_name() -> None:
    source = (_CRATES / "gcore/src/config/mod.rs").read_text()
    match = re.search(r'pub const CODE_GRAPH_NAME: &str = "([^"]+)";', source)
    assert match is not None, "the Rust CODE_GRAPH_NAME declaration moved"
    assert CODE_GRAPH_NAME == match[1]


@pytest.mark.asyncio
async def test_wired_lister_reads_the_code_graph_of_the_configured_store(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    assert graph_namespace_lister(DatabasesConfig()) is None, "FalkorDB off lists nothing"

    project_id = str(uuid.uuid4())
    store = _StubStore({"CodeModule": [[project_id]]})
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)
    databases = DatabasesConfig(
        falkordb=FalkorConfig(host="127.0.0.1", port=26379, password="secret")
    )
    lister = graph_namespace_lister(databases)
    assert lister is not None

    assert await lister() == [project_id]
    assert {key: store.connect_kwargs[key] for key in ("host", "port", "password")} == {
        "host": "127.0.0.1",
        "port": 26379,
        "password": "secret",
    }
    assert store.selected == [CODE_GRAPH_NAME]
    assert tuple(store.queried_labels) == CODE_GRAPH_NODE_LABELS
    assert store.closed


@pytest.mark.asyncio
async def test_listing_builds_the_store_client_off_the_event_loop(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The store client's constructor sends a blocking INFO, so it never runs on the loop."""
    store = _StubStore({"CodeModule": [[str(uuid.uuid4())]]})
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)

    await list_graph_namespaces(host="127.0.0.1", port=26379, password="secret")

    assert len(store.connect_threads) == 1
    assert store.connect_threads[0] != threading.get_ident()


@pytest.mark.asyncio
async def test_a_listing_cancelled_while_its_store_client_builds_still_closes_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    store = _StubStore()
    store.connect_release.clear()
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)

    listing = asyncio.create_task(
        list_graph_namespaces(host="127.0.0.1", port=26379, password="secret")
    )
    assert await asyncio.to_thread(store.connect_entered.wait, _STALL_BOUND_SECONDS)
    listing.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await listing
    store.connect_release.set()

    async with asyncio.timeout(_STALL_BOUND_SECONDS * 2):
        await store.closed_event.wait()
    assert listing.cancelled()
    assert store.queried_labels == []


@pytest.mark.asyncio
async def test_a_failed_store_build_raises_its_error(monkeypatch: pytest.MonkeyPatch) -> None:
    store = _StubStore(connect_error=ConnectionError("graph store down"))
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)

    with pytest.raises(ConnectionError, match="graph store down"):
        await list_graph_namespaces(host="127.0.0.1", port=26379, password=None)
    assert store.queried_labels == []
    assert not store.closed


@pytest.mark.asyncio
async def test_a_listing_cancelled_while_its_store_build_fails_leaves_no_loop_report(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    store = _StubStore(connect_error=ConnectionError("refused"))
    store.connect_release.clear()
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)
    loop = asyncio.get_running_loop()
    reports: list[dict[str, Any]] = []
    previous = loop.get_exception_handler()
    loop.set_exception_handler(lambda _loop, context: reports.append(context))
    try:
        listing = asyncio.create_task(
            list_graph_namespaces(host="127.0.0.1", port=26379, password="secret")
        )
        assert await asyncio.to_thread(store.connect_entered.wait, _STALL_BOUND_SECONDS)
        listing.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await listing
        store.connect_release.set()
        # The build outlives the listing. Its earlier done callbacks run before this wait returns.
        building = asyncio.all_tasks() - {asyncio.current_task()}
        assert building
        done, _ = await asyncio.wait(building, timeout=_STALL_BOUND_SECONDS * 2)
        assert done == building
        del listing, building, done
        # A task whose error nobody read reports it to the loop when it is collected.
        gc.collect()
    finally:
        loop.set_exception_handler(previous)

    assert reports == []
    assert not store.closed


class _StubResult:
    def __init__(self, rows: list[list[object]]) -> None:
        self.result_set = rows


class _StubGraph:
    def __init__(self, store: _StubStore) -> None:
        self.store = store

    async def ro_query(self, query: str, *, timeout: int) -> _StubResult:
        label = query.split(":", 1)[1].split(")", 1)[0]
        self.store.queried_labels.append(label)
        if self.store.query_error is not None:
            raise self.store.query_error
        return _StubResult(self.store.rows.get(label, []))


class _StubStore:
    """Stands in for the async graph-store client and records what the listing asks of it."""

    def __init__(
        self,
        rows: dict[str, list[list[object]]] | None = None,
        *,
        graphs: tuple[str, ...] = (CODE_GRAPH_NAME,),
        query_error: Exception | None = None,
        connect_error: Exception | None = None,
    ) -> None:
        self.rows = rows or {}
        self.graphs = graphs
        self.query_error = query_error
        self.connect_error = connect_error
        self.connect_kwargs: dict[str, object] = {}
        self.connect_threads: list[int] = []
        self.connect_entered = threading.Event()
        # Set unless a test holds the constructor; a held one waits at most the bound.
        self.connect_release = threading.Event()
        self.connect_release.set()
        self.closed_event = asyncio.Event()
        self.selected: list[str] = []
        self.queried_labels: list[str] = []
        self.closed = False

    def connect(self, **kwargs: object) -> _StubStore:
        self.connect_kwargs = kwargs
        self.connect_threads.append(threading.get_ident())
        self.connect_entered.set()
        self.connect_release.wait(_STALL_BOUND_SECONDS)
        if self.connect_error is not None:
            raise self.connect_error
        return self

    async def list_graphs(self) -> list[str]:
        return list(self.graphs)

    def select_graph(self, name: str) -> _StubGraph:
        self.selected.append(name)
        return _StubGraph(self)

    async def aclose(self) -> None:
        self.closed = True
        self.closed_event.set()


@pytest.mark.asyncio
async def test_malformed_namespace_value_is_skipped_and_valid_ids_are_kept(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    valid = sorted(str(uuid.uuid4()) for _ in range(2))
    store = _StubStore({"CodeSymbol": [[valid[0]], [42]], "CodeFile": [[valid[1]]]})
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)

    with caplog.at_level(logging.WARNING, logger="gobby.code_index.graph_namespaces"):
        listed = await list_graph_namespaces(host="127.0.0.1", port=26379, password=None)

    assert listed == valid
    assert "CodeSymbol" in caplog.text
    assert "42" in caplog.text
    assert store.closed


@pytest.mark.asyncio
async def test_failed_namespace_query_raises(monkeypatch: pytest.MonkeyPatch) -> None:
    store = _StubStore(
        {"CodeSymbol": [[str(uuid.uuid4())]]}, query_error=ConnectionError("graph store down")
    )
    monkeypatch.setattr(falkordb.asyncio, "FalkorDB", store.connect)

    with pytest.raises(ConnectionError, match="graph store down"):
        await list_graph_namespaces(host="127.0.0.1", port=26379, password=None)
    assert store.closed


@pytest.mark.integration
@pytest.mark.asyncio
async def test_lists_code_label_namespaces_only_without_creating_the_graph() -> None:
    store = isolated_falkor_or_skip()
    graph_name = f"gobby_code_namespaces_{uuid.uuid4().hex}"
    client = FalkorDB(host=store.host, port=store.port, password=store.password, socket_timeout=10)

    async def listed() -> list[str]:
        return await list_graph_namespaces(
            host=store.host, port=store.port, password=store.password, graph_name=graph_name
        )

    try:
        assert await listed() == []
        assert graph_name not in client.list_graphs(), "a listing never creates the graph"

        expected = sorted(str(uuid.uuid4()) for _ in CODE_GRAPH_NODE_LABELS)
        graph = client.select_graph(graph_name)
        for label, project_id in zip(CODE_GRAPH_NODE_LABELS, expected, strict=True):
            graph.query(f"CREATE (:{label} {{project: $id}})", {"id": project_id})
        graph.query("CREATE (:MemoryEntity {project: $id})", {"id": str(uuid.uuid4())})
        graph.query("CREATE (:CodeFile {path: 'no-project'})")
        graph.query("CREATE (:CodeSymbol {project: 42})")

        assert await listed() == expected
    finally:
        if graph_name in client.list_graphs():
            client.select_graph(graph_name).delete()
        client.close()
