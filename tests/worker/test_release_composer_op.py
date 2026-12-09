"""The Sessions composer release call through the Python worker facade."""

import json
from types import SimpleNamespace

import pytest

from gobby.terminals import composer_ledger
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import ErrorCode, Response

pytestmark = pytest.mark.unit

CREDENTIAL = "composer-fixture-credential"
GENERATION = 9
SESSION = "32000000-0000-4000-8000-000000000001"
CALLER = "32000000-0000-4000-8000-000000000002"
TERMINAL = "32000000-0000-4000-8000-000000000003"


async def _invoke_release(owner: object) -> Response:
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

    return await send(
        "invoke",
        {
            "op": "release_composer",
            "params": {"session_id": SESSION, "caller_session_id": CALLER},
        },
    )


async def test_release_composer_op_admits_only_mapped_worker_call(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manager = object()
    calls: list[tuple[object, str, str | None]] = []

    def release(terminals: object, session_id: str, *, caller_session_id: str | None) -> str:
        calls.append((terminals, session_id, caller_session_id))
        return TERMINAL

    monkeypatch.setattr(composer_ledger, "release_composer", release)

    accepted = await _invoke_release(SimpleNamespace(terminal_manager=manager))
    assert accepted.result == TERMINAL, accepted
    assert calls == [(manager, SESSION, CALLER)]

    refused = await _invoke_release(SimpleNamespace())
    assert refused.error is not None, refused
    assert refused.error.code == ErrorCode.OP_FAILED
    assert calls == [(manager, SESSION, CALLER)]
