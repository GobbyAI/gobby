"""Grok pending-context delivery contracts."""

from __future__ import annotations

import asyncio
import json
import subprocess
import sys
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import MagicMock

import pytest

from gobby.adapters.grok import GrokAdapter
from gobby.cli.utils import get_gobby_home
from gobby.hooks.envelope_dedupe import get_processed_envelope_dir, mark_envelope_processed
from gobby.hooks.event_enrichment import EventEnricher
from gobby.hooks.event_handlers import EventHandlers
from gobby.hooks.event_handlers._session_start.in_place_compact import (
    apply_in_place_compact_context_loss,
)
from gobby.hooks.events import ContextPart, HookEvent, HookEventType, HookResponse, SessionSource
from gobby.hooks.grok_pending_context import clear_queued_context
from gobby.hooks.hook_manager import HookManager
from gobby.hooks.receipt_effects import (
    STAGED_EFFECTS_FIELD,
    apply_acknowledged_receipt,
    record_worker_staging,
    take_worker_staging,
    worker_staging_scope,
)
from gobby.skills.formatting import skill_fetch_directive
from gobby.storage import workspace_machine_scope
from gobby.storage.context_usage_snapshot import ContextUsageSnapshot
from gobby.storage.machines import LocalMachineManager
from gobby.storage.sessions import SessionManager
from gobby.workflows.engine.core import RuleEngine
from gobby.workflows.observer_context_usage import detect_context_compact_guidance
from gobby.workflows.reserved_variables import is_reserved_workflow_variable
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.postgres import TEST_USER_ID

pytestmark = pytest.mark.unit


