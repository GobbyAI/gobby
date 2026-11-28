"""Periodic groups of the cron tick and cleanup loops, the cron startup reconcile op and the
manual-run gate it opens.

The group table is empty until the tick and cleanup loops are ported. The startup reconcile op
and the gate are signatures only: the op returns an empty output without touching the
database, and the gate refuses nothing.
"""

from __future__ import annotations

from dataclasses import dataclass

from gobby.worker.periodic.runtime import GroupDef

# Whether this worker process admits manual cron runs. Closed until this generation's cron
# startup reconcile commits.
_RECONCILED = False


@dataclass(frozen=True, slots=True)
class HeldRun:
    """An unlinked cron run the spawn-identity pre-pass held instead of linking."""

    cron_run_id: str
    reason: str
    candidates: tuple[str, ...]


@dataclass(frozen=True, slots=True)
class CronReconcileOutput:
    """What one cron startup reconcile did."""

    linked: int
    held: tuple[HeldRun, ...]
    interrupted: int
    requeued: int


async def startup_reconcile() -> CronReconcileOutput:
    """Reconcile this machine's active cron runs at startup. Not ported yet."""
    return CronReconcileOutput(linked=0, held=(), interrupted=0, requeued=0)


def manual_admission_open() -> bool:
    """Whether this process admits manual cron runs."""
    return _RECONCILED


def refuse_unless_reconciled() -> None:
    """Refuse a manual cron run in a worker process before its startup reconcile. Not
    ported yet."""


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    return ()
