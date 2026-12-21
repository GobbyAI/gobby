"""The worker op the native unhealthy-run sweep calls after each pass (#26965 A1).

Python's sweep runs the remote run reconcile at the end of the same pass, in its own try
(``agent_health.py``). Once the native sweep owns the step, it asks for that reconcile
through this one op, and the reconciler itself is unchanged.

The reconciler is reached through the owner's private monitor chain. That chain is
Python-only and is retired with the port.
"""

from __future__ import annotations


async def reconcile_remote_runs() -> dict[str, bool | int]:
    """Run the remote run reconcile once.

    Answers ``{"available": False}`` when the owner has no reconciler, and
    ``{"available": True, "cleaned": n}`` otherwise. A failed reconcile is logged, as
    Python's sweep logs it, and counts nothing. It never raises.
    """
    raise NotImplementedError("GREEN 5140")
