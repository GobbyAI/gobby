"""The catalog_cron lifecycle admission and upkeep scenarios, driven through the scheduler.

The scheduler reads due jobs through a storage that answers only the scenario's own projects,
so a heartbeat dispatches nothing another row owns. Scenarios whose answer depends on time run
at the case's fixed instant and seed their timestamps from that instant; the others seed from
the wall clock and answer only what holds whatever second they run in. Race scenarios answer
the invariant (how many runs and executions were admitted), never which path won.
"""

from __future__ import annotations

import asyncio
import dataclasses
import threading
from collections.abc import Mapping, Sequence
from datetime import UTC, datetime, timedelta
from typing import Any, cast

from gobby.config.cron import CronConfig
from gobby.scheduler import scheduler as scheduler_module
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronRunRejected, CronScheduler
from gobby.storage import cron_children, cron_runs
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_job_policy import CODEWIKI_NIGHTLY_JOB_PREFIX
from gobby.storage.cron_models import CronJob, CronRun
from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.machine_id import require_machine_id
from tests.config_runtime_helpers import static_cron_capture
from tests.contracts.catalog.catalog_cron.lifecycle_scenario import Lifecycle, log_subprocess
from tests.contracts.catalog.catalog_cron.targets import NAME_PREFIX

SHELL_OK = {"command": "printf", "args": ["catalog cron output"]}
DUE_OFFSET = timedelta(seconds=60)
RACE_WAIT_SECONDS = 5.0


class _ScopedStorage(CronJobStorage):
    """Cron storage whose due-job read answers only the scenario's projects."""

    def __init__(self, db: HubDatabase, projects: Sequence[str]) -> None:
        super().__init__(db)
        self._projects = projects

    def get_due_jobs(self) -> list[CronJob]:
        return [job for job in super().get_due_jobs() if job.project_id in self._projects]


class _HoldingExecutor:
    """An executor that holds every admitted run until released, then completes it."""

    def __init__(self, storage: CronJobStorage) -> None:
        self._storage = storage
        self.release = asyncio.Event()
        self.executed = 0

    async def execute(self, job: CronJob, run: CronRun) -> CronRun:
        self.executed += 1
        await self.release.wait()
        done = self._storage.update_run(run.id, status="completed", completed_at=datetime.now(UTC))
        return done or run

    async def shutdown(self) -> None:
        return None

    def reap_finished_cron_sessions(self, machine_id: str) -> int:
        return 0

    def action_timeout_seconds(self, job: CronJob) -> float:
        return 1440.0


def _scheduler(
    s: Lifecycle, config: CronConfig, executor: Any | None = None
) -> tuple[CronScheduler, CronJobStorage]:
    storage = _ScopedStorage(s.db, s.projects)
    built = CronScheduler(
        storage,
        cast(CronExecutor, executor) if executor is not None else CronExecutor(storage),
        capture_bundle=static_cron_capture(config),
    )
    s.labels[built._scheduler_owner] = "scheduler:own"
    return built, storage


async def _drain(scheduler: CronScheduler) -> None:
    while scheduler._active_tasks:
        await asyncio.gather(*list(scheduler._active_tasks), return_exceptions=True)
    background: set[asyncio.Task[None]] = getattr(scheduler.executor, "_background_tasks", set())
    while background:
        await asyncio.gather(*list(background), return_exceptions=True)


def _job_state(s: Lifecycle, job: CronJob, due_at: datetime | None = None) -> dict[str, Any]:
    stored = s.storage.get_job(job.id)
    if stored is None:
        return {"stored": None}
    state: dict[str, Any] = {
        "enabled": stored.enabled,
        "last_status": stored.last_status,
        "consecutive_failures": stored.consecutive_failures,
        "next_run_at_is_null": stored.next_run_at is None,
    }
    if due_at is not None and stored.next_run_at is not None:
        state["next_run_at_after_due"] = stored.next_run_at > due_at
    return state


