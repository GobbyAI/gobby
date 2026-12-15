"""The agent completion delivery ops the native deliverer calls, through the worker facade."""

import json
from types import SimpleNamespace
from typing import Any

import pytest

from gobby.agents import terminal_delivery
from gobby.storage.agents import LocalAgentRunManager
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import Response

pytestmark = pytest.mark.unit

CREDENTIAL = "completion-fixture-credential"
GENERATION = 11
RUN = "51010000-0000-4000-8000-000000000001"
MESSAGE = f"Agent {RUN} failed"


async def _invoke(owner: object, op: str, params: dict[str, Any]) -> Response:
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
            "generation": GENERATION,
            "operation_id": f"{GENERATION}:{operation}",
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

    return await send("invoke", {"op": op, "params": params})


def _owner() -> SimpleNamespace:
    return SimpleNamespace(database=object(), completion_registry=object())


@pytest.mark.parametrize("delivered", [True, False])
async def test_existing_op_rereads_and_delivers_with_the_owners_services(
    monkeypatch: pytest.MonkeyPatch, delivered: bool
) -> None:
    owner = _owner()
    calls: list[dict[str, Any]] = []

    async def deliver(**kwargs: Any) -> bool:
        calls.append(kwargs)
        assert await kwargs["run_db"](lambda value: value * 2, 21) == 42
        return delivered

    monkeypatch.setattr(terminal_delivery, "deliver_existing_terminal_run_unshielded", deliver)

    response = await _invoke(
        owner,
        "agents.deliver_existing_terminal_run",
        {"run_id": RUN, "message": MESSAGE},
    )

    assert response.error is None, response
    assert response.result is delivered
    assert len(calls) == 1
    call = calls[0]
    assert call["db"] is owner.database
    assert isinstance(call["agent_run_manager"], LocalAgentRunManager)
    assert call["agent_run_manager"].db is owner.database
    assert call["completion_registry"] is owner.completion_registry
    assert (call["run_id"], call["message"]) == (RUN, MESSAGE)


async def test_existing_op_raises_while_delivery_admission_is_closed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[dict[str, Any]] = []

    async def deliver(**kwargs: Any) -> bool:
        calls.append(kwargs)
        return True

    monkeypatch.setattr(terminal_delivery, "deliver_existing_terminal_run_unshielded", deliver)
    terminal_delivery.close_terminal_delivery_admission()
    try:
        response = await _invoke(
            _owner(),
            "agents.deliver_existing_terminal_run",
            {"run_id": RUN, "message": None},
        )
    finally:
        terminal_delivery.reopen_terminal_delivery_admission()

    assert response.error is not None, response
    assert response.error.code == "op_failed", response
    assert calls == []


@pytest.mark.parametrize(
    "result",
    [None, {"status": "success", "run_id": RUN, "dirty_paths": [], "signoff_message": "done"}],
)
async def test_composed_op_delivers_its_result_with_the_owners_services(
    monkeypatch: pytest.MonkeyPatch, result: dict[str, Any] | None
) -> None:
    owner = _owner()
    calls: list[dict[str, Any]] = []

    async def deliver(**kwargs: Any) -> dict[str, bool]:
        calls.append(kwargs)
        return {}

    monkeypatch.setattr(terminal_delivery, "deliver_and_cleanup_terminal_run", deliver)

    response = await _invoke(
        owner,
        "agents.deliver_composed_terminal_run",
        {"run_id": RUN, "result": result, "message": MESSAGE},
    )

    assert response.error is None, response
    assert len(calls) == 1
    call = calls[0]
    assert call["db"] is owner.database
    assert call["completion_registry"] is owner.completion_registry
    assert (call["run_id"], call["result"], call["message"]) == (RUN, result, MESSAGE)
    assert callable(call["run_db"])
