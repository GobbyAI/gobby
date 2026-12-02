"""The manual cron run gate in a worker process.

In a worker process the HTTP route and the MCP tool refuse a manual run with the retryable
``cron_reconciliation_pending`` until this generation's cron startup reconcile commits. A
refused call reads and writes nothing: no run row, nothing requeued, and a stale running row a
dead daemon left is not failed as stale. A process that serves no worker channel ignores the
gate. With the gate open, a manual run that meets the reconcile's admission key waits for it
and its run is never interrupted by that reconcile.

Every test runs on the isolated test hub through the real scheduler, route and tool.
"""

from __future__ import annotations

import asyncio
import os
import subprocess
import sys
import threading
from collections.abc import AsyncIterator, Callable, Iterator
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import AsyncMock, patch

import httpx
import pytest
from fastapi import FastAPI

import gobby
from gobby.config.cron import CronConfig
from gobby.mcp_proxy.tools.cron import create_cron_registry
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronRunRejected, CronScheduler
from gobby.servers.routes.cron import create_cron_router
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_models import CronJob, CronRun
from gobby.storage.hub.protocol import CronRunAdmission, HubDatabase
from gobby.worker import gate
from gobby.worker.gate import owner_scope
from gobby.worker.periodic import cron
from tests.config_runtime_helpers import static_cron_capture

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

pytestmark = pytest.mark.unit

PROJECT_ID = "00000000-0000-0000-0000-000000000000"
LOCAL_MACHINE_ID = "21000000-0000-4000-8000-000000000003"
PENDING = "cron_reconciliation_pending"
RETRY_AFTER_SECONDS = "5"
# How long a refused call may take: the gate answers before any database read.
REFUSAL_BOUND_SECONDS = 2.0
# How long a manual run is watched to show that it waits on the admission key.
WAIT_PROBE_SECONDS = 0.5
# The longest any blocked thread or task is given to finish once released.
RELEASE_BOUND_SECONDS = 15.0
# How long a test waits for the reconcile op to reach Python's pass.
ENTER_BOUND_SECONDS = 5.0
STALE_STARTED = timedelta(days=2)


@pytest.fixture(autouse=True)
def _local_machine_identity() -> Iterator[None]:
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        yield


@pytest.fixture(autouse=True)
def _gate_closed(monkeypatch: pytest.MonkeyPatch) -> None:
    """Each test starts as a new worker process does: the manual-run gate is closed."""
    monkeypatch.setattr(cron, "_RECONCILED", False)


@pytest.fixture
def in_worker() -> Iterator[None]:
    """This process serves a worker channel for the test."""
    gate.mark_in_worker()
    try:
        yield
    finally:
        gate.clear_in_worker()


@pytest.fixture
def storage(temp_db: HubDatabase) -> CronJobStorage:
    return CronJobStorage(temp_db)


@pytest.fixture
def scheduler(storage: CronJobStorage, monkeypatch: pytest.MonkeyPatch) -> CronScheduler:
    """The scheduler a worker retains, whose executor completes each run it is given."""
    executor = CronExecutor(storage=storage)

    def complete(job: CronJob, run: CronRun) -> CronRun:
        return storage.update_run(run.id, status="completed", completed_at=datetime.now(UTC)) or run

    monkeypatch.setattr(executor, "execute", AsyncMock(side_effect=complete))
    return CronScheduler(
        storage=storage,
        executor=executor,
        capture_bundle=static_cron_capture(CronConfig(max_concurrent_jobs=5)),
    )


