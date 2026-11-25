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


@pytest.mark.parametrize(
    ("event_type", "fields"),
    [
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
    ],
)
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
