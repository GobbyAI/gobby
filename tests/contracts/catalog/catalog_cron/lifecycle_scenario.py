"""The scenario and dispatch boundary doubles the catalog_cron lifecycle targets share.

A ``Lifecycle`` scenario owns the rows it seeds and every row the code under test creates for
them (cron sessions, agent runs, pipeline executions), and removes them before its target
returns. Each double appends one effect ``{"op": <name>, ...}`` per boundary call, with the
JSON-safe arguments it saw, in call order; ``run_scenario`` answers ``{"outcome", "effects"}``
with every scenario id, and every id generated at runtime, replaced by a stable label.
"""

from __future__ import annotations

import asyncio
import re
from collections.abc import Awaitable, Callable, Mapping
from contextlib import ExitStack
from datetime import datetime
from enum import Enum
from types import SimpleNamespace
from typing import Any
from unittest import mock

from gobby.agents import readiness
from gobby.storage.cron_models import CronJob, CronRun
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager, system_session_id
from gobby.utils import spawn
from gobby.utils.machine_id import require_machine_id
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.pipeline_state import ApprovalRequired, ExecutionStatus, StepStatus
from tests.contracts.catalog.catalog_cron.targets import (
    NAME_PREFIX,
    RUNTIME_FIELDS,
    RUNTIME_LABEL,
    _fixed_id,
    _Scenario,
)
from tests.contracts.catalog.corpus import jsonable

UUID_PATTERN = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
CHECKOUT_PATH = "/srv/catalog-cron/checkout"
PIPELINE_NAME = f"{NAME_PREFIX}pipeline"
HANDLER_NAME = f"{NAME_PREFIX}handler"
SPAWN_ERROR = "catalog spawn refused"
PIPELINE_ERROR = "catalog pipeline step failed"
REGISTER_ERROR = "catalog session store refused the cron session"


class Lifecycle(_Scenario):
    """One lifecycle scenario: its rows, its patches and the effects its doubles saw."""

    def __init__(self, db: HubDatabase) -> None:
        super().__init__(db)
        self.effects: list[dict[str, Any]] = []
        self.stack = ExitStack()
        self.generated = 0
        self.main_project: str | None = None
        self.labels[system_session_id()] = "session:system"

    def effect(self, op: str, **fields: Any) -> None:
        self.effects.append({"op": op, **{key: safe(value) for key, value in fields.items()}})

    def patch(self, owner: object, attribute: str, replacement: Any) -> None:
        self.stack.enter_context(mock.patch.object(owner, attribute, replacement))

    def main(self) -> str:
        """The scenario's project, checked out on this machine at a synthetic root."""
        if self.main_project is None:
            self.main_project = self.project("main")
            self.db.execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)"
                " VALUES (%s, %s, %s)",
                (require_machine_id(), self.main_project, CHECKOUT_PATH),
            )
        return self.main_project

    def cron_job(
        self, label: str, action_type: str, config: Mapping[str, Any], **fields: Any
    ) -> CronJob:
        fields.setdefault("schedule_type", "cron")
        fields.setdefault("cron_expr", "0 2 * * *")
        return self.job(
            label,
            self.main(),
            action_type=action_type,
            action_config=dict(config),
            timezone="UTC",
            **fields,
        )

    def run(self, job: CronJob, label: str = "dispatch") -> CronRun:
        created = self.storage.create_run(job.id)
        if created is None:
            raise LookupError(f"create_run refused the scenario's {label} run")
        self.labels[created.id] = f"run:{label}"
        return created

    def seed_run(
        self,
        job: CronJob,
        label: str,
        status: str,
        *,
        at: datetime,
        owner: str | None = None,
        started: bool = True,
    ) -> str:
        run_id = _fixed_id(f"run:{label}")
        self.labels[run_id] = f"run:{label}"
        self.db.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, started_at,"
            " status, scheduler_owner, created_at) VALUES (%s, %s, %s, %s, %s, %s, %s, %s)",
            (run_id, job.id, require_machine_id(), at, at if started else None, status, owner, at),
        )
        return run_id

    def active_agent_child(self, job: CronJob) -> None:
        first = self.run(job, "first")
        child = self.agent_run(self.main(), "child")
        self.storage.update_run(first.id, status="dispatched", agent_run_id=child)

    def active_pipeline_child(self, job: CronJob) -> None:
        first = self.run(job, "first")
        child = _fixed_id("pipeline-execution:child")
        self.labels[child] = "pipeline-execution:child"
        self.db.execute(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status)"
            " VALUES (%s, %s, %s, 'waiting_approval')",
            (child, PIPELINE_NAME, self.main()),
        )
        self.storage.update_run(first.id, status="dispatched", pipeline_execution_id=child)

    def stored_run(self, run_id: str) -> Any:
        found = self.storage.get_run(run_id)
        return None if found is None else found.to_dict()

    def runs_of(self, job: CronJob) -> list[Any]:
        return [run.to_dict() for run in reversed(self.storage.list_runs(job.id))]

    def label(self, value: Any) -> Any:
        """``value`` as plain JSON with scenario and runtime ids replaced by labels."""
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
        if not isinstance(plain, str):
            return plain
        if plain in self.labels:
            return self.labels[plain]
        for row_id, label in self.labels.items():
            plain = plain.replace(row_id, label)
        return UUID_PATTERN.sub(self._generated_label, plain)

    def _generated_label(self, match: re.Match[str]) -> str:
        self.generated += 1
        label = f"generated:{self.generated}"
        self.labels[match.group(0)] = label
        return label

    def cleanup(self) -> None:
        self.stack.close()
        projects = list(self.projects)
        for run_id in self.agent_runs:
            self.db.execute("DELETE FROM agent_runs WHERE id = %s", (run_id,))
        self.agent_runs.clear()
        self.db.execute(
            "DELETE FROM agent_runs WHERE parent_session_id IN"
            " (SELECT id FROM sessions WHERE project_id = ANY(%s::uuid[]))",
            (projects,),
        )
        self.db.execute(
            "DELETE FROM pipeline_executions WHERE project_id = ANY(%s::uuid[])", (projects,)
        )
        self.db.execute("DELETE FROM sessions WHERE project_id = ANY(%s::uuid[])", (projects,))
        self.db.execute(
            "DELETE FROM project_checkouts WHERE project_id = ANY(%s::uuid[])", (projects,)
        )
        self.sessions.clear()
        super().cleanup()


