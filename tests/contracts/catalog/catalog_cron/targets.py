"""Replay targets for the catalog_cron in-process cases.

A case names its target by a short name. ``schedule_targets`` answers the targets of
``schedules.json``: each builds a ``CronJob`` from the case's plain JSON fields and evaluates its
schedule under the case's fixed instant. ``service_targets`` answers the targets of
``services.json``: each runs one storage-layer scenario on the given hub database, owns the
rows it creates and answers plain JSON with generated ids and timestamps replaced by stable
labels. ``record_family`` takes one mapping, so a recording passes the union of both.

Every scenario creates its own projects with fixed ids, scopes its reads to them and deletes
them, with every row that hangs off them, before it returns, so a case answers the same
whatever ran before it on the same database. A case that pins the host zone sets ``TZ`` for
the scenario only. An error keeps its type; its message keeps its first line with every id
the scenario created replaced by its label.
"""

from __future__ import annotations

import os
import uuid
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from datetime import UTC, datetime, timedelta
from functools import partial
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, Literal, cast

from fastapi import APIRouter, FastAPI
from fastapi.testclient import TestClient

from gobby.mcp_proxy.tools.cron import create_cron_registry
from gobby.scheduler import scheduler as scheduler_module
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronScheduler
from gobby.servers.routes.admin._lifecycle import register_lifecycle_routes
from gobby.servers.routes.cron import create_cron_router
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_display import default_cron_display_name
from gobby.storage.cron_job_policy import (
    CODEWIKI_NIGHTLY_JOB_PREFIX,
    REMOVED_AUTOMATION_JOB_NAMES,
)
from gobby.storage.cron_models import CronJob
from gobby.storage.cron_schedule import compute_next_run
from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.machine_id import require_machine_id
from tests.contracts.catalog.corpus import jsonable

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

VECTOR_CREATED_AT = datetime(2027, 1, 1, tzinfo=UTC)
LIST_CREATED_AT = datetime(2026, 6, 1, tzinfo=UTC)
ID_NAMESPACE = uuid.UUID("6f1d2c4e-3a5b-4c7d-8e9f-0a1b2c3d4e5f")
NAME_PREFIX = "catalog-cron-"
RUNTIME_LABEL = "<set at runtime>"
RUNTIME_FIELDS = frozenset(
    {"created_at", "updated_at", "triggered_at", "started_at", "completed_at", "last_run_at"}
)


def _fixed_id(label: str) -> str:
    return str(uuid.uuid5(ID_NAMESPACE, label))


def _next_run(
    *,
    schedule_type: Literal["cron", "interval", "once"],
    cron_expr: str | None = None,
    interval_seconds: int | None = None,
    run_at: str | None = None,
    timezone: str = "UTC",
    enabled: bool = True,
) -> datetime | None:
    """``compute_next_run`` for one job built from plain JSON fields."""
    job = CronJob(
        id=_fixed_id("schedule-vector"),
        project_id=_fixed_id("schedule-vector-project"),
        name=f"{NAME_PREFIX}schedule-vector",
        schedule_type=schedule_type,
        action_type="shell",
        action_config={},
        created_at=VECTOR_CREATED_AT,
        updated_at=VECTOR_CREATED_AT,
        cron_expr=cron_expr,
        interval_seconds=interval_seconds,
        run_at=datetime.fromisoformat(run_at) if run_at is not None else None,
        timezone=timezone,
        enabled=enabled,
    )
    return compute_next_run(job)


def schedule_targets() -> dict[str, Callable[..., Any]]:
    """The targets ``schedules.json`` names, keyed by target name."""
    return {"compute_next_run": _next_run}


