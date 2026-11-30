"""Periodic groups of the cron tick and cleanup loops, the cron startup reconcile op and the
manual-run gate it opens.

The two groups are one iteration each of ``CronScheduler._check_loop`` and ``_cleanup_loop``
on the runner's retained scheduler, whose executor is the runner's too. Each loop body runs
in one ``try`` that logs and survives any failure, so a step never fails its attempt.

``cron.startup_reconcile`` is the worker's form of the scheduler's startup reconcile. It runs
in one transaction under the global cron admission key, so no tick or manual admission lands
between its passes. A spawn-identity pre-pass goes first: an unlinked pending or running
agent spawn row on this machine is linked to the one verified active agent run launched
under its cron session, or held as failed when its candidates cannot be verified. Python's
unchanged reconcile then marks linked rows dispatched and interrupts and requeues the rest.

The manual-run gate is closed in a new worker process. Only a committed startup reconcile
opens it, and a process that serves no worker channel ignores it.
"""

from __future__ import annotations

import logging
from dataclasses import dataclass
from typing import Any, cast

from gobby.config.cron import CronConfig
from gobby.scheduler.scheduler import CronRunRejected, CronRunRejectionCode, CronScheduler
from gobby.storage.agents import ACTIVE_AGENT_RUN_STATUSES
from gobby.storage.hub.protocol import CronRunAdmission, HubDatabase
from gobby.worker.gate import current_owner, in_worker
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import FixedDelay, Immediate

logger = logging.getLogger(__name__)

TICK_GROUP = "cron-tick"
CLEANUP_GROUP = "cron-cleanup"
# _cleanup_loop's fixed interval, which it also sleeps before its first pass.
CLEANUP_INTERVAL_MS = 6 * 3600 * 1000

HELD_ERROR_PREFIX = "cron_spawn_identity_held"
# The reason a row with more than one active candidate is held with.
AMBIGUOUS = "ambiguous"

# Whether this worker process admits manual cron runs. Closed until this generation's cron
# startup reconcile commits.
_RECONCILED = False

RECONCILIATION_PENDING = "cron_reconciliation_pending"
# How long a refused manual run is told to wait before it retries.
RETRY_AFTER_SECONDS = 5


class CronReconciliationPending(CronRunRejected):
    """A manual cron run refused in a worker process before its cron startup reconcile.

    It is retryable: the reconcile runs once in each worker generation's recovery order.
    """

    def __init__(self) -> None:
        # The scheduler's refusal codes are a closed Literal of its own refusals, and the
        # scheduler module stays unedited because it hosts the cron loop bodies the groups run.
        # This code is the worker's, so the cast widens that set on purpose. Callers tell this
        # refusal apart by its type, which they catch before CronRunRejected, never by its code.
        super().__init__(
            cast(CronRunRejectionCode, RECONCILIATION_PENDING),
            "Manual cron runs wait for this worker's cron startup reconciliation",
        )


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


def manual_admission_open() -> bool:
    """Whether this process admits manual cron runs."""
    return _RECONCILED


def refuse_unless_reconciled() -> None:
    """Refuse a manual cron run in a worker process whose cron startup reconcile has not
    committed. It reads and writes nothing, so a refusal never waits on the database.

    The HTTP route and the MCP tool call it first, before ``CronScheduler.run_now``. A process
    that serves no worker channel is never refused."""
    if in_worker() and not _RECONCILED:
        raise CronReconciliationPending()


# The startup reconcile.

