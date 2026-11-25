"""Service start ops a worker serves to the native start list.

Each start op reads its runner from the worker owner context and starts one entry of the
compiled worker start list (``tests/contracts/worker_start_list.json``) by calling the
Python function that starts it in Python mode. Every domain module is imported at call
time inside the op that uses it, so importing this module loads no other gobby module.

An op returns ``{"entry": <id>, "ran": <bool>, "result": <value>}``.
"""

from __future__ import annotations

from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

if TYPE_CHECKING:
    import uvicorn

# The bound on the message processor's start, as activate() bounds it in Python mode.
PROCESSOR_START_TIMEOUT_SECONDS = 4.5


def _not_run(entry: str) -> dict[str, Any]:
    return {"entry": entry, "ran": False, "result": None}


async def start_message_processor() -> dict[str, Any]:
    """Admit and start the current message processor on the owner loop."""
    return _not_run("message_processor")


async def start_owner_loop_bindings() -> dict[str, Any]:
    """Bind the owner loop fields and the loop-owned dispatch services."""
    return _not_run("owner_loop_bindings")


async def start_coordination_waits() -> dict[str, Any]:
    """Build and start the coordination wait service."""
    return _not_run("coordination_waits")


async def start_http_serve(*, lifespan: tuple[str, ...]) -> dict[str, Any]:
    """Store the lifespan start list, then serve HTTP until the listener is bound."""
    return _not_run("http_serve")


async def start_web_chat_runtime() -> dict[str, Any]:
    """Start the daemon-owned web chat runtime."""
    return _not_run("web_chat_runtime")


async def start_generation_endpoint_health() -> dict[str, Any]:
    """Start the generation endpoint health task."""
    return _not_run("generation_endpoint_health")


async def start_terminal_host() -> dict[str, Any]:
    """Adopt or spawn the terminal host."""
    return _not_run("terminal_host")


async def start_websocket_server() -> dict[str, Any]:
    """Start the WebSocket server task."""
    return _not_run("websocket_server")


async def start_mcp_connections() -> dict[str, Any]:
    """Connect the configured MCP servers."""
    return _not_run("mcp_connections")


async def start_code_index_bm25() -> dict[str, Any]:
    """Repair the code index BM25 projection; the result says whether it is ready."""
    return _not_run("code_index_bm25")


async def start_embedding_check() -> dict[str, Any]:
    """Check the embedding service."""
    return _not_run("embedding_check")


async def start_expansion_cleanup() -> dict[str, Any]:
    """Clean up stale expansion runs."""
    return _not_run("expansion_cleanup")


async def start_vector_store() -> dict[str, Any]:
    """Initialize the vector store."""
    return _not_run("vector_store")


async def start_code_index_tasks(*, bm25_ready: bool) -> dict[str, Any]:
    """Start the code index tasks when the BM25 projection is ready."""
    return _not_run("code_index_tasks")


async def start_ui_development_server() -> dict[str, Any]:
    """Start the UI development server when it is enabled."""
    return _not_run("ui_development_server")


async def start_transcript_pool_prewarm() -> dict[str, Any]:
    """Prewarm the transcript evidence pool."""
    return _not_run("transcript_pool_prewarm")


async def start_startup_ready() -> dict[str, Any]:
    """Mark startup ready."""
    return _not_run("startup_ready")


async def communications_start() -> None:
    """Hold inbound communications, then start the communications manager."""


def communications_inbound_open() -> None:
    """Open inbound communications held since communications_start."""


def build_worker_server(runner: Any) -> uvicorn.Server:
    """Build the worker's uvicorn server as run_daemon builds it."""
    return cast("uvicorn.Server", SimpleNamespace(capture_signals=None, config=None, started=False))