class _Scenario:
    """One service scenario's rows and the labels its answer uses for their ids."""

    def __init__(self, db: HubDatabase) -> None:
        self.db = db
        self.storage = CronJobStorage(db)
        self.labels: dict[str, str] = {require_machine_id(): "machine:local"}
        self.projects: list[str] = []
        self.sessions: list[str] = []
        self.agent_runs: list[str] = []

    def project(self, label: str) -> str:
        project_id = _fixed_id(f"project:{label}")
        self.db.execute(
            "INSERT INTO projects (id, name) VALUES (%s, %s)",
            (project_id, f"{NAME_PREFIX}{label}"),
        )
        self.projects.append(project_id)
        self.labels[project_id] = f"project:{label}"
        return project_id

    def absent(self, label: str) -> str:
        """A fixed id that names no row, labelled ``label``."""
        row_id = _fixed_id(f"absent:{label}")
        self.labels[row_id] = label
        return row_id

    def job(self, label: str, project_id: str | None, **fields: Any) -> CronJob:
        name = fields.pop("name", f"{NAME_PREFIX}{label}")
        # A None project is passed through as is: the no-project case records what storage does.
        created = self.storage.create_job(project_id=cast(str, project_id), name=name, **fields)
        self.labels[created.id] = f"job:{label}"
        return created

    def agent_run(self, project_id: str, label: str) -> str:
        session_id = _fixed_id(f"session:{label}")
        run_id = _fixed_id(f"agent-run:{label}")
        machine_id = require_machine_id()
        self.db.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)"
            " VALUES (%s, %s, %s, 'codex', %s)",
            (session_id, f"{NAME_PREFIX}{label}", machine_id, project_id),
        )
        self.sessions.append(session_id)
        self.db.execute(
            "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt, status)"
            " VALUES (%s, %s, %s, 'codex', %s, 'running')",
            (run_id, session_id, machine_id, f"{NAME_PREFIX}{label}"),
        )
        self.agent_runs.append(run_id)
        self.labels[session_id] = f"session:{label}"
        self.labels[run_id] = f"agent-run:{label}"
        return run_id

    def label(self, value: Any) -> Any:
        """``value`` as plain JSON with every scenario id replaced by its label."""
        plain = jsonable(value)
        if isinstance(plain, dict):
            return {
                key: RUNTIME_LABEL
                if key in RUNTIME_FIELDS and item is not None
                else self.label(item)
                for key, item in plain.items()
            }
        if isinstance(plain, list):
            return [self.label(item) for item in plain]
        if isinstance(plain, str):
            if plain in self.labels:
                return self.labels[plain]
            for row_id, label in self.labels.items():
                plain = plain.replace(row_id, label)
        return plain

    def payload(self, job: CronJob | None) -> Any:
        return None if job is None else self.label(job.to_dict())

    def cleanup(self) -> None:
        for run_id in self.agent_runs:
            self.db.execute("DELETE FROM agent_runs WHERE id = %s", (run_id,))
        for session_id in self.sessions:
            self.db.execute("DELETE FROM sessions WHERE id = %s", (session_id,))
        for project_id in self.projects:
            self.db.execute("DELETE FROM cron_jobs WHERE project_id = %s", (project_id,))
            self.db.execute("DELETE FROM projects WHERE id = %s", (project_id,))


@contextmanager
def _host_timezone(host_tz: str | None) -> Iterator[None]:
    if host_tz is None:
        yield
        return
    previous = os.environ.get("TZ")
    os.environ["TZ"] = host_tz
    try:
        yield
    finally:
        if previous is None:
            os.environ.pop("TZ", None)
        else:
            os.environ["TZ"] = previous


def _scenario_target(
    body: Callable[..., Any], db: HubDatabase, *, host_tz: str | None = None, **kwargs: Any
) -> Any:
    """Run ``body`` in a fresh scenario on ``db``; its rows are removed before this returns."""
    scenario = _Scenario(db)
    try:
        with _host_timezone(host_tz):
            return body(scenario, **kwargs)
    except Exception as raised:
        text = str(raised)
        stable = scenario.label(text.splitlines()[0] if text else "")
        if stable == text:
            raise
        raise type(raised)(stable) from None
    finally:
        scenario.cleanup()


def _project_for_create(s: _Scenario, project: str) -> str | None:
    if project == "unknown":
        return s.absent("project:unknown")
    if project == "none":
        return None
    main = s.project("main")
    return s.project("explicit") if project == "explicit" else main


def _create(s: _Scenario, *, job: Mapping[str, Any], project: str = "main") -> Any:
    created = s.job("created", _project_for_create(s, project), **job)
    return {"job": s.payload(created), "stored": s.payload(s.storage.get_job(created.id))}


def _create_name_taken(s: _Scenario, *, job: Mapping[str, Any]) -> Any:
    first = s.job("first", s.project("first"), name=f"{NAME_PREFIX}shared-name", **job)
    second = s.job("second", s.project("second"), name=f"{NAME_PREFIX}shared-name", **job)
    return {"first": s.payload(first), "second": s.payload(second)}


def _update(
    s: _Scenario, *, job: Mapping[str, Any], update: Mapping[str, Any], is_system: bool = False
) -> Any:
    created = s.job("updated", s.project("main"), is_system=is_system, **job)
    before = s.payload(created)
    after = s.storage.update_job(created.id, **update)
    return {"before": before, "after": s.payload(after)}


def _toggle(s: _Scenario, *, job: Mapping[str, Any], times: int) -> Any:
    created = s.job("toggled", s.project("main"), **job)
    states = [{"enabled": created.enabled, "next_run_at": jsonable(created.next_run_at)}]
    for _ in range(times):
        toggled = s.storage.toggle_job(created.id)
        if toggled is None:
            raise LookupError("toggle_job lost the scenario's row")
        states.append({"enabled": toggled.enabled, "next_run_at": jsonable(toggled.next_run_at)})
    return {"states": states, "stored": s.payload(s.storage.get_job(created.id))}


