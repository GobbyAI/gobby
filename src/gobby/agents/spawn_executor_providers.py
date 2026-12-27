"""Provider command/env preparation for execute_spawn.

These functions build a provider command and sandbox launch. They do not wrap
the command and do not talk to a terminal backend — wrap and dispatch live in
spawn_executor._runtime_spawn.
"""

from __future__ import annotations

import asyncio
import logging
from dataclasses import dataclass
from glob import has_magic
from pathlib import Path
from typing import TYPE_CHECKING, Any

from gobby.agents.agent_workspaces import grant_seat_workspace_paths
from gobby.agents.constants import (
    CLAUDE_MANAGED_AGENT_ENV,
    GOBBY_AGENT_RUN_ID,
    GOBBY_PROJECT_ID,
    GOBBY_SESSION_ID,
    MCP_CONNECT_TIMEOUT_MS,
    MCP_CONNECT_TIMEOUT_MS_VALUE,
    MCP_TIMEOUT,
    MCP_TIMEOUT_VALUE,
)
from gobby.agents.isolation_code_index import ensure_isolation_code_index
from gobby.agents.sandbox_policy import canonical_path
from gobby.agents.sandbox_resolvers import get_sandbox_resolver, managed_claude_settings_args
from gobby.agents.spawn import PreparedSpawn, build_cli_command
from gobby.agents.spawn_cache_policy import (
    sandbox_config_for_spawn as _sandbox_config_for_spawn,
)
from gobby.agents.spawn_executor_support import (
    _apply_extra_env,
    _codex_mcp_config_overrides,
    _record_actual_sandbox_enforcement,
    _record_resume_launch_details,
    _session_manager_validation_error,
)
from gobby.agents.spawn_models import SpawnRequest, SpawnResult
from gobby.agents.spawn_timing import finish_spawn_phase, start_spawn_phase
from gobby.agents.srt_runtime import (
    SandboxLaunch,
    SrtRuntimeError,
    prepare_sandbox_launch,
    record_run_socket_root,
)
from gobby.agents.trust import active_codex_launch_models, pre_approve_directory
from gobby.utils.terminal_output import redact_terminal_output

if TYPE_CHECKING:
    from gobby.providers.version_gate import AgySupportRecord
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.workflows.agent_models import AgentDefinitionBody

logger = logging.getLogger(__name__)


@dataclass
class ProviderSpawnPlan:
    """Provider-prepared command payload awaiting SRT wrap and runtime dispatch."""

    command: list[str]
    env: dict[str, str]
    launch: SandboxLaunch
    auth_cli: str
    child_session_id: str
    agent_run_id: str
    title: str | None = None
    codex_prompt: str | None = None
    inject_persona: bool = False


def code_index_warning(cwd: str, message: str) -> dict[str, str]:
    """Build the sanitized warning shared by local and node launch outcomes."""
    return {
        "preflight": "code_index",
        "cwd": redact_terminal_output(cwd),
        "message": redact_terminal_output(message),
    }


def _append_code_index_warning(prompt: str, warning: dict[str, str]) -> str:
    message = warning.get("message", "unknown")
    return (
        f"{prompt}\n\n---\n\n"
        "## Code Index\n"
        "Use standard file search and read tools for code navigation in this isolated "
        f"workspace. Code-index preflight failed: {message}"
    )


def render_agent_prompt_prefix(
    agent_body: AgentDefinitionBody | None,
    initial_variables: dict[str, Any] | None,
) -> str | None:
    """Render the agent body's spawn-surface prompt, or None without a body.

    Callers that already hold the agent body render it here; nothing is
    re-resolved.
    """
    if not agent_body:
        return None
    return agent_body.prompt_for("agent", variables=initial_variables)


def agent_prompt_prefix(
    db: HubDatabase,
    agent_name: str | None,
    initial_variables: dict[str, Any] | None,
    project_id: str | None,
) -> str | None:
    """Resolve an explicitly requested agent and render its spawn preamble.

    Falls back to ``initial_variables["_agent_type"]`` when no name is given.
    Resolution failures are logged at debug and yield None.
    """
    name = agent_name or (initial_variables or {}).get("_agent_type")
    if not name:
        return None
    try:
        from gobby.workflows.agent_resolver import resolve_agent

        agent_body = resolve_agent(str(name), db, project_id=project_id)
    except Exception:
        logger.debug("Prompt resolution failed for spawn agent %r", name, exc_info=True)
        return None
    return render_agent_prompt_prefix(agent_body, initial_variables)


