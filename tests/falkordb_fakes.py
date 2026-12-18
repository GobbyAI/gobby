"""One fake for the ``falkordb.asyncio`` package, so no test opens a socket to the graph service.

The real ``FalkorDB`` constructor sends a synchronous ``INFO`` to its server. ``install`` puts a
fake package in ``sys.modules`` for one test and returns the ``FalkorEdge`` that records every
build: which thread ran it, whether it failed, and what it built. ``stall`` holds
the next builds until ``release`` or ``STALL_BOUND_SECONDS``, so a stuck build always ends.
"""

from __future__ import annotations

import sys
import threading
import types
from typing import Any

import pytest

STALL_BOUND_SECONDS = 2.0


class FakeGraph:
    def __init__(self) -> None:
        self.next_result: Any = types.SimpleNamespace(
            header=["name", "score"],
            result_set=[["Python", 0.95], ["FalkorDB", 0.91]],
            statistics={},
        )
        self.results: list[Any] = []
        self.next_error: Exception | None = None
        self.queries: list[tuple[str, dict[str, Any] | None]] = []
        self.timeouts: list[int | None] = []

    async def query(
        self,
        cypher: str,
        params: dict[str, Any] | None = None,
        timeout: int | None = None,
    ) -> Any:
        self.queries.append((cypher, params))
        self.timeouts.append(timeout)
        if self.next_error is not None:
            raise self.next_error
        if self.results:
            return self.results.pop(0)
        return self.next_result

    async def ro_query(self, cypher: str, params: dict[str, Any] | None = None) -> Any:
        return await self.query(cypher, params)


class FakeFalkorDB:
    def __init__(self, kwargs: dict[str, Any]) -> None:
        self.kwargs = kwargs
        self.graph = FakeGraph()
        self.graph_name: str | None = None
        self.commands: list[tuple[Any, ...]] = []
        self.next_command_error: Exception | None = None
        self.closed = False

    def select_graph(self, graph_name: str) -> FakeGraph:
        self.graph_name = graph_name
        return self.graph

    async def execute_command(self, *args: Any) -> str:
        self.commands.append(args)
        if self.next_command_error is not None:
            raise self.next_command_error
        return "PENDING"

    async def aclose(self) -> None:
        self.closed = True


class FalkorEdge:
    """What the code under test did with the fake package during one test."""

    def __init__(self) -> None:
        self.builds: list[FakeFalkorDB] = []
        self.build_threads: list[int] = []
        self.entered = threading.Event()
        self.release = threading.Event()
        self.release.set()
        self.fail_next: Exception | None = None

    @property
    def last(self) -> FakeFalkorDB:
        assert self.builds, "no FalkorDB was built"
        return self.builds[-1]

    def stall(self) -> None:
        """Hold every later build until ``release`` is set, or for at most the bound."""
        self.release.clear()

    def build(self, **kwargs: Any) -> FakeFalkorDB:
        """Stands in for ``falkordb.asyncio.FalkorDB``."""
        self.build_threads.append(threading.get_ident())
        self.entered.set()
        self.release.wait(STALL_BOUND_SECONDS)
        if self.fail_next is not None:
            error, self.fail_next = self.fail_next, None
            raise error
        db = FakeFalkorDB(kwargs)
        self.builds.append(db)
        return db


def install(monkeypatch: pytest.MonkeyPatch) -> FalkorEdge:
    edge = FalkorEdge()
    package = types.ModuleType("falkordb")
    package_asyncio = types.ModuleType("falkordb.asyncio")
    monkeypatch.setattr(package_asyncio, "FalkorDB", edge.build, raising=False)
    monkeypatch.setitem(sys.modules, "falkordb", package)
    monkeypatch.setitem(sys.modules, "falkordb.asyncio", package_asyncio)
    return edge
