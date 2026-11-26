"""Worker ops for the Rust-mode daemon lifecycle: the DAEMON BACK notice.

Each op races its work against the worker's shutdown request, so a SIGTERM frees the serial
facade's frame at once and Python's shutdown sequence keeps its whole budget. Domain imports
happen at call time inside each op.
"""

from __future__ import annotations

import asyncio
import logging
import math
from collections.abc import Coroutine
from typing import Any

__all__ = ["admit_managed_activation", "restart_notice", "restart_start_proof"]

logger = logging.getLogger(__name__)

# The Rust wait for a notice is 5 s; the op replies inside it.
NOTICE_CAP_SECONDS = 4.5
ABORTED: dict[str, bool] = {"aborted": True}


async def _until_shutdown[T](runner: object, work: Coroutine[Any, Any, T]) -> T | dict[str, bool]:
    """Run ``work`` until it finishes or ``runner``'s shutdown request is set, whichever is first.

    Once the request is set the work is cancelled and the op answers ``{"aborted": True}``.
    """
    from gobby.worker.stop import shutdown_requested_event

    stop = shutdown_requested_event(runner)
    if stop.is_set():
        work.close()
        return dict(ABORTED)
    work_task = asyncio.ensure_future(work)
    stop_task = asyncio.ensure_future(stop.wait())
    try:
        done, _ = await asyncio.wait({work_task, stop_task}, return_when=asyncio.FIRST_COMPLETED)
    except BaseException:
        work_task.cancel()
        stop_task.cancel()
        raise
    if work_task in done:
        stop_task.cancel()
        return work_task.result()
    work_task.cancel()
    return dict(ABORTED)


def _notice_budget(timeout_seconds: str) -> float:
    """The caller's budget in seconds, capped at ``NOTICE_CAP_SECONDS``."""
    budget = float(timeout_seconds)
    if not math.isfinite(budget) or budget <= 0:
        raise ValueError(f"timeout_seconds must be a positive number of seconds: {timeout_seconds}")
    return min(budget, NOTICE_CAP_SECONDS)


async def restart_notice(notice: str, timeout_seconds: str) -> dict[str, bool] | None:
    """Send DAEMON BACK through Python's mailbox within the caller's budget, capped at 4.5 s.

    ``timeout_seconds`` arrives as decimal text, because the worker decoders have no float
    spec. The decoder admits only ``notice == "back"``. A failed send is logged, never raised.
    """
    from gobby.sessions import daemon_notices
    from gobby.worker.gate import current_owner

    del notice
    budget = _notice_budget(timeout_seconds)
    runner = current_owner()

    async def send() -> None:
        try:
            await daemon_notices.send_daemon_notice(
                runner, daemon_notices.BACK_NOTICE, timeout_seconds=budget
            )
        except Exception as exc:
            logger.warning("restart notice failed: %s", exc)

    return await _until_shutdown(runner, send())


async def restart_start_proof(action: str, proof_id: str) -> dict[str, object]:
    """Begin Python's restart start proof as a worker task, or poll it. Not yet built."""
    del action, proof_id
    return {}


async def admit_managed_activation(
    method: str, raw_path: str, query_string: str, body: str, headers: str, budget_ms: int
) -> dict[str, object]:
    """Python's managed-activation admission for one restart-intent request. Not yet built."""
    del method, raw_path, query_string, body, headers, budget_ms
    return {"admitted": False}
