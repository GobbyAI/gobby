"""The engines startup key at daemon start: one loopback LLM edge and run-unique stores per daemon.

A family whose manifest startup names ``engines`` gets, for each daemon it starts, a fresh run
token and its stores on the docker test stack (``recorder_v3_stores.run_stores``), embeddings at
the recorder's one loopback LLM edge, and the engine values written after the e2e seed
(``recorder_v3_stores.apply_engine_startup``). The edge is started on first use and serves every
daemon of the recording process, as the provider edge does; it stops when the process exits.
Every store a run was given is removed when the process exits, so no run leaves a Qdrant
collection or FalkorDB graph behind on the test stack. A store that cannot be removed is named
on stderr with the error's class, so a leftover never goes unreported.
"""

from __future__ import annotations

import atexit
import sys
import threading
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import httpx
from falkordb import FalkorDB
from redis.exceptions import RedisError

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.llm_edge import LlmEdge
from tests.contracts.recorder_v3_stores import (
    ENGINES_KEY,
    RunStores,
    apply_engine_startup,
    engine_startup_entry,
    falkor_test_password,
    new_run_token,
    run_stores,
)

# The embedding dimension of every engine family's daemon; the edge answers vectors of this size.
EDGE_EMBEDDING_DIM = 64
STORE_CLEANUP_TIMEOUT_SECONDS = 10.0
_lock = threading.Lock()
_edge: LlmEdge | None = None
_stores: list[RunStores] = []


def shared_edge() -> LlmEdge:
    """The recording process's loopback LLM edge, started on first use."""
    global _edge
    with _lock:
        if _edge is None:
            edge = LlmEdge(dim=EDGE_EMBEDDING_DIM)
            edge.start()
            _edge = edge
            atexit.register(_shutdown)
        return _edge


def issued_stores() -> tuple[RunStores, ...]:
    """The stores issued to this process's daemons so far, in issue order."""
    with _lock:
        return tuple(_stores)


def apply_engines(
    switches: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
) -> RunStores:
    """Apply one daemon's ``engines`` switches on fresh run-unique stores, and return the stores."""
    edge = shared_edge()
    stores = run_stores(new_run_token())
    with _lock:
        _stores.append(stores)
    entry = engine_startup_entry(
        {ENGINES_KEY: dict(switches)},
        stores=stores,
        edge_base_url=edge.base_url,
        embedding_dim=EDGE_EMBEDDING_DIM,
    )
    apply_engine_startup(
        entry, database=database, home=home, project_root=project_root, machine_id=machine_id
    )
    return stores


def remove_stores(stores: RunStores) -> None:
    """Drop the run's Qdrant collections and FalkorDB graph from the test stack, if present."""
    with httpx.Client(base_url=stores.qdrant_url, timeout=STORE_CLEANUP_TIMEOUT_SECONDS) as client:
        listed = client.get("/collections").json().get("result", {}).get("collections", [])
        names = {str(item.get("name")) for item in listed}
        for name in sorted(names):
            if stores.token in name:
                client.delete(f"/collections/{name}").raise_for_status()
    graphs = FalkorDB(
        host=stores.falkor_host, port=stores.falkor_port, password=falkor_test_password()
    )
    if stores.graph_name in graphs.list_graphs():
        graphs.select_graph(stores.graph_name).delete()


def _shutdown() -> None:
    global _edge
    with _lock:
        edge, _edge = _edge, None
        issued, _stores[:] = list(_stores), []
    for stores in issued:
        try:
            remove_stores(stores)
        except (httpx.HTTPError, OSError, ValueError, RedisError) as error:
            print(
                f"run {stores.token}: its test-stack stores were not removed "
                f"({type(error).__name__})",
                file=sys.stderr,
            )
    if edge is not None:
        edge.stop()
