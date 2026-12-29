"""Worker contract for the throwaway composer ledger ops (deleted at S3-DELETE).

At flip A Python's ComposerLedger is authoritative. Native turn handlers record into it
through five thin ops that mirror the hook path's calls in event_handlers/_base.py.
Each runs the eight-check guard, resolves the terminal itself and replies with a bool.
"""

import asyncio
from collections.abc import AsyncIterator, Callable
from contextlib import asynccontextmanager
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest

from gobby import app_context
from gobby.code_index.gcode_gateway import GcodeGateway
from gobby.utils import machine_id
from gobby.worker.protocol import ErrorCode
from tests.worker.op_invoke import invoke_op, invoke_ops

pytestmark = pytest.mark.unit

SESSION = "32000000-0000-4000-8000-000000000021"
MACHINE = "32000000-0000-4000-8000-000000000022"
PROJECT = "32000000-0000-4000-8000-000000000023"
OTHER = "32000000-0000-4000-8000-000000000024"
TERMINAL = "32000000-0000-4000-8000-000000000025"
EXTERNAL = "settled-provider-id"
CONSUMED_AT = "2026-12-18T21:04:05.123456+00:00"


class RecordingLedger:
    """Records every ledger call the ops make; ``has_open_waits`` is settable."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, tuple[Any, ...], dict[str, Any]]] = []
        self.has_open_waits = True
        self.submit_thread_loop: bool | None = None

    def _record(self, name: str, *args: Any, **kwargs: Any) -> None:
        self.calls.append((name, args, kwargs))

    def record_submit(self, terminal_id: str, *, adopt: bool, input_timeout: float) -> None:
        try:
            asyncio.get_running_loop()
            self.submit_thread_loop = True
        except RuntimeError:
            self.submit_thread_loop = False
        self._record("record_submit", terminal_id, adopt=adopt, input_timeout=input_timeout)

    def record_late_submit(self, terminal_id: str, *, submitted_at: datetime) -> None:
        self._record("record_late_submit", terminal_id, submitted_at=submitted_at)

    def record_queued_submit(self, terminal_id: str, *, consumed_at: datetime) -> None:
        self._record("record_queued_submit", terminal_id, consumed_at=consumed_at)

    def open_wait(self, terminal_id: str) -> None:
        self._record("open_wait", terminal_id)

    def close_wait(self, terminal_id: str, outcome: str) -> None:
        self._record("close_wait", terminal_id, outcome)

    def block(self, terminal_id: str, reason: str) -> None:
        self._record("block", terminal_id, reason)


type ComposerWorker = tuple[SimpleNamespace, SimpleNamespace, SimpleNamespace, RecordingLedger]


@pytest.fixture
async def composer_worker(monkeypatch: pytest.MonkeyPatch) -> ComposerWorker:
    row = SimpleNamespace(
        id=SESSION,
        machine_id=MACHINE,
        project_id=PROJECT,
        source="claude",
        external_id=EXTERNAL,
        session_type="terminal",
        status="active",
    )
    terminal = SimpleNamespace(id=TERMINAL, backend="native")
    database = Mock(name="database")
    owner = SimpleNamespace(
        database=database,
        session_manager=SimpleNamespace(db=database, get=Mock(return_value=row)),
        main_loop=asyncio.get_running_loop(),
        terminal_manager=SimpleNamespace(resolve_live_for_session_id=Mock(return_value=terminal)),
        terminal_runtime_registry=object(),
    )
    ledger = RecordingLedger()
    app = SimpleNamespace(write_coordinator=SimpleNamespace(composer_ledger=ledger))
    monkeypatch.setattr(machine_id, "get_machine_id", lambda: MACHINE)
    monkeypatch.setattr(app_context, "get_app_context", lambda: app)
    return owner, row, terminal, ledger


def _identity() -> dict[str, object]:
    return {
        "session_id": SESSION,
        "machine_id": MACHINE,
        "project_id": PROJECT,
        "source": "claude",
        "external_id": EXTERNAL,
    }


# op name, its extra params, the ledger call it must make.
OPS: dict[str, tuple[dict[str, object], tuple[str, tuple[Any, ...], dict[str, Any]]]] = {
    "composer.record_submit": (
        {"submitted_at": None},
        ("record_submit", (TERMINAL,), {"adopt": True, "input_timeout": 1.0}),
    ),
    "composer.record_queued_submit": (
        {"consumed_at": CONSUMED_AT},
        (
            "record_queued_submit",
            (TERMINAL,),
            {"consumed_at": datetime(2026, 12, 18, 21, 4, 5, 123456, tzinfo=UTC)},
        ),
    ),
    "composer.open_wait": ({}, ("open_wait", (TERMINAL,), {})),
    "composer.close_wait": ({"outcome": "abandoned"}, ("close_wait", (TERMINAL, "abandoned"), {})),
    "composer.block": ({"reason": "provider_limit"}, ("block", (TERMINAL, "provider_limit"), {})),
}


@pytest.mark.parametrize("op", sorted(OPS))
async def test_each_op_makes_its_one_ledger_call_on_the_resolved_terminal(
    composer_worker: ComposerWorker, op: str
) -> None:
    owner, _, _, ledger = composer_worker
    extra, expected = OPS[op]

    response = await invoke_op(owner, op, _identity() | extra)

    assert response.error is None, response
    assert response.result is True
    assert ledger.calls == [expected]
    owner.terminal_manager.resolve_live_for_session_id.assert_called_once_with(SESSION)


@pytest.mark.parametrize(
    ("backend", "adopt", "input_timeout"),
    [("native", True, 1.0), ("tmux", False, 0.0)],
)
async def test_record_submit_adopts_only_a_native_terminal_as_the_hook_path_does(
    composer_worker: ComposerWorker, backend: str, adopt: bool, input_timeout: float
) -> None:
    """X2: _base.py:220-233's rule, evaluated where the op runs; pin what it passes."""
    owner, _, terminal, ledger = composer_worker
    terminal.backend = backend

    response = await invoke_op(
        owner, "composer.record_submit", _identity() | {"submitted_at": None}
    )

    assert response.error is None, response
    assert ledger.calls == [
        ("record_submit", (TERMINAL,), {"adopt": adopt, "input_timeout": input_timeout})
    ]
    # The ledger call runs off the owner loop, as the hook worker's does.
    assert ledger.submit_thread_loop is False


