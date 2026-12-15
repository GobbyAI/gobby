"""Cron ownership handoff before registration, reconciliation, and dispatch."""

from __future__ import annotations

import asyncio
from contextlib import AbstractContextManager
from datetime import UTC, datetime, timedelta
from types import SimpleNamespace
from typing import TYPE_CHECKING, cast
from unittest.mock import MagicMock

import pytest

from gobby.agents import workspace_backups
from gobby.code_index import nightly_repair, prune
from gobby.config.code_index import CodeIndexConfig
from gobby.config.cron import CronConfig
from gobby.config.persistence import MemoryDreamConfig
from gobby.config.sessions import FeedbackReviewConfig
from gobby.feedback import cron as feedback_cron
from gobby.memory.dream import cron as dream_cron
from gobby.projects import purge
from gobby.runner_init import cron as startup_cron
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronRunRejected, CronScheduler
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_models import CronJob
from gobby.storage.hub.protocol import CronRunAdmission
from gobby.worker import cron_actions, recovery
from gobby.worker.gate import _ACTIVE, PhaseGate, owner_scope
from tests.config_runtime_helpers import static_cron_capture

if TYPE_CHECKING:
    from gobby.config.app import DaemonConfig
    from gobby.runner import GobbyRunner
    from gobby.storage.hub.protocol import HubDatabase, LockTarget, Transaction

pytestmark = pytest.mark.unit

PROJECT_ID = "00000000-0000-0000-0000-000000000000"
MACHINE_ID = "21000000-0000-4000-8000-000000000003"
NATIVE = "synthetic:native-owner"
PYTHON = "synthetic:python-owner"
PURGE = "synthetic:purge-owner"
FEEDBACK = "synthetic:feedback-owner"
WORKSPACE = "synthetic:workspace-owner"


@pytest.fixture
def storage(temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch) -> CronJobStorage:
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE_ID)
    monkeypatch.setenv("TZ", "America/Chicago")
    return CronJobStorage(temp_db)


def _job(storage: CronJobStorage, name: str, handler: str, *, system: bool = False) -> CronJob:
    return storage.create_job(
        project_id=PROJECT_ID,
        name=name,
        schedule_type="cron",
        cron_expr="0 2 * * *",
        timezone="UTC",
        action_type="handler",
        action_config={"handler": handler},
        is_system=system,
    )


@pytest.fixture
def registrars(monkeypatch: pytest.MonkeyPatch) -> frozenset[str]:
    entries = (
        (purge, "PROJECT_PURGE_HANDLER_NAME", PURGE),
        (feedback_cron, "FEEDBACK_REVIEW_CRON_HANDLER", FEEDBACK),
        (workspace_backups, "WORKSPACE_CRON_HANDLER", WORKSPACE),
        (dream_cron, "MEMORY_DREAM_CRON_HANDLER", "synthetic:dream-owner"),
        (prune, "CODE_INDEX_PRUNE_HANDLER", "synthetic:prune-owner"),
        (nightly_repair, "CODE_INDEX_NIGHTLY_REPAIR_HANDLER", "synthetic:repair-owner"),
    )
    for module, attribute, handler in entries:
        monkeypatch.setattr(module, attribute, handler)
    return frozenset(handler for _, _, handler in entries)


def _start_cron(
    storage: CronJobStorage,
    monkeypatch: pytest.MonkeyPatch,
    owned: frozenset[str],
    *,
    worker_form: bool = True,
) -> tuple[SimpleNamespace, MagicMock, MagicMock]:
    executor = CronExecutor(storage=storage)
    register = MagicMock(wraps=executor.register_handler)
    monkeypatch.setattr(executor, "register_handler", register)
    mark = MagicMock(return_value=1)
    config = SimpleNamespace(
        cron=CronConfig(),
        code_index=CodeIndexConfig(),
        memory=SimpleNamespace(dream=MemoryDreamConfig()),
        session_feedback=SimpleNamespace(review=FeedbackReviewConfig()),
    )
    runner = SimpleNamespace(
        database=storage.db,
        db_executor=SimpleNamespace(run=None),
        config_runtime=SimpleNamespace(capture=static_cron_capture(config.cron)),
        agent_runner=None,
        pipeline_executor=None,
        session_manager=None,
        completion_registry=None,
        project_id=PROJECT_ID,
        project_write_fence=object(),
        git_manager=None,
        task_manager=None,
        memory_dream_coordinator=object(),
        code_indexer=object(),
        worker_form=worker_form,
        feedback_cron_executor=None,
        degraded_services=set(),
    )
    service = SimpleNamespace(store=SimpleNamespace(mark_running_interrupted=mark))
    service.config = config.session_feedback.review
    with monkeypatch.context() as scope:
        scope.setattr("gobby.scheduler.executor.CronExecutor", lambda **_: executor)
        scope.setattr("gobby.feedback.agent.FeedbackReviewerAgent", MagicMock())
        scope.setattr("gobby.feedback.service.FeedbackReviewService", lambda *_: service)
        scope.setattr("gobby.system_automation.SystemAutomationLoop", MagicMock())
        scope.setattr(startup_cron, "_init_pipeline_heartbeat", lambda _: None)
        gate = PhaseGate()
        gate.native_cron_handlers = owned
        token = _ACTIVE.set(gate)
        try:
            startup_cron.init_cron(cast("GobbyRunner", runner), cast("DaemonConfig", config))
        finally:
            _ACTIVE.reset(token)
    assert runner.cron_scheduler is not None
    return runner, register, mark


