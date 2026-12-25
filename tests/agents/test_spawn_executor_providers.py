import json
import logging
import tomllib
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.agents import spawn_executor_codex
from gobby.agents.agent_workspaces import session_workspace_dir
from gobby.agents.sandbox import SandboxConfig, compute_sandbox_paths
from gobby.agents.session import ChildSessionManager
from gobby.agents.spawn import PreparedSpawn
from gobby.agents.spawn_executor_providers import (
    ProviderSpawnPlan,
    _agent_prompt_prefix,
    _prepare_provider_sandbox,
    prepare_agy_spawn,
    prepare_claude_spawn,
    prepare_codex_spawn,
    prepare_grok_spawn,
)
from gobby.agents.spawn_models import SpawnRequest, SpawnResult
from gobby.agents.srt_runtime import SandboxLaunch, SrtRuntimeError
from gobby.agents.srt_settings import render_srt_settings
from gobby.storage.project_checkouts import (
    CheckoutNotFoundError,
    CheckoutSentinelRejectedError,
    MissingMachineContextError,
)
from gobby.storage.sessions import SessionManager
from gobby.utils.project_context import get_project_sandbox_config
from tests.agents.prepared_spawn import prepared_spawn
from tests.fixtures.agent_definitions import make_agent_definition
from tests.fixtures.workspace_seat import WorkspaceSeat


@pytest.mark.parametrize(
    ("execution_mode", "prompt_flag"),
    [
        ("interactive", "--prompt-interactive"),
        ("one_shot", "--print"),
        ("unknown", "--print"),
        (None, "--print"),
    ],
)
@pytest.mark.asyncio
async def test_agy_spawn_uses_requested_terminal_lifetime(
    monkeypatch: pytest.MonkeyPatch, execution_mode: str | None, prompt_flag: str
) -> None:
    from gobby.agents.provider_capabilities import agent_run_is_headless

    request, _, _ = _sandbox_request()
    request = replace(
        request,
        provider="agy",
        prompt="--literal prompt",
        model="gemini-2.5-flash",
        effective_reasoning_effort="high",
        session_manager=MagicMock(),
        resume_metadata_json={"execution_mode": execution_mode} if execution_mode else {},
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=SandboxLaunch(backend="srt", enforced=True)),
    )
    record_launch = MagicMock()
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", record_launch
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())

    plan = await prepare_agy_spawn(request)

    assert isinstance(plan, ProviderSpawnPlan)
    assert plan.command == [
        "agy",
        "--dangerously-skip-permissions",
        "--add-dir",
        "/workspace",
        "--model",
        "gemini-2.5-flash",
        "--effort",
        "high",
        prompt_flag,
        "--literal prompt",
        "--sandbox=false",
    ]
    cli_mode = record_launch.call_args.kwargs.get("provider_cli_mode")
    assert agent_run_is_headless(
        SimpleNamespace(provider="agy", resume_metadata_json={"provider_cli_mode": cli_mode})
    ) == (execution_mode != "interactive")


def test_spawn_preamble_renders_launch_assignment(monkeypatch: pytest.MonkeyPatch) -> None:
    request, _, _ = _sandbox_request()
    request.agent_name = "assigned-seat"
    request.session_manager = MagicMock()
    request.initial_variables = {"seat_context": {"worktree": "custom"}}
    body = make_agent_definition(
        name="assigned-seat", prompts={"agent": "Assigned worktree {{ seat_context.worktree }}."}
    )
    resolver = MagicMock(return_value=body)
    monkeypatch.setattr("gobby.workflows.agent_resolver.resolve_agent", resolver)

    assert _agent_prompt_prefix(request) == "Assigned worktree custom."
    resolver.assert_called_once_with(
        "assigned-seat", request.session_manager._storage.db, project_id="project"
    )


def _sandbox_request() -> tuple[SpawnRequest, PreparedSpawn, MagicMock]:
    run_manager = MagicMock()
    spawn_context = prepared_spawn(
        session_id="child",
        agent_run_id="actual-run",
        env_vars={"GOBBY_SESSION_ID": "child"},
    )
    request = SpawnRequest(
        prompt="work",
        cwd="/workspace",
        provider="codex",
        session_id="parent",
        run_id="requested-run",
        parent_session_id="parent",
        project_id="project",
        run_manager=run_manager,
        sandbox_config=SandboxConfig(enabled=True, backend="srt"),
        prepared_spawn=spawn_context,
    )
    return request, spawn_context, run_manager


