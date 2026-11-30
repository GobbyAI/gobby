"""Compact-delivery replays for the sessions lifecycle corpus.

Every case first stages a compact handoff with one ``set_handoff`` call as the ``caller``
session (``sessions_lifecycle_replay_handoff``), then drives the delivery that follows it:

- ``classify``: the staged completion and each ``variants`` entry (keys merged over the
  staged result, ``tool`` naming another tool) classified; ``expect.outcomes`` holds each.
- ``post_tool``: the tool-completion observer arms the dispatch gate (unless ``arm_gate`` is
  false) and the post-tool hook schedules the delivery on the replay's loop.
- ``deliver`` and ``ladder``: the gate armed and the attempt claimed, then the staged compact
  delivered directly; ``expect.result`` is what delivery returned. ``confirm_seconds`` bounds
  the boundary watch (production waits ten minutes for a boundary that never comes).
- ``failure``: as ``post_tool``, with each ``panes_die`` pane gone before delivery.
- ``restart``: the staged marker is left claimed by another daemon ``dispatched_minutes_ago``
  minutes ago, then the start-up recovery resumes it.
- ``stop``: no completion hook ran; the provider's Stop hook recovers the staged attempt.

A scripted pane plays the provider (``panes``): its ``on_submit`` effect writes the compact
boundary record the transcript watch confirms. Each answer carries the pane writes, the
handoff state and the messages queued for the seat.
"""

from __future__ import annotations

import asyncio
import contextlib
from collections.abc import Iterator, Mapping
from dataclasses import asdict
from datetime import timedelta
from typing import Any
from unittest import mock

import gobby.hooks.terminal_handoff_delivery as delivery_hook
import gobby.mcp_proxy.tools.sessions._terminal_compaction as compaction_module
import gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery as delivery_module
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.sessions import handoff as handoff_module
from gobby.storage.agents import LocalAgentRunManager
from gobby.workflows.state_manager import SessionVariableManager
from tests.contracts.sessions_lifecycle_handoff_support import (
    HandoffWorld,
    handoff_state,
    handoff_world,
    pane_calls,
    run_replay,
)
from tests.contracts.sessions_lifecycle_replay_handoff import (
    arm_gate,
    call_set_handoff,
    completion_event,
    tool_registry,
)
from tests.contracts.sessions_lifecycle_seed import LOCAL_MACHINE_ID
from tests.contracts.sessions_lifecycle_support import CaseContext, Replay
from tests.contracts.vector_clock import FIXED_INSTANT

# Imported so the ladder's module binds its seams before any reach check breaks one.
SEAM_BINDING_MODULES = (compaction_module,)
FOREIGN_DISPATCH_OWNER = "synthetic-dead-daemon"


def _source(hw: HandoffWorld, caller: str) -> str:
    session = hw.seeded.manager.get(hw.session_id(caller))
    return str(getattr(session, "source", "claude"))


def _delivery_kwargs(hw: HandoffWorld) -> dict[str, Any]:
    return {
        "session_manager": hw.seeded.manager,
        "agent_run_manager": LocalAgentRunManager(hw.db),
        "terminal_manager": hw.terminal_manager,
        "terminal_runtime_registry": hw.runtime_registry,
    }


def _queued_messages(hw: HandoffWorld) -> list[dict[str, Any]]:
    rows = hw.db.fetchall(
        "SELECT to_session, message_type, content FROM inter_session_messages ORDER BY content"
    )
    return [
        {
            "to_session": str(row["to_session"]),
            "message_type": str(row["message_type"]),
            "content": str(row["content"]),
        }
        for row in rows
    ]


def _outcome(value: Any) -> dict[str, Any] | None:
    return None if value is None else {"type": type(value).__name__, **asdict(value)}


def _variant_event(
    hw: HandoffWorld, caller: str, result: Mapping[str, Any], variant: Mapping[str, Any]
) -> HookEvent:
    tool = str(variant.get("tool", "set_handoff"))
    merged = {**result, **{key: value for key, value in variant.items() if key != "tool"}}
    event = completion_event(hw, caller, merged, source=_source(hw, caller))
    if tool != "set_handoff":
        event.data["tool_input"]["tool_name"] = tool
        event.data["mcp_tool"] = tool
    return event