@pytest.mark.asyncio
async def test_native_init_leaves_stale_tz_row(
    storage: CronJobStorage, monkeypatch: pytest.MonkeyPatch, registrars: frozenset[str]
) -> None:
    owned = _job(storage, "synthetic-owned-stale", NATIVE, system=True)
    legacy = _job(storage, "synthetic-legacy-stale", PYTHON, system=True)
    _start_cron(storage, monkeypatch, frozenset({NATIVE}))
    repaired = storage.get_job(legacy.id)
    assert repaired is not None and repaired.timezone == "America/Chicago"
    after = storage.get_job(owned.id)
    assert after is not None
    assert (after.timezone, after.next_run_at, after.updated_at) == (
        owned.timezone,
        owned.next_run_at,
        owned.updated_at,
    )


@pytest.mark.asyncio
async def test_native_init_preserves_transferred_row_identity(
    storage: CronJobStorage, monkeypatch: pytest.MonkeyPatch, registrars: frozenset[str]
) -> None:
    row = _job(storage, workspace_backups.WORKSPACE_CRON_JOB_NAME, WORKSPACE, system=True)
    _, register, _ = _start_cron(storage, monkeypatch, frozenset({WORKSPACE}))
    assert (storage.get_job_by_name(row.name), WORKSPACE in _registered(register)) == (row, False)


@pytest.mark.asyncio
async def test_feedback_recovery_skips_transferred_registration_and_mark(
    storage: CronJobStorage, monkeypatch: pytest.MonkeyPatch, registrars: frozenset[str]
) -> None:
    runner, register, mark = _start_cron(storage, monkeypatch, frozenset({FEEDBACK}))
    with owner_scope(runner):
        interrupted = recovery.feedback_orphan_mark()
    assert (
        runner.feedback_cron_executor,
        interrupted,
        mark.call_count,
        FEEDBACK in _registered(register),
    ) == (None, 0, 0, False)


def _registered(register: MagicMock) -> set[str]:
    return {cast(str, call.args[0]) for call in register.call_args_list}


@pytest.mark.parametrize("existing", [False, True], ids=["absent", "stale"])
@pytest.mark.asyncio
async def test_native_init_skips_transferred_purge(
    storage: CronJobStorage,
    monkeypatch: pytest.MonkeyPatch,
    registrars: frozenset[str],
    existing: bool,
) -> None:
    name = purge.PROJECT_PURGE_JOB_NAME
    row = _job(storage, name, PURGE) if existing else None
    runner, register, _ = _start_cron(storage, monkeypatch, frozenset({PURGE}))
    assert isinstance(runner.project_purge_service, purge.ProjectPurgeService)
    assert (storage.get_job_by_name(name), PURGE in _registered(register)) == (row, False)


@pytest.mark.asyncio
async def test_native_init_registers_nothing_transferred(
    storage: CronJobStorage, monkeypatch: pytest.MonkeyPatch, registrars: frozenset[str]
) -> None:
    before = storage.list_jobs(is_system=True)
    writes = MagicMock()
    with monkeypatch.context() as scope:
        scope.setattr("gobby.storage.cron.CronJobStorage", lambda _: storage)
        for name in (
            "create_job",
            "update_job",
            "mark_as_system_job",
            "reconcile_system_job_definition",
            "reconcile_system_job_identity",
            "update_system_job_bookkeeping",
            "wake_system_job",
        ):
            write = MagicMock(wraps=getattr(storage, name))
            writes.attach_mock(write, name)
            scope.setattr(storage, name, write)
        _, register, _ = _start_cron(storage, scope, registrars, worker_form=False)
    observed = (_registered(register), storage.list_jobs(is_system=True), writes.mock_calls)
    _, control, _ = _start_cron(storage, monkeypatch, frozenset(), worker_form=False)
    assert _registered(control) == registrars
    assert observed == (set(), before, [])


@pytest.fixture
def scheduler(storage: CronJobStorage) -> CronScheduler:
    return CronScheduler(
        storage=storage,
        executor=CronExecutor(storage=storage),
        capture_bundle=static_cron_capture(CronConfig()),
        native_owned_handlers=frozenset({NATIVE}),
    )


def _transfer_before_admission(
    storage: CronJobStorage, job: CronJob, monkeypatch: pytest.MonkeyPatch
) -> None:
    open_transaction = storage.db.transaction_immediate
    transferred = False

    def transaction(lock: LockTarget) -> AbstractContextManager[Transaction]:
        nonlocal transferred
        if isinstance(lock, CronRunAdmission) and not transferred:
            transferred = True
            storage.update_job(job.id, action_config={"handler": NATIVE})
        return open_transaction(lock)

    monkeypatch.setattr(storage.db, "transaction_immediate", transaction)