def _agent_prompt_prefix(request: SpawnRequest) -> str:
    """Resolve the spawned agent's execution preamble for prompt assembly.

    Codex delivers hook-injected context after the composer prompt, so the
    agent block used to trail the task prompt (#20451). Prepending it at
    spawn assembly puts identity before the task. Only an explicitly requested
    agent is resolved here — activation may pick a configured default agent,
    and guessing it at spawn time risks front-loading the wrong persona.
    """
    if request.session_manager is None:
        return ""
    return (
        agent_prompt_prefix(
            request.session_manager._storage.db,
            request.agent_name,
            request.initial_variables,
            request.project_id,
        )
        or ""
    )


def ensure_sandbox_write_directories(declared_paths: list[str], workspace: str) -> list[str]:
    """Create declared directory grants before cache paths enrich the policy."""
    directories: list[str] = []
    for raw_path in declared_paths:
        if has_magic(raw_path):
            continue
        path = Path(canonical_path(raw_path, base=Path(workspace)))
        if not path.exists():
            path.mkdir(parents=True, exist_ok=True)
        if path.is_dir() and str(path) not in directories:
            directories.append(str(path))
    return directories


async def _record_sandbox_launch(
    request: SpawnRequest,
    spawn_context: PreparedSpawn,
    launch: SandboxLaunch,
) -> None:
    """Record the enforcement and the run socket root that this launch actually produced."""
    await asyncio.to_thread(_record_actual_sandbox_enforcement, request, spawn_context, launch)
    if request.session_manager is not None:
        await asyncio.to_thread(
            record_run_socket_root,
            request.session_manager._storage.db,
            spawn_context.session_id,
            launch,
        )


async def _prepare_provider_sandbox(
    request: SpawnRequest,
    spawn_context: PreparedSpawn,
    provider: str,
    env: dict[str, str],
) -> SandboxLaunch | SpawnResult:
    try:
        from gobby.utils.project_context import get_project_sandbox_config

        sandbox_config = request.sandbox_config
        project_root = Path(request.project_path).resolve() if request.project_path else None
        project_config = (
            await asyncio.to_thread(get_project_sandbox_config, project_root)
            if project_root is not None
            else None
        )
        if (
            sandbox_config is not None
            and sandbox_config.enabled
            and request.project_path is not None
            and request.session_manager is not None
            and request.machine_id is not None
        ):
            from gobby.storage.project_checkouts import (
                CheckoutNotFoundError,
                CheckoutSentinelRejectedError,
                MissingMachineContextError,
                require_root,
            )

            try:
                main_path = await asyncio.to_thread(
                    require_root,
                    request.session_manager._storage.db,
                    request.project_id,
                    request.machine_id,
                )
            except (
                CheckoutNotFoundError,
                CheckoutSentinelRejectedError,
                MissingMachineContextError,
            ):
                logger.debug("No primary checkout for optional nextest store grant", exc_info=True)
            else:
                main_root = Path(main_path).resolve()
                main_config = (
                    project_config
                    if main_root == project_root
                    else await asyncio.to_thread(get_project_sandbox_config, main_root)
                )
                # Sandboxed seats may validate the main manifest from their worktree.
                # Admit only the main checkout's explicitly declared nextest store.
                nextest_store = str(main_root / ".nextest")
                if (
                    main_config is not None
                    and nextest_store in main_config.extra_write_paths
                    and nextest_store not in sandbox_config.extra_write_paths
                ):
                    sandbox_config = sandbox_config.model_copy(
                        update={
                            "extra_write_paths": [*sandbox_config.extra_write_paths, nextest_store]
                        }
                    )
        if (
            sandbox_config is not None
            and sandbox_config.enabled
            and request.session_manager is not None
        ):
            # The seat's folders are declared grants: the ensure step below creates them
            # before the sandbox starts, since SRT cannot enforce a denyWrite under an absent root.
            sandbox_config = await asyncio.to_thread(
                grant_seat_workspace_paths,
                sandbox_config,
                request.session_manager._storage.db,
                spawn_context.session_id,
                request.agent_name,
            )
        if sandbox_config is not None and sandbox_config.enabled:
            declared_paths = [
                *sandbox_config.extra_write_paths,
                *(project_config.extra_write_paths if project_config is not None else []),
            ]
            directories = await asyncio.to_thread(
                ensure_sandbox_write_directories,
                declared_paths,
                request.cwd,
            )
            if request.resume_metadata_json is not None:
                request.resume_metadata_json["sandbox_directory_write_paths"] = directories
        config = _sandbox_config_for_spawn(
            sandbox_config,
            env,
            agent_name=request.agent_name,
            project_config=project_config,
            resume_metadata_json=request.resume_metadata_json,
        )
        if config is None:
            launch = SandboxLaunch(backend="provider-native", enforced=False)
            await _record_sandbox_launch(request, spawn_context, launch)
            return launch
        resolver = None
        if config.enabled and config.backend == "provider-native":
            resolver = get_sandbox_resolver(provider)
        daemon_port = int(getattr(request.daemon_config, "daemon_port", 60887))
        websocket = getattr(request.daemon_config, "websocket", None)
        websocket_port = int(getattr(websocket, "port", 60888))
        launch = await prepare_sandbox_launch(
            config=config,
            provider=provider,
            workspace_path=request.cwd,
            run_id=spawn_context.agent_run_id,
            resolver=resolver,
            daemon_port=daemon_port,
            websocket_port=websocket_port,
            api_base=request.api_base,
            env=env,
            phase_timings_ms=request.phase_timings_ms,
            allow_run_unix_sockets=True,
            prewarm_pre_commit_store=request.prewarm_pre_commit_store,
        )
    except (OSError, ValueError, SrtRuntimeError) as exc:
        exception_name = type(exc).__name__
        exception_message = str(exc)
        exception_detail = (
            f"{exception_name}: {exception_message}" if exception_message else exception_name
        )
        error = f"Sandbox startup failed closed for {provider}: {exception_detail}"
        logger.warning("%s", error, exc_info=exc)
        if request.run_manager is not None:
            await asyncio.to_thread(request.run_manager.fail, spawn_context.agent_run_id, error)
        return SpawnResult(
            success=False,
            run_id=spawn_context.agent_run_id,
            child_session_id=spawn_context.session_id,
            status="failed",
            error=error,
        )
    env.update(launch.provider_env)
    await _record_sandbox_launch(request, spawn_context, launch)
    return launch


