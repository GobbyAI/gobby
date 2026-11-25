from __future__ import annotations

from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock, call, patch

import pytest

from gobby.hooks.events import SessionSource
from gobby.mcp_proxy.services.session_context import (
    resolve_tool_event_context,
    should_synthesize_direct_after_tool,
)
from gobby.storage.project_checkouts import CheckoutNotFoundError
from gobby.storage.projects import CHECKOUT_FREE_PROJECT_IDS
from gobby.storage.workspace_machine_scope import MachineOwnershipMismatchError

pytestmark = pytest.mark.unit


class _Service:
    def __init__(self, hook_manager: object) -> None:
        self._hook_manager = hook_manager

    def _resolve_hook_manager(self) -> object:
        return self._hook_manager


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (SessionSource.CODEX, False),
        (SessionSource.CLAUDE, False),
        (SessionSource.DROID, False),
        (SessionSource.GROK, False),
        (SessionSource.AGY, False),
        (SessionSource.PIPELINE, True),
        (SessionSource.UNKNOWN, True),
        ("unsupported", True),
        (None, True),
    ],
)
def test_should_synthesize_direct_after_tool(
    source: SessionSource | str | None,
    expected: bool,
) -> None:
    assert should_synthesize_direct_after_tool(source) is expected


def test_resolve_tool_event_context_tolerates_unsupported_source() -> None:
    session = SimpleNamespace(
        source="unsupported",
        project_id="project-1",
        external_id="external-1",
    )
    session_storage = MagicMock()
    session_storage.get.return_value = session
    hook_manager = SimpleNamespace(_session_manager=session_storage)

    with patch(
        "gobby.utils.project_context.get_project_context",
        return_value={"project_path": "/tmp/repo", "id": "project-ctx"},
    ):
        (
            _hook_manager,
            _session_storage,
            returned_session,
            source,
            metadata,
            cwd,
            project_id,
        ) = resolve_tool_event_context(_Service(hook_manager), "session-1")

    assert returned_session is session
    assert source is SessionSource.UNKNOWN
    assert metadata["external_id"] == "external-1"
    assert cwd == "/tmp/repo"
    assert project_id == "project-ctx"


def test_resolve_tool_event_context_uses_registered_session_workspace() -> None:
    session = SimpleNamespace(
        source="codex",
        project_id="project-1",
        machine_id="machine-1",
        workspace_path="/tmp/worktree",
        external_id="external-1",
    )
    session_storage = MagicMock()
    session_storage.get.return_value = session
    hook_manager = SimpleNamespace(_session_manager=session_storage)

    with (
        patch(
            "gobby.utils.project_context.get_project_context",
            return_value={"project_path": "/tmp/main", "id": "project-main"},
        ),
        patch(
            "gobby.storage.project_checkouts.resolve_operation_root",
            side_effect=["/tmp/main", "/tmp/worktree"],
        ) as resolve_root,
    ):
        (
            _hook_manager,
            _session_storage,
            _returned_session,
            _source,
            metadata,
            cwd,
            project_id,
        ) = resolve_tool_event_context(_Service(hook_manager), "session-1")

    assert resolve_root.call_args_list == [
        call(session_storage.db, "project-1", "machine-1"),
        call(
            session_storage.db,
            "project-1",
            "machine-1",
            overlay_path="/tmp/worktree",
        ),
    ]
    assert cwd == "/tmp/worktree"
    assert project_id == "project-main"
    assert metadata["project_path"] == "/tmp/worktree"


def test_resolve_tool_event_context_accepts_primary_session_workspace() -> None:
    session = SimpleNamespace(
        source="codex",
        project_id="project-1",
        machine_id="machine-1",
        workspace_path="/tmp/main",
        external_id="external-1",
    )
    session_storage = MagicMock()
    session_storage.get.return_value = session
    hook_manager = SimpleNamespace(_session_manager=session_storage)

    with (
        patch("gobby.utils.project_context.get_project_context", return_value=None),
        patch(
            "gobby.storage.project_checkouts.resolve_operation_root",
            return_value="/tmp/main",
        ) as resolve_root,
    ):
        *_unused, metadata, cwd, project_id = resolve_tool_event_context(
            _Service(hook_manager), "session-1"
        )

    resolve_root.assert_called_once_with(session_storage.db, "project-1", "machine-1")
    assert cwd == "/tmp/main"
    assert project_id == "project-1"
    assert metadata["project_path"] == "/tmp/main"


