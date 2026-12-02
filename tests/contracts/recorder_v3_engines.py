"""The engines startup key at daemon start: one loopback LLM edge and run-unique stores per daemon.

A family whose manifest startup names ``engines`` gets, for each daemon it starts, a fresh run
token and its stores on the docker test stack (``recorder_v3_stores.run_stores``), embeddings at
the recorder's one loopback LLM edge, and the engine values written after the e2e seed
(``recorder_v3_stores.apply_engine_startup``). The edge is started on first use and serves every
daemon of the recording process, as the provider edge does; it stops when the process exits.
Every store a run was given is removed when the process exits, so no run leaves a Qdrant
collection or FalkorDB graph behind on the test stack; a store that cannot be removed is logged
with its run token, and the rest are still removed.
"""

from __future__ import annotations

import atexit
import logging
import threading
from collections.abc import Mapping, Sequence
from dataclasses import replace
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
    uses_vector_store,
)

# The embedding dimension of every engine family's daemon; the edge answers vectors of this size.
EDGE_EMBEDDING_DIM = 64
STORE_CLEANUP_TIMEOUT_SECONDS = 10.0
# Below the test stack Qdrant's idle close (about 4.8 s), so no request reuses a closed socket.
STORE_CLEANUP_KEEPALIVE_SECONDS = 2.0
logger = logging.getLogger(__name__)
_lock = threading.Lock()
_edge: LlmEdge | None = None
_stores: list[RunStores] = []
_cleanup_registered = False


def _register_cleanup() -> None:
    """Register the exit cleanup once; the caller holds the lock."""
    global _cleanup_registered
    if not _cleanup_registered:
        atexit.register(_shutdown)
        _cleanup_registered = True


def shared_edge() -> LlmEdge:
    """The recording process's loopback LLM edge, started on first use."""
    global _edge
    with _lock:
        if _edge is None:
            edge = LlmEdge(dim=EDGE_EMBEDDING_DIM)
            edge.start()
            _edge = edge
            _register_cleanup()
        return _edge


def issue_stores(switches: Mapping[str, bool]) -> RunStores:
    """Fresh run-unique stores, removed from the test stack when the process exits."""
    names = run_stores(new_run_token())
    has_qdrant = uses_vector_store(switches)
    has_graph = switches.get("graph", False)
    stores = replace(
        names,
        has_qdrant=has_qdrant,
        has_graph=has_graph,
    )
    with _lock:
        _stores.append(stores)
        _register_cleanup()
    return stores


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
    stores = issue_stores(switches)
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


def store_cleanup_client(qdrant_url: str) -> httpx.Client:
    """The HTTP client that removes a run's collections from the test stack's Qdrant."""
    return httpx.Client(
        base_url=qdrant_url,
        timeout=STORE_CLEANUP_TIMEOUT_SECONDS,
        limits=httpx.Limits(keepalive_expiry=STORE_CLEANUP_KEEPALIVE_SECONDS),
        trust_env=False,
    )


def remove_collections(stores: RunStores) -> None:
    """Drop the run's Qdrant collections from the test stack, if present."""
    with store_cleanup_client(stores.qdrant_url) as client:
        listing = client.get("/collections").raise_for_status()
        listed = listing.json().get("result", {}).get("collections", [])
        names = {str(item.get("name")) for item in listed}
        for name in sorted(names):
            if stores.token in name:
                client.delete(f"/collections/{name}").raise_for_status()


def remove_graph(stores: RunStores) -> None:
    """Drop the run's FalkorDB graph from the test stack, if present."""
    graphs = FalkorDB(
        host=stores.falkor_host, port=stores.falkor_port, password=falkor_test_password()
    )
    if stores.graph_name in graphs.list_graphs():
        graphs.select_graph(stores.graph_name).delete()


def remove_issued_stores(issued: Sequence[RunStores]) -> list[str]:
    """Remove each run's stores in turn and return the tokens whose removal failed.

    Each store of a run is removed on its own: a Qdrant failure is logged and the run's FalkorDB
    graph is still deleted. A failure is logged with the store, the run's token and graph name,
    and the remaining runs are still removed, so one unreachable store neither hides the others'
    errors nor leaves them behind. A run is returned once however many of its stores failed.
    """
    failed: list[str] = []
    for stores in issued:
        removals = (
            (stores.has_qdrant, "Qdrant collections", remove_collections),
            (stores.has_graph, "FalkorDB graph", remove_graph),
        )
        for enabled, store, remove in removals:
            if not enabled:
                continue
            try:
                remove(stores)
            except (httpx.HTTPError, OSError, ValueError, RedisError):
                logger.exception(
                    "could not remove the test-stack %s of run %s (graph %s); remove it by hand",
                    store,
                    stores.token,
                    stores.graph_name,
                )
                if stores.token not in failed:
                    failed.append(stores.token)
    return failed


def _shutdown() -> None:
    global _edge
    with _lock:
        edge, _edge = _edge, None
        issued, _stores[:] = list(_stores), []
    remove_issued_stores(issued)
    if edge is not None:
        edge.stop()
