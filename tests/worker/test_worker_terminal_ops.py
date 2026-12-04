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
from typing import Any

import pytest

from gobby.hub import remote_terminal
from gobby.storage.terminals import Terminal
from gobby.terminals import termination, web_spawn
from gobby.terminals.composer_ledger import LedgerRead
from gobby.terminals.host_client import HostCommandError
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.runtime import TerminalWriteError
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
        terminal_manager=SimpleNamespace(get=lambda _terminal_id: row),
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