def test_resolve_tool_event_context_builds_for_a_foreign_machine_session() -> None:
    """A session of another machine has no local checkout; the event builds without one."""
    session = SimpleNamespace(
        source="codex",
        project_id="project-1",
        machine_id="00000000-0000-4000-8000-0000000009f1",
        workspace_path=None,
        external_id="external-1",
    )
    session_storage = MagicMock()
    session_storage.get.return_value = session
    hook_manager = SimpleNamespace(_session_manager=session_storage)
    outcome: tuple[Any, ...] | None = None
    refusal: MachineOwnershipMismatchError | None = None

    with patch(
        "gobby.utils.project_context.get_project_context",
        return_value={"project_path": "/tmp/main", "id": "project-main"},
    ):
        try:
            outcome = resolve_tool_event_context(_Service(hook_manager), "session-1")
        except MachineOwnershipMismatchError as exc:
            refusal = exc

    assert refusal is None, f"tool event context raised: {refusal}"
    assert outcome is not None
    _hook, _storage, returned_session, _source, metadata, cwd, project_id = outcome
    assert returned_session is session
    assert cwd == "/tmp/main"
    assert project_id == "project-main"
    assert metadata["external_id"] == "external-1"


def test_resolve_tool_event_context_builds_for_a_project_without_a_checkout_row() -> None:
    """A project with no checkout row on this machine has no root; the event builds without one."""
    session = SimpleNamespace(
        source="codex",
        project_id="project-1",
        machine_id="machine-1",
        workspace_path=None,
        external_id="external-1",
    )
    session_storage = MagicMock()
    session_storage.get.return_value = session
    hook_manager = SimpleNamespace(_session_manager=session_storage)
    outcome: tuple[Any, ...] | None = None
    refusal: CheckoutNotFoundError | None = None

    with (
        patch(
            "gobby.utils.project_context.get_project_context",
            return_value={"project_path": "/tmp/main", "id": "project-main"},
        ),
        patch(
            "gobby.storage.project_checkouts.resolve_operation_root",
            side_effect=CheckoutNotFoundError(
                "no checkout for machine machine-1 project project-1"
            ),
        ) as resolve_root,
    ):
        try:
            outcome = resolve_tool_event_context(_Service(hook_manager), "session-1")
        except CheckoutNotFoundError as exc:
            refusal = exc

    resolve_root.assert_called_once_with(session_storage.db, "project-1", "machine-1")
    assert refusal is None, f"tool event context raised: {refusal}"
    assert outcome is not None
    _hook, _storage, returned_session, _source, metadata, cwd, project_id = outcome
    assert returned_session is session
    assert cwd == "/tmp/main"
    assert project_id == "project-main"
    assert metadata["external_id"] == "external-1"


@pytest.mark.parametrize("sentinel_project_id", sorted(CHECKOUT_FREE_PROJECT_IDS))
def test_resolve_tool_event_context_skips_checkout_free_projects(
    sentinel_project_id: str,
) -> None:
    """A session in a checkout-free project has no root to resolve, so the event still builds."""
    session = SimpleNamespace(
        source="codex",
        project_id=sentinel_project_id,
        machine_id="machine-1",
        workspace_path=None,
        external_id="external-1",
    )
    session_storage = MagicMock()
    session_storage.get.return_value = session
    hook_manager = SimpleNamespace(_session_manager=session_storage)

    with patch(
        "gobby.utils.project_context.get_project_context",
        return_value={"project_path": "/tmp/main", "id": "project-main"},
    ):
        *_unused, metadata, cwd, project_id = resolve_tool_event_context(
            _Service(hook_manager), "session-1"
        )

    assert cwd == "/tmp/main"
    assert project_id == "project-main"
    assert metadata["external_id"] == "external-1"