def _seat_request(seat: WorkspaceSeat) -> tuple[SpawnRequest, PreparedSpawn]:
    """A sandboxed spawn whose child is a real session row in a registered project."""
    request, prepared, _ = _sandbox_request()
    spawn_context = replace(prepared, session_id=seat.session_id)
    request.prepared_spawn = spawn_context
    request.session_manager = ChildSessionManager(SessionManager(seat.db))
    request.project_id = seat.project_id
    return request, spawn_context


@pytest.mark.parametrize("execution_mode", ["one_shot", "interactive"])
@pytest.mark.asyncio
async def test_grok_spawn_preserves_standing_seat_lifetime(
    monkeypatch: pytest.MonkeyPatch, execution_mode: str
) -> None:
    request, _, _ = _sandbox_request()
    request = replace(
        request,
        provider="grok",
        agent_name="fixture-definition-fc0c281e",
        model="grok-4.7",
        effective_reasoning_effort="xhigh",
        session_manager=MagicMock(),
        resume_metadata_json={"execution_mode": execution_mode},
    )
    sandbox = AsyncMock(return_value=SandboxLaunch(backend="srt", enforced=True))
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers._prepare_provider_sandbox", sandbox)
    record_launch = MagicMock()
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", record_launch
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())

    plan = await prepare_grok_spawn(request)

    assert isinstance(plan, ProviderSpawnPlan)
    expected = [
        "grok",
        "--always-approve",
        "--no-alt-screen",
        "--cwd",
        "/workspace",
        "--model",
        "grok-4.7",
        "--reasoning-effort",
        "xhigh",
    ]
    if execution_mode == "one_shot":
        expected.append("--single")
    assert plan.command == [*expected, "work"]
    assert plan.launch.enforced
    assert plan.env["GOBBY_SESSION_ID"] == "child"
    sandbox.assert_awaited_once()
    assert record_launch.call_args.kwargs["provider_cli_mode"] == (
        "terminal" if execution_mode == "interactive" else "agent"
    )


@pytest.mark.parametrize("agent_name", ["task-close-reviewer", "backend-developer"])
@pytest.mark.parametrize(
    ("backend", "enforced"),
    [("srt", True), ("srt", False), ("provider-native", True)],
)
@pytest.mark.asyncio
async def test_claude_spawn_preserves_housekeeping_settings_for_every_seat(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, agent_name: str, backend: str, enforced: bool
) -> None:
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "host-home")
    request, _, _ = _sandbox_request()
    request = replace(
        request,
        provider="claude",
        agent_name=agent_name,
        session_manager=MagicMock(),
        extra_env={
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "",
            "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL": "0",
            "XDG_CACHE_HOME": str(tmp_path / "run-cache"),
        },
    )
    launch = SandboxLaunch(backend=backend, enforced=enforced)
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=launch),
    )
    record_launch = MagicMock()
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", record_launch
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())

    plan = await prepare_claude_spawn(request)

    assert isinstance(plan, ProviderSpawnPlan)
    assert plan.env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] == ""
    assert plan.env["CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL"] == "0"
    assert record_launch.call_args.kwargs["env"] == plan.env
    assert plan.launch is launch


_RESOLVER_SETTINGS = {
    "allowManagedPermissionRulesOnly": True,
    "sandbox": {"enabled": True, "allowUnsandboxedCommands": False},
}


def _only_claude_settings(command: list[str]) -> dict[str, object]:
    """Parse the single ``--settings`` payload of a Claude argv."""
    assert command.count("--settings") == 1, command
    payload = json.loads(command[command.index("--settings") + 1])
    assert isinstance(payload, dict)
    return payload


