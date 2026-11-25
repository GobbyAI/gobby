"""An allowed rule evaluation carries its response-metadata effects to the hook response."""

from datetime import UTC, datetime
from typing import Any, cast
from unittest.mock import MagicMock, patch

import pytest

from gobby.hooks.events import HookEvent, HookEventType, HookResponse, SessionSource
from gobby.hooks.hook_manager import HookManager

pytestmark = pytest.mark.unit


def _event(event_type: HookEventType) -> HookEvent:
    return HookEvent(
        event_type=event_type,
        session_id="synthetic-external-id",
        source=SessionSource.CLAUDE,
        timestamp=datetime.now(UTC),
        data={},
        machine_id="21000000-0000-4000-8000-000000000002",
    )


def _handle(
    manager: HookManager,
    event_type: HookEventType,
    rule_response: HookResponse,
    handler_response: HookResponse,
) -> HookResponse:
    get_handler = cast(MagicMock, manager._event_handlers.get_handler)
    get_handler.return_value = MagicMock(return_value=handler_response)
    cast(MagicMock, manager._session_lookup.resolve).return_value = None
    cast(MagicMock, manager._workflow_handler.handle).return_value = rule_response
    with (
        patch.object(manager, "_dispatch_mcp_calls", MagicMock(return_value=[])),
        patch.object(manager._enricher, "enrich", MagicMock()),
    ):
        return manager._handle_internal(_event(event_type))


_FIELD_CASES: list[tuple[HookEventType, dict[str, Any]]] = [
    (HookEventType.MESSAGE_DISPLAY, {"display_content": "synthetic display"}),
    (
        HookEventType.PERMISSION_REQUEST,
        {
            "permission_decision": "deny",
            "updated_permissions": [{"type": "synthetic", "mode": "default"}],
        },
    ),
    (HookEventType.PERMISSION_DENIED, {"retry": True}),
    (HookEventType.FILE_CHANGED, {"watch_paths": ["/synthetic/watched"]}),
    (HookEventType.WORKTREE_CREATE, {"worktree_path": "/synthetic/worktree"}),
    (
        HookEventType.ELICITATION,
        {
            "elicitation_action": "accept",
            "elicitation_content": {"answer": "synthetic"},
            "elicitation_error": "synthetic error",
        },
    ),
]


@pytest.mark.parametrize(("event_type", "fields"), _FIELD_CASES)
def test_allowed_rule_response_fields_reach_the_hook_response(
    manager_with_mocks: HookManager,
    event_type: HookEventType,
    fields: dict[str, Any],
) -> None:
    rule_response = HookResponse(decision="allow", **fields)

    response = _handle(manager_with_mocks, event_type, rule_response, HookResponse())

    assert response.decision == "allow"
    assert {name: getattr(response, name) for name in fields} == fields


def test_rule_worktree_path_overrides_the_handler_path(
    manager_with_mocks: HookManager,
) -> None:
    response = _handle(
        manager_with_mocks,
        HookEventType.WORKTREE_CREATE,
        HookResponse(decision="allow", worktree_path="/synthetic/rule-path"),
        HookResponse(worktree_path="/synthetic/handler-path"),
    )

    assert response.worktree_path == "/synthetic/rule-path"


def test_handler_fields_survive_a_rule_that_sets_none(
    manager_with_mocks: HookManager,
) -> None:
    response = _handle(
        manager_with_mocks,
        HookEventType.WORKTREE_CREATE,
        HookResponse(decision="allow"),
        HookResponse(worktree_path="/synthetic/handler-path"),
    )

    assert response.worktree_path == "/synthetic/handler-path"
    assert response.retry is False
    assert response.permission_decision is None


@pytest.mark.parametrize(("event_type", "fields"), _FIELD_CASES)
def test_observers_see_the_rule_response_fields_the_caller_receives(
    manager_with_mocks: HookManager,
    event_type: HookEventType,
    fields: dict[str, Any],
) -> None:
    """An allowed rule followed by a blocking webhook returns the preserved block response;
    the broadcast and the non-blocking webhooks must describe that same response."""
    manager = manager_with_mocks
    manager.broadcaster = MagicMock()
    broadcast = MagicMock()
    dispatch_webhooks = MagicMock()
    webhook_block = HookResponse(decision="block", reason="synthetic webhook block")
    with (
        patch("gobby.hooks.hook_manager.schedule_hook_broadcast", broadcast),
        patch.object(manager, "_evaluate_blocking_webhooks", MagicMock(return_value=webhook_block)),
        patch.object(manager, "_dispatch_webhooks_async", dispatch_webhooks),
    ):
        returned = _handle(
            manager, event_type, HookResponse(decision="allow", **fields), HookResponse()
        )

    broadcast.assert_called_once()
    dispatch_webhooks.assert_called_once()
    broadcast_response = broadcast.call_args.args[2]
    webhook_response = dispatch_webhooks.call_args.args[1]
    assert returned.decision == "block"
    returned_fields = {name: getattr(returned, name) for name in fields}
    assert {name: getattr(broadcast_response, name) for name in fields} == returned_fields
    assert {name: getattr(webhook_response, name) for name in fields} == returned_fields


def test_observers_see_the_rewritten_input_and_approval_the_caller_receives(
    manager_with_mocks: HookManager,
) -> None:
    """An allowed rule that rewrote the tool input, followed by a blocking webhook, returns the
    preserved block response; the broadcast and the non-blocking webhooks must carry that
    response's modified_input and auto_approve, not the rule's rewrite and approval."""
    manager = manager_with_mocks
    manager.broadcaster = MagicMock()
    broadcast = MagicMock()
    dispatch_webhooks = MagicMock()
    webhook_block = HookResponse(decision="block", reason="synthetic webhook block")
    rule_response = HookResponse(
        decision="allow", modified_input={"synthetic": "rewrite"}, auto_approve=True
    )
    with (
        patch("gobby.hooks.hook_manager.schedule_hook_broadcast", broadcast),
        patch.object(manager, "_evaluate_blocking_webhooks", MagicMock(return_value=webhook_block)),
        patch.object(manager, "_dispatch_webhooks_async", dispatch_webhooks),
    ):
        returned = _handle(manager, HookEventType.BEFORE_TOOL, rule_response, HookResponse())

    broadcast.assert_called_once()
    dispatch_webhooks.assert_called_once()
    broadcast_response = broadcast.call_args.args[2]
    webhook_response = dispatch_webhooks.call_args.args[1]
    assert returned.decision == "block"
    returned_fields = (returned.modified_input, returned.auto_approve)
    assert (broadcast_response.modified_input, broadcast_response.auto_approve) == returned_fields
    assert (webhook_response.modified_input, webhook_response.auto_approve) == returned_fields
