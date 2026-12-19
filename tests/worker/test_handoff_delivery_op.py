"""Worker contract for the throwaway D75 handoff delivery entries (deleted at S3-DELETE).

Native hook handlers ask Python to run its own handoff delivery through one op,
``handoff_delivery``, with four entries. Each entry rebuilds only the input its Python
target reads, after the same eight-check guard as the compact continuation op.
"""

import asyncio
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest

from gobby.hooks import terminal_handoff_delivery
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.sessions import codex_compact_watch, compact_continuation
from gobby.storage.agents import LocalAgentRunManager
from gobby.utils import machine_id
from gobby.worker.protocol import ErrorCode
from tests.worker.op_invoke import invoke_op

pytestmark = pytest.mark.unit

OP = "handoff_delivery"
SESSION = "32000000-0000-4000-8000-000000000011"
MACHINE = "32000000-0000-4000-8000-000000000012"
PROJECT = "32000000-0000-4000-8000-000000000013"
OTHER = "32000000-0000-4000-8000-000000000014"
EXTERNAL = "settled-provider-id"
ENTRIES = ("after_tool", "stop", "compact_boundary", "codex_compact_watch")
TOOL_OUTPUT: dict[str, object] = {
    "success": True,
    "result": {"handoff_staged": True, "delivery_pending": True},
}
TOOL_OUTCOME: dict[str, object] = {"status": "succeeded", "provenance": "fixture"}

type HandoffWorker = tuple[SimpleNamespace, SimpleNamespace, dict[str, Mock]]


@pytest.fixture
async def handoff_worker(monkeypatch: pytest.MonkeyPatch) -> HandoffWorker:
    row = SimpleNamespace(
        id=SESSION,
        machine_id=MACHINE,
        project_id=PROJECT,
        source="claude",
        external_id=EXTERNAL,
        session_type="terminal",
        status="active",
        terminal_context={"tmux_pane": "%fixture"},
    )
    database = Mock(name="database")
    owner = SimpleNamespace(
        database=database,
        session_manager=SimpleNamespace(
            db=database,
            get=Mock(return_value=row),
            _notify_status_transition=Mock(name="status_notifier"),
        ),
        managed_credential_manager=None,
        main_loop=asyncio.get_running_loop(),
        terminal_manager=object(),
        terminal_runtime_registry=object(),
    )
    targets = {
        "after_tool": Mock(return_value=True),
        "stop": Mock(return_value=True),
        "compact_boundary": Mock(return_value=None),
        "codex_compact_watch": Mock(return_value=True),
    }
    monkeypatch.setattr(machine_id, "get_machine_id", lambda: MACHINE)
    monkeypatch.setattr(
        terminal_handoff_delivery, "schedule_terminal_handoff_delivery", targets["after_tool"]
    )
    monkeypatch.setattr(
        terminal_handoff_delivery, "schedule_staged_handoff_on_stop", targets["stop"]
    )
    monkeypatch.setattr(
        compact_continuation, "notify_compact_boundary", targets["compact_boundary"]
    )
    monkeypatch.setattr(
        codex_compact_watch, "watch_codex_out_of_band_compact", targets["codex_compact_watch"]
    )
    return owner, row, targets


def _params(entry: str) -> dict[str, object]:
    """Every key is always sent; only after_tool carries the tool fields."""
    tool = entry == "after_tool"
    return {
        "entry": entry,
        "session_id": SESSION,
        "machine_id": MACHINE,
        "project_id": PROJECT,
        "source": "claude",
        "external_id": EXTERNAL,
        "mcp_server": "gobby-sessions" if tool else None,
        "mcp_tool": "set_handoff" if tool else None,
        "tool_output": TOOL_OUTPUT if tool else None,
        "tool_outcome": TOOL_OUTCOME if tool else None,
    }


def _scheduler_kwargs(owner: SimpleNamespace, call: Any) -> None:
    kwargs = call.kwargs
    assert kwargs["session_manager"] is owner.session_manager
    assert isinstance(kwargs["agent_run_manager"], LocalAgentRunManager)
    assert kwargs["agent_run_manager"].db is owner.database
    assert kwargs["event_loop"] is owner.main_loop
    assert kwargs["terminal_manager"] is owner.terminal_manager
    assert kwargs["terminal_runtime_registry"] is owner.terminal_runtime_registry


async def test_after_tool_rebuilds_only_what_the_classifier_reads(
    handoff_worker: HandoffWorker,
) -> None:
    owner, _, targets = handoff_worker

    response = await invoke_op(owner, OP, _params("after_tool"))

    assert response.error is None, response
    assert response.result is True
    targets["after_tool"].assert_called_once()
    call = targets["after_tool"].call_args
    event = call.args[0]
    assert isinstance(event, HookEvent)
    assert event.event_type is HookEventType.AFTER_TOOL
    assert event.source is SessionSource.CLAUDE
    assert event.data == {
        "mcp_server": "gobby-sessions",
        "mcp_tool": "set_handoff",
        "tool_output": TOOL_OUTPUT,
        "tool_outcome": TOOL_OUTCOME,
    }
    assert event.metadata == {"_platform_session_id": SESSION}
    _scheduler_kwargs(owner, call)
    for name in ("stop", "compact_boundary", "codex_compact_watch"):
        targets[name].assert_not_called()