@pytest.mark.parametrize(
    ("launch", "expected"),
    [
        (
            SandboxLaunch(backend="srt", enforced=True),
            {"sandbox": {"enabled": False}, "idleCompaction": False},
        ),
        (
            SandboxLaunch(
                backend="provider-native",
                enforced=True,
                provider_args=["--settings", json.dumps(_RESOLVER_SETTINGS)],
            ),
            {**_RESOLVER_SETTINGS, "idleCompaction": False},
        ),
        (SandboxLaunch(backend="srt", enforced=False), {"idleCompaction": False}),
    ],
    ids=["srt", "provider-native", "unsandboxed"],
)
@pytest.mark.asyncio
async def test_claude_spawn_carries_one_settings_with_idle_compaction_off(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    launch: SandboxLaunch,
    expected: dict[str, object],
) -> None:
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "host-home")
    request, _, _ = _sandbox_request()
    request = replace(request, provider="claude", session_manager=MagicMock())
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=launch),
    )
    record_launch = MagicMock()
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", record_launch
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())

    plan = await prepare_claude_spawn(request)

    assert isinstance(plan, ProviderSpawnPlan)
    assert _only_claude_settings(plan.command) == expected
    assert plan.command[-1] == "work"
    # Resume re-derives from the raw resolver output, so the record keeps it unmerged.
    assert record_launch.call_args.kwargs["sandbox_args"] == launch.provider_args


@pytest.mark.parametrize(
    ("launch", "expected_sandbox"),
    [
        (
            SandboxLaunch(backend="srt", enforced=True),
            {"enabled": False, "allowUnsandboxedCommands": True},
        ),
        (
            SandboxLaunch(
                backend="provider-native",
                enforced=True,
                provider_args=["--settings", json.dumps(_RESOLVER_SETTINGS)],
            ),
            # The preflighted resolver policy outranks the caller's sandbox keys.
            {"enabled": True, "allowUnsandboxedCommands": False},
        ),
    ],
    ids=["srt", "provider-native"],
)
@pytest.mark.asyncio
async def test_claude_spawn_folds_caller_settings_under_the_managed_keys(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    launch: SandboxLaunch,
    expected_sandbox: dict[str, object],
) -> None:
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "host-home")
    request, _, _ = _sandbox_request()
    request = replace(
        request,
        provider="claude",
        session_manager=MagicMock(),
        provider_args=(
            "--add-dir",
            "/opt/shared",
            "--settings",
            '{"idleCompaction": true, "sandbox": {"enabled": true,'
            ' "allowUnsandboxedCommands": true}, "theme": "dark"}',
        ),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=launch),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", MagicMock()
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())

    plan = await prepare_claude_spawn(request)

    assert isinstance(plan, ProviderSpawnPlan)
    settings = _only_claude_settings(plan.command)
    assert settings["idleCompaction"] is False
    assert settings["theme"] == "dark"
    assert settings["sandbox"] == expected_sandbox
    add_dir = plan.command.index("--add-dir")
    assert plan.command[add_dir + 1] == "/opt/shared"


@pytest.mark.parametrize(
    ("declared_store", "lookup_error"),
    [
        (True, None),
        (False, None),
        (True, CheckoutNotFoundError),
        (True, CheckoutSentinelRejectedError),
        (True, MissingMachineContextError),
    ],
)
@pytest.mark.asyncio
async def test_sandbox_policy_grants_only_declared_main_nextest_store(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    workspace_seat: WorkspaceSeat,
    declared_store: bool,
    lookup_error: type[ValueError] | None,
) -> None:
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "home")
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    main = tmp_path / "main"
    lane = tmp_path / "lane"
    for root, grants in (
        (main, [".gobby/tmp", ".nextest"] if declared_store else [".gobby/tmp"]),
        (lane, [".gobby/tmp", ".nextest"]),
    ):
        (root / ".gobby").mkdir(parents=True)
        (root / ".gobby/project.json").write_text(
            json.dumps({"id": "project", "sandbox": {"extra_write_paths": grants}})
        )
    request, spawn_context = _seat_request(workspace_seat)
    request.machine_id = "machine"
    request.project_path = str(lane)
    request.cwd = str(lane)
    request.agent_name = "backend-developer"
    request.resume_metadata_json = {}
    lookup = MagicMock(
        return_value=str(main),
        side_effect=lookup_error("Primary checkout unavailable") if lookup_error else None,
    )
    monkeypatch.setattr("gobby.storage.project_checkouts.require_root", lookup)
    captured_writes: list[str] = []

    async def launch(
        *, config: SandboxConfig, workspace_path: str, env: dict[str, str], **_kwargs: object
    ) -> SandboxLaunch:
        paths = await compute_sandbox_paths(config, workspace_path, provider="codex", env=env)
        settings = render_srt_settings(paths)
        captured_writes.extend(settings["filesystem"]["allowWrite"])
        return SandboxLaunch(backend="srt", enforced=True)

    monkeypatch.setattr("gobby.agents.spawn_executor_providers.prepare_sandbox_launch", launch)
    result = await _prepare_provider_sandbox(
        request, spawn_context, "codex", {"GOBBY_SESSION_ID": spawn_context.session_id}
    )

    assert isinstance(result, SandboxLaunch)
    lookup.assert_called_once_with(workspace_seat.db, workspace_seat.project_id, "machine")
    expected_store = declared_store and lookup_error is None
    assert (str(main / ".nextest") in captured_writes) is expected_store
    assert str(main) not in captured_writes
    assert str(main / ".gobby/tmp") not in captured_writes
    assert str(lane / ".nextest") in captured_writes
    persisted = SandboxConfig.model_validate(request.resume_metadata_json["sandbox_config"])
    assert (str(main / ".nextest") in persisted.extra_write_paths) is expected_store