async def _prepare_managed_code_index(
    request: SpawnRequest,
    spawn_context: PreparedSpawn,
) -> SpawnResult | None:
    mode = request.code_index_preflight_mode
    if mode is None:
        return None
    try:
        credential = spawn_context.managed_credential
        if credential is None:
            raise RuntimeError("managed credential unavailable for code index preflight")
        # gcore's effective-config resolution requires the spawned run's
        # managed-execution identity; the daemon's own env carries none. The
        # machine id signs the probe grant's principal, which gcode checks
        # against the local machine before using the credential.
        identity_env = {
            name: value
            for name, value in spawn_context.env_vars.items()
            if name in (GOBBY_AGENT_RUN_ID, GOBBY_PROJECT_ID, GOBBY_SESSION_ID) and value
        }
        if request.machine_id:
            identity_env["GOBBY_MACHINE_ID"] = request.machine_id
        preflight = await ensure_isolation_code_index(
            request.cwd,
            credential=credential,
            identity_env=identity_env,
            config_snapshot=spawn_context.config_snapshot,
            phase_timings_ms=request.phase_timings_ms,
        )
        spawn_context.env_vars.update(preflight.env)
        return None
    except Exception as exc:
        warning = code_index_warning(request.cwd, str(exc))
        request.code_index_preflight_warning = warning
        request.prompt = _append_code_index_warning(request.prompt, warning)
        if request.initial_variables is not None:
            skills = request.initial_variables.get("additional_skills", [])
            if isinstance(skills, list):
                request.initial_variables["additional_skills"] = [
                    skill for skill in skills if skill != "gobby:references/code-index/overview.md"
                ]
            request.initial_variables["code_index_preflight_warning"] = warning
            request.initial_variables["prompt"] = request.prompt
            if request.session_manager is not None:
                from gobby.workflows.state_manager import SessionVariableManager

                await asyncio.to_thread(
                    SessionVariableManager(request.session_manager._storage.db).merge_variables,
                    spawn_context.session_id,
                    request.initial_variables,
                )
        logging.getLogger(__name__).warning(
            "Continuing spawn after scoped code index preflight failed for cwd=%s: %s",
            warning["cwd"],
            warning["message"],
        )
        return None