def test_due_claim_refuses_handler_transferred_after_selection(
    storage: CronJobStorage, scheduler: CronScheduler, monkeypatch: pytest.MonkeyPatch
) -> None:
    job = _job(storage, "synthetic-transfer-due", PYTHON)
    selected = storage.update_job(job.id, next_run_at=datetime.now(UTC) - timedelta(minutes=5))
    assert selected is not None
    _transfer_before_admission(storage, selected, monkeypatch)

    run = scheduler._create_scheduled_run(selected, CronConfig())

    current = storage.get_job(job.id)
    assert current is not None and current.action_config["handler"] == NATIVE
    assert (run, current.next_run_at, storage.list_runs(job.id)) == (
        None,
        selected.next_run_at,
        [],
    )


@pytest.mark.asyncio
async def test_manual_admission_refuses_handler_transferred_after_selection(
    storage: CronJobStorage, scheduler: CronScheduler, monkeypatch: pytest.MonkeyPatch
) -> None:
    job = _job(storage, "synthetic-transfer-manual", PYTHON)
    _transfer_before_admission(storage, job, monkeypatch)

    code = None
    try:
        await scheduler.run_now(job.id)
    except CronRunRejected as refusal:
        code = refusal.code
    await asyncio.gather(*scheduler._active_tasks)

    current = storage.get_job(job.id)
    assert current is not None and current.action_config["handler"] == NATIVE
    assert (code, storage.list_runs(job.id)) == ("cron_job_native_owned", [])


@pytest.mark.asyncio
async def test_due_and_manual_cannot_claim_transferred_handler(
    storage: CronJobStorage, scheduler: CronScheduler, monkeypatch: pytest.MonkeyPatch
) -> None:
    native = _job(storage, "synthetic-due-native", NATIVE)
    python = _job(storage, "synthetic-due-python", PYTHON)
    calls: list[str] = []

    async def handle(job: CronJob) -> str:
        calls.append(job.id)
        return "dispatched"

    scheduler.executor.register_handler(NATIVE, handle)
    scheduler.executor.register_handler(PYTHON, handle)
    for job in (native, python):
        storage.update_job(job.id, next_run_at=datetime.now(UTC) - timedelta(minutes=5))
    claim = MagicMock(wraps=scheduler._create_scheduled_run)
    monkeypatch.setattr(scheduler, "_create_scheduled_run", claim)
    await scheduler._check_due_jobs(CronConfig())
    await asyncio.gather(*scheduler._active_tasks)
    assert len(storage.list_runs(python.id)) == 1
    assert python.id in calls
    due_claims = [call.args[0].id for call in claim.call_args_list]

    manual = _job(storage, "synthetic-manual-native", NATIVE)
    sweep_stale = MagicMock(return_value=0)
    sweep_orphaned = MagicMock(return_value=0)
    monkeypatch.setattr(scheduler, "_sweep_stale_running_runs", sweep_stale)
    monkeypatch.setattr(scheduler, "_sweep_orphaned_active_runs", sweep_orphaned)
    code = None
    try:
        await scheduler.run_now(manual.id)
    except CronRunRejected as refusal:
        code = refusal.code
    await asyncio.gather(*scheduler._active_tasks)
    assert (
        due_claims,
        storage.list_runs(native.id),
        code,
        sweep_stale.call_count,
        sweep_orphaned.call_count,
        storage.list_runs(manual.id),
        calls,
    ) == ([python.id], [], "cron_job_native_owned", 0, 0, [], [python.id])


@pytest.mark.asyncio
async def test_direct_worker_action_cannot_start_transferred_handler(
    storage: CronJobStorage, scheduler: CronScheduler
) -> None:
    calls: list[str] = []

    async def handle(job: CronJob) -> str:
        calls.append(job.id)
        return "dispatched"

    scheduler.executor.register_handler(NATIVE, handle)
    scheduler.executor.register_handler(PYTHON, handle)
    owner = SimpleNamespace(cron_scheduler=scheduler)
    observations = []
    for key in (PYTHON, NATIVE):
        job = _job(storage, key, key)
        run = storage.create_run(job.id, scheduler_owner=scheduler._scheduler_owner)
        assert run is not None
        claim = cron_actions.NativeCronClaim(
            run.id, job.project_id, run.machine_id, scheduler._scheduler_owner
        )
        with owner_scope(owner):
            cron_actions._start(claim, "handler", key)
            task = cron_actions._work(scheduler.executor, claim).task
            assert task is not None
            try:
                await task
                result = cron_actions.action_poll(claim=claim)
            finally:
                cron_actions.action_release(claim=claim)
        observations.append((job.id, result, storage.get_run(run.id) == run))
    (allowed, allowed_result, _), (_, refused_result, retained) = observations
    assert allowed_result["status"] == "completed"
    assert (refused_result["status"], refused_result["error"], retained, calls) == (
        "failed",
        "cron_job_native_owned",
        True,
        [allowed],
    )
