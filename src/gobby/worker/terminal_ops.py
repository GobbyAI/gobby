"""Terminal lifecycle ops a worker serves to the native terminal WebSocket family.

The native family validates the request, checks machine ownership, answers the client and
publishes the terminal events, so neither op publishes one. Every domain module is imported
at call time, so importing this module loads no other gobby module.
"""

from __future__ import annotations

import asyncio
import logging
from typing import Any

logger = logging.getLogger(__name__)


def _runner() -> Any:
    from gobby.worker.gate import current_owner

    return current_owner()


async def spawn_web_terminal(
    project_id: str,
    rows: int,
    cols: int,
    cwd: Any,
    command: tuple[str, ...],
    terminal_theme: dict[str, object] | None,
) -> dict[str, Any]:
    """Spawn a terminal that belongs to no session."""
    from gobby.terminals.lifetime import NATIVE_FIRST_BACKEND
    from gobby.terminals.web_spawn import spawn_web_terminal as spawn

    runner = _runner()
    try:
        runtime = runner.terminal_runtime_registry.resolve(NATIVE_FIRST_BACKEND)
    except Exception as exc:
        return {
            "success": False,
            "terminal_id": None,
            "error": "runtime_unavailable",
            "error_detail": str(exc) or "terminal runtime unavailable",
        }
    result = await spawn(
        manager=runner.terminal_manager,
        runtime=runtime,
        project_id=project_id,
        session_id=None,
        rows=rows,
        cols=cols,
        cwd=cwd,
        command=list(command),
        terminal_theme=terminal_theme,
    )
    if not result.success:
        logger.warning(
            "terminal spawn failed (backend=%s, terminal=%s): %s",
            runtime.backend,
            result.terminal_id,
            result.error,
        )
    return {
        "success": result.success,
        "terminal_id": result.terminal_id,
        "error": result.error,
        "error_detail": result.error_detail,
    }


async def terminate_terminal(terminal_id: str) -> dict[str, Any]:
    """Kill a terminal. ``error`` is the failure the client is told."""
    from gobby.terminals.termination import kill_terminal

    runner = _runner()
    manager = runner.terminal_manager
    row = await asyncio.to_thread(manager.get, terminal_id)
    if row is None:
        return {"killed": False, "error": None}
    try:
        settled = await kill_terminal(manager, runner.terminal_runtime_registry, row)
    except Exception as exc:
        logger.warning("terminal kill failed for %s", terminal_id, exc_info=True)
        return {"killed": False, "error": str(exc) or type(exc).__name__}
    return {"killed": settled is not None, "error": None}