def _set_due(
    s: Lifecycle, job: CronJob, due_at: datetime, *, failures: int = 0, last_run: Any = None
) -> None:
    s.db.execute(
        "UPDATE cron_jobs SET next_run_at = %s, consecutive_failures = %s, last_run_at = %s"
        " WHERE id = %s",
        (due_at, failures, last_run, job.id),
    )


async def run_now(s: Lifecycle, *, mode: str, max_concurrent: int = 5) -> Any:
    """``run_now`` for an ``admitted``, ``already_running``, ``max_concurrent``, ``retired``
    or ``missing`` job."""
    log_subprocess(s)
    config = CronConfig(max_concurrent_jobs=max_concurrent)
    scheduler, _ = _scheduler(s, config)
    name = f"{CODEWIKI_NIGHTLY_JOB_PREFIX}{NAME_PREFIX}retired" if mode == "retired" else None
    fields = {"name": name} if name is not None else {}
    job = s.cron_job("manual", "shell", SHELL_OK, **fields)
    if mode == "already_running":
        s.run(job, "active")
    if mode == "max_concurrent":
        s.run(s.cron_job("busy", "shell", SHELL_OK), "busy")
    target = s.absent("job:missing") if mode == "missing" else job.id
    returned: Any = None
    rejected: Any = None
    try:
        returned = await scheduler.run_now(target)
    except CronRunRejected as refused:
        rejected = {"code": refused.code, "message": str(refused)}
    await _drain(scheduler)
    return {
        "returned": None if returned is None else returned.to_dict(),
        "rejected": rejected,
        "runs": s.runs_of(job),
        "job": _job_state(s, job),
    }


async def scheduled(
    s: Lifecycle,
    *,
    schedule: str = "cron",
    failures: int = 0,
    last_run_seconds_ago: int | None = None,
    busy_slot: bool = False,
    max_concurrent: int = 5,
    stale_expectation: bool = False,
) -> Any:
    """One heartbeat over a job due a minute ago, or a claim with a stale expectation."""
    log_subprocess(s)
    config = CronConfig(max_concurrent_jobs=max_concurrent)
    scheduler, storage = _scheduler(s, config)
    now = datetime.now(UTC)
    due_at = now - DUE_OFFSET
    if schedule == "once":
        job = s.cron_job(
            "due",
            "shell",
            SHELL_OK,
            schedule_type="once",
            cron_expr=None,
            run_at=(now + timedelta(days=1)).isoformat(),
        )
        s.db.execute("UPDATE cron_jobs SET run_at = %s WHERE id = %s", (due_at, job.id))
    else:
        job = s.cron_job("due", "shell", SHELL_OK)
    last_run = (
        None if last_run_seconds_ago is None else now - timedelta(seconds=last_run_seconds_ago)
    )
    _set_due(s, job, due_at, failures=failures, last_run=last_run)
    if busy_slot:
        busy = s.cron_job("busy", "shell", SHELL_OK, enabled=False)
        s.seed_run(busy, "busy", "running", at=now)
    outcome: dict[str, Any] = {}
    if stale_expectation:
        current = storage.get_job(job.id)
        if current is None or current.next_run_at is None:
            raise LookupError("the scenario's due job lost its schedule")
        stale = dataclasses.replace(current, next_run_at=current.next_run_at - DUE_OFFSET)
        claimed = await scheduler._run_db(scheduler._create_scheduled_run, stale, config)
        outcome["claimed_run"] = None if claimed is None else claimed.to_dict()
    else:
        await scheduler._check_due_jobs(config)
        await _drain(scheduler)
    outcome["runs"] = s.runs_of(job)
    outcome["job"] = _job_state(s, job, due_at)
    return outcome


async def _wait_executed(executor: _HoldingExecutor, count: int) -> None:
    deadline = asyncio.get_running_loop().time() + RACE_WAIT_SECONDS
    while executor.executed < count:
        if asyncio.get_running_loop().time() > deadline:
            raise TimeoutError(f"{count} admitted execution(s) did not start")
        await asyncio.sleep(0.01)


