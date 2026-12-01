"""Local spawn runner for the agents launch vector family.

A ``local_spawn`` case prepares a child seat with the real ``prepare_terminal_spawn`` on the
case's database and launches it through ``execute_spawn``. The fake launcher binds a
``FakeRuntime`` and an in-memory terminal store to the request, so the recorded launch is the
argv, working directory, environment keys and title the provider path handed the runtime.

Doubled collaborators, each logged in the case's call log: the provider trust-profile write,
the Codex prompt delivery task, the AGY version probe, and the provider-native sandbox
resolver (its policy embeds host paths, so the double answers a fixed policy that names the
case's own paths). The ``input.runtime`` block scripts the fake runtime: ``typed_fail`` and
``fail_spawn`` fail the prepare, ``commit_error`` fails the commit after the host may have run.
"""

from __future__ import annotations

import contextlib
import json
from collections.abc import Iterator, Mapping
from typing import Any

from gobby.agents import sandbox as sandbox_module
from gobby.agents import spawn_executor_codex, spawn_executor_providers, srt_runtime
from gobby.agents.sandbox import ResolvedSandboxPaths, SandboxConfig
from gobby.agents.session import ChildSessionManager
from gobby.agents.spawn import prepare_terminal_spawn
from gobby.agents.spawn_executor import execute_spawn
from gobby.agents.spawn_models import SpawnRequest
from gobby.config.app import DaemonConfig
from gobby.providers import version_gate
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.terminals.host_client import CommitTransportError
from gobby.utils.daemon_git import GitFailed
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID, CaseContext
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime

AGY_VERSION_OUTPUT = f"agy {version_gate.AGY_REQUIRED_VERSION}"


SANDBOX_POLICY = {"sandbox": {"enabled": True, "allowUnsandboxedCommands": False}}
"""The provider-native policy the resolver double answers in place of one listing host paths."""


class _RecordedResolver:
    """A provider-native resolver that logs its call and answers ``SANDBOX_POLICY``.

    The real policy lists every sensitive root on the recording host, so it cannot be a
    host-independent recording; the policy check that reads it is doubled alongside.
    """

    def __init__(self, calls: CallLog, provider: str) -> None:
        self._calls = calls
        self._provider = provider

    def resolve(
        self, config: SandboxConfig, paths: ResolvedSandboxPaths
    ) -> tuple[list[str], dict[str, str]]:
        self._calls.record(
            "sandbox_resolver", "resolve", (self._provider, config.backend, paths.provider)
        )
        return ["--settings", json.dumps(SANDBOX_POLICY)], {"SYNTHETIC_SANDBOX_PROFILE": "on"}


def _policy_check(calls: CallLog) -> Any:
    """The provider-native policy check, logged by provider and policy keys."""

    def check(provider: str, settings: Mapping[str, Any], paths: object) -> None:
        del paths
        calls.record("sandbox_policy", "preflight_provider_native", (provider, sorted(settings)))

    return check


def _replace(target: object, attribute: str, value: object) -> None:
    """Replace one attribute of a per-case double."""
    setattr(target, attribute, value)


@contextlib.contextmanager
def _patched(target: object, attribute: str, value: object) -> Iterator[None]:
    original = getattr(target, attribute)
    setattr(target, attribute, value)
    try:
        yield
    finally:
        setattr(target, attribute, original)


def _prompt_delivery(calls: CallLog) -> Any:
    """The Codex prompt delivery scheduler, logged by terminal, prompt and run; it schedules."""

    def schedule(
        coordinator: object, terminal: Any, prompt: str, run_id: str, *_rest: object
    ) -> bool:
        del coordinator
        calls.record("codex", "schedule_prompt_delivery", (terminal.id, prompt, run_id))
        return True

    return schedule


