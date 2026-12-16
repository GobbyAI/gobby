"""The dormant D110 launch envelope at the worker's invoke boundary."""

import json
from datetime import UTC, datetime
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from gobby.agents import spawn_executor_runtime
from gobby.agents.spawn_executor_providers import ProviderSpawnPlan
from gobby.agents.spawn_models import SpawnRequest, SpawnResult
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import ErrorCode, Response

pytestmark = pytest.mark.unit

CREDENTIAL = "runtime-spawn-fixture-credential"
ARGV = ["/fixture/srt", "--settings", "/fixture/policy", "--", "/fixture/cli", "a b"]
ENV = {"FIXTURE_SETTING": "two words", "FIXTURE_EMPTY": ""}


def _envelope() -> dict[str, object]:
    return {
        "argv": ARGV,
        "env": ENV,
        "project_id": "fixture-project",
        "machine_id": "fixture-machine",
        "child_session_id": "fixture-child",
        "parent_session_id": "fixture-parent",
        "agent_run_id": "fixture-run",
        "title": "Fixture seat",
        "auth_cli": "fixture-cli",
        "cwd": "/fixture/workspace",
        "timeout_ms": 1750,
        "retry_terminal_id": None,
    }


async def _invoke(owner: object, params: dict[str, object]) -> Response:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, owner):
                pass
        return owner

    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=create)
    operation = 0

    async def send(command: str, body: object) -> Response:
        nonlocal operation
        operation += 1
        request = {
            "protocol_version": 1,
            "generation": 11,
            "operation_id": f"11:{operation}",
            "command": command,
            "body": body,
        }
        return Response.model_validate_json(await facade.handle(json.dumps(request).encode()))

    handshake = await send("handshake", {"credential": CREDENTIAL})
    assert handshake.error is None, handshake
    for phase in InitPhase:
        initialized = await send("initialize", {"phase": phase.value})
        assert initialized.error is None, initialized
        assert isinstance(initialized.result, dict), initialized
        assert initialized.result.get("status") == "ready", initialized

    return await send("invoke", {"op": "agent_runtime_spawn", "params": params})


async def test_invoke_forwards_admitted_launch_to_runtime(monkeypatch: pytest.MonkeyPatch) -> None:
    owner = SimpleNamespace(terminal_manager=object(), terminal_runtime_registry=object())
    runtime = AsyncMock(
        return_value=SpawnResult(
            success=True,
            run_id="fixture-run",
            child_session_id="fixture-child",
            status="running",
            pid=1234,
            backend="fixture-backend",
            terminal_id="fixture-terminal",
        )
    )
    monkeypatch.setattr(spawn_executor_runtime, "_runtime_spawn", runtime)

    response = await _invoke(owner, _envelope())

    assert response.error is None, response
    assert isinstance(response.result, dict)
    assert response.result["_type"] == "SpawnResult"
    assert response.result["success"] is True
    assert response.result["run_id"] == "fixture-run"
    assert response.result["child_session_id"] == "fixture-child"
    assert response.result["status"] == "running"
    assert response.result["pid"] == 1234
    assert response.result["backend"] == "fixture-backend"
    assert response.result["terminal_id"] == "fixture-terminal"
    runtime.assert_awaited_once()
    assert runtime.await_args is not None
    request, plan = runtime.await_args.args
    assert isinstance(request, SpawnRequest)
    assert isinstance(plan, ProviderSpawnPlan)
    assert (request.project_id, request.machine_id) == ("fixture-project", "fixture-machine")
    assert (request.session_id, request.parent_session_id) == ("fixture-child", "fixture-parent")
    assert (request.run_id, request.agent_run_id) == ("fixture-run", "fixture-run")
    assert (request.cwd, request.timeout_seconds) == ("/fixture/workspace", 1.75)
    assert request.terminal_manager is owner.terminal_manager
    assert request.terminal_runtime_registry is owner.terminal_runtime_registry
    assert request.session_manager is None
    assert request.run_manager is None
    assert request.placement_binder is None
    assert request.cancel_event is None
    assert request.retry_terminal_id is None
    assert (plan.child_session_id, plan.agent_run_id) == ("fixture-child", "fixture-run")
    assert (plan.title, plan.auth_cli) == ("Fixture seat", "fixture-cli")
    assert plan.command == ARGV
    assert plan.launch.wrap(plan.command) == ARGV
    assert plan.env == ENV


async def test_invoke_returns_retry_failure_with_attempt(monkeypatch: pytest.MonkeyPatch) -> None:
    owner = SimpleNamespace(terminal_manager=object(), terminal_runtime_registry=object())
    runtime = AsyncMock(
        return_value=SpawnResult(
            success=False,
            run_id="fixture-run",
            child_session_id="fixture-child",
            status="failed",
            error="spawn_timeout",
            error_detail="fixture detail",
            terminal_id="fixture-terminal",
            retryable_infrastructure=True,
            prior_attempt=(4, datetime(2026, 1, 2, tzinfo=UTC)),
        )
    )
    monkeypatch.setattr(spawn_executor_runtime, "_runtime_spawn", runtime)
    params = _envelope() | {"retry_terminal_id": "fixture-terminal"}

    response = await _invoke(owner, params)

    assert response.error is None, response
    assert isinstance(response.result, dict)
    assert response.result["success"] is False
    assert response.result["status"] == "failed"
    assert response.result["error"] == "spawn_timeout"
    assert response.result["error_detail"] == "fixture detail"
    assert response.result["terminal_id"] == "fixture-terminal"
    assert response.result["retryable_infrastructure"] is True
    assert response.result["prior_attempt"] == [4, "2026-01-02T00:00:00+00:00"]
    runtime.assert_awaited_once()
    assert runtime.await_args is not None
    request, _plan = runtime.await_args.args
    assert isinstance(request, SpawnRequest)
    assert request.retry_terminal_id == "fixture-terminal"
    assert request.placement_binder is None


@pytest.mark.parametrize(
    ("field", "value", "code"),
    [
        ("argv", [], ErrorCode.OP_FAILED),
        ("env", {"FIXTURE_SETTING": 42}, ErrorCode.OP_FAILED),
        ("timeout_ms", 0, ErrorCode.OP_FAILED),
        ("timeout_ms", True, ErrorCode.INVALID_REQUEST),
    ],
)
async def test_invoke_rejects_invalid_envelope_before_runtime(
    monkeypatch: pytest.MonkeyPatch, field: str, value: object, code: ErrorCode
) -> None:
    owner = SimpleNamespace(terminal_manager=object(), terminal_runtime_registry=object())
    runtime = AsyncMock()
    monkeypatch.setattr(spawn_executor_runtime, "_runtime_spawn", runtime)

    response = await _invoke(owner, _envelope() | {field: value})

    assert response.error is not None
    assert response.error.code == code, response
    runtime.assert_not_awaited()
