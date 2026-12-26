from __future__ import annotations

import inspect
import json
import threading
import uuid
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock
from uuid import UUID

import pytest

from gobby.agents import resume_executor
from gobby.agents.resume_placement import launch_resume
from gobby.agents.spawn_executor_support import schedule_codex_prompt_delivery
from gobby.agents.srt_runtime import SandboxLaunch
from gobby.ai.codex_endpoint import CODEX_ENDPOINT_API_KEY_ENV
from gobby.config.ai import GenerationEndpointConfig
from gobby.config.app import DaemonConfig
from gobby.providers.capabilities.local_context import (
    LocalContextInstance,
    LocalContextObservation,
)
from gobby.providers.capabilities.local_context_config import LocalContextRoute, endpoint_route
from gobby.sessions.context_usage import (
    LOCAL_CONTEXT_OBSERVATION_VARIABLE,
    LOCAL_CONTEXT_ROUTE_VARIABLE,
)
from gobby.storage.agents import AgentRun
from tests.terminals.fakes import bind_spawn_runtime

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("stub_srt_verifier")]


@pytest.mark.asyncio
async def test_resume_seeds_trust_off_event_loop(monkeypatch: pytest.MonkeyPatch) -> None:
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    runner = _runner()
    _patch_common(monkeypatch, spawner=MagicMock(), finalize=AsyncMock())
    loop_thread = threading.get_ident()
    trust_threads: list[int] = []

    def seed(provider: str, cwd: str, codex_models: tuple[str, ...]) -> None:
        assert provider == "claude"
        assert cwd == metadata["cwd"]
        assert codex_models == ()
        trust_threads.append(threading.get_ident())

    monkeypatch.setattr(resume_executor, "pre_approve_directory", seed)
    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )
    assert result.success is True
    assert len(trust_threads) == 1
    assert trust_threads[0] != loop_thread


_SUCCESSOR_ID = UUID("8d3579d5-f8ac-4db8-8ea6-b29027e8514f")


@pytest.fixture(autouse=True)
def mock_codex_prompt_delivery(monkeypatch: pytest.MonkeyPatch) -> MagicMock:
    """Keep the fire-and-forget Codex prompt delivery task out of resume tests.

    Codex resumes schedule a real background coroutine against the spawner's
    terminal runtime; against MagicMock spawners that coroutine would
    outlive the test's event loop. Tests that assert delivery use this mock.
    """
    mock_delivery = MagicMock(return_value=True)
    monkeypatch.setattr(resume_executor, "schedule_codex_prompt_delivery", mock_delivery)
    return mock_delivery


def _original_run(*, provider: str = "codex", agent_name: str | None = None) -> AgentRun:
    return AgentRun(
        id="e87bc595-eb81-4cd2-9745-06fc59dcd13d",
        parent_session_id="7d307ae2-5834-43d0-8d59-c385ab37885f",
        child_session_id="0bd17b43-4097-4efe-b16c-4c739ea4787d",
        provider=provider,
        agent_name=agent_name,
        prompt="Original prompt",
        status="cancelled",
        created_at=datetime(2026, 5, 30, tzinfo=UTC),
        updated_at=datetime(2026, 5, 30, tzinfo=UTC),
        continuation_prompt="Continue",
        terminal_reason="daemon_stop",
    )


def _resume_metadata() -> dict[str, Any]:
    return {
        "provider": "codex",
        "provider_native_session_id": "native-123",
        "cwd": "/repo",
        "project_id": "f963cb16-3802-4fcf-b202-0198bb4d271c",
        "parent_session_id": "7d307ae2-5834-43d0-8d59-c385ab37885f",
        "machine_id": "21000000-0000-4000-8000-000000000001",
        "sandbox_config": {"enabled": True, "backend": "srt"},
        "env": {
            "UV_CACHE_DIR": "/cache/uv",
            "OPENAI_API_KEY": "must-not-survive",
            "GOBBY_AGENT_RUN_ID": "stale-run",
        },
    }


def _runner(*, storage: MagicMock | None = None) -> SimpleNamespace:
    run_storage = storage or MagicMock()
    run_storage.db = MagicMock()
    # No session row: these runs carry no seat folder grants.
    run_storage.db.execute.return_value.fetchone.return_value = None
    running = SimpleNamespace(
        id=str(_SUCCESSOR_ID),
        status="running",
        resume_metadata_json={"daemon_stop_resume_phase": "runtime_persisted"},
    )
    run_storage.transition_resume_phase.return_value = running
    run_storage.start.return_value = running
    run_storage.get.return_value = running
    bound = SimpleNamespace()
    manager, runtime = bind_spawn_runtime(bound)
    return SimpleNamespace(
        child_session_manager=MagicMock(),
        run_storage=run_storage,
        terminal_manager=manager,
        write_coordinator=bound.write_coordinator,
        terminal_runtime_registry=SimpleNamespace(
            resolve=lambda _backend: runtime,
        ),
        _test_runtime=runtime,
    )


def _spawn_result(*, success: bool = True) -> SimpleNamespace:
    return SimpleNamespace(
        success=success,
        pid=123,
        terminal_id="gobby-resume-successor",
        error=None if success else "spawn failed",
        message=None,
    )