@pytest.mark.asyncio
async def test_spawn_creates_absent_directory_write_grants_before_the_sandbox_starts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, workspace_seat: WorkspaceSeat
) -> None:
    # SRT refuses to create an absent ancestor of a denyWrite entry. The control
    # denies under each grant stay, so spawn must create the grant directories
    # first, or a fresh worktree cannot create .nextest or .gobby/tmp (#24949).
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "home")
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    # Provider runtime roots exist on any provisioned host; only declared grants are fresh.
    for runtime_root in (".codex", ".gobby/hooks/inbox"):
        (tmp_path / "home" / runtime_root).mkdir(parents=True)
    lane = tmp_path.resolve() / "lane"
    (lane / ".gobby").mkdir(parents=True)
    (lane / "notes.txt").write_text("kept")
    grants = [".gobby/tmp", ".nextest", "notes.txt", "logs/*.log"]
    (lane / ".gobby/project.json").write_text(
        json.dumps({"id": "project", "sandbox": {"extra_write_paths": grants}})
    )
    # The seat's own folder is named from its session row, which spawn reads at spawn time.
    request, spawn_context = _seat_request(workspace_seat)
    request.machine_id = "machine"
    request.project_path = str(lane)
    request.cwd = str(lane)
    request.agent_name = "backend-developer"
    request.resume_metadata_json = {}
    read_config = MagicMock(wraps=get_project_sandbox_config)
    monkeypatch.setattr("gobby.utils.project_context.get_project_sandbox_config", read_config)
    monkeypatch.setattr(
        "gobby.storage.project_checkouts.require_root",
        MagicMock(side_effect=CheckoutNotFoundError("Primary checkout unavailable")),
    )
    granted: list[str] = []
    denied: list[str] = []
    # Disk state SRT sees when the seat starts.
    at_launch: dict[str, bool] = {}
    absent_roots: list[str] = []

    async def launch(
        *, config: SandboxConfig, workspace_path: str, env: dict[str, str], **_kwargs: object
    ) -> SandboxLaunch:
        paths = await compute_sandbox_paths(config, workspace_path, provider="codex", env=env)
        filesystem = render_srt_settings(paths)["filesystem"]
        granted.extend(filesystem["allowWrite"])
        denied.extend(filesystem["denyWrite"])
        at_launch.update(
            nextest_dir=(lane / ".nextest").is_dir(),
            tmp_dir=(lane / ".gobby/tmp").is_dir(),
            file_grant_is_file=(lane / "notes.txt").is_file(),
            glob_parent_exists=(lane / "logs").exists(),
        )
        # No denyWrite entry may sit below an allowWrite root that is absent at launch.
        absent_roots.extend(
            root
            for root in filesystem["allowWrite"]
            if not Path(root).exists()
            and any(Path(deny).is_relative_to(root) for deny in filesystem["denyWrite"])
        )
        return SandboxLaunch(backend="srt", enforced=True)

    monkeypatch.setattr("gobby.agents.spawn_executor_providers.prepare_sandbox_launch", launch)
    result = await _prepare_provider_sandbox(
        request, spawn_context, "codex", {"GOBBY_SESSION_ID": spawn_context.session_id}
    )

    assert isinstance(result, SandboxLaunch)
    # Control denies under the grants stay; the grant directories must exist instead.
    assert str(lane / ".nextest/.claude/settings.json") in denied
    assert str(lane / ".gobby/tmp/.codex/hooks.json") in denied
    assert (lane / "notes.txt").read_text() == "kept"
    assert {str(lane / ".nextest"), str(lane / ".gobby/tmp")} <= set(granted)
    seat_folder = session_workspace_dir(
        workspace_seat.project_name, "backend-developer", workspace_seat.seq_num
    )
    assert str(seat_folder.resolve()) in granted
    assert absent_roots == []
    assert at_launch == {
        "nextest_dir": True,
        "tmp_dir": True,
        "file_grant_is_file": True,
        "glob_parent_exists": False,
    }
    assert read_config.call_count == 1
    directories = request.resume_metadata_json["sandbox_directory_write_paths"]
    assert str(lane / ".nextest") in directories
    assert str(lane / ".gobby/tmp") in directories
    assert str(lane / "notes.txt") not in directories
    assert str(lane / "logs/*.log") not in directories


