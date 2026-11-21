"""Tests for the startup_content initialize members (C-2): sync_bundled and import_landed.

Every test drives WorkerFacade.handle with bytes, as the Rust client does. The fake create
runs the five phase scopes and, inside the startup_content scope, Python's own
init_startup_content with the recorder's callees, so the recorded order is the order the
real content sync would run under the request's members. Nothing opens a database.
"""

from __future__ import annotations

import json
from collections.abc import Callable, Coroutine, Mapping
from pathlib import Path
from typing import Any

import pytest

from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from scripts.port.record_startup_progress import record_content_order

pytestmark = pytest.mark.unit

CREDENTIAL = "content-steps-credential"
GENERATION = 7
CONTENT_PATH = Path(__file__).resolve().parents[1] / "contracts" / "startup_content.json"
_CONTENT: dict[str, Any] = json.loads(CONTENT_PATH.read_text(encoding="utf-8"))
DEV_ON_ORDER: list[str] = next(
    case["calls"] for case in _CONTENT["cases"] if case["name"] == "dev_on"
)

Create = Callable[[], Coroutine[Any, Any, object]]


def _envelope(command: str, body: Mapping[str, object]) -> bytes:
    obj = {
        "protocol_version": 1,
        "generation": GENERATION,
        "operation_id": f"{GENERATION}:1",
        "command": command,
        "body": dict(body),
    }
    return json.dumps(obj, separators=(",", ":")).encode("utf-8")


def _recording_create(orders: list[list[str]]) -> Create:
    """A create with the five phase scopes that runs the dev-on content sync in its own scope."""

    async def create() -> object:
        owner = object()
        for phase in InitPhase:
            async with phase_scope(phase, owner):
                if phase is InitPhase.STARTUP_CONTENT:
                    orders.append(record_content_order(True))
        return owner

    return create


async def _content_order(members: Mapping[str, object]) -> list[str]:
    """Run every phase through the facade, sending members on startup_content only."""
    orders: list[list[str]] = []
    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=_recording_create(orders))
    bound = json.loads(await facade.handle(_envelope("handshake", {"credential": CREDENTIAL})))
    assert "result" in bound, bound
    for phase in InitPhase:
        body: dict[str, object] = {"phase": phase.value}
        if phase is InitPhase.STARTUP_CONTENT:
            body.update(members)
        reply = json.loads(await facade.handle(_envelope("initialize", body)))
        assert reply.get("result", {}).get("status") == "ready", reply
    assert len(orders) == 1, orders
    return orders[0]


async def test_absent_members_run_all_five_steps_in_order() -> None:
    assert await _content_order({}) == DEV_ON_ORDER


async def test_sync_bundled_false_skips_only_the_bundled_step() -> None:
    order = await _content_order({"sync_bundled": False})

    # The dev-mode flag is still set and still reaches the prompt manager.
    assert order == [call for call in DEV_ON_ORDER if call != "bundled"]
    assert "prompt_manager(dev_mode=true)" in order


async def test_import_landed_false_skips_only_the_import() -> None:
    order = await _content_order({"import_landed": False})

    assert order == [call for call in DEV_ON_ORDER if call != "import"]


async def test_both_members_false_skip_both() -> None:
    order = await _content_order({"sync_bundled": False, "import_landed": False})

    assert order == [
        "project_skills",
        "migration",
        "prompt_manager(dev_mode=true)",
        "skill_manager",
    ]


@pytest.mark.parametrize("member", ["sync_bundled", "import_landed"])
async def test_true_member_equals_absent(member: str) -> None:
    assert await _content_order({member: True}) == await _content_order({})