def _patch_common(
    monkeypatch: pytest.MonkeyPatch,
    *,
    spawner: MagicMock,
    finalize: MagicMock,
) -> MagicMock:
    prepare = MagicMock(
        return_value=SimpleNamespace(
            session_id=_original_run().child_session_id,
            env_vars={
                "GOBBY_SESSION_ID": _original_run().child_session_id,
                "GOBBY_AGENT_RUN_ID": str(_SUCCESSOR_ID),
            },
        )
    )
    monkeypatch.setattr(uuid, "uuid4", lambda: _SUCCESSOR_ID)
    monkeypatch.setattr(resume_executor, "prepare_terminal_resume", prepare)
    monkeypatch.setattr(resume_executor, "pre_approve_directory", lambda *_args: None)
    monkeypatch.setattr("gobby.workflows.agent_resolver.resolve_agent", MagicMock())
    monkeypatch.setattr(
        resume_executor,
        "prepare_sandbox_launch",
        AsyncMock(
            return_value=SandboxLaunch(
                backend="srt",
                enforced=True,
                provider_executable="/managed/provider",
                policy_path="/policy/settings.json",
                violation_path="/policy/violations.jsonl",
                node_path="/managed/node",
                runner_path="/managed/runner.mjs",
                policy_hash="e" * 64,
            )
        ),
    )
    monkeypatch.setattr(resume_executor, "finalize_resume_handoff_async", finalize)
    monkeypatch.setattr(
        "gobby.agents.resume_finalization.finalize_resume_handoff_async",
        finalize,
    )
    monkeypatch.setattr(resume_executor, "notify_parent_of_recovery", MagicMock())
    monkeypatch.setattr(resume_executor, "_fire_resume_started", MagicMock())
    return prepare


@pytest.mark.asyncio
async def test_codex_resume_delivers_prompt_via_composer_not_argv(
    monkeypatch: pytest.MonkeyPatch,
    mock_codex_prompt_delivery: MagicMock,
) -> None:
    """A CLI-argument prompt cancels Codex's in-flight MCP client startup."""
    runner = _runner()
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    live_models = MagicMock(return_value=("gpt-future-policy",))
    seed_trust = MagicMock()
    monkeypatch.setattr(resume_executor, "active_codex_launch_models", live_models)
    monkeypatch.setattr(resume_executor, "pre_approve_directory", seed_trust)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    live_models.assert_called_once_with(runner.run_storage.db, _resume_metadata()["project_id"])
    seed_trust.assert_called_once_with("codex", _resume_metadata()["cwd"], ("gpt-future-policy",))
    wrapped = runner._test_runtime.last_request.command
    command = wrapped[wrapped.index("--") + 1 :]
    assert command[0:2] == ["/managed/provider", "resume"]
    assert command[-1] == "native-123"
    assert "Continue" not in command
    mock_codex_prompt_delivery.assert_called_once()
    delivery_args = mock_codex_prompt_delivery.call_args.args
    assert delivery_args[0] is runner.write_coordinator
    assert delivery_args[1].spawn_key == runner._test_runtime.last_request.spawn_key
    assert delivery_args[2] == "Continue"
    assert delivery_args[3] == str(_SUCCESSOR_ID)
    assert delivery_args[4] is runner.run_storage


@pytest.mark.asyncio
async def test_placed_codex_resume_hands_its_releaser_to_delivery(
    monkeypatch: pytest.MonkeyPatch,
    mock_codex_prompt_delivery: MagicMock,
) -> None:
    """A late Codex delivery failure must release the pane that a placed resume bound."""
    runner = _runner()
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    releaser = AsyncMock()
    spawn_and_bind = launch_resume

    async def placed_launch(request: Any, plan: Any, **kwargs: Any) -> Any:
        # The real launch spawns the terminal; the placement binder then sets the releaser
        # on the same request that delivery is scheduled from.
        result = await spawn_and_bind(request, plan, **kwargs)
        request.placement_releaser = releaser
        return result

    monkeypatch.setattr(resume_executor, "launch_resume", placed_launch)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    mock_codex_prompt_delivery.assert_called_once()
    call = mock_codex_prompt_delivery.call_args
    # Bind against the real signature: the releaser must reach placement_releaser by name,
    # not by position into cleanup_agent.
    bound = inspect.signature(schedule_codex_prompt_delivery).bind(*call.args, **call.kwargs)
    assert bound.arguments.get("placement_releaser") is releaser
    assert bound.arguments.get("cleanup_agent") is None


@pytest.mark.asyncio
async def test_srt_codex_resume_keeps_tui_and_composer_prompt(
    monkeypatch: pytest.MonkeyPatch,
    mock_codex_prompt_delivery: MagicMock,
) -> None:
    runner = _runner()
    _patch_common(monkeypatch, spawner=MagicMock(), finalize=AsyncMock())
    prepare_sandbox = AsyncMock(
        return_value=SandboxLaunch(
            backend="srt",
            enforced=True,
            provider_executable="/opt/codex/versions/0.157.0",
            policy_path="/policy/settings.json",
            violation_path="/policy/violations.jsonl",
            node_path="/managed/node",
            runner_path="/managed/runner.mjs",
        )
    )
    monkeypatch.setattr(resume_executor, "prepare_sandbox_launch", prepare_sandbox)
    metadata = _resume_metadata()
    metadata["sandbox_config"] = {"enabled": True, "backend": "srt"}
    metadata["config_overrides"] = ["features.plugins=false", "features.remote_plugin=false"]

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    command = runner._test_runtime.last_request.command
    provider_argv = command[command.index("--") + 1 :]
    assert provider_argv[:2] == ["/opt/codex/versions/0.157.0", "resume"]
    assert "exec" not in provider_argv
    assert "Continue" not in provider_argv
    assert "features.plugins=false" in provider_argv
    assert "features.remote_plugin=false" in provider_argv
    mock_codex_prompt_delivery.assert_called_once()
    prepare_sandbox.assert_awaited_once()


@pytest.mark.asyncio
@pytest.mark.parametrize(("persisted", "expected"), [(False, False), (None, True)])
async def test_resumed_opt_out_run_skips_pre_commit_prewarm(
    monkeypatch: pytest.MonkeyPatch,
    mock_codex_prompt_delivery: MagicMock,
    persisted: bool | None,
    expected: bool,
) -> None:
    _patch_common(monkeypatch, spawner=MagicMock(), finalize=AsyncMock())
    prepare_sandbox = AsyncMock(
        return_value=SandboxLaunch(
            backend="srt",
            enforced=True,
            provider_executable="/managed/provider",
            policy_path="/policy/settings.json",
            violation_path="/policy/violations.jsonl",
            node_path="/managed/node",
            runner_path="/managed/runner.mjs",
        )
    )
    monkeypatch.setattr(resume_executor, "prepare_sandbox_launch", prepare_sandbox)
    metadata = _resume_metadata()
    metadata["sandbox_config"] = {"enabled": True, "backend": "srt"}
    if persisted is not None:
        metadata["prewarm_pre_commit_store"] = persisted

    await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=_runner(),
        session_manager=MagicMock(),
    )

    assert prepare_sandbox.await_args is not None
    assert prepare_sandbox.await_args.kwargs["prewarm_pre_commit_store"] is expected


