"""Adapt an admitted native agent launch to the worker's terminal runtime."""

from collections.abc import Mapping

from gobby.agents import spawn_executor_runtime
from gobby.agents.spawn import PreparedSpawn
from gobby.agents.spawn_executor_providers import ProviderSpawnPlan
from gobby.agents.spawn_models import SpawnRequest, SpawnResult
from gobby.agents.srt_runtime import SandboxLaunch
from gobby.worker.gate import current_owner


async def agent_runtime_spawn(
    *,
    argv: tuple[str, ...],
    env: Mapping[str, object],
    project_id: str,
    machine_id: str,
    child_session_id: str,
    parent_session_id: str,
    agent_run_id: str,
    title: str | None,
    auth_cli: str,
    cwd: str,
    timeout_ms: int,
    retry_terminal_id: str | None,
) -> SpawnResult:
    """Launch already-wrapped argv using the worker's terminal services."""
    if not argv or not argv[0]:
        raise ValueError("argv must contain an executable")
    if timeout_ms <= 0:
        raise ValueError("timeout_ms must be positive")
    environment: dict[str, str] = {}
    for name, value in env.items():
        if not isinstance(value, str):
            raise ValueError("env values must be strings")
        environment[name] = value

    owner = current_owner()
    prepared = PreparedSpawn(
        session_id=child_session_id,
        agent_run_id=agent_run_id,
        parent_session_id=parent_session_id,
        project_id=project_id,
        workflow_name=None,
        agent_depth=0,
        env_vars=environment,
    )
    request = SpawnRequest(
        prompt="",
        cwd=cwd,
        provider=auth_cli,
        session_id=child_session_id,
        run_id=agent_run_id,
        parent_session_id=parent_session_id,
        project_id=project_id,
        agent_run_id=agent_run_id,
        machine_id=machine_id,
        timeout_seconds=timeout_ms / 1000,
        prepared_spawn=prepared,
        terminal_manager=getattr(owner, "terminal_manager", None),
        terminal_runtime_registry=getattr(owner, "terminal_runtime_registry", None),
        retry_terminal_id=retry_terminal_id,
    )
    plan = ProviderSpawnPlan(
        command=list(argv),
        env=environment,
        launch=SandboxLaunch(backend="provider-native", enforced=False),
        auth_cli=auth_cli,
        child_session_id=child_session_id,
        agent_run_id=agent_run_id,
        title=title,
    )
    return await spawn_executor_runtime._runtime_spawn(request, plan)
