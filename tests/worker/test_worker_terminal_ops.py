"""The terminal lifecycle ops: what they pass to the domain functions and what they answer."""

from __future__ import annotations

import asyncio
import inspect
import json
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Literal

import pytest

from gobby.hub import remote_runtime, remote_terminal
from gobby.storage.terminals import Terminal
from gobby.terminals import termination, web_spawn
from gobby.terminals.composer_ledger import LedgerRead
from gobby.terminals.host_client import HostCommandError
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.runtime import (
    IndeterminateWrite,
    SnapshotMode,
    SnapshotResult,
    TerminalWriteError,
)
from gobby.terminals.web_spawn import WebSpawnResult
from gobby.terminals.write_coordinator import WriteCoordinator
from gobby.worker.decode import DecodeError
from gobby.worker.encode import encode_value
from gobby.worker.gate import owner_scope
from gobby.worker.ops import OPS, resolve
from tests.terminals.fakes import (
    FakeRuntime,
    MemoryTerminalStore,
    make_memory_terminal,
    runtime_registry,
)

pytestmark = pytest.mark.unit


def _terminal_wire_fields(terminal: Terminal) -> dict[str, object]:
    fields = encode_value(terminal)
    assert isinstance(fields, dict)
    return {key: value for key, value in fields.items() if key != "_type"}