def safe(value: Any) -> Any:
    """``value`` as JSON-safe data; an object stands as its type name, a definition by name."""
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, AgentDefinitionBody):
        return {"definition": value.name}
    if value is None or isinstance(value, str | int | float | bool | datetime):
        return jsonable(value)
    if isinstance(value, Mapping):
        return {str(key): safe(item) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [safe(item) for item in value]
    return f"<{type(value).__name__}>"


async def run_scenario(
    body: Callable[..., Awaitable[Any]], db: HubDatabase, **kwargs: Any
) -> dict[str, Any]:
    """Run ``body`` in a fresh scenario on ``db``; its rows are removed before this returns."""
    scenario = Lifecycle(db)
    try:
        outcome = await body(scenario, **kwargs)
        answer: dict[str, Any] = scenario.label({"outcome": outcome, "effects": scenario.effects})
        return answer
    finally:
        scenario.cleanup()


class SessionsDouble:
    """The session store: ``register`` is logged, then refused or passed to the hub."""

    def __init__(self, s: Lifecycle, *, fails: bool = False) -> None:
        self._s = s
        self._real = SessionManager(s.db)
        self._fails = fails

    def register(self, **kwargs: Any) -> Any:
        self._s.effect("register_session", **kwargs)
        if self._fails:
            raise RuntimeError(REGISTER_ERROR)
        return self._real.register(**kwargs)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._real, name)


class ChildDouble:
    """A shell child whose output never arrives before the timeout."""

    def __init__(self, s: Lifecycle, *, honours_term: bool) -> None:
        self._s = s
        self._honours_term = honours_term
        self.returncode: int | None = None

    async def communicate(self) -> tuple[bytes, bytes]:
        raise TimeoutError

    def terminate(self) -> None:
        self._s.effect("terminate")
        if self._honours_term:
            self.returncode = -15

    def kill(self) -> None:
        self._s.effect("kill")
        self.returncode = -9

    async def wait(self) -> int | None:
        return self.returncode


def log_subprocess(s: Lifecycle, child: ChildDouble | None = None) -> None:
    """Log every shell spawn; spawn ``child`` in place of a real process when one is given."""
    real = spawn.create_subprocess_exec

    async def create(*argv: Any, **kwargs: Any) -> Any:
        s.effect("subprocess", argv=list(argv), cwd=kwargs.get("cwd"))
        if child is not None:
            return child
        return await real(*argv, **kwargs)

    s.patch(spawn, "create_subprocess_exec", create)


def log_readiness(s: Lifecycle) -> None:
    real = readiness.spawn_readiness_blocker

    def check(services: object | None) -> str | None:
        reason = real(services)
        s.effect("readiness", reason=reason)
        return reason

    s.patch(readiness, "spawn_readiness_blocker", check)


class PipelineDouble:
    """The pipeline executor with its loader and execution store, every call logged."""

    def __init__(self, s: Lifecycle, *, pipeline: str, execute: str) -> None:
        self._s = s
        self._pipeline = pipeline
        self._execute = execute
        self.loader = self
        self.session_manager = SessionsDouble(s)
        self.execution_manager = self
        self.execution_id = _fixed_id("pipeline-execution:created")
        self.step_id = _fixed_id("pipeline-step:running")
        s.labels[self.execution_id] = "pipeline-execution:created"
        s.labels[self.step_id] = "pipeline-step:running"
        self.started = asyncio.Event()

    async def load_pipeline(self, name: str, project_id: str) -> Any:
        self._s.effect("load_pipeline", pipeline_name=name, project_id=project_id)
        if self._pipeline == "missing":
            return None
        snapshot = f'{{"name": "{name}"}}'
        return SimpleNamespace(
            name=name, enabled=self._pipeline != "disabled", model_dump_json=lambda: snapshot
        )

    def create_execution(self, **kwargs: Any) -> Any:
        self._s.effect("create_execution", **kwargs)
        return SimpleNamespace(id=self.execution_id)

    def get_steps_for_execution(self, execution_id: str) -> list[Any]:
        return [SimpleNamespace(id=self.step_id, status=StepStatus.RUNNING)]

    def update_step_execution(self, **kwargs: Any) -> None:
        self._s.effect("update_step_execution", **kwargs)

    def update_execution_status(self, **kwargs: Any) -> None:
        self._s.effect("update_execution_status", **kwargs)

    def close_pipeline_child_session(self, execution_id: str) -> None:
        self._s.effect("close_child_session", execution_id=execution_id)

    async def execute(self, **kwargs: Any) -> Any:
        pipeline = kwargs.pop("pipeline")
        self._s.effect("execute_pipeline", pipeline=pipeline.name, **kwargs)
        self.started.set()
        mode = self._execute
        if mode == "raises":
            raise RuntimeError(PIPELINE_ERROR)
        if mode == "timeout":
            raise TimeoutError
        if mode == "approval":
            raise ApprovalRequired(
                str(kwargs["execution_id"]), "catalog-step", "catalog-token", "approve the step"
            )
        if mode == "hang":
            await asyncio.Event().wait()
        return SimpleNamespace(status=ExecutionStatus(mode))
