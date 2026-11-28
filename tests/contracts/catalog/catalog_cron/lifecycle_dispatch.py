"""The catalog_cron lifecycle dispatch scenarios: one executor run per action type.

Each scenario builds a ``CronExecutor`` on the test hub with doubles at the dispatch boundary,
executes one run of a job it seeds, drains the executor's background work and answers the
stored run with whatever else the case observes. A double that times out raises
``TimeoutError`` itself, so the timeout envelope does not depend on wall time.
"""

from __future__ import annotations

import asyncio
import dataclasses
from collections.abc import Mapping
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast

from gobby.mcp_proxy.tools.spawn_agent import _implementation as spawn_implementation
from gobby.scheduler.executor import CronExecutor
from gobby.storage.cron_models import CronJob
from gobby.storage.sessions import system_session_id
from gobby.utils.machine_id import require_machine_id
from gobby.workflows import agent_resolver
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts.catalog.catalog_cron.lifecycle_scenario import (
    CHECKOUT_PATH,
    HANDLER_NAME,
    SPAWN_ERROR,
    ChildDouble,
    Lifecycle,
    PipelineDouble,
    SessionsDouble,
    log_readiness,
    log_subprocess,
)
from tests.contracts.catalog.catalog_cron.targets import _fixed_id

if TYPE_CHECKING:
    from gobby.workflows.pipeline_executor import PipelineExecutor

SLOW_HANDLER_SECONDS = 0.05
OVERSIZED_OUTPUT = "output:" + "x" * 12_000
TIMEOUT_TEXT = {"nan": float("nan"), "inf": float("inf")}


async def _drain(executor: CronExecutor) -> None:
    while executor._background_tasks:
        await asyncio.gather(*list(executor._background_tasks), return_exceptions=True)


def _with_config(job: CronJob, extra: Mapping[str, Any]) -> CronJob:
    """``job`` with ``extra`` merged into its action config in memory only."""
    return dataclasses.replace(job, action_config={**job.action_config, **extra})


async def shell_action(
    s: Lifecycle, *, config: Mapping[str, Any], child: str = "real", action_type: str | None = None
) -> Any:
    """Run one shell job: ``child`` is ``real``, ``honours_term`` or ``ignores_term``."""
    job = s.cron_job("shell", "shell", config)
    if action_type is not None:
        # The case's action type lies outside the declared ones on purpose.
        job = dataclasses.replace(job, action_type=cast(Any, action_type))
    double = None if child == "real" else ChildDouble(s, honours_term=child == "honours_term")
    log_subprocess(s, double)
    executor = CronExecutor(s.storage)
    run = s.run(job)
    await executor.execute(job, run)
    await _drain(executor)
    outcome: dict[str, Any] = {"run": s.stored_run(run.id)}
    if double is not None:
        outcome["child_returncode_after"] = double.returncode
    return outcome


async def handler_action(
    s: Lifecycle,
    *,
    handler: str = HANDLER_NAME,
    mode: str = "returns",
    timeout: Any = None,
    budget_seconds: float | None = None,
) -> Any:
    """Run one handler job; ``timeout`` (``"nan"`` and ``"inf"`` as text) joins its config."""
    job = s.cron_job("handler", "handler", {"handler": handler})
    if timeout is not None:
        job = _with_config(job, {"timeout_seconds": TIMEOUT_TEXT.get(timeout, timeout)})
    executor = CronExecutor(s.storage)
    if budget_seconds is not None:
        # The validated config refuses a budget this small; set it past validation.
        executor.config = executor.config.model_copy(
            update={"running_timeout_seconds": budget_seconds}
        )

    async def registered(called: CronJob) -> object:
        s.effect("handler", job_id=called.id, job_name=called.name)
        if mode == "timeout":
            raise TimeoutError
        if mode == "oversized":
            return OVERSIZED_OUTPUT
        if mode == "slow":
            await asyncio.sleep(SLOW_HANDLER_SECONDS)
            return "catalog handler finished past the default budget"
        return f"handled: {called.name}"

    executor.register_handler(HANDLER_NAME, registered)
    run = s.run(job)
    await executor.execute(job, run)
    return {"run": s.stored_run(run.id)}


def _definition(fields: Mapping[str, Any]) -> AgentDefinitionBody:
    return AgentDefinitionBody.model_validate(dict(fields))


