"""Terminal completion redelivery keeps durable wake eligibility in worker form.

A wake that persists its completion notification but finds no live transport has not reached
the subscriber yet. In worker form the subscriber row stays, so a later pass delivers it; the
notification itself stays a single row because its persistence is idempotent per run. Python
mode removes the row on any persisted notification, and that side is pinned here as observed.

The runner is a double with ``worker_form`` set on it, never on ``GobbyRunner``. The stores are
in-memory doubles; the wake double persists through Python's own notification helper.
"""

from __future__ import annotations

import contextlib
import json
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import patch

import pytest

from gobby import runner_lifecycle_agents
from gobby.events.wake_notifications import persist_completion_notification
from gobby.runner import GobbyRunner
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.utils.machine_id import require_machine_id

pytestmark = pytest.mark.unit

RUN_ID = "run-terminal-1"
SESSION_ID = "session-subscriber-1"
NO_LIVE_TRANSPORT: dict[str, Any] = {
    "ism_persisted": True,
    "delivered": False,
    "error_code": "no_live_wake_channel",
}
LIVE_DELIVERY: dict[str, Any] = {"ism_persisted": True, "delivered": True}


class SubscriberStore:
    """Durable completion subscriber rows, keyed by run id."""

    def __init__(self, rows: dict[str, list[str]]) -> None:
        self.rows = rows

    def list_completion_ids(self) -> list[str]:
        return [run_id for run_id, sessions in self.rows.items() if sessions]

    def get_completion_subscribers(self, run_id: str) -> list[str]:
        return list(self.rows.get(run_id, []))

    def remove_completion_subscribers(self, run_id: str, *, session_ids: list[str]) -> None:
        self.rows[run_id] = [sid for sid in self.rows.get(run_id, []) if sid not in session_ids]


@dataclass
class NotificationRow:
    to_session: str
    message_type: str
    metadata_json: str


class _Transaction:
    @contextlib.contextmanager
    def bounded_transaction(self) -> Iterator[None]:
        yield


@dataclass
class NotificationStore:
    """Inter-session message rows written by the completion notification helper."""

    rows: list[NotificationRow] = field(default_factory=list)
    db: _Transaction = field(default_factory=_Transaction)

    def has_completion_notification(
        self, session_id: str, message_type: str, completion_id: str
    ) -> bool:
        return any(
            row.to_session == session_id
            and row.message_type == message_type
            and json.loads(row.metadata_json).get("completion_id") == completion_id
            for row in self.rows
        )

    def create_message(
        self,
        *,
        from_session: str,
        to_session: str,
        content: str,
        message_type: str,
        priority: str,
        metadata_json: str,
    ) -> None:
        del from_session, content, priority
        self.rows.append(NotificationRow(to_session, message_type, metadata_json))


async def _run_inline(operation: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    return operation(*args, **kwargs)


def _wake_double(
    notifications: NotificationStore, outcomes: list[dict[str, Any]]
) -> tuple[Callable[..., Any], list[str]]:
    """A wake that persists the notification, then answers with the next scripted outcome."""
    calls: list[str] = []
    store = cast(InterSessionMessageManager, notifications)

    async def wake(session_id: str, message: str, payload: dict[str, Any]) -> dict[str, Any]:
        calls.append(session_id)
        persisted = await persist_completion_notification(
            store, _run_inline, session_id, message, payload
        )
        assert persisted is True
        return dict(outcomes[min(len(calls), len(outcomes)) - 1])

    return wake, calls


def _runner(wake: Callable[..., Any], *, worker_form: bool) -> GobbyRunner:
    runner = SimpleNamespace(
        database=SimpleNamespace(),
        db_executor=None,
        wake_dispatcher=SimpleNamespace(wake=wake),
    )
    if worker_form:
        runner.worker_form = True
    return cast(GobbyRunner, runner)


async def _passes(runner: GobbyRunner, store: SubscriberStore, count: int) -> list[int]:
    run = SimpleNamespace(
        id=RUN_ID,
        status="success",
        machine_id=require_machine_id(),
        terminal_reason=None,
        resume_metadata_json=None,
    )
    run_manager = SimpleNamespace(get={RUN_ID: run}.get)
    results: list[int] = []
    with (
        patch.object(runner_lifecycle_agents, "CompletionSubscriberManager", return_value=store),
        patch.object(runner_lifecycle_agents, "LocalAgentRunManager", return_value=run_manager),
    ):
        for _ in range(count):
            results.append(
                await runner_lifecycle_agents._cleanup_terminal_agent_completion_subscribers(runner)
            )
    return results


async def test_worker_form_keeps_subscriber_when_no_live_transport() -> None:
    store = SubscriberStore({RUN_ID: [SESSION_ID]})
    notifications = NotificationStore()
    wake, calls = _wake_double(notifications, [NO_LIVE_TRANSPORT])

    delivered = await _passes(_runner(wake, worker_form=True), store, 2)

    assert store.rows == {RUN_ID: [SESSION_ID]}, "the undelivered subscriber was removed"
    assert delivered == [0, 0]
    assert calls == [SESSION_ID, SESSION_ID]
    assert len(notifications.rows) == 1


async def test_worker_form_removes_subscriber_once_a_later_pass_delivers() -> None:
    store = SubscriberStore({RUN_ID: [SESSION_ID]})
    notifications = NotificationStore()
    wake, calls = _wake_double(notifications, [NO_LIVE_TRANSPORT, LIVE_DELIVERY])
    runner = _runner(wake, worker_form=True)

    first = await _passes(runner, store, 1)
    after_first = store.get_completion_subscribers(RUN_ID)
    second = await _passes(runner, store, 1)

    assert after_first == [SESSION_ID], "the undelivered subscriber was removed"
    assert (first, second) == ([0], [1])
    assert store.rows == {RUN_ID: []}
    assert calls == [SESSION_ID, SESSION_ID]
    assert len(notifications.rows) == 1


async def test_python_mode_removes_subscriber_on_persisted_notification() -> None:
    store = SubscriberStore({RUN_ID: [SESSION_ID]})
    notifications = NotificationStore()
    wake, calls = _wake_double(notifications, [NO_LIVE_TRANSPORT])

    delivered = await _passes(_runner(wake, worker_form=False), store, 2)

    assert delivered == [1, 0]
    assert store.rows == {RUN_ID: []}
    assert calls == [SESSION_ID]
    assert len(notifications.rows) == 1