@pytest.mark.parametrize("outcome", ["resumed", "abandoned", "ambiguous"])
async def test_close_wait_passes_each_declared_outcome_through(
    composer_worker: ComposerWorker, outcome: str
) -> None:
    owner, _, _, ledger = composer_worker

    response = await invoke_op(owner, "composer.close_wait", _identity() | {"outcome": outcome})

    assert response.error is None, response
    assert response.result is True
    assert ledger.calls == [("close_wait", (TERMINAL, outcome), {})]


async def test_landed_index_yields_worker_to_handoff_close_wait(
    composer_worker: ComposerWorker, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    owner, _, _, ledger = composer_worker
    trigger = Mock()
    owner.code_indexer = SimpleNamespace(launch_factory=Mock(), index_trigger=trigger)
    monkeypatch.setattr("gobby.worker.landing_index.project_checkout_root", lambda *_: tmp_path)

    @asynccontextmanager
    async def launch(*_args: object, **_kwargs: object) -> AsyncIterator[SimpleNamespace]:
        yield SimpleNamespace(env={})

    async def held_index(*_args: object, **_kwargs: object) -> None:
        # The index lock stays held throughout the handoff's stop hook.
        await asyncio.Event().wait()

    # Before the fix a configured launch path sends indexing through this same worker.
    monkeypatch.setattr("gobby.tasks.land_commit.open_launch_async", launch)
    monkeypatch.setattr(GcodeGateway, "incremental_index", held_index)

    async with asyncio.timeout(5):
        landing, close = await invoke_ops(
            owner,
            (
                "refresh_landed_index",
                {"project_id": PROJECT, "commit": "a" * 40, "paths": ["a.py"]},
            ),
            ("composer.close_wait", _identity() | {"outcome": "resumed"}),
        )

    assert landing.error is None and landing.result == {"queued": True}, landing
    assert close.error is None and close.result is True, close
    assert ledger.calls == [("close_wait", (TERMINAL, "resumed"), {})]
    trigger.notify_file_changed.assert_called_once_with(
        str(tmp_path / "a.py"), PROJECT, str(tmp_path)
    )


async def test_close_wait_with_no_open_wait_skips_the_terminal_and_returns_false(
    composer_worker: ComposerWorker,
) -> None:
    owner, _, _, ledger = composer_worker
    ledger.has_open_waits = False

    response = await invoke_op(owner, "composer.close_wait", _identity() | {"outcome": "resumed"})

    assert response.error is None, response
    assert response.result is False
    assert ledger.calls == []
    owner.terminal_manager.resolve_live_for_session_id.assert_not_called()


@pytest.mark.parametrize("op", sorted(OPS))
async def test_no_live_terminal_returns_false(composer_worker: ComposerWorker, op: str) -> None:
    owner, _, _, ledger = composer_worker
    owner.terminal_manager.resolve_live_for_session_id.return_value = None

    response = await invoke_op(owner, op, _identity() | OPS[op][0])

    assert response.error is None, response
    assert response.result is False
    assert ledger.calls == []


@pytest.mark.parametrize("op", sorted(OPS))
async def test_a_failed_terminal_lookup_is_an_error_only_for_close_wait(
    composer_worker: ComposerWorker, op: str
) -> None:
    """False would tell the caller that no wait is open, and the wait would stay open."""
    owner, _, _, ledger = composer_worker
    owner.terminal_manager.resolve_live_for_session_id.side_effect = RuntimeError(
        f"MARKER {SESSION}"
    )

    response = await invoke_op(owner, op, _identity() | OPS[op][0])

    assert ledger.calls == []
    if op == "composer.close_wait":
        assert response.error is not None, response
        assert response.error.code == ErrorCode.OP_FAILED
        assert response.error.message == "composer terminal lookup failed"
    else:
        assert response.error is None, response
        assert response.result is False


NO_LEDGER: list[Callable[[], object]] = [
    lambda: None,
    lambda: SimpleNamespace(write_coordinator=None),
    lambda: SimpleNamespace(write_coordinator=SimpleNamespace(composer_ledger=None)),
]


@pytest.mark.parametrize("op", sorted(OPS))
@pytest.mark.parametrize("app", NO_LEDGER)
async def test_no_ledger_returns_false(
    composer_worker: ComposerWorker,
    monkeypatch: pytest.MonkeyPatch,
    op: str,
    app: Callable[[], object],
) -> None:
    owner, _, _, ledger = composer_worker
    monkeypatch.setattr(app_context, "get_app_context", app)

    response = await invoke_op(owner, op, _identity() | OPS[op][0])

    assert response.error is None, response
    assert response.result is False
    assert ledger.calls == []


@pytest.mark.parametrize(
    ("op", "extra"),
    [
        ("composer.close_wait", {"outcome": "timed_out"}),
        ("composer.close_wait", {"outcome": None}),
        ("composer.block", {"reason": "gap"}),
        ("composer.block", {"reason": "interrupt"}),
        ("composer.record_queued_submit", {"consumed_at": "yesterday"}),
        ("composer.record_queued_submit", {"consumed_at": 1766091845}),
    ],
)
async def test_a_value_outside_the_declared_set_is_refused(
    composer_worker: ComposerWorker, op: str, extra: dict[str, object]
) -> None:
    owner, _, _, ledger = composer_worker

    response = await invoke_op(owner, op, _identity() | extra)

    assert response.error is not None
    assert response.error.code == ErrorCode.INVALID_REQUEST
    owner.session_manager.get.assert_not_called()
    assert ledger.calls == []


@pytest.mark.parametrize("backend", ["native", "tmux"])
async def test_a_record_with_its_submit_time_is_a_late_one(
    composer_worker: ComposerWorker, backend: str
) -> None:
    """It adopts nothing and waits for no input, whatever the backend."""
    owner, _, terminal, ledger = composer_worker
    terminal.backend = backend

    response = await invoke_op(
        owner, "composer.record_submit", _identity() | {"submitted_at": CONSUMED_AT}
    )

    assert response.error is None, response
    assert response.result is True
    assert ledger.calls == [
        (
            "record_late_submit",
            (TERMINAL,),
            {"submitted_at": datetime(2026, 12, 18, 21, 4, 5, 123456, tzinfo=UTC)},
        )
    ]


async def test_a_naive_submitted_at_is_refused(composer_worker: ComposerWorker) -> None:
    owner, _, _, ledger = composer_worker

    response = await invoke_op(
        owner,
        "composer.record_submit",
        _identity() | {"submitted_at": "2026-12-18T21:04:05.123456"},
    )

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    assert ledger.calls == []


@pytest.mark.parametrize(
    ("field", "value"), [("machine_id", OTHER), ("status", "expired"), ("external_id", "other")]
)
async def test_a_late_record_for_another_machine_or_an_ended_session_is_refused(
    composer_worker: ComposerWorker, field: str, value: str
) -> None:
    """The guard of every composer op: times of two machines are never compared."""
    owner, row, _, ledger = composer_worker
    params = _identity() | {"submitted_at": CONSUMED_AT}
    if field == "machine_id":
        params[field] = value
    setattr(row, field, value)

    response = await invoke_op(owner, "composer.record_submit", params)

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    assert ledger.calls == []


async def test_a_naive_consumed_at_is_refused(composer_worker: ComposerWorker) -> None:
    """X1: Python passes an aware lifecycle.started_at; an offset-less value is invalid."""
    owner, _, _, ledger = composer_worker

    response = await invoke_op(
        owner,
        "composer.record_queued_submit",
        _identity() | {"consumed_at": "2026-12-18T21:04:05.123456"},
    )

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    assert ledger.calls == []


# Security 8a: each of the eight guard checks refuses on its own, before the ledger.
GUARD_MISMATCHES: list[tuple[str, str, object]] = [
    ("request", "machine_id", OTHER),
    ("row", "missing", None),
    ("row", "machine_id", OTHER),
    ("row", "project_id", OTHER),
    ("row", "source", "codex"),
    ("row", "external_id", "pre-compact-provider-id"),
    ("row", "session_type", "web_chat"),
    ("row", "status", "deleted"),
]


@pytest.mark.parametrize("op", sorted(OPS))
@pytest.mark.parametrize(("side", "field", "value"), GUARD_MISMATCHES)
async def test_every_guard_mismatch_refuses_before_the_ledger(
    composer_worker: ComposerWorker, op: str, side: str, field: str, value: object
) -> None:
    owner, row, _, ledger = composer_worker
    params = _identity() | OPS[op][0]
    if side == "request":
        params[field] = value
    elif field == "missing":
        owner.session_manager.get.return_value = None
    else:
        setattr(row, field, value)

    response = await invoke_op(owner, op, params)

    assert response.error is not None
    assert response.error.code == ErrorCode.OP_FAILED
    for identifier in (SESSION, MACHINE, PROJECT, OTHER, EXTERNAL, TERMINAL):
        assert identifier not in response.error.message
    owner.terminal_manager.resolve_live_for_session_id.assert_not_called()
    assert ledger.calls == []


# Security 8b: no param names a terminal, pane or tmux target.
@pytest.mark.parametrize("op", sorted(OPS))
@pytest.mark.parametrize(
    "bad",
    [
        {"terminal_id": TERMINAL},
        {"pane": "%7"},
        {"tmux_target": "gobby:1.0"},
        {"adopt": True},
        {"input_timeout": 1},
        {"session_id": [SESSION]},
    ],
)
async def test_undeclared_or_untyped_inputs_are_refused(
    composer_worker: ComposerWorker, op: str, bad: dict[str, object]
) -> None:
    owner, _, _, ledger = composer_worker

    response = await invoke_op(owner, op, _identity() | OPS[op][0] | bad)

    assert response.error is not None
    assert response.error.code == ErrorCode.INVALID_REQUEST
    owner.session_manager.get.assert_not_called()
    assert ledger.calls == []