async def prepare_claude_spawn(request: SpawnRequest) -> ProviderSpawnPlan | SpawnResult:
    if validation_error := _session_manager_validation_error(request, "Claude"):
        return validation_error
    spawn_context = request.prepared_spawn
    gobby_session_id = spawn_context.session_id
    cmd, _cmd_env = build_cli_command(
        cli="claude",
        prompt=None,
        session_id=gobby_session_id,
        resume_session_id=request.resume_session_id,
        auto_approve=request.auto_approve,
        model=request.model,
        reasoning_effort=request.effective_reasoning_effort,
    )
    claude_mcp_config_path = Path(request.cwd) / ".mcp.json"
    claude_mcp_config_arg: str | None = None
    strict_mcp = False
    if claude_mcp_config_path.exists():
        claude_mcp_config_arg = str(claude_mcp_config_path)
        strict_mcp = True
        cmd.extend(["--mcp-config", claude_mcp_config_arg, "--strict-mcp-config"])
    if preflight_error := await _prepare_managed_code_index(request, spawn_context):
        return preflight_error
    env = spawn_context.env_vars.copy()
    _apply_extra_env(env, request)
    env.update(CLAUDE_MANAGED_AGENT_ENV)
    env[MCP_TIMEOUT] = MCP_TIMEOUT_VALUE
    if strict_mcp:
        env[MCP_CONNECT_TIMEOUT_MS] = MCP_CONNECT_TIMEOUT_MS_VALUE
    if request.api_base:
        env["ANTHROPIC_BASE_URL"] = request.api_base
    if request.api_token:
        env["ANTHROPIC_AUTH_TOKEN"] = request.api_token
    if request.machine_id:
        env["GOBBY_MACHINE_ID"] = request.machine_id
    sandbox_result = await _prepare_provider_sandbox(request, spawn_context, "claude", env)
    if isinstance(sandbox_result, SpawnResult):
        return sandbox_result
    launch = sandbox_result
    post_sandbox_started = start_spawn_phase()
    cmd.extend(
        managed_claude_settings_args(
            # The preflighted resolver policy outranks caller settings.
            request.provider_args,
            launch.provider_args,
            srt_enforced=launch.enforced and launch.backend == "srt",
        )
    )
    if request.prompt:
        cmd.append(request.prompt)
    await asyncio.to_thread(
        _record_resume_launch_details,
        request,
        agent_run_id=spawn_context.agent_run_id,
        sandbox_args=launch.provider_args,
        sandbox_env=launch.provider_env,
        env=env,
        mcp_path=claude_mcp_config_arg,
        strict_mcp=strict_mcp,
        sandbox_launch=launch,
    )
    if request.auto_approve:
        await asyncio.to_thread(pre_approve_directory, "claude", request.cwd)
    finish_spawn_phase(request.phase_timings_ms, "provider_post_sandbox", post_sandbox_started)
    return ProviderSpawnPlan(
        command=cmd,
        env=env,
        launch=launch,
        auth_cli="claude",
        child_session_id=gobby_session_id,
        agent_run_id=spawn_context.agent_run_id,
        title=f"gobby-claude-d{request.agent_depth}",
    )


async def prepare_grok_spawn(request: SpawnRequest) -> ProviderSpawnPlan | SpawnResult:
    if validation_error := _session_manager_validation_error(request, "Grok"):
        return validation_error
    spawn_context = request.prepared_spawn
    gobby_session_id = spawn_context.session_id
    if preflight_error := await _prepare_managed_code_index(request, spawn_context):
        return preflight_error
    env = spawn_context.env_vars.copy()
    _apply_extra_env(env, request)
    if request.api_base:
        env["GROK_API_BASE"] = request.api_base
    if request.api_token:
        env["XAI_API_KEY"] = request.api_token
    if request.machine_id:
        env["GOBBY_MACHINE_ID"] = request.machine_id
    sandbox_result = await _prepare_provider_sandbox(request, spawn_context, "grok", env)
    if isinstance(sandbox_result, SpawnResult):
        return sandbox_result
    launch = sandbox_result
    post_sandbox_started = start_spawn_phase()
    mode = (
        "terminal"
        if (request.resume_metadata_json or {}).get("execution_mode") == "interactive"
        else "agent"
    )
    cmd, _cmd_env = build_cli_command(
        cli="grok",
        mode=mode,
        resume_session_id=request.resume_session_id,
        prompt=request.prompt,
        auto_approve=True,
        working_directory=request.cwd,
        model=request.model,
        reasoning_effort=request.effective_reasoning_effort,
        sandbox_args=launch.provider_args or None,
    )
    await asyncio.to_thread(
        _record_resume_launch_details,
        request,
        agent_run_id=spawn_context.agent_run_id,
        sandbox_args=launch.provider_args,
        sandbox_env=launch.provider_env,
        env=env,
        sandbox_launch=launch,
        provider_cli_mode=mode,
    )
    await asyncio.to_thread(pre_approve_directory, "grok", request.cwd)
    finish_spawn_phase(request.phase_timings_ms, "provider_post_sandbox", post_sandbox_started)
    return ProviderSpawnPlan(
        command=cmd,
        env=env,
        launch=launch,
        auth_cli="grok",
        child_session_id=gobby_session_id,
        agent_run_id=spawn_context.agent_run_id,
        title=f"gobby-grok-d{request.agent_depth}",
    )