@pytest.fixture
def grok_session_id(
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> str:
    machine_id = "d60ca585-39ea-4280-8b2f-9bd641bd6012"
    LocalMachineManager(session_manager.db).upsert_seen(machine_id, TEST_USER_ID)
    monkeypatch.setattr(workspace_machine_scope, "require_machine_id", lambda: machine_id)
    return session_manager.register_session(
        external_id="grok-external",
        machine_id=machine_id,
        source="grok",
        project_id=sample_project["id"],
    )


def _event(
    event_type: HookEventType,
    session_id: str,
    *,
    envelope_id: str | None = "envelope-1",
    metadata: dict[str, Any] | None = None,
) -> HookEvent:
    data = {"source_event_id": envelope_id} if envelope_id else {}
    return HookEvent(
        event_type=event_type,
        session_id="grok-external",
        source=SessionSource.GROK,
        timestamp=datetime.now(UTC),
        data=data,
        metadata={"_platform_session_id": session_id, **(metadata or {})},
    )


def _configure_manager(
    manager: HookManager,
    session_manager: SessionManager,
) -> SessionVariableManager:
    mocks = cast(Any, manager)
    mocks._session_manager = session_manager
    mocks._database = session_manager.db
    return SessionVariableManager(session_manager.db)


def _component(
    component_id: str,
    text: str,
    *,
    message_ids: list[str] | None = None,
    parts: list[ContextPart] | None = None,
) -> dict[str, Any]:
    component: dict[str, Any] = {
        "id": component_id,
        "text": text,
        "message_ids": message_ids or [],
    }
    if parts is not None:
        component["parts"] = [list(part) for part in parts]
    return component


def test_first_prompt_context_is_stashed_as_briefing(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    session_id = grok_session_id
    variables = _configure_manager(manager_with_mocks, session_manager)
    event = _event(
        HookEventType.BEFORE_AGENT,
        session_id,
        metadata={"_grok_briefing_turn": True},
    )

    result = manager_with_mocks._complete_response(
        event,
        HookResponse(decision="allow", context="startup briefing"),
        workflow_context=None,
    )

    assert result.context is None
    assert variables.get_variables(session_id)["grok_pending_briefing"] == [
        _component(
            "turn:envelope-1",
            "startup briefing",
            parts=[("response.context", "startup briefing")],
        )
    ]


def test_live_decision_keeps_context_until_its_response_is_acknowledged(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    message_manager = MagicMock()
    manager_with_mocks._inter_session_msg_manager = message_manager
    briefing = _component("p2p:first", "queued message", message_ids=["first"])
    turn = _component("ctx:prompt:1", "queued turn")
    variables.merge_variables(
        grok_session_id,
        {"grok_pending_briefing": [briefing], "grok_pending_turn_context": [turn]},
    )
    for carrier in ("live-first", "live-second"):
        with worker_staging_scope():
            response = manager_with_mocks._complete_response(
                _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id=carrier),
                HookResponse(decision="allow"),
                workflow_context=None,
            )
        wire = GrokAdapter().translate_from_hook_response(response, hook_type="pre_tool_use")
        context = wire["hookSpecificOutput"]["additionalContext"]
        assert "queued message" in context
        assert "queued turn" in context
        pending = variables.get_variables(grok_session_id)
        assert pending["grok_pending_briefing"] == [briefing]
        assert pending["grok_pending_turn_context"] == [turn]
        message_manager.mark_delivered_batch.assert_not_called()

    newer = _component("ctx:new:1", "new turn while stdout was in flight")
    variables.merge_variables(grok_session_id, {"grok_pending_turn_context": [turn, newer]})
    apply_acknowledged_receipt(
        SimpleNamespace(
            session_id=grok_session_id, staged_payload=response.metadata[STAGED_EFFECTS_FIELD]
        ),
        variable_manager=variables,
        message_manager=message_manager,
    )
    pending = variables.get_variables(grok_session_id)
    assert pending["grok_pending_briefing"] == []
    assert pending["grok_pending_turn_context"] == [newer]
    message_manager.mark_delivered_batch.assert_called_once_with(["first"], grok_session_id)


def test_first_pre_tool_use_delivers_briefing_as_context_then_acknowledges(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {"grok_pending_briefing": [_component("turn:briefing", "read this first")]},
    )

    first = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="gate-1"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    # Grok clips a deny reason to ~256 characters, so the briefing rides the allowed call.
    assert first.decision == "allow"
    assert first.reason is None
    assert first.context == "read this first"
    wire = GrokAdapter().translate_from_hook_response(first, hook_type="pre_tool_use")
    assert "read this first" in wire["hookSpecificOutput"]["additionalContext"]
    assert variables.get_variables(grok_session_id)["grok_pending_delivery"] == {
        "envelope_id": "gate-1",
        "components": [_component("turn:briefing", "read this first")],
    }

    second = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="gate-2"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    assert second.decision == "allow"
    assert "grok_pending_delivery" not in variables.get_variables(grok_session_id)


@pytest.mark.parametrize(
    "gate",
    [
        HookResponse(decision="deny", reason="policy says no"),
        HookResponse(decision="allow", permission_decision="deny", reason="policy says no"),
    ],
    ids=["decision", "permission-decision"],
)
def test_denied_pre_tool_use_keeps_pending_text_queued_for_allowed_call(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
    gate: HookResponse,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    briefing = [_component("p2p:message-1", "message body", message_ids=["message-1"])]
    turn_context = [_component("ctx:turn:1", "turn context")]
    variables.merge_variables(
        grok_session_id,
        {"grok_pending_briefing": briefing, "grok_pending_turn_context": turn_context},
    )

    denied = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="denied-call"),
        gate,
        workflow_context=None,
        preserve_original=True,
    )

    # Grok clips a deny reason and drops its additionalContext: nothing pending is spent.
    assert denied.reason == "policy says no"
    assert denied.context is None
    stored = variables.get_variables(grok_session_id)
    assert stored["grok_pending_briefing"] == briefing
    assert stored["grok_pending_turn_context"] == turn_context
    assert "grok_pending_delivery" not in stored

    allowed = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="allowed-call"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    assert allowed.decision == "allow"
    assert allowed.context == "message body\n\nturn context"
    stored = variables.get_variables(grok_session_id)
    assert stored["grok_pending_turn_context"] == []
    assert stored["grok_pending_delivery"]["envelope_id"] == "allowed-call"


def test_allowed_pre_tool_use_delivers_its_own_context_once(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)

    result = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="own-context"),
        HookResponse(decision="allow", context="rule note"),
        workflow_context=None,
    )

    assert result.context == "rule note"
    assert variables.get_variables(grok_session_id)["grok_pending_turn_context"] == []