@pytest.fixture
async def client(
    temp_db: HubDatabase, storage: CronJobStorage, scheduler: CronScheduler
) -> AsyncIterator[httpx.AsyncClient]:
    """The cron HTTP routes over the test hub, with ``scheduler`` as the server's scheduler."""

    async def run_db(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return await asyncio.to_thread(func, *args, **kwargs)

    server = SimpleNamespace(
        services=SimpleNamespace(cron_scheduler=scheduler, cron_storage=storage, database=temp_db),
        run_db=run_db,
    )
    app = FastAPI()
    app.include_router(create_cron_router(cast("HTTPServer", server)))
    transport = httpx.ASGITransport(app=app)
    async with httpx.AsyncClient(transport=transport, base_url="http://cron.test") as http:
        yield http
    await _settle(scheduler)


async def _settle(scheduler: CronScheduler) -> None:
    """Await every run task the scheduler started."""
    if scheduler._active_tasks:
        await asyncio.wait_for(
            asyncio.gather(*list(scheduler._active_tasks), return_exceptions=True),
            RELEASE_BOUND_SECONDS,
        )


def _tool(storage: CronJobStorage, scheduler: CronScheduler) -> Callable[..., Any]:
    tool = create_cron_registry(storage, scheduler).get_tool("run_cron_job")
    assert tool is not None, "the cron registry has its manual run tool"
    return tool


def _owner(scheduler: CronScheduler) -> SimpleNamespace:
    """The worker owner, holding the scheduler where the runner holds it."""
    return SimpleNamespace(cron_scheduler=scheduler)


def _job(storage: CronJobStorage, name: str) -> CronJob:
    job = storage.create_job(
        project_id=PROJECT_ID,
        name=name,
        schedule_type="interval",
        action_type="handler",
        action_config={"handler": "synthetic.manual"},
        interval_seconds=3600,
    )
    storage.update_job(job.id, next_run_at=datetime.now(UTC) + timedelta(days=1))
    refreshed = storage.get_job(job.id)
    assert refreshed is not None
    return refreshed


def _stale_running_run(storage: CronJobStorage, job: CronJob) -> CronRun:
    """A run a dead daemon left running on this machine, long past the stale timeout."""
    run = storage.create_run(job.id)
    assert run is not None
    storage.update_run(run.id, status="running", started_at=datetime.now(UTC) - STALE_STARTED)
    refreshed = storage.get_run(run.id)
    assert refreshed is not None
    return refreshed


def _cron_rows(db: HubDatabase) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Every cron run and cron job row, each in id order."""
    runs = [dict(row) for row in db.fetchall("SELECT * FROM cron_runs ORDER BY id")]
    jobs = [dict(row) for row in db.fetchall("SELECT * FROM cron_jobs ORDER BY id")]
    return runs, jobs


def _assert_refused_detail(response: httpx.Response) -> None:
    assert response.status_code == 503, response.text
    assert response.headers.get("retry-after") == RETRY_AFTER_SECONDS
    detail = response.json()["detail"]
    assert detail["code"] == PENDING
    assert detail["retryable"] is True


def _assert_refused_result(result: dict[str, Any]) -> None:
    assert result["success"] is False, result
    assert result["error_code"] == PENDING
    assert result["retryable"] is True


async def test_the_gate_refuses_in_a_worker_until_reconciled_and_python_mode_ignores_it() -> None:
    cron.refuse_unless_reconciled()

    gate.mark_in_worker()
    try:
        with pytest.raises(CronRunRejected) as refused:
            cron.refuse_unless_reconciled()
    finally:
        gate.clear_in_worker()

    assert refused.value.code == PENDING
    assert "startup reconciliation" in str(refused.value)
    assert cron.manual_admission_open() is False


@pytest.mark.usefixtures("in_worker")
async def test_the_route_refuses_retryable_and_reads_and_writes_nothing(
    temp_db: HubDatabase,
    storage: CronJobStorage,
    client: httpx.AsyncClient,
) -> None:
    job = _job(storage, "synthetic-route-refused")
    stale = _stale_running_run(storage, job)
    before = _cron_rows(temp_db)

    response = await client.post(f"/api/cron/jobs/{job.id}/run")

    _assert_refused_detail(response)
    assert _cron_rows(temp_db) == before
    refreshed = storage.get_run(stale.id)
    assert refreshed is not None
    assert (refreshed.status, refreshed.error, refreshed.completed_at) == ("running", None, None)


@pytest.mark.usefixtures("in_worker")
async def test_the_tool_refuses_retryable_and_reads_and_writes_nothing(
    temp_db: HubDatabase,
    storage: CronJobStorage,
    scheduler: CronScheduler,
) -> None:
    job = _job(storage, "synthetic-tool-refused")
    stale = _stale_running_run(storage, job)
    before = _cron_rows(temp_db)

    result = await _tool(storage, scheduler)(job.id)

    _assert_refused_result(result)
    assert _cron_rows(temp_db) == before
    refreshed = storage.get_run(stale.id)
    assert refreshed is not None
    assert (refreshed.status, refreshed.error, refreshed.completed_at) == ("running", None, None)


@pytest.mark.usefixtures("in_worker")
async def test_a_manual_run_is_admitted_once_the_reconcile_op_succeeds(
    storage: CronJobStorage,
    scheduler: CronScheduler,
    client: httpx.AsyncClient,
) -> None:
    route_job = _job(storage, "synthetic-route-admitted")
    tool_job = _job(storage, "synthetic-tool-admitted")
    refused = await client.post(f"/api/cron/jobs/{route_job.id}/run")

    with owner_scope(_owner(scheduler)):
        await cron.startup_reconcile()
    response = await client.post(f"/api/cron/jobs/{route_job.id}/run")
    result = await _tool(storage, scheduler)(tool_job.id)
    await _settle(scheduler)

    _assert_refused_detail(refused)
    assert cron.manual_admission_open() is True
    assert response.status_code == 200, response.text
    assert response.json()["run"]["cron_job_id"] == route_job.id
    assert result["success"] is True, result
    assert len(storage.list_runs(route_job.id, limit=10)) == 1
    assert len(storage.list_runs(tool_job.id, limit=10)) == 1


@pytest.mark.usefixtures("in_worker")
async def test_a_withheld_reconcile_leaves_the_gate_closed_with_zero_cron_delta(
    temp_db: HubDatabase,
    storage: CronJobStorage,
    scheduler: CronScheduler,
    client: httpx.AsyncClient,
) -> None:
    """The op is never called: nothing about cron changes and both entries keep refusing."""
    job = _job(storage, "synthetic-withheld")
    _stale_running_run(storage, job)
    before = _cron_rows(temp_db)

    response = await client.post(f"/api/cron/jobs/{job.id}/run")
    result = await _tool(storage, scheduler)(job.id)

    _assert_refused_detail(response)
    _assert_refused_result(result)
    assert cron.manual_admission_open() is False
    assert _cron_rows(temp_db) == before


@pytest.mark.usefixtures("in_worker")
async def test_a_failed_reconcile_leaves_the_gate_closed_and_commits_nothing(
    temp_db: HubDatabase,
    storage: CronJobStorage,
    scheduler: CronScheduler,
    client: httpx.AsyncClient,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    job = _job(storage, "synthetic-failed-reconcile")
    _stale_running_run(storage, job)
    before = _cron_rows(temp_db)

    def failing_reconcile(machine_id: str) -> dict[str, int]:
        raise RuntimeError("synthetic reconcile failure")

    monkeypatch.setattr(storage, "reconcile_interrupted_runs", failing_reconcile)
    with owner_scope(_owner(scheduler)), pytest.raises(RuntimeError, match="synthetic"):
        await cron.startup_reconcile()
    response = await client.post(f"/api/cron/jobs/{job.id}/run")
    result = await _tool(storage, scheduler)(job.id)

    assert cron.manual_admission_open() is False
    _assert_refused_detail(response)
    _assert_refused_result(result)
    assert _cron_rows(temp_db) == before


def test_a_fresh_worker_process_starts_with_the_gate_closed() -> None:
    """A replacement worker is a new process; nothing it inherits opens the gate."""
    code = (
        "from gobby.scheduler.scheduler import CronRunRejected\n"
        "from gobby.worker import gate\n"
        "from gobby.worker.periodic import cron\n"
        "gate.mark_in_worker()\n"
        "try:\n"
        "    cron.refuse_unless_reconciled()\n"
        "except CronRunRejected as exc:\n"
        "    print(exc.code)\n"
        "else:\n"
        "    print('admitted')\n"
    )
    src = Path(gobby.__file__).resolve().parents[1]
    env = {**os.environ, "PYTHONPATH": str(src)}
    completed = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        env=env,
        timeout=120,
        check=False,
    )

    assert completed.returncode == 0, completed.stderr
    assert completed.stdout.strip() == PENDING


class _AdmissionKeyHolder:
    """Holds the cron admission key from another connection until released."""

    def __init__(self, db: HubDatabase) -> None:
        self._db = db
        self.held = threading.Event()
        self.release = threading.Event()
        self._thread = threading.Thread(target=self._hold, daemon=True)

    def _hold(self) -> None:
        with self._db.transaction_immediate(lock=CronRunAdmission()):
            self.held.set()
            self.release.wait(RELEASE_BOUND_SECONDS)

    def __enter__(self) -> _AdmissionKeyHolder:
        self._thread.start()
        assert self.held.wait(RELEASE_BOUND_SECONDS), "the admission key was taken"
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.release.set()
        self._thread.join(RELEASE_BOUND_SECONDS)


@pytest.mark.usefixtures("in_worker")
async def test_in_a_worker_an_interleaved_manual_run_is_refused_at_once_with_no_row(
    temp_db: HubDatabase,
    storage: CronJobStorage,
    scheduler: CronScheduler,
) -> None:
    """While the admission key is held, the closed gate answers without waiting on it."""
    job = _job(storage, "synthetic-interleaved-refused")
    before = _cron_rows(temp_db)
    tool = _tool(storage, scheduler)

    with _AdmissionKeyHolder(temp_db):
        call = asyncio.ensure_future(tool(job.id))
        done, _ = await asyncio.wait({call}, timeout=REFUSAL_BOUND_SECONDS)
        rows_while_held = _cron_rows(temp_db)
    result = await asyncio.wait_for(call, RELEASE_BOUND_SECONDS)
    await _settle(scheduler)

    assert call in done, "the gate refused without waiting on the admission key"
    _assert_refused_result(result)
    assert rows_while_held == before
    assert _cron_rows(temp_db) == before


async def test_with_the_gate_open_an_interleaved_manual_run_waits_and_is_never_interrupted(
    storage: CronJobStorage,
    scheduler: CronScheduler,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The reconcile holds the admission key across its passes; a manual run sent meanwhile
    waits, then admits one run that the reconcile never interrupts."""
    job = _job(storage, "synthetic-interleaved-admitted")
    entered = threading.Event()
    release = threading.Event()
    reconcile = storage.reconcile_interrupted_runs

    def paused_reconcile(machine_id: str) -> dict[str, int]:
        entered.set()
        release.wait(RELEASE_BOUND_SECONDS)
        return reconcile(machine_id)

    monkeypatch.setattr(storage, "reconcile_interrupted_runs", paused_reconcile)
    tool = _tool(storage, scheduler)
    with owner_scope(_owner(scheduler)):
        op = asyncio.ensure_future(cron.startup_reconcile())
    manual: asyncio.Future[dict[str, Any]] | None = None
    try:
        reached = await asyncio.to_thread(entered.wait, ENTER_BOUND_SECONDS)
        manual = asyncio.ensure_future(tool(job.id))
        done, _ = await asyncio.wait({manual}, timeout=WAIT_PROBE_SECONDS)
    finally:
        release.set()
        pending = [task for task in (op, manual) if task is not None]
        await asyncio.wait_for(
            asyncio.gather(*pending, return_exceptions=True), RELEASE_BOUND_SECONDS
        )
        await _settle(scheduler)

    assert reached, "the reconcile reached Python's pass while holding the admission key"
    assert manual is not None
    assert manual not in done, "the manual run waited on the admission key"
    result = manual.result()
    assert result["success"] is True, result
    runs = storage.list_runs(job.id, limit=10)
    assert len(runs) == 1
    assert runs[0].id == result["run"]["id"]
    assert runs[0].status != "interrupted"
