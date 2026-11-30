"""The frame-recording node double."""

from __future__ import annotations

import asyncio
import importlib
from typing import Any

import pytest

from gobby.hub.node_client import DeliveryStage, NodeCommandError
from tests.contracts.node_double import (
    NODE_CONSUMER_MODULES,
    Frame,
    NodeDouble,
    NodeDoubleUnscripted,
)

pytestmark = pytest.mark.unit

MACHINE = "synthetic-node-machine"
OTHER_MACHINE = "synthetic-other-machine"

CONSUMERS = (
    "gobby.hooks.checkout_reads",
    "gobby.hub.machine_routing",
    "gobby.hub.remote_cancel",
    "gobby.hub.remote_reconcile",
    "gobby.hub.remote_spawn",
    "gobby.hub.remote_terminal",
    "gobby.hub.remote_workspaces",
    "gobby.servers.routes.source_control",
)


def _send(node: NodeDouble, machine_id: str, command: str, **payload: Any) -> dict[str, Any]:
    return asyncio.run(node.send(machine_id, command, dict(payload), 5000))


def test_send_records_each_frame_as_sent_and_returns_its_scripted_result() -> None:
    node = NodeDouble()
    node.script("agent.spawn", {"accepted": True})
    payload: dict[str, Any] = {"run_id": "synthetic-run", "argv": ["synthetic-provider"]}

    result = asyncio.run(node.send(MACHINE, "agent.spawn", payload, 5000))
    payload["argv"].append("changed-after-send")
    result["accepted"] = False

    assert result == {"accepted": False}, "the caller gets its own copy of the scripted result"
    assert _send(node, MACHINE, "agent.spawn") == {"accepted": True}, (
        "a caller's change to a returned result never reaches the script"
    )
    assert node.frames() == [
        Frame(
            MACHINE,
            "agent.spawn",
            {"run_id": "synthetic-run", "argv": ["synthetic-provider"]},
            5000,
        ),
        Frame(MACHINE, "agent.spawn", {}, 5000),
    ], "each frame is recorded in order as it was at the send"


@pytest.mark.parametrize(
    ("code", "stage"),
    [
        ("node_routing_unavailable", "none"),
        ("node_reply_lost", None),
        ("synthetic_busy", "partial"),
    ],
)
def test_a_scripted_routing_code_raises_with_its_delivery_stage(
    code: str, stage: DeliveryStage
) -> None:
    node = NodeDouble()
    node.script("agent.cancel", code=code, stage=stage)

    with pytest.raises(NodeCommandError) as raised:
        _send(node, MACHINE, "agent.cancel", run_id="synthetic-run")

    assert (raised.value.code, raised.value.stage) == (code, stage), "code and stage are kept"
    assert node.frames() == [Frame(MACHINE, "agent.cancel", {"run_id": "synthetic-run"}, 5000)], (
        "a refused frame is still recorded"
    )


def test_scripted_answers_are_used_in_order_and_the_last_repeats() -> None:
    node = NodeDouble()
    node.script("checkout.status", code="node_reply_lost")
    node.script("checkout.status", {"dirty": False})

    with pytest.raises(NodeCommandError, match="node_reply_lost"):
        _send(node, MACHINE, "checkout.status")

    assert _send(node, MACHINE, "checkout.status") == {"dirty": False}, "the second answer"
    assert _send(node, MACHINE, "checkout.status") == {"dirty": False}, "the last answer repeats"
    assert len(node.frames()) == 3, "every send is recorded"


def test_a_machine_script_wins_over_the_command_default() -> None:
    node = NodeDouble()
    node.script("workspace.remove", {"removed": True})
    node.script("workspace.remove", code="node_routing_unavailable", machine_id=OTHER_MACHINE)

    assert _send(node, MACHINE, "workspace.remove") == {"removed": True}, "the default answers"
    with pytest.raises(NodeCommandError, match="node_routing_unavailable"):
        _send(node, OTHER_MACHINE, "workspace.remove")


def test_an_unscripted_command_is_recorded_and_refused() -> None:
    node = NodeDouble()

    with pytest.raises(NodeDoubleUnscripted, match="workspace.merge"):
        _send(node, MACHINE, "workspace.merge", branch="synthetic-branch")

    assert node.frame_log() == [
        {
            "machine_id": MACHINE,
            "command": "workspace.merge",
            "payload": {"branch": "synthetic-branch"},
            "timeout_ms": 5000,
        }
    ], "the frame log holds the refused frame in JSON form"


def test_connected_machines_follow_connect_and_disconnect() -> None:
    node = NodeDouble(connected=[MACHINE])
    node.connect(OTHER_MACHINE)

    assert asyncio.run(node.connected_machine_ids()) == {MACHINE, OTHER_MACHINE}, "both connected"
    node.disconnect(MACHINE)
    assert asyncio.run(node.connected_machine_ids()) == {OTHER_MACHINE}, "one disconnected"
    assert asyncio.run(node.is_connected(OTHER_MACHINE)), "a connected machine reads connected"
    assert not asyncio.run(node.is_connected(MACHINE)), "a disconnected machine reads absent"


def test_reported_panes_are_recorded_as_case_inputs() -> None:
    node = NodeDouble()
    panes: list[dict[str, Any]] = [{"run_id": "synthetic-run", "state": "idle"}]

    applied = node.report_panes(MACHINE, panes)
    panes[0]["state"] = "changed-after-report"

    assert applied == [{"run_id": "synthetic-run", "state": "idle"}], "a copy is returned"
    assert node.reported() == [
        {"machine_id": MACHINE, "panes": [{"run_id": "synthetic-run", "state": "idle"}]}
    ], "the entries are recorded as reported"
    assert node.frames() == [], "a report is an input, not an outbound frame"


def test_installed_routes_every_consumer_module_to_the_double_and_restores_it() -> None:
    node = NodeDouble()
    modules = [importlib.import_module(name) for name in CONSUMERS]
    originals = [module.node_command_client for module in modules]

    assert sorted(NODE_CONSUMER_MODULES) == sorted(CONSUMERS), "every consumer module is listed"
    with node.installed():
        assert [module.node_command_client() for module in modules] == [node] * len(modules), (
            "each consumer's client is the double"
        )

    assert [module.node_command_client for module in modules] == originals, "restored on exit"
