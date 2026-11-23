"""The worker owner context: an op reads the runner it serves through ``current_owner``.

The facade binds the phase driver's owner around both the op call and its await, so an
``async def`` op sees the owner after it has yielded to the loop.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Coroutine
from typing import Any

import pytest

from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import current_owner, owner_scope, phase_scope
from gobby.worker.ops import DomainOp
from gobby.worker.phase_ids import InitPhase

pytestmark = pytest.mark.unit

CREDENTIAL = "owner-context-credential"
GENERATION = 3
DRIVER_OWNER = "driver-owner-7f3a"


async def owner_after_yield_op() -> object:
    await asyncio.sleep(0)
    return current_owner()


def _create() -> Coroutine[Any, Any, object]:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, DRIVER_OWNER):
                pass
        return DRIVER_OWNER

    return create()


def _envelope(command: str, body: object) -> bytes:
    request = {
        "protocol_version": 1,
        "generation": GENERATION,
        "operation_id": f"{GENERATION}:{command}",
        "command": command,
        "body": body,
    }
    return json.dumps(request, separators=(",", ":")).encode("utf-8")


async def _send(facade: WorkerFacade, command: str, body: object) -> dict[str, Any]:
    reply: dict[str, Any] = json.loads(await facade.handle(_envelope(command, body)))
    return reply


def test_current_owner_inside_scope_is_the_driver_owner() -> None:
    owner = object()

    with owner_scope(owner):
        seen = current_owner()

    assert seen is owner


def test_current_owner_outside_a_scope_raises() -> None:
    with pytest.raises(RuntimeError, match="no worker owner"):
        current_owner()


async def test_facade_runs_an_op_inside_the_owner_scope() -> None:
    probe = DomainOp(name="probe.owner", func=f"{__name__}:owner_after_yield_op", params={})
    facade = WorkerFacade(credential=CREDENTIAL, ops={probe.name: probe}, create=_create)
    handshake = await _send(facade, "handshake", {"credential": CREDENTIAL})
    assert "result" in handshake, handshake
    for phase in InitPhase:
        initialized = await _send(facade, "initialize", {"phase": phase.value})
        assert initialized.get("result", {}).get("status") == "ready", initialized

    reply = await _send(facade, "invoke", {"op": probe.name, "params": {}})

    assert reply.get("result") == DRIVER_OWNER, reply