@pytest.mark.asyncio
async def test_codex_spawn_uses_sandbox_effective_cache_paths(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request, spawn_context, _ = _sandbox_request()
    cache_env = {
        "UV_CACHE_DIR": "/sandbox/cache/uv",
        "CARGO_HOME": "/sandbox/shared/cargo-home",
        "CARGO_TARGET_DIR": "/sandbox/checkout/cargo-target",
    }
    spawn_context.env_vars.update({name: f"/operator/{name}" for name in cache_env})
    request = replace(request, project_path="/main/repo", session_manager=MagicMock())
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=SandboxLaunch(backend="srt", enforced=True, provider_env=cache_env)),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", MagicMock()
    )
    seed_trust = MagicMock()
    live_models = MagicMock(return_value=("gpt-future-policy",))
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", seed_trust)
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers.active_codex_launch_models", live_models
    )
    build_command = MagicMock(return_value=(["codex"], {}))
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.build_cli_command", build_command)

    result = await prepare_codex_spawn(request)

    assert isinstance(result, ProviderSpawnPlan)
    assert request.run_manager is not None
    live_models.assert_called_once_with(request.run_manager.db, request.project_id)
    seed_trust.assert_called_once_with("codex", request.cwd, ("gpt-future-policy",))
    config = tomllib.loads("\n".join(build_command.call_args.kwargs["config_overrides"]))
    for name, path in cache_env.items():
        assert config["shell_environment_policy"]["set"][name] == path
        assert config["mcp_servers"]["gobby"]["env"][name] == path


@pytest.mark.parametrize("agent_name", ["task-close-reviewer", "backend-developer"])
@pytest.mark.asyncio
async def test_codex_launch_preserves_plugins_for_every_seat(
    monkeypatch: pytest.MonkeyPatch, agent_name: str
) -> None:
    request, _, _ = _sandbox_request()
    request = replace(
        request,
        agent_name=agent_name,
        project_path="/main/repo",
        session_manager=MagicMock(),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=SandboxLaunch(backend="provider-native", enforced=False)),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", MagicMock()
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())
    build_command = MagicMock(return_value=(["codex"], {}))
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.build_cli_command", build_command)

    await prepare_codex_spawn(request)

    overrides = build_command.call_args.kwargs["config_overrides"]
    assert "mcp_servers.gobby.required=true" in overrides
    assert "features.plugins=false" not in overrides
    assert "features.remote_plugin=false" not in overrides
    assert 'plugins."unified-computer-use@openai-bundled".enabled=false' not in overrides
    assert "mcp_servers.node_repl.enabled=false" not in overrides


@pytest.mark.asyncio
async def test_srt_codex_legacy_reviewer_uses_ordinary_agent_launch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request, _, _ = _sandbox_request()
    request = replace(
        request,
        agent_name="task-close-reviewer",
        prompt="Review task close",
        session_manager=MagicMock(),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_managed_code_index",
        AsyncMock(return_value=None),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._prepare_provider_sandbox",
        AsyncMock(return_value=SandboxLaunch(backend="srt", enforced=True)),
    )
    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers._record_resume_launch_details", MagicMock()
    )
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.pre_approve_directory", MagicMock())
    build_command = MagicMock(return_value=(["codex"], {}))
    monkeypatch.setattr("gobby.agents.spawn_executor_providers.build_cli_command", build_command)

    plan = await prepare_codex_spawn(request)

    assert not isinstance(plan, SpawnResult)
    assert plan.command == ["codex"]
    assert plan.codex_prompt == "Review task close"
    assert build_command.call_args.kwargs["mode"] == "agent"
    assert build_command.call_args.kwargs["prompt"] == ""
    assert 'sandbox_mode="danger-full-access"' in build_command.call_args.kwargs["config_overrides"]
    assert "external_sandbox_enforced" not in build_command.call_args.kwargs