async def race_heartbeat_and_run_now(s: Lifecycle) -> Any:
    """A heartbeat and ``run_now`` admit the same due job at once: exactly one run."""
    config = CronConfig()
    holding = _HoldingExecutor(s.storage)
    scheduler, storage = _scheduler(s, config, holding)
    job = s.cron_job("raced", "shell", SHELL_OK)
    _set_due(s, job, datetime.now(UTC) - DUE_OFFSET)
    barrier = threading.Barrier(2)
    scheduled_create = scheduler._create_scheduled_run
    manual_create = storage.create_run_if_admitted

    def racing_scheduled(raced: CronJob, current: CronConfig) -> CronRun | None:
        barrier.wait(timeout=2)
        return scheduled_create(raced, current)

    def racing_manual(cron_job_id: str, **kwargs: Any) -> Any:
        barrier.wait(timeout=2)
        return manual_create(cron_job_id, **kwargs)

    s.patch(scheduler, "_create_scheduled_run", racing_scheduled)
    s.patch(storage, "create_run_if_admitted", racing_manual)
    try:
        _, manual = await asyncio.gather(
            scheduler._check_due_jobs(config), scheduler.run_now(job.id)
        )
        await _wait_executed(holding, 1)
    finally:
        holding.release.set()
        await _drain(scheduler)
    runs = storage.list_runs(job.id)
    return {
        "runs": len(runs),
        "executions": holding.executed,
        "manual_answer_is_the_run": manual is None or [manual.id] == [run.id for run in runs],
    }


async def race_heartbeat_capacity(s: Lifecycle) -> Any:
    """A manual run takes the last slot while a heartbeat waits to admit: the heartbeat stops."""
    config = CronConfig(max_concurrent_jobs=1)
    holding = _HoldingExecutor(s.storage)
    scheduler, storage = _scheduler(s, config, holding)
    due_job = s.cron_job("scheduled", "shell", SHELL_OK)
    manual_job = s.cron_job("manual", "shell", SHELL_OK)
    _set_due(s, due_job, datetime.now(UTC) - DUE_OFFSET)
    ready = threading.Event()
    release = threading.Event()
    scheduled_create = scheduler._create_scheduled_run

    def delayed_scheduled(raced: CronJob, current: CronConfig) -> CronRun | None:
        ready.set()
        if not release.wait(timeout=5):
            raise TimeoutError("the manual admission did not finish")
        return scheduled_create(raced, current)

    s.patch(scheduler, "_create_scheduled_run", delayed_scheduled)
    heartbeat = asyncio.create_task(scheduler._check_due_jobs(config))
    try:
        if not await asyncio.to_thread(ready.wait, 5):
            raise TimeoutError("the heartbeat did not reach its admission")
        manual = await scheduler.run_now(manual_job.id)
        release.set()
        await heartbeat
        await _wait_executed(holding, 1)
        running = storage.count_running(require_machine_id())
    finally:
        release.set()
        holding.release.set()
        await heartbeat
        await _drain(scheduler)
    return {
        "manual_admitted": manual is not None,
        "scheduled_runs": len(storage.list_runs(due_job.id)),
        "manual_runs": len(storage.list_runs(manual_job.id)),
        "executions": holding.executed,
        "running_while_held": running,
    }


def _instant(module: Any) -> datetime:
    """The case's fixed instant, read through the module clock it patches."""
    clock: Any = vars(module)["utc_now"]
    return cast(datetime, clock())