@pytest.mark.parametrize(
    ("execution_mode", "expected_mode", "headless"),
    [("interactive", "terminal", False), ("one_shot", "agent", True)],
)
@pytest.mark.asyncio
async def test_grok_resume_records_actual_terminal_lifetime(
    monkeypatch: pytest.MonkeyPatch, execution_mode: str, expected_mode: str, headless: bool
) -> None:
    from gobby.agents.provider_capabilities import agent_run_is_headless

    metadata = _resume_metadata()
    metadata.update(provider="grok", execution_mode=execution_mode, provider_cli_mode="terminal")
    runner = _runner()
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())

    result = await resume_executor.resume_agent_run(
        _original_run(provider="grok", agent_name="fixture-definition-fc0c281e"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success
    command = runner._test_runtime.last_request.command
    assert ("--single" in command) is headless
    assert command[command.index("--resume") + 1] == "native-123"
    assert command[-1] == "Continue"
    successor = prepare.call_args.kwargs["resume_metadata_json"]
    assert successor["provider_cli_mode"] == expected_mode
    assert (
        agent_run_is_headless(SimpleNamespace(provider="grok", resume_metadata_json=successor))
        is headless
    )


@pytest.mark.asyncio
async def test_claude_resume_keeps_prompt_in_argv(
    monkeypatch: pytest.MonkeyPatch,
    mock_codex_prompt_delivery: MagicMock,
) -> None:
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    runner = _runner()
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    command = runner._test_runtime.last_request.command
    assert command[-1] == "Continue"
    mock_codex_prompt_delivery.assert_not_called()


@pytest.mark.asyncio
async def test_resume_reuses_child_session_and_finalizes_durable_phases(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    sessions = MagicMock()
    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=sessions,
    )

    assert result.success is True
    assert result.run_id == str(_SUCCESSOR_ID)
    assert result.child_session_id == _original_run().child_session_id
    runner.child_session_manager.update_sandbox_policy_hash.assert_called_once_with(
        _original_run().child_session_id, "e" * 64
    )
    assert prepare.call_args.kwargs["existing_session_id"] == _original_run().child_session_id
    assert prepare.call_args.kwargs["original_run_id"] == _original_run().id
    assert storage.transition_resume_phase.call_args_list[0].kwargs == {
        "expected_phase": "prepared",
        "new_phase": "launch_requested",
    }
    assert storage.transition_resume_phase.call_args_list[1].kwargs == {
        "expected_phase": "launch_requested",
        "new_phase": "runtime_persisted",
    }
    finalize.assert_called_once_with(
        storage.db,
        original_run_id=_original_run().id,
        successor_run_id=str(_SUCCESSOR_ID),
        child_session_id=_original_run().child_session_id,
        completion_registry=None,
    )
    spawn_env = runner._test_runtime.last_request.env
    assert spawn_env["UV_CACHE_DIR"] == "/cache/uv"
    assert "OPENAI_API_KEY" not in spawn_env
    assert spawn_env["GOBBY_AGENT_RUN_ID"] == str(_SUCCESSOR_ID)


@pytest.mark.asyncio
async def test_srt_resume_executes_resolved_provider_target(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    target = "/opt/claude/versions/2.1.220"
    launch = SandboxLaunch(
        backend="srt",
        enforced=True,
        provider_executable=target,
        policy_path="/policy/settings.json",
        violation_path="/policy/violations.jsonl",
        node_path="/managed/node",
        runner_path="/managed/runner.mjs",
    )
    prepare_sandbox = AsyncMock(return_value=launch)
    monkeypatch.setattr(resume_executor, "prepare_sandbox_launch", prepare_sandbox)
    metadata = _resume_metadata()
    metadata.update(
        {
            "provider": "claude",
            "sandbox_config": {
                "enabled": True,
                "backend": "srt",
                "allow_network": False,
            },
        }
    )
    from gobby.agents.external_write_grants import GRANT_KEY

    roots = [str(tmp_path.resolve())]
    metadata[GRANT_KEY] = {
        "requested_roots": roots,
        "canonical_roots": roots,
        "reason": "authorized",
    }
    metadata["sandbox_config"]["extra_write_paths"] = roots

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    spawn_kwargs = {
        "command": runner._test_runtime.last_request.command,
        "cwd": runner._test_runtime.last_request.cwd,
        "env": runner._test_runtime.last_request.env,
        "auth_cli": runner._test_runtime.last_request.auth_cli,
    }
    command = spawn_kwargs["command"]
    assert command[command.index("--") + 1] == target
    assert spawn_kwargs["auth_cli"] == "claude"
    prepare_sandbox.assert_awaited_once()
    assert prepare_sandbox.await_args is not None
    assert prepare_sandbox.await_args.kwargs["allow_run_unix_sockets"] is True
    assert prepare_sandbox.await_args.kwargs["run_id"] == str(_SUCCESSOR_ID)
    assert prepare_sandbox.await_args.kwargs["config"].extra_write_paths == roots


@pytest.mark.parametrize("metadata_slug", [None, "retired-metadata-seat"])
@pytest.mark.parametrize("invalid", [False, True])
async def test_resume_refuses_unresolved_definition_before_successor(
    monkeypatch: pytest.MonkeyPatch,
    metadata_slug: str | None,
    invalid: bool,
) -> None:
    from gobby.storage import agent_resume
    from gobby.workflows import agent_resolver

    runner = _runner()
    prepare = _patch_common(monkeypatch, spawner=MagicMock(), finalize=AsyncMock())
    resolve = MagicMock(return_value=None)
    if invalid:
        resolve.side_effect = agent_resolver.AgentResolutionError("invalid definition")
    refuse = MagicMock(return_value=True)
    delivery = AsyncMock()
    monkeypatch.setattr("gobby.agents.terminal_delivery.deliver_and_cleanup_terminal_run", delivery)
    monkeypatch.setattr(agent_resolver, "resolve_agent", resolve)
    monkeypatch.setattr(agent_resume, "refuse_parked_daemon_resume", refuse)
    metadata = _resume_metadata()
    if metadata_slug is not None:
        metadata["agent_slug"] = metadata_slug
    original = _original_run(agent_name="retired-seat")
    result = await resume_executor.resume_agent_run(
        original, resume_metadata=metadata, runner=runner, session_manager=MagicMock()
    )
    assert result.success is False
    assert result.error == f"resume_agent_definition_unavailable:{metadata_slug or 'retired-seat'}"
    resolve.assert_called_once_with(
        metadata_slug or "retired-seat",
        runner.run_storage.db,
        cli_source="codex",
        project_id=metadata["project_id"],
    )
    refuse.assert_called_once_with(
        runner.run_storage.db,
        original_run_id=original.id,
        child_session_id=original.child_session_id,
        error=result.error,
    )
    prepare.assert_not_called()
    # The fenced run stays parked for the orphan reaper, which releases its
    # resources and delivers the single terminal notification.
    delivery.assert_not_awaited()


async def test_resume_rejects_changed_grant_before_successor(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    from gobby.agents.external_write_grants import GRANT_KEY

    prepare = MagicMock()
    monkeypatch.setattr(resume_executor, "prepare_terminal_resume", prepare)
    metadata = _resume_metadata()
    metadata[GRANT_KEY] = {
        "requested_roots": [str(tmp_path)],
        "canonical_roots": [str(tmp_path / "changed")],
        "reason": "authorized",
    }
    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=_runner(),
        session_manager=MagicMock(),
    )
    assert result.success is False
    assert result.error is not None and "canonical identity changed" in result.error
    prepare.assert_not_called()


@pytest.mark.asyncio
async def test_live_spawn_is_left_provisional_when_runtime_persistence_fails(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    storage = MagicMock()
    storage.update_runtime.side_effect = RuntimeError("database unavailable")
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    assert result.error == "resume_runtime_persist_failed:RuntimeError"
    finalize.assert_not_called()
    storage.cancel.assert_not_called()


@pytest.mark.asyncio
async def test_spawn_failure_parks_successor_without_releasing_session(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    finalize = AsyncMock()
    cleanup_runtime = MagicMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    runner._test_runtime.typed_fail = True
    monkeypatch.setattr(
        "gobby.agents.runtime_cleanup.cleanup_agent_runtime_state",
        cleanup_runtime,
    )

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is False
    assert result.error is not None
    finalize.assert_called_once()
    assert finalize.call_count == 1
    storage.cancel.assert_called_once_with(
        str(_SUCCESSOR_ID),
        terminal_reason="daemon_stop",
    )
    assert storage.cancel.call_count == 1
    cleanup_runtime.assert_called_once_with(
        storage.db,
        run_id=str(_SUCCESSOR_ID),
        child_session_id=_original_run().child_session_id,
        terminal_reason="daemon_stop",
    )
    assert cleanup_runtime.call_count == 1


@pytest.mark.asyncio
async def test_resume_rejects_relative_cwd_before_preparing_successor(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    prepare = MagicMock()
    monkeypatch.setattr(resume_executor, "prepare_terminal_resume", prepare)
    metadata = _resume_metadata()
    metadata["cwd"] = "relative/repo"

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=_runner(),
        session_manager=MagicMock(),
    )

    assert result.success is False
    assert result.error == "resume_cwd_not_absolute"
    prepare.assert_not_called()


@pytest.mark.asyncio
async def test_resume_responses_endpoint_rebuilds_child_scoped_codex_config(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    provider_override = 'model_provider="gobby_endpoint_openrouter"'
    metadata = _resume_metadata()
    metadata["model"] = "endpoint:openrouter/moonshotai/kimi-k3"
    metadata["config_overrides"] = [provider_override]
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    build_cli = MagicMock(return_value=(["codex", "resume"], {}))
    monkeypatch.setattr(resume_executor, "build_cli_command", build_cli)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
        daemon_config=DaemonConfig(
            ai={
                "generation": {
                    "endpoints": {
                        "openrouter": {
                            "protocol": "openai-compatible",
                            "wire_api": "responses",
                            "api_base": "https://openrouter.ai/api/v1",
                            "api_key": "sk-openrouter-test",
                            "model": "moonshotai/kimi-k3",
                        }
                    }
                }
            }
        ),
    )

    assert result.success is True
    build_kwargs = build_cli.call_args.kwargs
    assert build_kwargs["cli"] == "codex"
    assert build_kwargs["model"] == "moonshotai/kimi-k3"
    assert build_kwargs["resume_session_id"] == "native-123"
    overrides = build_kwargs["config_overrides"]
    assert overrides.count(provider_override) == 1
    assert 'model="moonshotai/kimi-k3"' in overrides
    assert (
        'model_providers.gobby_endpoint_openrouter.base_url="https://openrouter.ai/api/v1"'
        in overrides
    )
    spawn_env = runner._test_runtime.last_request.env
    assert spawn_env["GOBBY_CODEX_ENDPOINT_API_KEY"] == "sk-openrouter-test"
    assert "sk-openrouter-test" not in repr(build_kwargs)
    assert "sk-openrouter-test" not in repr(prepare.call_args.kwargs)
    merge_calls = storage.merge_resume_metadata.call_args_list
    assert merge_calls, "launch updates must be merged onto the successor"
    assert all("sk-openrouter-test" not in repr(call) for call in merge_calls)
    launch_updates = merge_calls[0].args[1]
    assert launch_updates["config_overrides"].count(provider_override) == 1
    assert 'model="moonshotai/kimi-k3"' in launch_updates["config_overrides"]


@pytest.mark.asyncio
async def test_resume_vllm_endpoint_uses_config_override(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    secret = "sk-vllm-resume-never-in-argv"
    metadata = _resume_metadata()
    metadata["model"] = "endpoint:metal"
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    build_cli = MagicMock(return_value=(["codex", "resume"], {}))
    monkeypatch.setattr(resume_executor, "build_cli_command", build_cli)
    concrete_model = "Qwen/Qwen2.5-7B-Instruct"
    events: list[str] = []
    context: dict[str, LocalContextRoute | LocalContextObservation] = {}

    async def ensure_local_model(
        endpoint: GenerationEndpointConfig,
        **_kwargs: object,
    ) -> str:
        assert endpoint.model == "auto"
        events.append("ensure")
        return concrete_model

    async def refresh_local_context(
        endpoint: GenerationEndpointConfig,
        *,
        endpoint_name: str,
        model: str,
        machine_id: str | None = None,
    ) -> tuple[LocalContextRoute, LocalContextObservation]:
        assert model == concrete_model
        events.append("refresh")
        route = endpoint_route(
            machine_id=machine_id or "",
            endpoint_name=endpoint_name,
            endpoint=endpoint,
            model_id=model,
        )
        observation = LocalContextObservation(
            machine_id=route.machine_id,
            endpoint_id=route.endpoint_id,
            configuration_fingerprint=route.configuration_fingerprint,
            provider=route.provider,
            model_id=route.model_id,
            canonical_limit=65_536,
            provenance={"runtime_limit": "test:runtime"},
            instances=(
                LocalContextInstance(
                    model_id=route.model_id,
                    runtime_limit=32_768,
                    provenance={"runtime_limit": "test:runtime"},
                ),
            ),
        )
        context.update(route=route, observation=observation)
        return route, observation

    monkeypatch.setattr(resume_executor, "ensure_local_model", ensure_local_model)
    monkeypatch.setattr(resume_executor, "refresh_local_model_context", refresh_local_context)
    monkeypatch.setattr(resume_executor, "get_machine_id", lambda: metadata["machine_id"])

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
        daemon_config=DaemonConfig(
            ai={
                "generation": {
                    "endpoints": {
                        "metal": {
                            "protocol": "vllm",
                            "api_base": "http://127.0.0.1:8000/v1",
                            "api_key": secret,
                            "model": "auto",
                        }
                    }
                }
            }
        ),
    )

    assert result.success is True
    assert events == ["ensure", "refresh"]
    build_kwargs = build_cli.call_args.kwargs
    assert build_kwargs["cli"] == "codex"
    assert build_kwargs["codex_oss_provider"] is None
    assert build_kwargs["model"] == concrete_model
    overrides = build_kwargs["config_overrides"]
    assert 'model_provider="gobby-vllm-metal"' in overrides
    assert 'model_providers.gobby-vllm-metal.wire_api="responses"' in overrides
    assert f'model_providers.gobby-vllm-metal.env_key="{CODEX_ENDPOINT_API_KEY_ENV}"' in overrides
    assert f'shell_environment_policy.exclude=["{CODEX_ENDPOINT_API_KEY_ENV}"]' in overrides
    assert "--oss" not in repr(build_kwargs)
    assert secret not in repr(build_kwargs)
    spawned = runner._test_runtime.last_request
    assert spawned is not None and spawned.env is not None
    assert spawned.env[CODEX_ENDPOINT_API_KEY_ENV] == secret
    route = context["route"]
    observation = context["observation"]
    assert isinstance(route, LocalContextRoute)
    assert isinstance(observation, LocalContextObservation)
    initial_variables = prepare.call_args.kwargs["initial_variables"]
    resume_metadata = prepare.call_args.kwargs["resume_metadata_json"]
    assert initial_variables[LOCAL_CONTEXT_ROUTE_VARIABLE] == route.to_dict()
    assert initial_variables[LOCAL_CONTEXT_OBSERVATION_VARIABLE] == observation.to_dict()
    assert resume_metadata[LOCAL_CONTEXT_ROUTE_VARIABLE] == route.to_dict()
    assert resume_metadata[LOCAL_CONTEXT_OBSERVATION_VARIABLE] == observation.to_dict()
    assert resume_metadata["initial_variables"] == initial_variables


@pytest.mark.asyncio
async def test_resume_never_replays_stored_secret_overrides(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Non-allowlisted stored overrides are dropped; the capability is re-minted."""
    cache_env = {
        "UV_CACHE_DIR": "/sandbox/cache/uv",
        "CARGO_HOME": "/sandbox/shared/cargo-home",
        "CARGO_TARGET_DIR": "/sandbox/checkout/cargo-target",
    }
    legacy_token_override = 'mcp_servers.gobby.env.GOBBY_AGENT_API_TOKEN="stale-capability"'
    metadata = _resume_metadata()
    metadata["config_overrides"] = [
        legacy_token_override,
        'mcp_servers.gobby.env.GOBBY_AGENT_RUN_ID="old-run"',
        'mcp_servers.gobby.env.TMPDIR="/old-tmp"',
        'shell_environment_policy.set.TMPDIR="/old-tmp"',
        'shell_environment_policy.set.GOBBY_DAEMON_URL="http://127.0.0.1:1"',
        'mcp_servers.gobby.command="uv"',
    ]
    metadata["sandbox_config"] = {"enabled": True, "backend": "srt"}
    runner = _runner()
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    prepare.return_value.env_vars.update(
        {
            "GOBBY_DAEMON_URL": "http://127.0.0.1:31579",
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP": "/fresh/grant.json",
            "GOBBY_AGENT_API_TOKEN": "fresh-capability",
            **{name: f"/operator/{name}" for name in cache_env},
        }
    )
    prepare_sandbox = AsyncMock(
        return_value=SandboxLaunch(
            backend="srt",
            enforced=True,
            provider_env={"TMPDIR": "/fresh-tmp", **cache_env},
            provider_executable="/managed/codex",
            policy_path="/fresh/policy.json",
            violation_path="/fresh/violations.jsonl",
            node_path="/managed/node",
            runner_path="/managed/runner.mjs",
        )
    )
    monkeypatch.setattr(resume_executor, "prepare_sandbox_launch", prepare_sandbox)
    build_cli = MagicMock(return_value=(["codex", "resume"], {}))
    monkeypatch.setattr(resume_executor, "build_cli_command", build_cli)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    overrides = build_cli.call_args.kwargs["config_overrides"]
    assert 'mcp_servers.gobby.command="uv"' in overrides
    assert legacy_token_override not in overrides
    assert "stale-capability" not in repr(build_cli.call_args)
    assert "fresh-capability" not in repr(build_cli.call_args)
    assert "old-run" not in repr(overrides)
    assert "/old-tmp" not in repr(overrides)
    assert 'http://127.0.0.1:1"' not in repr(overrides)
    assert 'mcp_servers.gobby.env.TMPDIR="/fresh-tmp"' in overrides
    assert 'shell_environment_policy.set.TMPDIR="/fresh-tmp"' in overrides
    assert 'shell_environment_policy.set.TMPPREFIX="/fresh-tmp/zsh"' in overrides
    assert runner._test_runtime.last_request.env["TMPDIR"] == "/fresh-tmp"
    assert prepare_sandbox.await_args is not None
    assert prepare_sandbox.await_args.kwargs["allow_run_unix_sockets"] is True
    assert prepare_sandbox.await_args.kwargs["run_id"] == str(_SUCCESSOR_ID)
    assert f'mcp_servers.gobby.env.GOBBY_AGENT_RUN_ID="{_SUCCESSOR_ID}"' in overrides
    assert 'mcp_servers.gobby.env.GOBBY_DAEMON_URL="http://127.0.0.1:31579"' in overrides
    assert 'shell_environment_policy.set.GOBBY_DAEMON_URL="http://127.0.0.1:31579"' in overrides
    assert (
        'mcp_servers.gobby.env.GOBBY_MANAGED_EXECUTION_BOOTSTRAP="/fresh/grant.json"' in overrides
    )
    assert not any("GOBBY_AGENT_API_TOKEN" in override for override in overrides)
    for name, path in cache_env.items():
        assert f'shell_environment_policy.set.{name}="{path}"' in overrides
        assert f'mcp_servers.gobby.env.{name}="{path}"' in overrides


@pytest.mark.parametrize(
    ("provider", "base_env", "token_env"),
    [
        ("droid", "FACTORY_API_BASE_URL", "FACTORY_API_KEY"),
        ("grok", "GROK_API_BASE", "XAI_API_KEY"),
    ],
)
@pytest.mark.asyncio
async def test_resume_non_codex_endpoint_uses_provider_specific_environment(
    provider: str,
    base_env: str,
    token_env: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    metadata = _resume_metadata()
    metadata["provider"] = provider
    metadata["model"] = "endpoint:resume-test/provider-model"
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())
    monkeypatch.setattr(
        "gobby.agents.resume_executor.shutil.which",
        lambda _command: "/usr/bin/provider",
    )
    monkeypatch.setattr(
        resume_executor,
        "build_cli_command",
        MagicMock(return_value=([provider, "resume"], {})),
    )

    result = await resume_executor.resume_agent_run(
        _original_run(provider=provider),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
        daemon_config=DaemonConfig(
            ai={
                "generation": {
                    "endpoints": {
                        "resume-test": {
                            "protocol": "openai-compatible",
                            "wire_api": "chat-completions",
                            "api_base": "https://resume.example/v1",
                            "api_key": "resume-secret",
                            "model": "provider-model",
                        }
                    }
                }
            }
        ),
    )

    assert result.success is True
    spawn_env = runner._test_runtime.last_request.env
    assert spawn_env[base_env] == "https://resume.example/v1"
    assert spawn_env[token_env] == "resume-secret"


@pytest.mark.parametrize(("backend", "enforced"), [("srt", False), ("provider-native", True)])
@pytest.mark.asyncio
async def test_resume_persists_empty_wrap_prefix_for_inactive_srt(
    monkeypatch: pytest.MonkeyPatch, backend: str, enforced: bool
) -> None:
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())
    launch = SandboxLaunch(backend=backend, enforced=enforced)
    monkeypatch.setattr(resume_executor, "prepare_sandbox_launch", AsyncMock(return_value=launch))

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    launch_updates = storage.merge_resume_metadata.call_args_list[0].args[1]
    assert launch_updates["sandbox"] == {**launch.metadata(), "wrap_prefix": []}


@pytest.mark.asyncio
async def test_resume_reuses_persisted_claude_mcp_config(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    metadata["mcp_path"] = "/persisted/.mcp.json"
    metadata["strict_mcp"] = True
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    wrapped = runner._test_runtime.last_request.command
    command = wrapped[wrapped.index("--") + 1 :]
    assert command[0:3] == ["/managed/provider", "--resume", "native-123"]
    assert command[command.index("--mcp-config") + 1] == "/persisted/.mcp.json"
    assert command.index("--strict-mcp-config") == command.index("--mcp-config") + 2
    assert command.index("--strict-mcp-config") < command.index("Continue")
    assert command[-1] == "Continue"
    successor_metadata = prepare.call_args.kwargs["resume_metadata_json"]
    assert successor_metadata["mcp_path"] == "/persisted/.mcp.json"
    assert successor_metadata["strict_mcp"] is True
    launch_updates = storage.merge_resume_metadata.call_args_list[0].args[1]
    assert launch_updates["sandbox"]["wrap_prefix"] == wrapped[: wrapped.index("--") + 1]
    assert "mcp_path" not in launch_updates
    assert "strict_mcp" not in launch_updates
    # Claude Code connects `--mcp-config` servers without blocking the session and
    # waits only for the ones the config marks `alwaysLoad`, then for no longer than
    # `MCP_CONNECT_TIMEOUT_MS`. Its 5s default is under the cold start of
    # `uv run ... gobby mcp-server` in an agent sandbox, so a resumed agent would
    # reach the model before its Gobby tools exist.
    assert int(runner._test_runtime.last_request.env["MCP_CONNECT_TIMEOUT_MS"]) >= 30000
    assert int(runner._test_runtime.last_request.env["MCP_TIMEOUT"]) >= 120000


@pytest.mark.asyncio
async def test_resume_discovers_workspace_mcp_config_for_claude(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    mcp_config = tmp_path / ".mcp.json"
    mcp_config.write_text(
        '{"mcpServers":{"gobby":{"command":"uv","args":["run","gobby","mcp-server"]}}}',
        encoding="utf-8",
    )
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    metadata["cwd"] = str(tmp_path)
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    wrapped = runner._test_runtime.last_request.command
    command = wrapped[wrapped.index("--") + 1 :]
    assert command[0:3] == ["/managed/provider", "--resume", "native-123"]
    assert command[command.index("--mcp-config") + 1] == str(mcp_config)
    assert command.index("--strict-mcp-config") < command.index("Continue")
    assert command[-1] == "Continue"
    launch_updates = storage.merge_resume_metadata.call_args_list[0].args[1]
    assert launch_updates["mcp_path"] == str(mcp_config)
    assert launch_updates["strict_mcp"] is True
    ordered = [name for name, _args, _kwargs in storage.mock_calls]
    assert ordered.index("merge_resume_metadata") < ordered.index("transition_resume_phase")
    assert int(runner._test_runtime.last_request.env["MCP_TIMEOUT"]) >= 120000


@pytest.mark.asyncio
async def test_resume_without_mcp_config_still_sets_claude_server_connect_deadline(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    # The Gobby server usually comes from user-scope Claude config, which a
    # workspace without `.mcp.json` still loads, so its connect deadline applies.
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    metadata["cwd"] = str(tmp_path)
    runner = _runner(storage=MagicMock())
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    request = runner._test_runtime.last_request
    assert "--mcp-config" not in request.command
    assert "MCP_CONNECT_TIMEOUT_MS" not in request.env
    assert int(request.env["MCP_TIMEOUT"]) >= 120000


@pytest.mark.asyncio
async def test_resumed_claude_launch_carries_the_managed_agent_env(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    # A resumed launch must not bring back the prompt suggestion that composer
    # probes read as an operator draft, nor Claude's own auto-memory.
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    metadata["cwd"] = str(tmp_path)
    runner = _runner(storage=MagicMock())
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    env = runner._test_runtime.last_request.env
    assert env["CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION"] == "false"
    assert env["CLAUDE_CODE_DISABLE_AUTO_MEMORY"] == "1"


@pytest.mark.parametrize(
    ("enforced", "expected"),
    [
        (True, {"sandbox": {"enabled": False}, "idleCompaction": False}),
        (False, {"idleCompaction": False}),
    ],
    ids=["srt", "unsandboxed"],
)
@pytest.mark.asyncio
async def test_resumed_claude_launch_carries_one_settings_with_idle_compaction_off(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    enforced: bool,
    expected: dict[str, Any],
) -> None:
    # Resume must match the spawn launch: SRT disables Claude's own sandbox inside
    # the wrapper, and every managed launch turns idle compaction off.
    metadata = _resume_metadata()
    metadata["provider"] = "claude"
    metadata["cwd"] = str(tmp_path)
    runner = _runner(storage=MagicMock())
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())
    if not enforced:
        monkeypatch.setattr(
            resume_executor,
            "prepare_sandbox_launch",
            AsyncMock(return_value=SandboxLaunch(backend="srt", enforced=False)),
        )

    result = await resume_executor.resume_agent_run(
        _original_run(provider="claude"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    command = list(runner._test_runtime.last_request.command)
    # Count only Claude's argv, never the SRT runner's own policy-file --settings.
    claude_argv = command[command.index("--") + 1 :] if "--" in command else command
    assert claude_argv.count("--settings") == 1, claude_argv
    settings = json.loads(claude_argv[claude_argv.index("--settings") + 1])
    assert settings == expected
    assert claude_argv[-1] == "Continue"


@pytest.mark.asyncio
async def test_successor_metadata_strips_inherited_protocol_keys(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    metadata = _resume_metadata()
    metadata.update(
        {
            "daemon_stop_resume_phase": "finalized",
            "daemon_stop_resume_consumed_at": "2026-05-30T00:00:00+00:00",
            "daemon_stop_resume_consumed_by_run_id": "stale-successor",
            "daemon_stop_resume_failure_count": 2,
            "daemon_stop_resume_finalized_at": "2026-05-30T00:00:00+00:00",
            "daemon_stop_resume_terminal_id": "stale-terminal",
            "daemon_stop_resume_spawn_key": "stale-key",
            "daemon_stop_orphan_reap_started_at": "2026-05-30T00:00:00+00:00",
            "daemon_stop_orphan_reap_requested_at": "2026-05-30T00:00:00+00:00",
            "daemon_stop_orphan_reaped_at": "2026-05-30T00:00:00+00:00",
            "reconciliation_pending": True,
            "resumed_from_run_id": "stale",
        }
    )
    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    successor_metadata = prepare.call_args.kwargs["resume_metadata_json"]
    refreshed_keys = {
        "daemon_stop_resume_phase",
        "resumed_from_run_id",
    }
    for key in resume_executor._INHERITED_PROTOCOL_KEYS:
        assert key in metadata, f"test must seed protocol key {key!r}"
        if key in refreshed_keys:
            continue
        assert key not in successor_metadata, f"protocol key {key!r} leaked into successor"
    assert successor_metadata["resumed_from_run_id"] == _original_run().id
    assert successor_metadata["daemon_stop_resume_phase"] == "prepared"
    assert "daemon_stop_resume_spawn_key" not in successor_metadata


@pytest.mark.asyncio
async def test_daemon_stop_resume_uses_terminal_id_and_spawn_key(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.storage import daemon_resume_keys

    storage = MagicMock()
    runner = _runner(storage=storage)
    spawner = MagicMock()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=_resume_metadata(),
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    identity_writes = [
        call.args[1]
        for call in storage.merge_resume_metadata.call_args_list
        if daemon_resume_keys.TERMINAL_ID_KEY in call.args[1]
        or daemon_resume_keys.SPAWN_KEY_KEY in call.args[1]
    ]
    assert identity_writes
    written = identity_writes[-1]
    assert daemon_resume_keys.TERMINAL_ID_KEY in written
    assert daemon_resume_keys.SPAWN_KEY_KEY in written
    assert all("session_name" not in key for key in written)
    assert all("planned" not in key for key in written)
    runtime_kwargs = storage.update_runtime.call_args.kwargs
    assert runtime_kwargs["terminal_id"] == written[daemon_resume_keys.TERMINAL_ID_KEY]


@pytest.mark.asyncio
async def test_resume_vllm_endpoint_reports_unresolved_secret(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An unresolved $secret: api_key fails the resume contract instead of raising."""
    metadata = _resume_metadata()
    metadata["model"] = "endpoint:metal/Qwen/Qwen2.5-7B-Instruct"
    runner = _runner(storage=MagicMock())
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    _patch_common(monkeypatch, spawner=spawner, finalize=AsyncMock())
    monkeypatch.setattr(resume_executor, "build_cli_command", MagicMock())
    monkeypatch.setattr(
        resume_executor,
        "ensure_local_model",
        AsyncMock(return_value="Qwen/Qwen2.5-7B-Instruct"),
    )

    result = await resume_executor.resume_agent_run(
        _original_run(),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
        daemon_config=DaemonConfig(
            ai={
                "generation": {
                    "endpoints": {
                        "metal": {
                            "protocol": "vllm",
                            "api_base": "http://127.0.0.1:8000/v1",
                            "api_key": "$secret:missing",
                            "model": "Qwen/Qwen2.5-7B-Instruct",
                        }
                    }
                }
            }
        ),
    )

    assert result.success is False
    assert "secret" in (result.error or "")
    assert runner._test_runtime.create_calls == 0


@pytest.mark.parametrize(
    ("execution_mode", "cli_mode", "prompt_flag"),
    [
        ("interactive", "terminal", "--prompt-interactive"),
        ("one_shot", "agent", "--print"),
        (None, "agent", "--print"),
    ],
)
@pytest.mark.asyncio
async def test_agy_resume_uses_conversation_and_preserves_terminal_lifetime(
    monkeypatch: pytest.MonkeyPatch, execution_mode: str | None, cli_mode: str, prompt_flag: str
) -> None:
    from gobby.agents.provider_capabilities import agent_run_is_headless

    metadata = _resume_metadata()
    metadata.update(provider="agy", auto_approve=True)
    if execution_mode is not None:
        metadata.update(execution_mode=execution_mode, provider_cli_mode=cli_mode)
    runner = _runner()
    spawner = MagicMock()
    spawner.spawn.return_value = _spawn_result()
    finalize = AsyncMock()
    prepare = _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    record = SimpleNamespace(
        supported=True,
        reason="Antigravity 1.1.18 meets required version 1.1.18.",
    )
    monkeypatch.setattr(
        resume_executor,
        "ensure_agy_support",
        AsyncMock(return_value=record),
        raising=False,
    )

    result = await resume_executor.resume_agent_run(
        _original_run(provider="agy"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is True
    command = runner._test_runtime.last_request.command
    assert "--conversation" in command
    assert "--add-dir" in command
    conversation_at = command.index("--conversation")
    add_dir_at = command.index("--add-dir")
    assert command[conversation_at : conversation_at + 2] == [
        "--conversation",
        "native-123",
    ]
    assert command[add_dir_at : add_dir_at + 2] == ["--add-dir", "/repo"]
    assert "--dangerously-skip-permissions" in command
    assert "--mode" not in command
    prompt_at = command.index(prompt_flag)
    assert command[prompt_at : prompt_at + 2] == [prompt_flag, "Continue"]
    successor = prepare.call_args.kwargs["resume_metadata_json"]
    assert successor["provider_cli_mode"] == cli_mode
    assert agent_run_is_headless(
        SimpleNamespace(provider="agy", resume_metadata_json=successor)
    ) == (execution_mode != "interactive")
    assert result.error != "resume_unsupported_provider:agy"


@pytest.mark.asyncio
async def test_agy_resume_refuses_unsupported_record_before_spawn(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    metadata = _resume_metadata()
    metadata["provider"] = "agy"
    runner = _runner()
    spawner = MagicMock()
    finalize = AsyncMock()
    _patch_common(monkeypatch, spawner=spawner, finalize=finalize)
    record = SimpleNamespace(
        supported=False,
        reason="Installed Antigravity version 1.1.0 does not meet required version 1.1.18.",
    )
    monkeypatch.setattr(
        resume_executor,
        "ensure_agy_support",
        AsyncMock(return_value=record),
        raising=False,
    )

    result = await resume_executor.resume_agent_run(
        _original_run(provider="agy"),
        resume_metadata=metadata,
        runner=runner,
        session_manager=MagicMock(),
    )

    assert result.success is False
    assert result.error == record.reason
    assert runner._test_runtime.last_request is None