def _stop_event(hw: HandoffWorld, caller: str) -> HookEvent:
    return HookEvent(
        event_type=HookEventType.STOP,
        session_id=caller,
        source=SessionSource(_source(hw, caller)),
        timestamp=FIXED_INSTANT,
        data={},
        metadata={"_platform_session_id": hw.session_id(caller)},
    )


def _leave_dispatch_to_dead_daemon(hw: HandoffWorld, caller: str, minutes_ago: int) -> None:
    session_id = hw.session_id(caller)
    manager = SessionVariableManager(hw.db)
    marker = dict(manager.get_variables(session_id)[handoff_module.PENDING_HANDOFF_VARIABLE])
    marker["dispatch_owner"] = FOREIGN_DISPATCH_OWNER
    marker["dispatch_started_at"] = (FIXED_INSTANT - timedelta(minutes=minutes_ago)).isoformat()
    manager.merge_variables(session_id, {handoff_module.PENDING_HANDOFF_VARIABLE: marker})


@contextlib.contextmanager
def _confirm_window(case: Mapping[str, Any]) -> Iterator[None]:
    if "confirm_seconds" not in case:
        yield
        return
    with mock.patch.object(
        delivery_module, "_COMPACT_BOUNDARY_CONFIRM_SECONDS", float(case["confirm_seconds"])
    ):
        yield


def replay_compact_delivery(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    operation = str(case["operation"])
    caller = str(case["caller"])
    with handoff_world(case, context) as hw, _confirm_window(case):
        registry = tool_registry(hw)
        answer: dict[str, Any] = {}

        async def main() -> None:
            loop = asyncio.get_running_loop()
            staged = await call_set_handoff(registry, hw, case)
            answer["tool_result"] = staged
            attempt_id = str(staged.get("attempt_id"))
            source = _source(hw, caller)
            event = completion_event(hw, caller, staged, source=source)
            if operation == "classify":
                variants = [{}, *case.get("variants", [])]
                answer["outcomes"] = [
                    _outcome(
                        delivery_hook.classify_set_handoff_completion(
                            _variant_event(hw, caller, staged, variant)
                        )
                    )
                    for variant in variants
                ]
                return
            for pane in case.get("panes_die", []):
                hw.runtime.scripts[str(pane)].dead = True
            if operation in ("post_tool", "failure"):
                if case.get("arm_gate", True):
                    arm_gate(hw, event)
                answer["scheduled"] = delivery_hook.schedule_terminal_handoff_delivery(
                    event, event_loop=loop, **_delivery_kwargs(hw)
                )
            elif operation in ("deliver", "ladder"):
                arm_gate(hw, event)
                claimed = handoff_module.claim_staged_handoff_delivery(
                    hw.db, hw.session_id(caller), attempt_id
                )
                if claimed is None:
                    raise RuntimeError("a freshly armed attempt must be claimable")
                answer["result"] = await delivery_module.deliver_staged_compact_handoff(
                    claimed.session_id,
                    claimed.attempt_id,
                    claimed.handoff_record_id,
                    db=hw.db,
                    **_delivery_kwargs(hw),
                )
            elif operation == "restart":
                arm_gate(hw, event)
                _leave_dispatch_to_dead_daemon(
                    hw, caller, int(case.get("dispatched_minutes_ago", 5))
                )
                answer["resumed"] = delivery_hook.resume_dead_handoff_dispatches(
                    LOCAL_MACHINE_ID, event_loop=loop, **_delivery_kwargs(hw)
                )
            elif operation == "stop":
                answer["scheduled"] = delivery_hook.schedule_staged_handoff_on_stop(
                    _stop_event(hw, caller), event_loop=loop, **_delivery_kwargs(hw)
                )

        run_replay(main)
        answer["terminal_calls"] = pane_calls(hw)
        answer["state"] = handoff_state(hw)
        answer["queued_messages"] = _queued_messages(hw)
        return hw.normalize(answer)


DELIVERY_REPLAYS: dict[tuple[str, str], Replay] = {
    ("compact_delivery", operation): replay_compact_delivery
    for operation in ("classify", "post_tool", "deliver", "ladder", "failure", "restart", "stop")
}