async def startup_reconcile(s: Lifecycle, *, jobs: Sequence[Mapping[str, Any]]) -> Any:
    """Startup reconciliation over active runs this machine left behind.

    Each job is ``{"label", "status", "next_run_in_seconds"?, "enabled"?}``: one run of that
    status, its job scheduled that many seconds after the case's fixed instant.
    """
    instant = _instant(cron_children)
    seeded = []
    for spec in jobs:
        label = str(spec["label"])
        job = s.cron_job(label, "shell", SHELL_OK)
        if "next_run_in_seconds" in spec:
            next_run = instant + timedelta(seconds=int(spec["next_run_in_seconds"]))
            s.db.execute(
                "UPDATE cron_jobs SET next_run_at = %s, enabled = %s WHERE id = %s",
                (next_run, bool(spec.get("enabled", True)), job.id),
            )
        status = str(spec["status"])
        s.seed_run(job, label, status, at=instant - DUE_OFFSET, started=status == "running")
        seeded.append(job)
    result = s.storage.reconcile_interrupted_runs(require_machine_id())
    jobs_after = {}
    for job in seeded:
        stored = s.storage.get_job(job.id)
        jobs_after[s.labels[job.id]] = None if stored is None else stored.next_run_at
    return {
        "result": result,
        "runs": [run for job in seeded for run in s.runs_of(job)],
        "next_run_at": jobs_after,
    }


async def sweep_orphans(s: Lifecycle) -> Any:
    """The orphan sweep over this scheduler's active runs, one tracked and one foreign."""
    scheduler, _ = _scheduler(s, CronConfig())
    now = datetime.now(UTC)
    owner = scheduler._scheduler_owner
    orphan = s.seed_run(
        s.cron_job("orphan", "shell", SHELL_OK), "orphan", "running", at=now, owner=owner
    )
    tracked = s.seed_run(
        s.cron_job("tracked", "shell", SHELL_OK), "tracked", "running", at=now, owner=owner
    )
    foreign = s.seed_run(s.cron_job("foreign", "shell", SHELL_OK), "foreign", "running", at=now)
    scheduler._active_run_ids.add(tracked)
    swept = scheduler._sweep_orphaned_active_runs()
    return {"swept": swept, "runs": [s.stored_run(run) for run in (orphan, tracked, foreign)]}


async def sweep_stale(s: Lifecycle, *, started_seconds_ago: int) -> Any:
    """The stale sweep at the case's fixed instant over one running run."""
    config = CronConfig()
    scheduler, _ = _scheduler(s, config)
    instant = _instant(cron_runs)
    job = s.cron_job("stale", "shell", SHELL_OK)
    run_id = s.seed_run(
        job, "stale", "running", at=instant - timedelta(seconds=started_seconds_ago)
    )
    swept = scheduler._sweep_stale_running_runs(config)
    return {
        "stale_run_timeout_seconds": config.stale_run_timeout_seconds,
        "swept": swept,
        "run": s.stored_run(run_id),
    }


async def protected_leases(s: Lifecycle, *, runs: Sequence[Mapping[str, Any]]) -> Any:
    """This scheduler's restart leases at the case's fixed instant.

    Each run is ``{"label", "config", "started_seconds_ago"}``: a running row of a shell job
    whose action config adds ``config``, started that long before the instant.
    """
    scheduler, _ = _scheduler(s, CronConfig())
    instant = _instant(scheduler_module)
    flags = {}
    for spec in runs:
        label = str(spec["label"])
        job = s.cron_job(label, "shell", {**SHELL_OK, **spec["config"]})
        flags[f"job:{label}"] = job.restart_protected
        started = instant - timedelta(seconds=int(spec["started_seconds_ago"]))
        s.seed_run(job, label, "running", at=started, owner=scheduler._scheduler_owner)
    return {"restart_protected": flags, "protected_runs": scheduler.list_protected_runs()}


async def cleanup_runs(s: Lifecycle, *, days: int, runs: Sequence[Mapping[str, Any]]) -> Any:
    """``cleanup_old_runs(days)`` at the case's fixed instant.

    Each run is ``{"label", "status", "age_days"}``.
    """
    instant = _instant(cron_runs)
    job = s.cron_job("history", "shell", SHELL_OK)
    for spec in runs:
        at = instant - timedelta(days=float(spec["age_days"]))
        s.seed_run(job, str(spec["label"]), str(spec["status"]), at=at)
    deleted = s.storage.cleanup_old_runs(days)
    return {"deleted": deleted, "kept": sorted(s.label(run["id"]) for run in s.runs_of(job))}