# One row per unlinked active agent spawn run on this machine, joined to each active agent run
# under its cron session and that run's terminal. A row with no candidate has NULL candidate
# columns.
_CANDIDATES_SQL = """
SELECT cr.id::text AS cron_run_id,
       ar.id::text AS agent_run_id,
       ar.terminal_id::text AS terminal_id,
       COALESCE(ar.resume_metadata_json -> 'reconciliation_pending' = 'true'::jsonb, FALSE)
           AS fenced,
       t.id::text AS terminal_row,
       t.agent_run_id::text AS terminal_agent_run_id,
       t.machine_id::text AS terminal_machine_id,
       t.state AS terminal_state,
       t.project_id::text AS terminal_project_id,
       cj.project_id::text AS project_id
  FROM cron_runs cr
  JOIN cron_jobs cj ON cj.id = cr.cron_job_id
  LEFT JOIN sessions s
    ON s.external_id = 'cron-' || cj.id::text || '-' || cr.id::text || '-agent-spawn'
   AND s.source = 'cron'
   AND s.project_id = cj.project_id
   AND s.machine_id = cr.machine_id
  LEFT JOIN agent_runs ar
    ON ar.parent_session_id = s.id
   AND ar.status = ANY(%s)
  LEFT JOIN terminals t ON t.id = ar.terminal_id
 WHERE cr.machine_id = %s
   AND cr.status IN ('pending', 'running')
   AND cr.agent_run_id IS NULL
   AND cj.action_type = 'agent_spawn'
 ORDER BY cr.id, ar.id
"""

_LINK_SQL = """
UPDATE cron_runs
   SET agent_run_id = %s
 WHERE id = %s
   AND status IN ('pending', 'running')
   AND agent_run_id IS NULL
"""

_HOLD_SQL = """
UPDATE cron_runs
   SET status = 'failed',
       completed_at = COALESCE(completed_at, NOW()),
       error = %s
 WHERE id = %s
   AND status IN ('pending', 'running')
   AND agent_run_id IS NULL
"""


def _unverified_reason(candidate: dict[str, Any], machine_id: str) -> str | None:
    """Why ``candidate`` cannot be linked, or ``None`` when it is verified: its terminal is
    recorded, exists, is bound to no other run, lives on this machine in the job's project and
    is pending or live, and the run is not fenced for reconciliation."""
    if candidate["terminal_id"] is None:
        return "no_terminal"
    if candidate["terminal_row"] is None:
        return "terminal_missing"
    if candidate["fenced"]:
        return "reconciliation_pending"
    if candidate["terminal_agent_run_id"] not in (None, candidate["agent_run_id"]):
        return "terminal_bound_to_another_run"
    if candidate["terminal_machine_id"] != machine_id:
        return "terminal_on_another_machine"
    if candidate["terminal_project_id"] not in (None, candidate["project_id"]):
        return "terminal_in_another_project"
    if candidate["terminal_state"] not in ("pending", "live"):
        return f"terminal_{candidate['terminal_state']}"
    return None


def _spawn_identity_pre_pass(db: HubDatabase, machine_id: str) -> tuple[int, tuple[HeldRun, ...]]:
    """Link or hold each unlinked active agent spawn row that has a candidate. A row with no
    active candidate is left to Python's reconcile. Returns the linked count and the holds."""
    rows = db.fetchall(_CANDIDATES_SQL, (list(ACTIVE_AGENT_RUN_STATUSES), machine_id))
    by_run: dict[str, list[dict[str, Any]]] = {}
    for row in rows:
        candidates = by_run.setdefault(str(row["cron_run_id"]), [])
        if row["agent_run_id"] is not None:
            candidates.append(dict(row))
    linked = 0
    held: list[HeldRun] = []
    for cron_run_id, candidates in by_run.items():
        if not candidates:
            continue
        ids = tuple(str(candidate["agent_run_id"]) for candidate in candidates)
        reason = AMBIGUOUS if len(candidates) > 1 else _unverified_reason(candidates[0], machine_id)
        if reason is None:
            db.execute(_LINK_SQL, (ids[0], cron_run_id))
            linked += 1
            continue
        error = f"{HELD_ERROR_PREFIX}:{reason}:{','.join(ids)}"
        db.execute(_HOLD_SQL, (error, cron_run_id))
        held.append(HeldRun(cron_run_id=cron_run_id, reason=reason, candidates=ids))
    return linked, tuple(held)