async def prepare_codex_spawn(request: SpawnRequest) -> ProviderSpawnPlan | SpawnResult:
    if validation_error := _session_manager_validation_error(request, "Codex"):
        return validation_error
    spawn_context = request.prepared_spawn
    gobby_session_id = spawn_context.session_id
    if preflight_error := await _prepare_managed_code_index(request, spawn_context):
        return preflight_error
    env = spawn_context.env_vars.copy()
    _apply_extra_env(env, request)
    if request.api_base:
        env["OPENAI_BASE_URL"] = request.api_base
    if request.api_token:
        env["OPENAI_API_KEY"] = request.api_token
    if request.machine_id:
        env["GOBBY_MACHINE_ID"] = request.machine_id
    sandbox_result = await _prepare_provider_sandbox(request, spawn_context, "codex", env)
    if isinstance(sandbox_result, SpawnResult):
        return sandbox_result
    launch = sandbox_result
    post_sandbox_started = start_spawn_phase()
    config_overrides = [
        *_codex_mcp_config_overrides(
            request.project_path,
            (launch.provider_env or {}).get("TMPDIR"),
            managed_identity_env={**env, **launch.provider_env},
        ),
        *request.codex_config_overrides,
    ]
    if launch.enforced and launch.backend == "srt":
        config_overrides.append('sandbox_mode="danger-full-access"')
    prompt_text = request.prompt or ""
    agent_prompt = _agent_prompt_prefix(request)
    inject_persona = bool(agent_prompt and request.session_manager is not None)
    if inject_persona:
        prompt_text = f"{agent_prompt}\n\n{prompt_text}" if prompt_text else agent_prompt
    cmd, _cmd_env = build_cli_command(
        cli="codex",
        resume_session_id=request.resume_session_id,
        prompt="",
        auto_approve=True,
        working_directory=request.cwd,
        model=request.model,
        codex_oss_provider=request.codex_oss_provider,
        reasoning_effort=request.effective_reasoning_effort,
        sandbox_args=launch.provider_args or None,
        config_overrides=config_overrides,
        mode="agent",
    )
    await asyncio.to_thread(
        _record_resume_launch_details,
        request,
        agent_run_id=spawn_context.agent_run_id,
        sandbox_args=launch.provider_args,
        sandbox_env=launch.provider_env,
        env=env,
        config_overrides=config_overrides,
        sandbox_launch=launch,
    )
    codex_models = await asyncio.to_thread(
        active_codex_launch_models,
        request.run_manager.db if request.run_manager is not None else None,
        request.project_id,
    )
    await asyncio.to_thread(pre_approve_directory, "codex", request.cwd, codex_models)
    finish_spawn_phase(request.phase_timings_ms, "provider_post_sandbox", post_sandbox_started)
    return ProviderSpawnPlan(
        command=cmd,
        env=env,
        launch=launch,
        auth_cli="codex",
        child_session_id=gobby_session_id,
        agent_run_id=spawn_context.agent_run_id,
        title=f"gobby-codex-d{request.agent_depth}",
        codex_prompt=prompt_text,
        inject_persona=inject_persona,
    )


