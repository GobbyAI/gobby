"""Drive ops through a ready WorkerFacade, as the native worker channel does."""

import json

from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import Response

CREDENTIAL = "op-invoke-fixture"
GENERATION = 9


async def invoke_op(owner: object, op: str, params: dict[str, object]) -> Response:
    (response,) = await invoke_ops(owner, (op, params))
    return response


async def invoke_ops(owner: object, *calls: tuple[str, dict[str, object]]) -> list[Response]:
    """Initialize one facade and await each op serially on the same generation."""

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

    return [await send("invoke", {"op": op, "params": params}) for op, params in calls]
