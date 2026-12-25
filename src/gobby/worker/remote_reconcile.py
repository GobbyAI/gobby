"""The worker op the native unhealthy-run sweep calls after each pass (#26965 A1).

Python's sweep runs the remote run reconcile at the end of the same pass, in its own try
(``agent_health.py``). Once the native sweep owns the step, it asks for that reconcile
through this one op, and the reconciler itself is unchanged.

The reconciler is reached through the owner's private monitor chain. That chain is
Python-only and is retired with the port.
"""

from __future__ import annotations

import logging

from gobby.worker.gate import current_owner

logger = logging.getLogger(__name__)


async def reconcile_remote_runs() -> dict[str, bool | int]:
    """Run the remote run reconcile once.

    Answers ``{"available": False}`` when the owner has no reconciler, and
    ``{"available": True, "cleaned": n}`` otherwise. A failed reconcile is logged, as
    Python's sweep logs it, and counts nothing. Called as a worker op, inside its owner
    scope, it never raises; outside one, ``current_owner`` raises ``RuntimeError``.
    """
    monitor = getattr(current_owner(), "agent_lifecycle_monitor", None)
    health = getattr(monitor, "_health_monitor", None)
    reconciler = getattr(health, "_remote_reconciler", None)
    if reconciler is None:
        return {"available": False}
    try:
        cleaned = int(await reconciler.reconcile())
    except Exception as error:
        # The failure's own text can quote a row, so only its type is logged.
        logger.warning("Remote run reconciliation failed: %s", type(error).__name__)
        cleaned = 0
    return {"available": True, "cleaned": cleaned}