def test_operator_write_decodes_the_rust_adapter_request(monkeypatch: pytest.MonkeyPatch) -> None:
    fixture = Path(__file__).parent / "fixtures" / "terminal_operator_write.json"
    params = json.loads(fixture.read_text(encoding="utf-8"))
    terminal = OPS["terminal_operator_write"].params["terminal"].decode(params["terminal"])
    assert isinstance(terminal, Terminal)
    assert terminal.id == params["terminal_id"]
    assert terminal.machine_id == "00000000-0000-0000-0000-000000000003"
    assert terminal.locator == {"host_terminal_id": "terminal-1"}
    assert terminal.created_at.isoformat() == "2026-12-03T23:00:00+00:00"

    store = MemoryTerminalStore(terminal)
    runtime = FakeRuntime()
    coordinator = WriteCoordinator(
        store,
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    monkeypatch.setattr(
        "gobby.terminals.write_coordinator.is_local_machine",
        lambda machine_id: machine_id == terminal.machine_id,
    )
    result = _call(
        SimpleNamespace(write_coordinator=coordinator), "terminal_operator_write", params
    )

    assert result == {"outcome": "delivered", "reason": None}
    assert runtime.write_log == [("input", b"\x03")]


@pytest.mark.parametrize(
    ("error", "outcome", "reason"),
    [
        pytest.param(None, "delivered", None, id="delivered"),
        pytest.param(TerminalWriteError(stage="none"), "refused", "held", id="no-bytes"),
        pytest.param(
            TerminalWriteError(stage="partial", delivered_bytes=2),
            "indeterminate",
            "indeterminate_partial_delivered:2",
            id="partial",
        ),
        pytest.param(ConnectionError(), "indeterminate", "indeterminate_backend", id="lost"),
    ],
)
def test_operator_write_preserves_human_provenance_under_the_worker_lock(
    error: BaseException | None,
    outcome: str,
    reason: str | None,
) -> None:
    terminal = make_memory_terminal()
    store = MemoryTerminalStore(terminal)
    runtime = FakeRuntime(raise_on_write=error)
    coordinator = WriteCoordinator(
        store,
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    coordinator.composer_ledger.release(terminal.id)
    coordinator.quarantine(terminal.id, "wake:lost")
    calls: list[str] = []

    def check_dispatch() -> None:
        calls.append(terminal.id)
        assert coordinator.lock_held(terminal.id)
        assert terminal.unresolved_writes == {}
        assert coordinator.composer_ledger.read(terminal.id) == LedgerRead("draft")

    runtime.gate = check_dispatch
    attachment_id = "00000000000000000000000000000002"
    result = _call(
        SimpleNamespace(
            write_coordinator=coordinator, terminal_manager=SimpleNamespace(store=store)
        ),
        "terminal_operator_write",
        {
            "terminal_id": terminal.id,
            "attachment_id": attachment_id,
            "action_key": f"ws:{attachment_id}:1",
            "kind": "input",
            "payload": "éx",
            "terminal": _terminal_wire_fields(terminal),
        },
    )

    assert result == {"outcome": outcome, "reason": reason}
    assert calls == [terminal.id]
    expected_writes = [("input", "éx".encode())] if error is None else []
    assert runtime.write_log == expected_writes
    assert terminal.unresolved_writes == {}
    assert (terminal.automatic_write_quarantined_at is None) == (outcome == "delivered")


def test_operator_write_proxy_host_dispatches_node_terminals(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    machine = "30000000-0000-4000-8000-000000000003"
    terminal = make_memory_terminal(machine_id=machine)
    store = MemoryTerminalStore(terminal)
    runtime = FakeRuntime()
    coordinator = WriteCoordinator(
        store,
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    calls: list[tuple[str, str, dict[str, object]]] = []

    async def send(target: str, command: str, payload: dict[str, object]) -> None:
        assert coordinator.lock_held(terminal.id)
        calls.append((target, command, payload))

    monkeypatch.setattr(remote_terminal, "node_command_client", lambda: SimpleNamespace(send=send))
    attachment_id = "00000000000000000000000000000002"
    result = _call(
        SimpleNamespace(
            write_coordinator=coordinator, terminal_manager=SimpleNamespace(store=store)
        ),
        "terminal_operator_write",
        {
            "terminal_id": terminal.id,
            "attachment_id": attachment_id,
            "action_key": f"ws:{attachment_id}:1",
            "kind": "paste",
            "payload": "remote paste",
            "terminal": _terminal_wire_fields(terminal),
        },
    )

    assert result == {"outcome": "delivered", "reason": None}
    assert calls == [
        (
            machine,
            "terminal.write",
            {
                "terminal_id": terminal.id,
                "kind": "paste",
                "data": "remote paste",
                "submit": False,
            },
        ),
    ]
    assert runtime.write_log == []
    assert terminal.unresolved_writes == {}


def test_operator_write_refuses_mismatched_snapshot_before_dispatch() -> None:
    terminal = make_memory_terminal()
    store = MemoryTerminalStore(terminal)
    runtime = FakeRuntime()
    coordinator = WriteCoordinator(
        store,
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    other_terminal = replace(terminal, id="00000000-0000-4000-8000-000000000099")
    attachment_id = "00000000000000000000000000000002"
    result = _call(
        SimpleNamespace(
            write_coordinator=coordinator, terminal_manager=SimpleNamespace(store=store)
        ),
        "terminal_operator_write",
        {
            "terminal_id": terminal.id,
            "attachment_id": attachment_id,
            "action_key": f"ws:{attachment_id}:1",
            "kind": "input",
            "payload": "mismatched write",
            "terminal": _terminal_wire_fields(other_terminal),
        },
    )

    assert result == {"outcome": "refused", "reason": "terminal_mismatch"}
    assert runtime.write_log == []
    assert terminal.unresolved_writes == {}


def _owner(*, row: object = None, runtime: object = None) -> SimpleNamespace:
    def resolve_backend(_backend: str) -> object:
        if runtime is None:
            raise LookupError("no native runtime")
        return runtime

    return SimpleNamespace(
        terminal_manager=SimpleNamespace(get=lambda _terminal_id: row, db=None),
        terminal_runtime_registry=SimpleNamespace(resolve=resolve_backend),
    )


def _call(owner: object, name: str, params: dict[str, object]) -> Any:
    """Decode ``params`` with the op's own specs, as the facade does, and run it."""
    op = OPS[name]
    assert params.keys() == op.params.keys()
    decoded = {key: spec.decode(params[key]) for key, spec in op.params.items()}

    async def run() -> Any:
        with owner_scope(owner):
            answer = resolve(op)(**decoded)
            assert inspect.isawaitable(answer)
            return await answer

    return asyncio.run(run())


def test_capture_terminal_preserves_snapshot_and_nullable_byte_counts() -> None:
    terminal = make_memory_terminal()
    snapshot = SnapshotResult("first\nsecond", True, None, 12)
    captures: list[tuple[str, int, SnapshotMode]] = []

    class CaptureRuntime(FakeRuntime):
        async def snapshot(
            self, row: Terminal, lines: int = 50, *, mode: SnapshotMode = "text"
        ) -> SnapshotResult:
            captures.append((row.id, lines, mode))
            return snapshot

    result = _call(
        _owner(row=terminal, runtime=CaptureRuntime()),
        "capture_terminal",
        {"terminal_id": terminal.id, "lines": 2},
    )

    assert captures == [(terminal.id, 2, "text")]
    assert encode_value(result) == encode_value(snapshot)


def test_capture_terminal_answers_none_for_a_missing_row() -> None:
    assert _call(_owner(), "capture_terminal", {"terminal_id": "gone", "lines": 2}) is None


def test_capture_terminal_reads_a_node_terminal_through_the_hub(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    terminal = make_memory_terminal(machine_id="55555555-5555-4555-8555-555555555555")
    snapshot = SnapshotResult("node output", False, 0, 11)

    async def node_snapshot(_self: object, row: Terminal, lines: int) -> SnapshotResult:
        assert (row.id, lines) == (terminal.id, 3)
        return snapshot

    monkeypatch.setattr(remote_runtime.RemoteTerminalRuntime, "snapshot", node_snapshot)

    # The owner has no local runtime, so a local lookup would raise.
    result = _call(
        _owner(row=terminal), "capture_terminal", {"terminal_id": terminal.id, "lines": 3}
    )

    assert result == snapshot


def test_worker_tool_write_without_a_coordinator_is_a_definite_refusal() -> None:
    result = _call(
        SimpleNamespace(write_coordinator=None),
        "write_terminal",
        {
            "request": {
                "terminal_id": "terminal",
                "action_key": "mcp-send-keys:fixture:no-coordinator",
                "origin": "daemon",
                "kind": "text",
                "payload": "test input",
            }
        },
    )

    assert result["code"] == "terminal_target_unavailable"


def test_send_keys_worker_gate_refuses_when_no_terminal_can_be_inspected() -> None:
    response = encode_value(
        _call(
            SimpleNamespace(terminal_manager=None, terminal_runtime_registry=None),
            "send_keys_target_refusal",
            {
                "session_id": "33333333-3333-4333-8333-333333333333",
                "terminal_context": None,
                "clear_held": False,
                "composer_gate": True,
            },
        )
    )

    assert isinstance(response, dict)
    assert response["code"] == "send_keys_target_unconfirmed"
    assert "cannot be inspected" in response["message"]
    assert response["recovery"] is None


def test_worker_recipient_policy_withholds_recipient_of_an_unknown_sender() -> None:
    sender = "33333333-3333-4333-8333-333333333333"
    recipient = "44444444-4444-4444-8444-444444444444"
    requested: list[object] = []

    def fetchall(_sql: str, params: object) -> list[dict[str, object]]:
        requested.append(params)
        return []

    db = SimpleNamespace(fetchall=fetchall)
    result = encode_value(
        _call(
            SimpleNamespace(session_manager=SimpleNamespace(db=db)),
            "recipient_policy",
            {"sender_id": sender, "recipient_ids": [recipient]},
        )
    )

    assert requested == [([sender, recipient],)]
    assert isinstance(result, dict)
    assert result["withheld"] == [recipient]


def test_worker_tool_write_preserves_coordinator_idempotency() -> None:
    # The coordinator latches a keyed write only while its outcome is unknown; a delivered
    # write clears its key (write_coordinator.py, ``_write_locked``).
    terminal = make_memory_terminal()
    runtime = FakeRuntime(outcome=IndeterminateWrite(detail="the reply was lost"))
    coordinator = WriteCoordinator(
        MemoryTerminalStore(terminal),
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    owner = SimpleNamespace(write_coordinator=coordinator)
    request = {
        "terminal_id": terminal.id,
        "action_key": "mcp-send-keys:fixture:retry-me",
        "origin": "daemon",
        "kind": "text",
        "payload": "test input",
        "submit": True,
        "idempotency_key": "retry-me",
    }

    first = _call(owner, "write_terminal", {"request": request})
    replay = _call(owner, "write_terminal", {"request": request})
    conflict = _call(owner, "write_terminal", {"request": {**request, "payload": "changed text"}})

    # IndeterminateWrite is an exception, so it compares by identity.
    assert isinstance(first, IndeterminateWrite)
    assert first.detail == "the reply was lost"
    assert isinstance(replay, IndeterminateWrite)
    assert replay.detail == "send_keys write outcome remains indeterminate"
    assert conflict["code"] == "idempotency_conflict"
    assert conflict["error"]
    assert runtime.write_log == [("text", "test input\n")]


@pytest.mark.parametrize("stage", ["none", "partial"])
def test_worker_tool_write_preserves_the_terminal_error_stage(
    stage: Literal["none", "partial"],
) -> None:
    terminal = make_memory_terminal()
    error = TerminalWriteError(stage=stage)
    runtime = FakeRuntime(raise_on_write=error)
    coordinator = WriteCoordinator(
        MemoryTerminalStore(terminal),
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )

    result = _call(
        SimpleNamespace(write_coordinator=coordinator),
        "write_terminal",
        {
            "request": {
                "terminal_id": terminal.id,
                "action_key": "mcp-send-keys:fixture:write-error",
                "origin": "daemon",
                "kind": "text",
                "payload": "test input",
            }
        },
    )

    assert result["stage"] == stage
    assert result["error"] == str(error)


SPAWN: dict[str, object] = {
    "project_id": "project",
    "rows": 24,
    "cols": 80,
    "cwd": "/work",
    "command": ["zsh", "-l"],
    "terminal_theme": {"background": "#000000"},
}


def test_spawn_passes_the_request_and_answers_the_outcome(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen: dict[str, object] = {}

    async def spawn(**kwargs: object) -> WebSpawnResult:
        seen.update(kwargs)
        return WebSpawnResult(False, "terminal", "host_unavailable", "gterm is down")

    monkeypatch.setattr(web_spawn, "spawn_web_terminal", spawn)
    runtime = SimpleNamespace(backend="native")
    owner = _owner(runtime=runtime)

    answer = _call(owner, "spawn_web_terminal", SPAWN)

    assert answer == {
        "success": False,
        "terminal_id": "terminal",
        "error": "host_unavailable",
        "error_detail": "gterm is down",
    }
    assert seen == {
        **SPAWN,
        "manager": owner.terminal_manager,
        "runtime": runtime,
        "session_id": None,
    }


def test_spawn_without_a_runtime_is_refused() -> None:
    assert _call(_owner(), "spawn_web_terminal", SPAWN) == {
        "success": False,
        "terminal_id": None,
        "error": "runtime_unavailable",
        "error_detail": "no native runtime",
    }


def test_spawn_refuses_a_theme_that_is_not_an_object() -> None:
    with pytest.raises(DecodeError):
        _call(_owner(), "spawn_web_terminal", {**SPAWN, "terminal_theme": "dark"})


@pytest.mark.parametrize(
    ("outcome", "answer"),
    [
        (SimpleNamespace(id="terminal"), {"killed": True, "error": None}),
        (None, {"killed": False, "error": None}),
        (RuntimeError("still present"), {"killed": False, "error": "still present"}),
        (TimeoutError(), {"killed": False, "error": "TimeoutError"}),
    ],
)
def test_terminate_answers_each_outcome(
    monkeypatch: pytest.MonkeyPatch, outcome: object, answer: dict[str, object]
) -> None:
    row = SimpleNamespace(id="terminal")
    owner = _owner(row=row)
    seen: list[object] = []

    async def kill(*args: object) -> object:
        seen.extend(args)
        if isinstance(outcome, Exception):
            raise outcome
        return outcome

    monkeypatch.setattr(termination, "kill_terminal", kill)

    assert _call(owner, "terminate_terminal", {"terminal_id": "terminal"}) == answer
    assert seen == [owner.terminal_manager, owner.terminal_runtime_registry, row]


def test_terminate_of_an_unknown_terminal_kills_nothing() -> None:
    answer = _call(_owner(), "terminate_terminal", {"terminal_id": "terminal"})

    assert answer == {"killed": False, "error": None}


@pytest.mark.parametrize(
    ("epoch", "failure", "expected", "calls"),
    [
        ("host-1", None, {"applied": True}, [(25, 90)]),
        ("host-2", None, {"applied": False, "refusal": "stale_terminal"}, []),
        ("host-1", "host_draining", {"applied": False, "refusal": "host_draining"}, [(25, 90)]),
    ],
)
def test_resize_fences_attempt_and_reports_host_refusal(
    epoch: str,
    failure: str | None,
    expected: dict[str, bool | str],
    calls: list[tuple[int, int]],
) -> None:
    seen: list[tuple[int, int]] = []
    row = SimpleNamespace(state="live", host_epoch="host-1", attempt_generation=3, backend="native")

    @asynccontextmanager
    async def settle_lock(terminal_id: str) -> AsyncIterator[None]:
        assert terminal_id == "terminal-1"
        yield

    async def resize(terminal: object, rows: int, cols: int) -> None:
        assert terminal is row
        seen.append((rows, cols))
        if failure:
            raise HostCommandError(failure)

    owner = _owner(row=row, runtime=SimpleNamespace(resize=resize))
    owner.terminal_manager.settle_lock = settle_lock
    params = {
        "terminal_id": "terminal-1",
        "host_epoch": epoch,
        "attempt_generation": 3,
        "rows": 25,
        "cols": 90,
    }
    assert _call(owner, "resize_terminal", params) == expected
    assert seen == calls