@pytest.mark.asyncio
async def test_headless_codex_persona_is_marked_before_runtime_start(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request, _, _ = _sandbox_request()
    request = replace(request, session_manager=MagicMock())
    plan = ProviderSpawnPlan(
        command=["codex", "exec", "Review"],
        env={},
        launch=SandboxLaunch(backend="srt", enforced=True),
        auth_cli="codex",
        child_session_id="child",
        agent_run_id="actual-run",
        codex_prompt=None,
        inject_persona=True,
    )
    events: list[tuple[str, object]] = []

    def mark_persona(child_session_id: str, values: dict[str, bool]) -> None:
        events.append(("mark", (child_session_id, values)))

    monkeypatch.setattr(
        "gobby.workflows.state_manager.SessionVariableManager",
        lambda _db: SimpleNamespace(merge_variables=mark_persona),
    )
    monkeypatch.setattr(spawn_executor_codex, "prepare_codex_spawn", AsyncMock(return_value=plan))
    result = SpawnResult(
        success=True, run_id="actual-run", child_session_id="child", status="running"
    )

    async def runtime_spawn(_request: SpawnRequest, _plan: ProviderSpawnPlan) -> SpawnResult:
        events.append(("spawn", (_request, _plan)))
        return result

    monkeypatch.setattr("gobby.agents.spawn_executor._runtime_spawn", runtime_spawn)

    spawned = await spawn_executor_codex._spawn_codex_terminal(request)
    assert spawned is result
    assert spawned.success is True
    assert events == [
        ("mark", ("child", {"_agent_context_injected": True})),
        ("spawn", (request, plan)),
    ]


@pytest.mark.parametrize(
    ("exception", "expected_detail"),
    [
        (TimeoutError(), "TimeoutError"),
        (
            SrtRuntimeError("managed SRT preflight timed out"),
            "SrtRuntimeError: managed SRT preflight timed out",
        ),
    ],
)
@pytest.mark.asyncio
async def test_sandbox_failure_names_exception_class(
    monkeypatch: pytest.MonkeyPatch,
    exception: Exception,
    expected_detail: str,
) -> None:
    request, spawn_context, run_manager = _sandbox_request()

    async def fail_sandbox_launch(**_kwargs: object) -> None:
        raise exception

    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers.prepare_sandbox_launch",
        fail_sandbox_launch,
    )

    result = await _prepare_provider_sandbox(
        request, spawn_context, "codex", {"GOBBY_SESSION_ID": spawn_context.session_id}
    )

    assert isinstance(result, SpawnResult)
    expected_error = f"Sandbox startup failed closed for codex: {expected_detail}"
    assert result.error == expected_error
    run_manager.fail.assert_called_once_with("actual-run", expected_error)


@pytest.mark.asyncio
async def test_sandbox_failure_logs_traceback(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    request, spawn_context, _run_manager = _sandbox_request()
    exception = TimeoutError()

    async def fail_sandbox_launch(**_kwargs: object) -> None:
        raise exception

    monkeypatch.setattr(
        "gobby.agents.spawn_executor_providers.prepare_sandbox_launch",
        fail_sandbox_launch,
    )
    caplog.set_level(logging.WARNING, logger="gobby.agents.spawn_executor_providers")

    result = await _prepare_provider_sandbox(
        request, spawn_context, "codex", {"GOBBY_SESSION_ID": spawn_context.session_id}
    )

    assert isinstance(result, SpawnResult)
    records = [
        record
        for record in caplog.records
        if record.message == "Sandbox startup failed closed for codex: TimeoutError"
    ]
    assert len(records) == 1
    record = records[0]
    assert record.levelno == logging.WARNING
    assert record.exc_info is not None
    assert record.exc_info[1] is exception
