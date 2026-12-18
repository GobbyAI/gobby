"""The code-index graph's project namespaces, read by the daemon for maintenance.

Maintenance with no admitted project still has to find namespaces the hub no longer knows, so
the daemon reads them from the graph store itself rather than launching gcode without a project.
The read is label-anchored to the code-index node labels, so nodes other graphs keep in the same
store are never listed, and read-only, so it never creates the graph.
"""

from __future__ import annotations

import asyncio
import functools
import logging
from collections.abc import Awaitable, Callable
from typing import Any

from gobby.config.persistence import DatabasesConfig, is_falkordb_enabled

logger = logging.getLogger(__name__)

CODE_GRAPH_NAME = "gobby_code"
"""The code-index graph key. The Rust twin is ``gobby_core::config::CODE_GRAPH_NAME``."""

CODE_GRAPH_NODE_LABELS: tuple[str, ...] = (
    "CodeSymbol",
    "CodeFile",
    "CodeModule",
    "UnresolvedCallee",
    "ExternalSymbol",
)
"""Every code-index node label, matching ``NODE_LABELS`` in gcode's namespace clear."""

_QUERY_TIMEOUT_MS = 25_000
_SOCKET_TIMEOUT_SECONDS = 30.0
_CONNECT_TIMEOUT_SECONDS = 5.0

GraphNamespaceLister = Callable[[], Awaitable[list[str]]]

# Closes of stores whose listing was cancelled while they were built, held until they end.
_ABANDONED_CLOSES: set[asyncio.Task[Any]] = set()


def _build_store(build: Callable[[], Any]) -> Any:
    """The store client, or the error building it: a shield whose caller left logs a raise."""
    try:
        return build()
    except Exception as exc:
        return exc


def _close_abandoned_store(build: asyncio.Task[Any]) -> None:
    """Close the store a cancelled listing left building; a failed build has nothing to close."""
    if build.cancelled() or isinstance(store := build.result(), Exception):
        return
    closing = asyncio.ensure_future(store.aclose())
    _ABANDONED_CLOSES.add(closing)
    closing.add_done_callback(_abandoned_close_ended)


def _abandoned_close_ended(closing: asyncio.Task[Any]) -> None:
    _ABANDONED_CLOSES.discard(closing)
    if not closing.cancelled() and (error := closing.exception()) is not None:
        logger.debug("Closing an abandoned graph store client failed: %s", type(error).__name__)


async def list_graph_namespaces(
    *, host: str, port: int, password: str | None, graph_name: str = CODE_GRAPH_NAME
) -> list[str]:
    """The distinct project ids on code-index nodes in ``graph_name``, sorted.

    A store without the graph has no namespaces; the graph is not created. A value that is not
    a string is logged and skipped; connection and query failures raise.
    """
    from falkordb.asyncio import FalkorDB

    # The constructor sends a blocking INFO, so it runs in a thread, off the event loop.
    build = asyncio.create_task(
        asyncio.to_thread(
            _build_store,
            functools.partial(
                FalkorDB,
                host=host,
                port=port,
                password=password,
                socket_timeout=_SOCKET_TIMEOUT_SECONDS,
                socket_connect_timeout=_CONNECT_TIMEOUT_SECONDS,
            ),
        )
    )
    try:
        store = await asyncio.shield(build)
    except asyncio.CancelledError:
        build.add_done_callback(_close_abandoned_store)
        raise
    if isinstance(store, Exception):
        raise store
    project_ids: set[str] = set()
    try:
        if graph_name not in await store.list_graphs():
            return []
        graph = store.select_graph(graph_name)
        for label in CODE_GRAPH_NODE_LABELS:
            result = await graph.ro_query(
                f"MATCH (n:{label}) WHERE n.project IS NOT NULL RETURN DISTINCT n.project",
                timeout=_QUERY_TIMEOUT_MS,
            )
            for (project_id,) in result.result_set:
                if not isinstance(project_id, str):
                    logger.warning(
                        "Skipping graph namespace on %s that is not a string: %r",
                        label,
                        project_id,
                    )
                    continue
                project_ids.add(project_id)
    finally:
        await store.aclose()
    return sorted(project_ids)


def graph_namespace_lister(databases: DatabasesConfig) -> GraphNamespaceLister | None:
    """The configured graph store's namespace listing, or None when FalkorDB is off."""
    if not is_falkordb_enabled(databases):
        return None
    falkor = databases.falkordb
    return functools.partial(
        list_graph_namespaces, host=falkor.host, port=falkor.port, password=falkor.password
    )