class _SandboxGit:
    """The sandbox's git reader: logs each argv and answers that the checkout is no repo."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    async def run(self, argv: list[str], **_kwargs: object) -> GitFailed:
        self._calls.record("sandbox_git", "run", (list(argv),))
        return GitFailed(
            status="failed",
            argv=("git", *argv),
            returncode=128,
            stdout="",
            stderr="fatal: not a git repository (or any of the parent directories): .git",
        )


def _version_probe(calls: CallLog) -> Any:
    """The CLI version probe, logged by executable name; it answers the required version."""

    async def probe(name: str, **_kwargs: object) -> str:
        calls.record("version_gate", "get_cli_version", (name,))
        return AGY_VERSION_OUTPUT

    return probe


@contextlib.contextmanager
def provider_doubles(calls: CallLog) -> Iterator[None]:
    """Double the provider collaborators that would write host state or start a probe."""
    version_gate.reset_agy_support_for_tests()
    with contextlib.ExitStack() as stack:
        stack.enter_context(
            _patched(
                spawn_executor_providers,
                "pre_approve_directory",
                calls.recorder("trust", "pre_approve_directory"),
            )
        )
        stack.enter_context(
            _patched(
                spawn_executor_codex,
                "schedule_codex_prompt_delivery",
                _prompt_delivery(calls),
            )
        )
        stack.enter_context(
            _patched(
                version_gate,
                "get_cli_version",
                _version_probe(calls),
            )
        )
        stack.enter_context(
            _patched(
                spawn_executor_providers,
                "get_sandbox_resolver",
                lambda provider: _RecordedResolver(calls, provider),
            )
        )
        stack.enter_context(_patched(sandbox_module, "daemon_git", _SandboxGit(calls)))
        stack.enter_context(
            _patched(srt_runtime, "preflight_provider_native_settings", _policy_check(calls))
        )
        try:
            yield
        finally:
            version_gate.reset_agy_support_for_tests()


def _script_runtime(runtime: FakeRuntime, spec: Mapping[str, Any]) -> None:
    runtime.typed_fail = bool(spec.get("typed_fail", False))
    runtime.fail_spawn = bool(spec.get("fail_spawn", False))
    if "spawn_error" in spec:
        runtime.spawn_error = str(spec["spawn_error"])
    commit_error = spec.get("commit_error")
    if commit_error is not None:
        error = CommitTransportError(
            str(commit_error["message"]), request_written=bool(commit_error["request_written"])
        )

        async def commit(prepared: object) -> object:
            del prepared
            raise error

        _replace(runtime, "commit_spawn", commit)


def synthetic_executable(context: CaseContext, name: str) -> str:
    """A synthetic executable file for a provider whose path is stat'ed; it is never run."""
    path = context.root / "bin" / name
    path.parent.mkdir(exist_ok=True)
    path.write_text("")
    path.chmod(0o755)
    return str(path)


def _sandbox(spec: Mapping[str, Any] | None) -> SandboxConfig | None:
    return None if spec is None else SandboxConfig(**dict(spec))


async def run_local_spawn(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """Prepare one child seat and launch it through ``execute_spawn``."""
    seeded = context.seeded
    provider = str(case_input["provider"])
    source = str(case_input.get("source", provider))
    agent_name = str(case_input.get("agent_name", "synthetic-agent"))
    prompt = str(case_input.get("prompt", "Run the synthetic launch"))
    if case_input.get("agy_executable"):
        context.launcher.which["agy"] = synthetic_executable(context, "agy")
    sessions = ChildSessionManager(SessionManager(context.db), max_agent_depth=5)
    runs = LocalAgentRunManager(context.db)
    manager, registry, coordinator, runtime = context.terminal_services()
    _script_runtime(runtime, case_input.get("runtime", {}))
    with provider_doubles(context.calls):
        prepared = prepare_terminal_spawn(
            sessions,
            seeded.parent_session_id,
            seeded.project_id,
            LOCAL_MACHINE_ID,
            source=source,
            agent_name=agent_name,
            prompt=prompt,
            model=case_input.get("model"),
        )
        request = SpawnRequest(
            prompt=prompt,
            cwd=seeded.checkout,
            provider=provider,
            session_id=prepared.session_id,
            run_id=prepared.agent_run_id,
            parent_session_id=seeded.parent_session_id,
            project_id=seeded.project_id,
            project_path=seeded.checkout,
            agent_run_id=prepared.agent_run_id,
            agent_name=agent_name,
            agent_depth=prepared.agent_depth,
            session_manager=sessions,
            run_manager=runs,
            machine_id=LOCAL_MACHINE_ID,
            model=case_input.get("model"),
            sandbox_config=_sandbox(case_input.get("sandbox")),
            daemon_config=DaemonConfig(),
            prepared_spawn=prepared,
            terminal_manager=manager,
            terminal_runtime_registry=registry,
            write_coordinator=coordinator,
        )
        result = await execute_spawn(request)
    return {"spawn": result, "agent_depth": prepared.agent_depth}