async def agent_action(
    s: Lifecycle,
    *,
    config: Mapping[str, Any],
    runner: bool = True,
    services: str = "ready",
    register: str = "ok",
    spawn: str = "dispatched",
    definition: Mapping[str, Any] | None = None,
    active_child: bool = False,
) -> Any:
    """Run one agent_spawn job with a logged readiness check, resolver, session store and spawn.

    ``services`` is ``ready``, ``blocked`` (startup not ready), ``no_git`` or ``no_sessions``;
    ``spawn`` is ``dispatched``, ``no_run_id``, ``fails`` or ``timeout``.
    """
    job = s.cron_job("agent", "agent_spawn", config)
    if active_child:
        s.active_agent_child(job)
    log_readiness(s)
    if definition is not None:
        body = _definition(definition)

        def resolve(
            name: str, db: Any, cli_source: str | None = None, project_id: str | None = None
        ) -> AgentDefinitionBody:
            s.effect("resolve_agent", name=name, project_id=project_id, cli_source=cli_source)
            return body

        s.patch(agent_resolver, "resolve_agent", resolve)
    spawned = _fixed_id("agent-run:spawned")
    s.labels[spawned] = "agent-run:spawned"

    async def spawn_agent(**kwargs: Any) -> dict[str, Any]:
        s.effect("spawn_agent", **kwargs)
        if spawn == "timeout":
            raise TimeoutError
        if spawn == "fails":
            return {"success": False, "error": SPAWN_ERROR}
        if spawn == "no_run_id":
            return {"success": True}
        s.db.execute(
            "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt, status)"
            " VALUES (%s, %s, %s, %s, %s, 'running')",
            (
                spawned,
                kwargs["parent_session_id"],
                require_machine_id(),
                kwargs["provider"],
                kwargs["prompt"],
            ),
        )
        s.agent_runs.append(spawned)
        return {"success": True, "run_id": spawned}

    s.patch(spawn_implementation, "spawn_agent_impl", spawn_agent)
    checkout = SimpleNamespace(repo_path=Path(CHECKOUT_PATH))
    namespace = SimpleNamespace(
        completion_registry=None,
        get_git_manager=lambda project_id: None if services == "no_git" else checkout,
    )
    if services != "no_sessions":
        namespace.session_manager = SessionsDouble(s, fails=register == "fails")
    if services == "blocked":
        namespace.startup_ready = False
    executor = CronExecutor(
        s.storage,
        agent_runner=SimpleNamespace(config=None) if runner else None,
        services=namespace,
    )
    run = s.run(job)
    await executor.execute(job, run)
    return {"run": s.stored_run(run.id)}


async def pipeline_action(
    s: Lifecycle,
    *,
    config: Mapping[str, Any],
    executor_from: str = "direct",
    pipeline: str = "found",
    execute: str = "completed",
    active_child: bool = False,
    drop_system_session: bool = False,
    shutdown: bool = False,
) -> Any:
    """Run one pipeline job and its background execution.

    ``executor_from`` is ``direct``, ``services`` (resolved per job project) or ``none``;
    ``pipeline`` is ``found``, ``disabled`` or ``missing``; ``execute`` is an execution status
    the executor returns, or ``raises``, ``timeout``, ``approval`` or ``hang``. ``shutdown``
    shuts the executor down while the background execution hangs.
    """
    job = s.cron_job("pipeline", "pipeline", config)
    if active_child:
        s.active_pipeline_child(job)
    double = PipelineDouble(s, pipeline=pipeline, execute=execute)
    requested: list[str] = []
    if executor_from == "services":

        def get_pipeline_executor(project_id: str) -> PipelineDouble:
            requested.append(project_id)
            return double

        executor = CronExecutor(
            s.storage, services=SimpleNamespace(get_pipeline_executor=get_pipeline_executor)
        )
    else:
        direct = double if executor_from == "direct" else None
        executor = CronExecutor(
            s.storage, pipeline_executor=cast("PipelineExecutor | None", direct)
        )
    if drop_system_session:
        s.db.execute("DELETE FROM sessions WHERE id = %s", (system_session_id(),))
    run = s.run(job)
    await executor.execute(job, run)
    outcome: dict[str, Any] = {}
    if shutdown:
        await asyncio.wait_for(double.started.wait(), timeout=30)
        tasks = list(executor._background_tasks)
        await executor.shutdown()
        outcome["background_cancelled"] = [task.cancelled() for task in tasks]
        outcome["background_left"] = len(executor._background_tasks)
    await _drain(executor)
    outcome["run"] = s.stored_run(run.id)
    if executor_from == "services":
        outcome["executor_requested_for"] = requested
    if drop_system_session:
        found = s.db.fetchone("SELECT id FROM sessions WHERE id = %s", (system_session_id(),))
        outcome["system_session_present_after"] = found is not None
    return outcome