def _reconcile(scheduler: CronScheduler) -> CronReconcileOutput:
    """The pre-pass and Python's reconcile, committed as one unit under the admission key."""
    storage = scheduler.storage
    machine_id = scheduler._machine_id
    with storage.db.transaction_immediate(lock=CronRunAdmission()):
        linked, held = _spawn_identity_pre_pass(storage.db, machine_id)
        result = storage.reconcile_interrupted_runs(machine_id)
    for run in held:
        logger.warning(
            "Cron run %s held at startup reconcile: %s (candidates %s)",
            run.cron_run_id,
            run.reason,
            ", ".join(run.candidates),
        )
    if linked or held or result["dispatched"] or result["interrupted"]:
        logger.info(
            "Reconciled cron runs at worker startup: linked=%s held=%s dispatched=%s "
            "interrupted=%s requeued=%s",
            linked,
            len(held),
            result["dispatched"],
            result["interrupted"],
            result["requeued"],
        )
    return CronReconcileOutput(
        linked=linked,
        held=held,
        interrupted=result["interrupted"],
        requeued=result["requeued"],
    )


def _retained_scheduler(owner: object) -> CronScheduler | None:
    scheduler = getattr(owner, "cron_scheduler", None)
    return scheduler if isinstance(scheduler, CronScheduler) else None


async def startup_reconcile() -> CronReconcileOutput:
    """Reconcile this machine's active cron runs at startup, then open the manual-run gate.

    The whole op runs in one thread through the scheduler's database runner, because its
    transaction holds the admission key across both passes. The gate opens only once that
    transaction committed; a failure leaves it closed and commits nothing.
    """
    global _RECONCILED
    scheduler = _retained_scheduler(current_owner())
    if scheduler is None:
        raise RuntimeError("no cron scheduler is retained in this worker")
    output: CronReconcileOutput = await scheduler._run_db(_reconcile, scheduler)
    _RECONCILED = True
    return output


# The tick and cleanup groups.


def _as_config(captured: object) -> CronConfig:
    if not isinstance(captured, CronConfig):
        raise TypeError(f"cron capture has type {type(captured).__name__}")
    return captured


class _Cron:
    """The groups' steps, bound to the runner's retained ``CronScheduler``."""

    def __init__(self, scheduler: CronScheduler) -> None:
        self._scheduler = scheduler

    async def capture(self) -> CronConfig:
        """The loops' per-iteration config read."""
        return self._scheduler._capture_config()

    @staticmethod
    def tick_delay_ms(captured: object) -> int:
        return round(_as_config(captured).check_interval_seconds * 1000)

    async def check_due_jobs(self, context: StepContext) -> None:
        """One pass of ``_check_loop``. Its run tasks stay on the scheduler, as the loop's do."""
        config = _as_config(context.capture)
        try:
            if config.enabled:
                await self._scheduler._check_due_jobs(config)
        except Exception as e:
            logger.exception("Cron check loop error: %s", e)

    async def run_history_cleanup(self, context: StepContext) -> None:
        """One pass of ``_cleanup_loop`` after its sleep."""
        config = _as_config(context.capture)
        scheduler = self._scheduler
        try:
            deleted = 0
            if config.enabled:
                deleted = await scheduler._run_db(
                    scheduler.storage.cleanup_old_runs, config.cleanup_after_days
                )
            if deleted > 0:
                logger.info("Cleaned up %s old cron runs", deleted)
        except Exception as e:
            logger.exception("Cron cleanup error: %s", e)


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances.

    With no retained scheduler, as when its construction failed, the runner starts no cron
    loop, so neither group is built.
    """
    scheduler = _retained_scheduler(owner)
    if scheduler is None:
        return ()
    cron = _Cron(scheduler)
    return (
        GroupDef(
            name=TICK_GROUP,
            steps=(StepDef(name="check-due-jobs", body=cron.check_due_jobs),),
            first_run=Immediate(),
            capture=cron.capture,
            next_delay_ms=cron.tick_delay_ms,
        ),
        GroupDef(
            name=CLEANUP_GROUP,
            steps=(StepDef(name="run-history-cleanup", body=cron.run_history_cleanup),),
            first_run=FixedDelay(CLEANUP_INTERVAL_MS),
            capture=cron.capture,
            next_delay_ms=lambda _captured: CLEANUP_INTERVAL_MS,
        ),
    )