def test_present_inbox_file_requeues_and_redelivers_briefing(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {"grok_pending_briefing": [_component("turn:retry", "retry briefing")]},
    )
    first = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="failed-gate"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    assert first.context == "retry briefing"
    inbox_path = get_gobby_home() / "hooks" / "inbox" / "failed-gate.json"
    inbox_path.parent.mkdir(parents=True, exist_ok=True)
    inbox_path.write_text("{}", encoding="utf-8")

    retried = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="retry-gate"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    assert retried.decision == "allow"
    assert retried.context == "retry briefing"
    assert not inbox_path.exists()
    assert (
        variables.get_variables(grok_session_id)["grok_pending_delivery"]["envelope_id"]
        == "retry-gate"
    )


def test_turn_context_only_augments_real_stop_gate(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {"grok_pending_turn_context": [_component("ctx:turn:1", "turn context")]},
    )

    allowed = manager_with_mocks._complete_response(
        _event(HookEventType.STOP, grok_session_id, envelope_id="stop-allow"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    assert allowed.decision == "allow"
    assert allowed.context is None
    assert variables.get_variables(grok_session_id)["grok_pending_turn_context"] == []

    variables.merge_variables(
        grok_session_id,
        {"grok_pending_turn_context": [_component("ctx:turn:2", "blocked context")]},
    )
    blocked = manager_with_mocks._complete_response(
        _event(HookEventType.STOP, grok_session_id, envelope_id="stop-block"),
        HookResponse(decision="block", reason="real stop gate"),
        workflow_context=None,
        preserve_original=True,
    )

    assert blocked.decision == "block"
    assert blocked.reason == "real stop gate"
    assert blocked.context == "blocked context"
    assert variables.get_variables(grok_session_id)["grok_pending_turn_context"] == []


def test_stop_with_briefing_blocks_once(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {"grok_pending_briefing": [_component("turn:text", "briefing text")]},
    )

    first = manager_with_mocks._complete_response(
        _event(HookEventType.STOP, grok_session_id, envelope_id="stop-1"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    assert first.decision == "allow"
    assert first.context == "briefing text"

    second = manager_with_mocks._complete_response(
        _event(HookEventType.STOP, grok_session_id, envelope_id="stop-2"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    assert second.decision == "allow"
    assert second.context is None


def test_turn_context_bounds_and_briefing_deduplication(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    briefing_event = _event(
        HookEventType.BEFORE_AGENT,
        grok_session_id,
        envelope_id="same-turn",
        metadata={"_grok_briefing_turn": True},
    )
    for _ in range(2):
        manager_with_mocks._complete_response(
            briefing_event,
            HookResponse(decision="allow", context="deduplicated"),
            workflow_context=None,
        )

    for index in range(33):
        manager_with_mocks._complete_response(
            _event(HookEventType.AFTER_TOOL, grok_session_id, envelope_id=f"turn-{index}"),
            HookResponse(decision="allow", context=f"context {index}"),
            workflow_context=None,
        )
    manager_with_mocks._complete_response(
        _event(HookEventType.AFTER_TOOL, grok_session_id, envelope_id="oversized"),
        HookResponse(decision="allow", context="x" * 9_000),
        workflow_context=None,
    )

    stored = variables.get_variables(grok_session_id)
    assert stored["grok_pending_briefing"] == [
        _component("turn:same-turn", "deduplicated", parts=[("response.context", "deduplicated")])
    ]
    turn_context = stored["grok_pending_turn_context"]
    assert len(turn_context) == 32
    assert all(component["id"] != "ctx:oversized:1" for component in turn_context)


def test_no_envelope_or_processed_envelope_cannot_claim_briefing(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    briefing = [_component("turn:guarded", "guarded briefing")]
    variables.merge_variables(grok_session_id, {"grok_pending_briefing": briefing})

    direct = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id=None),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    assert direct.decision == "allow"
    assert variables.get_variables(grok_session_id)["grok_pending_briefing"] == briefing

    processed_dir = get_processed_envelope_dir()
    mark_envelope_processed(
        "already-processed",
        response={"decision": "allow"},
        processed_dir=processed_dir,
    )
    late = manager_with_mocks._complete_response(
        _event(
            HookEventType.BEFORE_TOOL,
            grok_session_id,
            envelope_id="already-processed",
        ),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    assert late.decision == "allow"
    assert variables.get_variables(grok_session_id)["grok_pending_briefing"] == briefing


def test_no_ups_first_pre_tool_stashes_and_flushes_startup_packet(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    event = _event(
        HookEventType.BEFORE_TOOL,
        grok_session_id,
        envelope_id="first-tool",
        metadata={
            "_session_just_materialized": True,
            "_startup_context": [("claimed_tasks", "startup packet")],
        },
    )

    result = manager_with_mocks._complete_response(
        event,
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    assert result.decision == "allow"
    assert result.context_parts == [("claimed_tasks", "startup packet")]
    delivery = variables.get_variables(grok_session_id)["grok_pending_delivery"]
    assert delivery["components"] == [
        _component(
            f"startup:{grok_session_id}",
            "startup packet",
            parts=[("claimed_tasks", "startup packet")],
        )
    ]


def test_binding_session_start_stashes_briefing_without_passive_output(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    result = manager_with_mocks._complete_response(
        _event(HookEventType.SESSION_START, grok_session_id, envelope_id="binding"),
        HookResponse(
            decision="allow",
            context="binding context",
            system_message="binding role",
        ),
        workflow_context=None,
    )

    assert result.context is None
    assert result.system_message is None
    assert variables.get_variables(grok_session_id)["grok_pending_briefing"] == [
        _component(
            "session_start:binding",
            "binding context\n\nbinding role",
            parts=[("response.context", "binding context"), ("system_message", "binding role")],
        )
    ]


def test_p2p_message_is_marked_delivered_only_after_acknowledgment(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    message_manager = MagicMock()
    manager_with_mocks._inter_session_msg_manager = message_manager
    variables.merge_variables(
        grok_session_id,
        {
            "grok_pending_briefing": [
                _component("p2p:message-1", "message body", message_ids=["message-1"])
            ]
        },
    )

    manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="p2p-gate"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    message_manager.mark_delivered_batch.assert_not_called()

    manager_with_mocks._complete_response(
        _event(HookEventType.AFTER_TOOL, grok_session_id, envelope_id="ack"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    message_manager.mark_delivered_batch.assert_called_once_with(
        ["message-1"],
        grok_session_id,
    )
    stored = variables.get_variables(grok_session_id)
    assert "grok_pending_delivery" not in stored
    assert stored["grok_pending_briefing"] == []


def test_grok_pending_variables_are_reserved() -> None:
    assert all(
        is_reserved_workflow_variable(name)
        for name in (
            "grok_pending_briefing",
            "grok_pending_turn_context",
            "grok_pending_delivery",
        )
    )


def test_clear_queued_context_drops_briefing_turn_context_and_delivery(
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = SessionVariableManager(session_manager.db)
    stale = (
        "Context is 356k tokens. Call gobby-sessions:set_handoff now, before any other tool call."
    )
    variables.merge_variables(
        grok_session_id,
        {
            "grok_pending_briefing": [_component("turn:stale", stale)],
            "grok_pending_turn_context": [_component("ctx:turn:1", "mid-turn pressure")],
            "grok_pending_delivery": {
                "envelope_id": "gate-1",
                "components": [_component("turn:stale", stale)],
            },
        },
    )

    clear_queued_context(session_manager, grok_session_id)

    stored = variables.get_variables(grok_session_id)
    assert stored.get("grok_pending_briefing") in ([], None)
    assert stored.get("grok_pending_turn_context") in ([], None)
    assert stored.get("grok_pending_delivery") is None


def test_pre_tool_use_does_not_deny_stale_briefing_after_clear(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {
            "grok_pending_briefing": [
                _component(
                    "turn:stale",
                    "Context is 356k tokens. Call gobby-sessions:set_handoff now, "
                    "before any other tool call.",
                )
            ]
        },
    )

    clear_queued_context(session_manager, grok_session_id)
    result = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="after-compact"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )

    assert result.decision == "allow"
    assert result.reason is None
    assert result.context is None


def test_in_place_compact_clears_queued_context(
    session_manager: SessionManager,
    grok_session_id: str,
) -> None:
    variables = SessionVariableManager(session_manager.db)
    variables.merge_variables(
        grok_session_id,
        {
            "grok_pending_briefing": [_component("turn:stale", "Context is 356k tokens.")],
            "grok_pending_turn_context": [_component("ctx:turn:1", "turn context")],
            "brevity_level": "max",
        },
    )
    handler = SimpleNamespace(_session_manager=session_manager, _task_manager=None)

    apply_in_place_compact_context_loss(handler, grok_session_id)

    stored = variables.get_variables(grok_session_id)
    assert stored.get("grok_pending_briefing") in ([], None)
    assert stored.get("grok_pending_turn_context") in ([], None)
    assert stored["brevity_level"] == "max"


def test_grok_post_compact_runs_session_start_compact_rules(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
    sample_project: dict[str, Any],
    mock_dependencies: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Grok PostCompact dispatches session_start(compact) through HookManager."""
    from gobby.storage.definitions.rules import RuleDefinitionManager

    RuleDefinitionManager(session_manager.db).create(
        "synthetic-compact-observer",
        {
            "event": "session_start",
            "when": "event.data.get('source') == 'compact'",
            "effects": [
                {"type": "set_variable", "variable": "compact_rule_observed", "value": True},
                {"type": "inject_context", "template": "{{ task_context }}"},
            ],
        },
        tags=["default"],
    )

    task_context = "Synthetic context survives the provider delivery boundary."
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {
            "task_context": task_context,
        },
    )

    mock_dependencies["session_manager"] = session_manager
    mock_dependencies["session_storage"] = session_manager
    mock_dependencies["task_manager"] = None
    handlers = EventHandlers(**mock_dependencies)
    order: list[str] = []

    def tracking_handler(event: HookEvent) -> HookResponse:
        order.append("handler")
        return EventHandlers.handle_post_compact(handlers, event)

    handlers._handler_map[HookEventType.POST_COMPACT] = tracking_handler
    manager_with_mocks._event_handlers = handlers
    manager_with_mocks._enricher = EventEnricher(session_manager, set())

    def evaluate_rules(
        event: HookEvent,
        _blocking_deadline: object | None = None,
    ) -> tuple[list[ContextPart] | None, HookResponse | None]:
        order.append("rules")
        stored = variables.get_variables(grok_session_id)
        response = asyncio.run(
            RuleEngine(session_manager.db).evaluate(event, grok_session_id, stored)
        )
        variables.merge_variables(grok_session_id, stored)
        context = response.context_contributors() or None
        if response.decision != "allow":
            return context, response
        return context, None

    monkeypatch.setattr(manager_with_mocks, "_evaluate_workflow_rules", evaluate_rules)
    monkeypatch.setattr(
        manager_with_mocks, "_evaluate_blocking_webhooks", lambda *args, **kwargs: None
    )

    event = _event(HookEventType.POST_COMPACT, grok_session_id)
    event.project_id = sample_project["id"]
    response = manager_with_mocks.handle(event)
    assert response.decision == "allow"
    assert order == ["handler", "rules"]

    stored = variables.get_variables(grok_session_id)
    assert stored["compact_rule_observed"] is True

    delivered = manager_with_mocks._complete_response(
        _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="after-compact"),
        HookResponse(decision="allow"),
        workflow_context=None,
    )
    assert delivered.decision == "allow"
    assert task_context in (delivered.context or "")

    assert session_manager.update_context_usage(
        grok_session_id,
        ContextUsageSnapshot.from_reported_occupancy(
            source="grok",
            context_window=None,
            context_used_tokens=210_000,
        ),
    )
    guidance_vars = variables.get_variables(grok_session_id)
    detect_context_compact_guidance(guidance_vars, grok_session_id, session_manager)
    assert guidance_vars["context_compact_guidance_kind"] == "warn"


def test_grok_pending_context_imports_before_the_event_handler_package() -> None:
    """Importing it first used to hit a half-built module and raise ImportError.

    The cycle resolved itself whenever `gobby.hooks.event_handlers` was imported
    first, so only a fresh interpreter that reaches this module first can prove
    the upward edge is gone.
    """
    result = subprocess.run(
        [sys.executable, "-c", "import gobby.hooks.grok_pending_context"],
        capture_output=True,
        text=True,
        check=False,
    )

    assert result.returncode == 0, result.stderr
    assert "circular import" not in result.stderr


@pytest.mark.parametrize(
    "event_type,hook_type",
    [(HookEventType.BEFORE_TOOL, "pre_tool_use"), (HookEventType.STOP, "stop")],
)
def test_later_directive_receipt_follows_retryable_synthetic_gate(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
    event_type: HookEventType,
    hook_type: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    staged = {
        "session_id": grok_session_id,
        "session_variables": {"plan_skill_directive_delivered": True},
    }
    with worker_staging_scope():
        record_worker_staging(staged)
        passive = manager_with_mocks._complete_response(
            _event(HookEventType.BEFORE_AGENT, grok_session_id, envelope_id="later-prompt"),
            HookResponse(context="Load plan now.", metadata={STAGED_EFFECTS_FIELD: staged}),
            workflow_context=None,
        )
        assert take_worker_staging() == {}
    assert STAGED_EFFECTS_FIELD not in passive.metadata
    assert passive.context is None
    assert variables.get_variables(grok_session_id).get("plan_skill_directive_delivered") is None

    inbox = get_gobby_home() / "hooks" / "inbox"
    inbox.mkdir(parents=True, exist_ok=True)
    failed_path = inbox / "failed-gate.json"
    failed_path.write_text("{}", encoding="utf-8")
    for envelope_id in ("failed-gate", "retry-gate"):
        with worker_staging_scope():
            response = manager_with_mocks._complete_response(
                _event(event_type, grok_session_id, envelope_id=envelope_id),
                HookResponse(decision="allow"),
                workflow_context=None,
            )
            assert take_worker_staging() == staged
        wire = GrokAdapter().translate_from_hook_response(response, hook_type=hook_type)
        assert "Load plan now." in json.dumps(wire)
        assert response.metadata[STAGED_EFFECTS_FIELD] == staged
        assert (
            variables.get_variables(grok_session_id).get("plan_skill_directive_delivered") is None
        )

    assert not failed_path.exists()
    apply_acknowledged_receipt(
        SimpleNamespace(session_id=grok_session_id, staged_payload=staged),
        variable_manager=variables,
    )
    assert variables.get_variables(grok_session_id)["plan_skill_directive_delivered"] is True


@pytest.mark.parametrize(
    "plan_mode,delivered,count", [(False, False, 0), (True, False, 1), (True, True, 0)]
)
@pytest.mark.parametrize("other_context", ["Keep this context.", ""])
def test_queued_plan_directives_follow_current_mode_without_losing_other_receipts(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
    plan_mode: bool,
    delivered: bool,
    count: int,
    other_context: str,
) -> None:
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id,
        {"plan_mode": plan_mode, "plan_skill_directive_delivered": delivered},
    )
    directive = skill_fetch_directive("gobby:references/plan/overview.md")
    for index in range(2):
        staged = {
            "session_id": grok_session_id,
            "session_variables": {"plan_skill_directive_delivered": True, f"other_{index}": True},
        }
        with worker_staging_scope():
            manager_with_mocks._complete_response(
                _event(HookEventType.BEFORE_AGENT, grok_session_id, envelope_id=f"prompt-{index}"),
                HookResponse(
                    context=f"{directive}\n\n{other_context}",
                    metadata={STAGED_EFFECTS_FIELD: staged},
                ),
                workflow_context=None,
            )
    with worker_staging_scope():
        response = manager_with_mocks._complete_response(
            _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="mode-filter-gate"),
            HookResponse(decision="allow"),
            workflow_context=None,
        )
    wire = json.dumps(
        GrokAdapter().translate_from_hook_response(response, hook_type="pre_tool_use")
    )
    assert wire.count(json.dumps(directive)[1:-1]) == count
    if other_context:
        assert other_context in wire
    elif not count:
        assert response.decision == "allow"
    apply_acknowledged_receipt(
        SimpleNamespace(
            session_id=grok_session_id, staged_payload=response.metadata[STAGED_EFFECTS_FIELD]
        ),
        variable_manager=variables,
    )
    final = variables.get_variables(grok_session_id)
    assert final["other_0"] is True and final["other_1"] is True
    assert final["plan_skill_directive_delivered"] is (delivered or bool(count))


def test_staged_plan_directive_round_trips_to_flush(
    manager_with_mocks: HookManager,
    session_manager: SessionManager,
    grok_session_id: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    directive = "Load the fixture plan guide."
    monkeypatch.setattr(
        "gobby.hooks.grok_pending_context.skill_fetch_directive", lambda _identity: directive
    )
    variables = _configure_manager(manager_with_mocks, session_manager)
    variables.merge_variables(
        grok_session_id, {"plan_mode": True, "plan_skill_directive_delivered": False}
    )
    staged = {
        "session_id": grok_session_id,
        "session_variables": {"plan_skill_directive_delivered": True, "other": "kept"},
    }
    passive = HookResponse(metadata={STAGED_EFFECTS_FIELD: staged})
    passive.add_context(("skill:fixture-plan-guide", directive), ("notes", "Keep the notes."))
    with worker_staging_scope():
        manager_with_mocks._complete_response(
            _event(HookEventType.BEFORE_AGENT, grok_session_id, envelope_id="fixture-plan-prompt"),
            passive,
            workflow_context=None,
        )
    briefing = variables.get_variables(grok_session_id)["grok_pending_briefing"]
    assert briefing[0].get("plan_directive") == directive
    assert briefing[0]["staged_effects"] == staged

    variables.merge_variables(grok_session_id, {"plan_mode": False})
    with worker_staging_scope():
        response = manager_with_mocks._complete_response(
            _event(HookEventType.BEFORE_TOOL, grok_session_id, envelope_id="fixture-plan-gate"),
            HookResponse(decision="allow"),
            workflow_context=None,
        )
    wire = json.dumps(
        GrokAdapter().translate_from_hook_response(response, hook_type="pre_tool_use")
    )
    assert directive not in wire
    assert "Keep the notes." in wire
    assert response.metadata[STAGED_EFFECTS_FIELD]["session_variables"] == {"other": "kept"}