def _delete(s: _Scenario, *, job: Mapping[str, Any] | None = None, is_system: bool = False) -> Any:
    if job is None:
        target = s.absent("job:missing")
    else:
        target = s.job("deleted", s.project("main"), is_system=is_system, **job).id
    deleted = s.storage.delete_job(target)
    return {"deleted": deleted, "stored": s.payload(s.storage.get_job(target))}


def _list_many(s: _Scenario, *, job: Mapping[str, Any], count: int) -> Any:
    project_id = s.project("main")
    for index in range(count):
        created = s.job(f"listed-{index:02d}", project_id, **job)
        s.db.execute(
            "UPDATE cron_jobs SET created_at = %s WHERE id = %s",
            (LIST_CREATED_AT + timedelta(seconds=index), created.id),
        )
    listed = s.storage.list_jobs(project_id=project_id)
    return {"count": len(listed), "jobs": [s.label(item.id) for item in listed]}


def _list_equal_created_at(s: _Scenario, *, job: Mapping[str, Any], count: int) -> Any:
    project_id = s.project("main")
    for index in range(count):
        created = s.job(f"tied-{index:02d}", project_id, **job)
        s.db.execute(
            "UPDATE cron_jobs SET created_at = %s WHERE id = %s", (LIST_CREATED_AT, created.id)
        )
    listed = s.storage.list_jobs(project_id=project_id)
    return {
        "count": len(listed),
        "jobs_sorted": sorted(s.label(item.id) for item in listed),
        "created_at_values": sorted({jsonable(item.created_at) for item in listed}),
    }


def _list_retired(s: _Scenario, *, job: Mapping[str, Any]) -> Any:
    project_id = s.project("main")
    s.job("kept", project_id, **job)
    s.job("removed-name", project_id, name=sorted(REMOVED_AUTOMATION_JOB_NAMES)[0], **job)
    s.job("retired-prefix", project_id, name=f"{CODEWIKI_NIGHTLY_JOB_PREFIX}{NAME_PREFIX}x", **job)
    answers = {}
    for exclude in (False, True):
        listed = s.storage.list_jobs(project_id=project_id, exclude_removed_automation=exclude)
        answers[f"exclude_removed_automation={exclude}"] = sorted(
            s.label(item.id) for item in listed
        )
    return answers


def _get(s: _Scenario, *, job_id: str | None = None) -> Any:
    target = job_id if job_id is not None else s.absent("job:missing")
    return s.payload(s.storage.get_job(target))


def _run_with_child(s: _Scenario, child: str) -> tuple[CronJob, str]:
    project_id = s.project("main")
    action = {"agent_run": "agent_spawn", "pipeline_execution": "pipeline"}[child]
    created = s.job(
        "with-run",
        project_id,
        schedule_type="cron",
        cron_expr="0 * * * *",
        action_type=action,
        action_config={},
    )
    run = s.storage.create_run(created.id)
    if run is None:
        raise LookupError("create_run refused the scenario's first run")
    s.labels[run.id] = "run:first"
    if child == "agent_run":
        child_id = s.agent_run(project_id, "child")
        s.storage.update_run(run.id, status="dispatched", agent_run_id=child_id)
    else:
        child_id = _fixed_id("pipeline-execution:child")
        s.labels[child_id] = "pipeline-execution:child"
        s.db.execute(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status)"
            " VALUES (%s, %s, %s, 'waiting_approval')",
            (child_id, f"{NAME_PREFIX}pipeline", project_id),
        )
        s.storage.update_run(run.id, status="dispatched", pipeline_execution_id=child_id)
    return created, run.id


def _runs_list(s: _Scenario, *, child: str) -> Any:
    created, _ = _run_with_child(s, child)
    return [s.label(run.to_dict()) for run in s.storage.list_runs(created.id)]


def _run_get(s: _Scenario) -> Any:
    _, run_id = _run_with_child(s, "pipeline_execution")
    found = s.storage.get_run(run_id)
    return {
        "found": None if found is None else s.label(found.to_dict()),
        "missing": s.storage.get_run(s.absent("run:missing")),
        "malformed": s.storage.get_run("not-a-run-id"),
    }


def _display_name(*, name: str, project_names: Mapping[str, str]) -> str | None:
    return default_cron_display_name(name, project_names)


SCENARIOS: dict[str, Callable[..., Any]] = {
    "create_job": _create,
    "create_job_name_taken": _create_name_taken,
    "update_job": _update,
    "toggle_job": _toggle,
    "delete_job": _delete,
    "list_jobs": _list_many,
    "list_jobs_equal_created_at": _list_equal_created_at,
    "list_jobs_retired": _list_retired,
    "get_job": _get,
    "list_runs": _runs_list,
    "get_run": _run_get,
}


