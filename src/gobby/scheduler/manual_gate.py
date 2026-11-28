"""The manual cron-run gate as the two callers of ``CronScheduler.run_now`` reach it.

The HTTP route and the MCP tool call ``refuse_unless_reconciled`` first. A process that serves
no worker channel is never refused and loads no worker module beyond the stdlib-only gate. A
worker process defers to the flag of ``gobby.worker.periodic.cron``, which only a committed
cron startup reconcile opens.
"""

from __future__ import annotations

from typing import cast

from gobby.scheduler.scheduler import CronRunRejected, CronRunRejectionCode

RECONCILIATION_PENDING = "cron_reconciliation_pending"
# How long a refused manual run is told to wait before it retries.
RETRY_AFTER_SECONDS = 5


class CronReconciliationPending(CronRunRejected):
    """A manual cron run refused in a worker process before its cron startup reconcile.

    It is retryable: the reconcile runs once in each worker generation's recovery order.
    """

    def __init__(self) -> None:
        # The scheduler's code type names its own refusals; this one is the worker's.
        super().__init__(
            cast(CronRunRejectionCode, RECONCILIATION_PENDING),
            "Manual cron runs wait for this worker's cron startup reconciliation",
        )


def refuse_unless_reconciled() -> None:
    """Raise ``CronReconciliationPending`` in a worker process whose cron startup reconcile
    has not committed. It reads and writes nothing, so a refusal never waits on the database.

    Both imports are at call time, so an unmarked process loads only the gate.
    """
    from gobby.worker.gate import in_worker

    if not in_worker():
        return
    from gobby.worker.periodic.cron import refuse_unless_reconciled as refuse

    refuse()