async def prepare_droid_spawn(request: SpawnRequest) -> ProviderSpawnPlan | SpawnResult:
    if validation_error := _session_manager_validation_error(request, "Droid"):
        return validation_error
    spawn_context = request.prepared_spawn
    gobby_session_id = spawn_context.session_id
    if preflight_error := await _prepare_managed_code_index(request, spawn_context):
        return preflight_error
    env = spawn_context.env_vars.copy()
    _apply_extra_env(env, request)
    if request.api_token:
        env["FACTORY_API_KEY"] = request.api_token
    if request.api_base:
        env["FACTORY_API_BASE_URL"] = request.api_base
    if request.machine_id:
        env["GOBBY_MACHINE_ID"] = request.machine_id
    sandbox_result = await _prepare_provider_sandbox(request, spawn_context, "droid", env)
    if isinstance(sandbox_result, SpawnResult):
        return sandbox_result
    launch = sandbox_result
    post_sandbox_started = start_spawn_phase()
    cmd, _cmd_env = build_cli_command(
        cli="droid",
        resume_session_id=request.resume_session_id,
        prompt=request.prompt,
        auto_approve=True,
        working_directory=request.cwd,
        model=request.model,
        reasoning_effort=request.effective_reasoning_effort,
        sandbox_args=launch.provider_args or None,
        mode="interactive" if request.droid_mode == "interactive" else "agent",
    )
    await asyncio.to_thread(
        _record_resume_launch_details,
        request,
        agent_run_id=spawn_context.agent_run_id,
        sandbox_args=launch.provider_args,
        sandbox_env=launch.provider_env,
        env=env,
        sandbox_launch=launch,
    )
    await asyncio.to_thread(pre_approve_directory, "droid", request.cwd)
    finish_spawn_phase(request.phase_timings_ms, "provider_post_sandbox", post_sandbox_started)
    return ProviderSpawnPlan(
        command=cmd,
        env=env,
        launch=launch,
        auth_cli="droid",
        child_session_id=gobby_session_id,
        agent_run_id=spawn_context.agent_run_id,
        title=f"gobby-droid-d{request.agent_depth}",
    )


def agy_support_refusal(record: AgySupportRecord) -> str:
    """Return the one refusal message every AGY spawn path emits for an unsupported record.

    The record's reason already names the installed and required versions (or
    the absent, unparseable, unpublished, or revalidating state), so the spawn
    gate and the terminal executor surface it verbatim.
    """
    return record.reason


async def prepare_agy_spawn(request: SpawnRequest) -> ProviderSpawnPlan | SpawnResult:
    if validation_error := _session_manager_validation_error(request, "Antigravity"):
        return validation_error
    spawn_context = request.prepared_spawn
    gobby_session_id = spawn_context.session_id
    if preflight_error := await _prepare_managed_code_index(request, spawn_context):
        return preflight_error
    env = spawn_context.env_vars.copy()
    _apply_extra_env(env, request)
    if request.machine_id:
        env["GOBBY_MACHINE_ID"] = request.machine_id
    sandbox_result = await _prepare_provider_sandbox(request, spawn_context, "agy", env)
    if isinstance(sandbox_result, SpawnResult):
        return sandbox_result
    launch = sandbox_result
    post_sandbox_started = start_spawn_phase()
    sandbox_args = list(launch.provider_args)
    if launch.enforced and launch.backend == "srt" and "--sandbox=false" not in sandbox_args:
        sandbox_args.append("--sandbox=false")
    mode = (
        "terminal"
        if (request.resume_metadata_json or {}).get("execution_mode") == "interactive"
        else "agent"
    )
    cmd, _cmd_env = build_cli_command(
        cli="agy",
        mode=mode,
        resume_session_id=request.resume_session_id,
        prompt=request.prompt,
        auto_approve=True,
        working_directory=request.cwd,
        model=request.model,
        reasoning_effort=request.effective_reasoning_effort,
        sandbox_args=sandbox_args or None,
    )
    await asyncio.to_thread(
        _record_resume_launch_details,
        request,
        agent_run_id=spawn_context.agent_run_id,
        sandbox_args=sandbox_args,
        sandbox_env=launch.provider_env,
        env=env,
        sandbox_launch=launch,
        provider_cli_mode=mode,
    )
    await asyncio.to_thread(pre_approve_directory, "agy", request.cwd)
    if request.initial_variables and request.session_manager is not None:
        storage = getattr(request.session_manager, "_storage", None)
        db = getattr(storage, "db", None)
        if db is not None:
            from gobby.workflows.state_manager import SessionVariableManager

            await asyncio.to_thread(
                SessionVariableManager(db).merge_variables,
                gobby_session_id,
                dict(request.initial_variables),
            )
    finish_spawn_phase(request.phase_timings_ms, "provider_post_sandbox", post_sandbox_started)
    return ProviderSpawnPlan(
        command=cmd,
        env=env,
        launch=launch,
        auth_cli="agy",
        child_session_id=gobby_session_id,
        agent_run_id=spawn_context.agent_run_id,
        title=f"gobby-agy-d{request.agent_depth}",
    )