def service_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The targets ``services.json`` names, each bound to ``db``, keyed by target name."""
    bound: dict[str, Callable[..., Any]] = {
        name: partial(_scenario_target, body, db) for name, body in SCENARIOS.items()
    }
    bound["default_cron_display_name"] = _display_name
    return bound


class _StandInRunner:
    """The runner attribute the protected-runs route reads, holding a scheduler or none."""

    def __init__(self, cron_scheduler: CronScheduler | None) -> None:
        self.cron_scheduler = cron_scheduler


class _StandInServer:
    """The server surface the protected-runs route and the cron router read."""

    def __init__(
        self, runner: _StandInRunner | None, storage: CronJobStorage | None = None
    ) -> None:
        self._runner = runner
        self.services = SimpleNamespace(cron_storage=storage, cron_scheduler=None)

    def get_runner(self) -> _StandInRunner | None:
        return self._runner

    async def run_db(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return func(*args, **kwargs)


def _answer(response: Any) -> dict[str, Any]:
    return {"status": response.status_code, "body": response.json()}


def _protected_runs_answer(server: _StandInServer) -> dict[str, Any]:
    router = APIRouter(prefix="/api/admin")
    register_lifecycle_routes(router, cast("HTTPServer", server))
    app = FastAPI()
    app.include_router(router)
    with TestClient(app) as client:
        return _answer(client.get("/api/admin/cron/protected-runs"))


def _no_bundle() -> Any:
    raise LookupError("the protected-runs read captures no runtime bundle")


def _protected_runs(s: _Scenario, *, runner: str, runs: Sequence[Mapping[str, Any]] = ()) -> Any:
    """The protected-runs route with no runner, no scheduler or this scheduler's own runs.

    Each run is ``{"label", "protected", "started_seconds_ago"}``: a running row of a job of its
    own, owned by this scheduler and started that many seconds before the case's fixed instant.
    """
    if runner == "none":
        return _protected_runs_answer(_StandInServer(None))
    if runner == "no_scheduler":
        return _protected_runs_answer(_StandInServer(_StandInRunner(None)))
    scheduler = CronScheduler(s.storage, CronExecutor(s.storage), capture_bundle=_no_bundle)
    owner = scheduler._scheduler_owner
    s.labels[owner] = "scheduler:own"
    project_id = s.project("main")
    # The scheduler module's own clock, which the case's fixed instant patches.
    instant: datetime = vars(scheduler_module)["utc_now"]()
    for run in runs:
        label = str(run["label"])
        config: dict[str, Any] = {"command": "printf", "args": ["ok"]}
        if run["protected"]:
            config["restart_protected"] = True
        job = s.job(
            label,
            project_id,
            schedule_type="cron",
            cron_expr="0 2 * * *",
            action_type="shell",
            action_config=config,
            timezone="UTC",
        )
        started = instant - timedelta(seconds=int(run["started_seconds_ago"]))
        run_id = _fixed_id(f"run:{label}")
        s.labels[run_id] = f"run:{label}"
        s.db.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, started_at,"
            " status, scheduler_owner, created_at)"
            " VALUES (%s, %s, %s, %s, %s, 'running', %s, %s)",
            (run_id, job.id, require_machine_id(), started, started, owner, started),
        )
    return s.label(_protected_runs_answer(_StandInServer(_StandInRunner(scheduler))))


def _run_now_without_scheduler(s: _Scenario) -> Any:
    """The run route on a daemon whose cron scheduler is not built."""
    job = s.job(
        "unscheduled",
        s.project("main"),
        schedule_type="cron",
        cron_expr="0 2 * * *",
        action_type="shell",
        action_config={"command": "printf"},
        timezone="UTC",
    )
    app = FastAPI()
    app.include_router(create_cron_router(cast("HTTPServer", _StandInServer(None, s.storage))))
    with TestClient(app) as client:
        return s.label(_answer(client.post(f"/api/cron/jobs/{job.id}/run")))


async def _run_tool_without_scheduler(db: HubDatabase, *, job_id: str) -> Any:
    """The run tool of a registry built with no cron scheduler."""
    registry = create_cron_registry(CronJobStorage(db), None)
    return await registry.call("run_cron_job", {"job_id": job_id})


ROUTE_SCENARIOS: dict[str, Callable[..., Any]] = {
    "protected_runs": _protected_runs,
    "run_now_without_scheduler": _run_now_without_scheduler,
}


def route_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The targets ``routes.json`` names, each bound to ``db``, keyed by target name."""
    bound: dict[str, Callable[..., Any]] = {
        name: partial(_scenario_target, body, db) for name, body in ROUTE_SCENARIOS.items()
    }
    bound["run_tool_without_scheduler"] = partial(_run_tool_without_scheduler, db)
    return bound