@pytest.mark.parametrize("scheduled", [True, False])
async def test_stop_rebuilds_a_stop_event_and_returns_the_python_answer(
    handoff_worker: HandoffWorker, scheduled: bool
) -> None:
    owner, _, targets = handoff_worker
    targets["stop"].return_value = scheduled

    response = await invoke_op(owner, OP, _params("stop"))

    assert response.error is None, response
    assert response.result is scheduled
    call = targets["stop"].call_args
    event = call.args[0]
    assert isinstance(event, HookEvent)
    assert event.event_type is HookEventType.STOP
    assert event.source is SessionSource.CLAUDE
    assert event.data == {}
    assert event.metadata == {"_platform_session_id": SESSION}
    _scheduler_kwargs(owner, call)
    targets["after_tool"].assert_not_called()


async def test_compact_boundary_uses_the_reread_row_terminal_context(
    handoff_worker: HandoffWorker,
) -> None:
    owner, row, targets = handoff_worker

    response = await invoke_op(owner, OP, _params("compact_boundary"))

    assert response.error is None, response
    assert response.result is True
    targets["compact_boundary"].assert_called_once_with(
        owner.database, SESSION, row.terminal_context
    )


@pytest.mark.parametrize("watching", [True, False])
async def test_codex_compact_watch_passes_the_reread_row(
    handoff_worker: HandoffWorker, watching: bool
) -> None:
    owner, row, targets = handoff_worker
    targets["codex_compact_watch"].return_value = watching

    response = await invoke_op(owner, OP, _params("codex_compact_watch"))

    assert response.error is None, response
    assert response.result is watching
    targets["codex_compact_watch"].assert_called_once_with(
        owner.database,
        row,
        loop=owner.main_loop,
        terminal_manager=owner.terminal_manager,
        terminal_runtime_registry=owner.terminal_runtime_registry,
    )


# Security 8a: each of the eight guard checks refuses on its own, before any target.
GUARD_MISMATCHES: list[tuple[str, str, object]] = [
    ("request", "machine_id", OTHER),  # request machine is not this machine
    ("row", "missing", None),  # no row
    ("row", "machine_id", OTHER),
    ("row", "project_id", OTHER),
    ("row", "source", "codex"),
    ("row", "external_id", "pre-compact-provider-id"),
    ("row", "session_type", "web_chat"),
    ("row", "status", "deleted"),
]


@pytest.mark.parametrize("entry", ENTRIES)
@pytest.mark.parametrize(("side", "field", "value"), GUARD_MISMATCHES)
async def test_every_guard_mismatch_refuses_before_python_delivery(
    handoff_worker: HandoffWorker, entry: str, side: str, field: str, value: object
) -> None:
    owner, row, targets = handoff_worker
    params = _params(entry)
    if side == "request":
        params[field] = value
    elif field == "missing":
        owner.session_manager.get.return_value = None
    else:
        setattr(row, field, value)

    response = await invoke_op(owner, OP, params)

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    # Condition 5: fixed text with no ids.
    for identifier in (SESSION, MACHINE, PROJECT, OTHER, EXTERNAL):
        assert identifier not in response.error.message
    for target in targets.values():
        target.assert_not_called()


@pytest.mark.parametrize("entry", ENTRIES)
async def test_an_agreeing_foreign_row_and_request_are_refused(
    handoff_worker: HandoffWorker, entry: str
) -> None:
    owner, row, targets = handoff_worker
    row.machine_id = OTHER

    response = await invoke_op(owner, OP, _params(entry) | {"machine_id": OTHER})

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    for target in targets.values():
        target.assert_not_called()


# Security 8b plus condition 4: strict params; no terminal, pane or tmux target.
@pytest.mark.parametrize("entry", ENTRIES)
@pytest.mark.parametrize(
    "bad",
    [
        {"terminal_id": "32000000-0000-4000-8000-0000000000ff"},
        {"pane": "%7"},
        {"tmux_target": "gobby:1.0"},
        {"terminal_context": {}},
        {"source": ["claude"]},
        {"entry": "pre_compact"},
    ],
)
async def test_undeclared_untyped_or_unknown_inputs_are_refused(
    handoff_worker: HandoffWorker, entry: str, bad: dict[str, object]
) -> None:
    owner, _, targets = handoff_worker

    response = await invoke_op(owner, OP, _params(entry) | bad)

    assert response.error is not None
    assert response.error.code == ErrorCode.INVALID_REQUEST
    owner.session_manager.get.assert_not_called()
    for target in targets.values():
        target.assert_not_called()


@pytest.mark.parametrize(
    ("entry", "field", "value"),
    [
        ("after_tool", "mcp_server", None),
        ("after_tool", "mcp_tool", None),
        ("after_tool", "tool_outcome", None),
        ("stop", "mcp_server", "gobby-sessions"),
        ("compact_boundary", "tool_output", TOOL_OUTPUT),
        ("codex_compact_watch", "tool_outcome", TOOL_OUTCOME),
    ],
)
async def test_an_entry_refuses_fields_that_are_not_its_own(
    handoff_worker: HandoffWorker, entry: str, field: str, value: object
) -> None:
    owner, _, targets = handoff_worker

    response = await invoke_op(owner, OP, _params(entry) | {field: value})

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    for target in targets.values():
        target.assert_not_called()
