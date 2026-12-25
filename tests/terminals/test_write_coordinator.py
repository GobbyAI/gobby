"""WriteCoordinator latch, lock, lease, and sequence tests (plan 2.2)."""

from __future__ import annotations

import asyncio
import threading
from typing import Any, Literal, cast

import pytest

from gobby.storage.terminals import (
    UNRESOLVED_WRITE_ACTION_KEY_MAX_BYTES,
    UNRESOLVED_WRITE_MAX_ENTRIES,
    Terminal,
    UnresolvedWriteCapacityError,
)
from gobby.terminals.composer_ledger import LedgerRead
from gobby.terminals.host_client import HostCommandError
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.runtime import (
    AutomaticWriteQuarantined,
    Delivered,
    IndeterminateWrite,
    TerminalWriteError,
    UnregisteredBackendError,
    WriteOutcome,
)
from gobby.terminals.write_coordinator import (
    SequenceDelay,
    StaleTerminalLeaseError,
    UnresolvedWriteStore,
    WriteCoordinator,
    WriteRequest,
)
from tests.terminals.fakes import (
    FakeRuntime,
    MemoryTerminalStore,
    make_memory_terminal,
    runtime_registry,
)


async def _let_tasks_run() -> None:
    """Yield one loop iteration so just-created tasks reach their first await."""
    loop = asyncio.get_running_loop()
    ready: asyncio.Future[None] = loop.create_future()
    loop.call_soon(ready.set_result, None)
    await ready


def _unresolved(store: MemoryTerminalStore, terminal_id: str) -> dict[str, Any]:
    row = store.get(terminal_id)
    assert row is not None
    return row.unresolved_writes


pytestmark = pytest.mark.unit


def _coordinator(
    runtime: FakeRuntime | None = None,
    *,
    unresolved: dict[str, Any] | None = None,
    backend: Literal["native"] = "native",
) -> tuple[WriteCoordinator, FakeRuntime, MemoryTerminalStore]:
    terminal = make_memory_terminal(backend=backend, unresolved_writes=unresolved)
    store = MemoryTerminalStore(terminal)
    fake = runtime or FakeRuntime(backend=backend)
    coordinator = WriteCoordinator(
        cast(UnresolvedWriteStore, store),
        runtime_registry(fake),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    return coordinator, fake, store


async def _grant(
    coordinator: WriteCoordinator,
    terminal_id: str,
    attachment_id: str = "att-1",
    *,
    takeover: bool = False,
) -> int:
    await coordinator.lease_registry.attach(terminal_id, attachment_id=attachment_id, viewer="web")
    result = await coordinator.lease_registry.take_control(
        terminal_id,
        attachment_id,
        takeover=takeover,
    )
    assert result.granted
    return result.lease_generation


@pytest.mark.asyncio
async def test_require_reads_terminal_on_worker_thread(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    coordinator, _runtime, store = _coordinator()
    terminal_id = next(iter(store.rows))
    loop_thread = threading.get_ident()
    original_get = store.get
    reads: list[str] = []

    def get_on_worker(requested_id: str) -> Terminal | None:
        assert threading.get_ident() != loop_thread
        reads.append(requested_id)
        return original_get(requested_id)

    monkeypatch.setattr(store, "get", get_on_worker)
    outcome = await coordinator.write(
        WriteRequest(
            terminal_id=terminal_id,
            action_key="worker-read",
            origin="daemon",
            kind="text",
            payload="hello",
        )
    )
    assert isinstance(outcome, Delivered)
    assert reads == [terminal_id]


async def test_observe_resolved_async_keeps_all_store_calls_off_loop(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    coordinator, _runtime, store = _coordinator()
    terminal_id = next(iter(store.rows))
    store.persist_unresolved_write(terminal_id, "wake:old", "automatic", daemon_epoch="test-epoch")
    loop_thread = threading.get_ident()
    original_clear = store.clear_unresolved_write
    original_get = store.get
    observed: list[str] = []

    def worker_clear(requested_id: str, action_key: str) -> Terminal:
        assert threading.get_ident() != loop_thread
        observed.append("clear")
        return original_clear(requested_id, action_key)

    def worker_get(requested_id: str) -> Terminal | None:
        assert threading.get_ident() != loop_thread
        observed.append("get")
        return original_get(requested_id)

    monkeypatch.setattr(store, "clear_unresolved_write", worker_clear)
    monkeypatch.setattr(store, "get", worker_get)

    await coordinator.observe_resolved_async(terminal_id, "wake:old")

    assert observed == ["clear", "get"]


@pytest.mark.asyncio
async def test_cancel_during_offloop_latch_waits_and_clears_before_unlock(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    coordinator, runtime, store = _coordinator()
    terminal_id = next(iter(store.rows))
    persisted = threading.Event()
    release = threading.Event()
    original_persist = store.persist_unresolved_write

    def hold_persist(*args: Any, **kwargs: Any) -> Terminal:
        row = original_persist(*args, **kwargs)
        persisted.set()
        assert release.wait(timeout=5)
        return row

    monkeypatch.setattr(store, "persist_unresolved_write", hold_persist)
    task = asyncio.create_task(
        coordinator.write(
            WriteRequest(
                terminal_id=terminal_id,
                action_key="cancel-before-dispatch",
                origin="automatic",
                kind="text",
                payload="hello",
            )
        )
    )
    assert await asyncio.to_thread(persisted.wait, 5)
    task.cancel()
    await _let_tasks_run()
    assert coordinator.lock_held(terminal_id)
    release.set()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert not coordinator.lock_held(terminal_id)
    assert _unresolved(store, terminal_id) == {}
    assert runtime.write_log == []


@pytest.mark.asyncio
@pytest.mark.parametrize("sequence", [False, True])
async def test_cancel_during_delivered_clear_returns_result_without_duplicate_retry(
    monkeypatch: pytest.MonkeyPatch,
    sequence: bool,
) -> None:
    coordinator, runtime, store = _coordinator()
    terminal_id = next(iter(store.rows))
    clearing = threading.Event()
    release = threading.Event()
    original_clear = store.clear_unresolved_write

    def hold_clear(requested_id: str, action_key: str) -> Terminal:
        row = original_clear(requested_id, action_key)
        clearing.set()
        assert release.wait(timeout=5)
        return row

    monkeypatch.setattr(store, "clear_unresolved_write", hold_clear)
    request = WriteRequest(
        terminal_id=terminal_id,
        action_key="delivered-once",
        origin="automatic",
        kind="text",
        payload="hello",
    )

    async def attempt() -> WriteOutcome:
        if sequence:
            return await coordinator.run_sequence(
                terminal_id,
                action_key=request.action_key,
                origin="automatic",
                steps=[request],
            )
        return await coordinator.write(request)

    task = asyncio.create_task(attempt())
    assert await asyncio.to_thread(clearing.wait, 5)
    task.cancel()
    release.set()
    try:
        outcome = await task
    except asyncio.CancelledError:
        outcome = await attempt()
    assert isinstance(outcome, Delivered)
    assert runtime.write_log == [("text", "hello")]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("origin", "expected"),
    [
        ("automatic", LedgerRead("held", pending="continue", unsubmitted=True)),
        ("attention", LedgerRead("draft")),
    ],
)
async def test_dispatch_records_the_write_origin_in_the_composer_ledger(
    origin: Literal["automatic", "attention"], expected: LedgerRead
) -> None:
    coordinator, _fake, store = _coordinator()
    terminal_id = next(iter(store.rows))
    coordinator.composer_ledger.release(terminal_id)

    await coordinator.write(
        WriteRequest(
            terminal_id=terminal_id,
            action_key="write-1",
            origin=origin,
            kind="text",
            payload="continue",
        )
    )

    assert coordinator.composer_ledger.read(terminal_id) == expected


@pytest.mark.asyncio
@pytest.mark.parametrize("remote", [False, True], ids=["non-control", "remote"])
async def test_non_control_dispatch_records_once(
    monkeypatch: pytest.MonkeyPatch, remote: bool
) -> None:
    coordinator, _, store = _coordinator()
    terminal_id = next(iter(store.rows))
    ledger = coordinator.composer_ledger
    ledger.release(terminal_id)
    monkeypatch.setattr("gobby.terminals.write_coordinator.is_local_machine", lambda _: not remote)

    async def remote_write(terminal: Terminal, request: WriteRequest) -> Delivered:
        assert ledger.read(terminal.id).pending == request.payload
        return Delivered()

    monkeypatch.setattr("gobby.terminals.write_coordinator.remote_terminal.write", remote_write)
    result = await coordinator.write(
        WriteRequest(
            terminal_id=terminal_id,
            action_key="one",
            origin="automatic",
            kind="text",
            payload="continue",
        )
    )
    assert isinstance(result, Delivered)
    assert ledger.read(terminal_id) == LedgerRead("held", pending="continue", unsubmitted=True)


@pytest.mark.asyncio
@pytest.mark.parametrize("delivered", [True, False])
async def test_operator_type_erase_requires_delivery_confirmation(delivered: bool) -> None:
    coordinator, runtime, _store, terminal = _counting_coordinator()
    terminal_id = terminal.id
    generation = await _grant(coordinator, terminal_id)
    ledger = coordinator.composer_ledger
    ledger.release(terminal_id)
    await coordinator.write(_operator_input(terminal, generation, 1, payload="draft-probe"))
    assert ledger.read(terminal_id) == LedgerRead("draft")
    runtime.outcome = Delivered() if delivered else IndeterminateWrite()
    await coordinator.write(_operator_input(terminal, generation, 2, payload="\x7f" * 11))
    assert ledger.read(terminal_id) == LedgerRead("empty" if delivered else "draft")


@pytest.mark.asyncio
async def test_attention_and_lease_writes_serialize() -> None:
    hold = asyncio.Event()
    runtime = FakeRuntime(backend="native", hold=hold)
    recapture_at: list[int] = []
    coordinator, _fake, store = _coordinator(runtime)
    terminal = store.get(next(iter(store.rows)))
    assert terminal is not None

    async def recapture(_terminal: Any) -> None:
        recapture_at.append(1)
        assert coordinator.lock_held(terminal.id)

    coordinator.set_attention_gate(recapture)
    await _grant(coordinator, terminal.id)

    async def attention() -> None:
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="attn-1",
                origin="attention",
                kind="text",
                payload="attention",
            )
        )

    async def lease_holder() -> None:
        await runtime.started.wait()
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="lease-1",
                origin="operator",
                kind="text",
                payload="lease",
                attachment_id="att-1",
                expected_lease_generation=1,
            )
        )

    task_a = asyncio.create_task(attention())
    task_b = asyncio.create_task(lease_holder())
    await runtime.started.wait()
    assert recapture_at == [1]
    hold.set()
    await asyncio.gather(task_a, task_b)
    payloads = [payload for _kind, payload in runtime.write_log]
    assert payloads[0] == "attention"
    assert isinstance(payloads[1], str)
    assert payloads[1].startswith("lease")


@pytest.mark.asyncio
async def test_coordinator_owns_lock_identity_and_latch() -> None:
    coordinator, runtime, store = _coordinator()
    terminal = next(iter(store.rows.values()))
    await coordinator.write(
        WriteRequest(
            terminal_id=terminal.id,
            action_key="a1",
            origin="automatic",
            kind="text",
            payload="same",
        )
    )
    runtime.outcome = IndeterminateWrite(detail="lost")
    await coordinator.write(
        WriteRequest(
            terminal_id=terminal.id,
            action_key="a2",
            origin="automatic",
            kind="text",
            payload="same",
        )
    )
    assert "a1" not in _unresolved(store, terminal.id)
    assert "a2" in _unresolved(store, terminal.id)

    await runtime.write_text(terminal, "bypass", submit=False)
    assert "bypass" not in _unresolved(store, terminal.id)

    recapture_under_lock = []

    async def recapture(_terminal: Any) -> None:
        recapture_under_lock.append(coordinator.lock_held(terminal.id))

    coordinator.set_attention_gate(recapture)
    await coordinator.write(
        WriteRequest(
            terminal_id=terminal.id,
            action_key="attn-cas",
            origin="attention",
            kind="text",
            payload="cas",
        )
    )
    assert recapture_under_lock == [True]


@pytest.mark.asyncio
async def test_sequence_holds_lock_across_steps(monkeypatch: pytest.MonkeyPatch) -> None:
    coordinator, runtime, store = _coordinator()
    terminal = next(iter(store.rows.values()))
    await _grant(coordinator, terminal.id)
    delay_started = asyncio.Event()
    original_sleep = asyncio.sleep

    async def marked_sleep(delay: float) -> None:
        delay_started.set()
        await original_sleep(delay)

    runtime.outcome = Delivered()
    interleaved: list[str] = []

    async def interloper() -> None:
        await delay_started.wait()
        interleaved.append("trying")
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="lease-text",
                origin="operator",
                kind="text",
                payload="interleave",
                attachment_id="att-1",
                expected_lease_generation=1,
            )
        )
        interleaved.append("done")

    monkey_seq: list[WriteRequest | SequenceDelay] = [
        WriteRequest(
            terminal_id=terminal.id,
            action_key="wake",
            origin="automatic",
            kind="key",
            payload="escape",
        ),
        SequenceDelay(0.05),
        WriteRequest(
            terminal_id=terminal.id,
            action_key="wake",
            origin="automatic",
            kind="text",
            payload="hello",
        ),
        SequenceDelay(0.05),
        WriteRequest(
            terminal_id=terminal.id,
            action_key="wake",
            origin="automatic",
            kind="key",
            payload="enter",
        ),
    ]
    task = asyncio.create_task(interloper())
    monkeypatch.setattr("gobby.terminals.write_coordinator.asyncio.sleep", marked_sleep)
    await coordinator.run_sequence(
        terminal.id,
        action_key="wake",
        origin="automatic",
        steps=monkey_seq,
    )
    await task
    kinds = [kind for kind, _payload in runtime.write_log]
    assert kinds[0] == "key"
    assert "text" in kinds
    assert kinds[-2] == "key" or kinds[-1] == "key"
    assert interleaved == ["trying", "done"]
    assert runtime.write_log[-1][1] in {"interleave", "interleave\n", "enter"}

    runtime.write_log.clear()
    runtime.outcome = IndeterminateWrite(detail="middle")
    hold = asyncio.Event()
    hold.set()
    runtime.hold = None
    await coordinator.run_sequence(
        terminal.id,
        action_key="wake-indeterminate",
        origin="automatic",
        steps=[
            WriteRequest(
                terminal_id=terminal.id,
                action_key="wake-indeterminate",
                origin="automatic",
                kind="key",
                payload="escape",
            ),
            WriteRequest(
                terminal_id=terminal.id,
                action_key="wake-indeterminate",
                origin="automatic",
                kind="text",
                payload="body",
            ),
            WriteRequest(
                terminal_id=terminal.id,
                action_key="wake-indeterminate",
                origin="automatic",
                kind="key",
                payload="enter",
            ),
        ],
    )
    payloads = [payload for _kind, payload in runtime.write_log]
    assert "enter" not in payloads
    assert "wake-indeterminate" in _unresolved(store, terminal.id)


@pytest.mark.asyncio
async def test_sequence_cancellation_settles_once() -> None:
    for backend in ("native",):
        hold = asyncio.Event()
        runtime = FakeRuntime(backend=backend, hold=hold)
        coordinator, _runtime, store = _coordinator(runtime, backend=backend)
        terminal = next(iter(store.rows.values()))
        task = asyncio.create_task(
            coordinator.run_sequence(
                terminal.id,
                action_key="seq-pre",
                origin="automatic",
                steps=[
                    SequenceDelay(30),
                    WriteRequest(
                        terminal_id=terminal.id,
                        action_key="seq-pre",
                        origin="automatic",
                        kind="text",
                        payload="one",
                    ),
                ],
            )
        )
        await _let_tasks_run()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert _unresolved(store, terminal.id) == {}
        assert runtime.write_log == []

        hold2 = asyncio.Event()
        runtime2 = FakeRuntime(backend=backend, hold=hold2)
        coordinator2, _r, store2 = _coordinator(runtime2, backend=backend)
        terminal2 = next(iter(store2.rows.values()))
        task2 = asyncio.create_task(
            coordinator2.run_sequence(
                terminal2.id,
                action_key="seq-mid",
                origin="automatic",
                steps=[
                    WriteRequest(
                        terminal_id=terminal2.id,
                        action_key="seq-mid",
                        origin="automatic",
                        kind="key",
                        payload="escape",
                    ),
                    WriteRequest(
                        terminal_id=terminal2.id,
                        action_key="seq-mid",
                        origin="automatic",
                        kind="key",
                        payload="enter",
                    ),
                ],
            )
        )
        await runtime2.started.wait()
        task2.cancel()
        hold2.set()
        with pytest.raises(asyncio.CancelledError):
            await task2
        await _let_tasks_run()
        assert "seq-mid" in _unresolved(store2, terminal2.id)
        payloads = [payload for _kind, payload in runtime2.write_log]
        assert "enter" not in payloads


@pytest.mark.asyncio
async def test_revalidate_before_persist() -> None:
    hold = asyncio.Event()
    started = asyncio.Event()
    runtime = FakeRuntime(backend="native", hold=hold)
    runtime.started = started
    coordinator, _fake, store = _coordinator(runtime)
    terminal = next(iter(store.rows.values()))
    await _grant(coordinator, terminal.id)
    await coordinator.lease_registry.attach(terminal.id, attachment_id="att-2", viewer="web")

    async def first() -> None:
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="hold",
                origin="automatic",
                kind="text",
                payload="first",
            )
        )

    holder = asyncio.create_task(first())
    await started.wait()
    takeover_task = asyncio.create_task(
        coordinator.lease_registry.take_control(terminal.id, "att-2", takeover=True)
    )
    await _let_tasks_run()

    async def waiting_operator() -> None:
        with pytest.raises(StaleTerminalLeaseError):
            await coordinator.write(
                WriteRequest(
                    terminal_id=terminal.id,
                    action_key="op",
                    origin="operator",
                    kind="text",
                    payload="should-not-land",
                    attachment_id="att-1",
                    expected_lease_generation=1,
                )
            )

    waiter = asyncio.create_task(waiting_operator())
    await _let_tasks_run()
    hold.set()
    await holder
    await takeover_task
    await waiter
    assert all(payload != "should-not-land" for _kind, payload in runtime.write_log)
    assert "op" not in _unresolved(store, terminal.id)


@pytest.mark.asyncio
async def test_gclient_operator_write_is_not_revalidated_against_the_lease() -> None:
    # A gclient pane is always writable, so its operator write lands even when
    # a web viewer takes the lease while the write is still held.
    hold = asyncio.Event()
    started = asyncio.Event()
    runtime = FakeRuntime(backend="native", hold=hold)
    runtime.started = started
    coordinator, _fake, store = _coordinator(runtime)
    terminal = next(iter(store.rows.values()))
    await _grant(coordinator, terminal.id)
    await coordinator.lease_registry.attach(terminal.id, attachment_id="att-g", viewer="gclient")
    await coordinator.lease_registry.attach(terminal.id, attachment_id="att-2", viewer="web")

    async def first() -> None:
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="hold",
                origin="automatic",
                kind="text",
                payload="first",
            )
        )

    holder = asyncio.create_task(first())
    await started.wait()
    takeover_task = asyncio.create_task(
        coordinator.lease_registry.take_control(terminal.id, "att-2", takeover=True)
    )
    await _let_tasks_run()

    waiter = asyncio.create_task(
        coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="op",
                origin="operator",
                kind="text",
                payload="gclient-typed",
                attachment_id="att-g",
            )
        )
    )
    await _let_tasks_run()
    hold.set()
    await holder
    await takeover_task
    await waiter
    assert ("text", "gclient-typed") in runtime.write_log


class _CountingStore(MemoryTerminalStore):
    """Memory store that records every coordinator-facing call."""

    def __init__(self, terminal: Terminal) -> None:
        super().__init__(terminal)
        self.calls: list[str] = []

    def get(self, terminal_id: str) -> Terminal | None:
        self.calls.append("get")
        return super().get(terminal_id)

    def persist_unresolved_write(
        self,
        terminal_id: str,
        action_key: str,
        origin: str,
        *,
        daemon_epoch: str,
        at: Any = None,
        payload_fingerprint: str | None = None,
    ) -> Terminal:
        self.calls.append("persist")
        return super().persist_unresolved_write(
            terminal_id,
            action_key,
            origin,
            daemon_epoch=daemon_epoch,
            at=at,
            payload_fingerprint=payload_fingerprint,
        )

    def clear_unresolved_write(self, terminal_id: str, action_key: str) -> Terminal:
        self.calls.append("clear")
        return super().clear_unresolved_write(terminal_id, action_key)

    def clear_automatic_write_quarantine(self, terminal_id: str) -> Terminal:
        self.calls.append("clear_quarantine")
        return super().clear_automatic_write_quarantine(terminal_id)


def _counting_coordinator() -> tuple[WriteCoordinator, FakeRuntime, _CountingStore, Terminal]:
    terminal = make_memory_terminal(backend="native")
    store = _CountingStore(terminal)
    runtime = FakeRuntime(backend="native")
    coordinator = WriteCoordinator(
        cast(UnresolvedWriteStore, store),
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    return coordinator, runtime, store, terminal


def _operator_input(
    terminal: Terminal,
    generation: int,
    seq: int,
    *,
    payload: str = "k",
) -> WriteRequest:
    return WriteRequest(
        terminal_id=terminal.id,
        action_key=f"ws:att-1:{seq}",
        origin="operator",
        kind="input",
        payload=payload,
        attachment_id="att-1",
        expected_lease_generation=generation,
        terminal=terminal,
    )


@pytest.mark.asyncio
async def test_web_input_routes_through_runtime_write() -> None:
    coordinator, runtime, store, terminal = _counting_coordinator()
    generation = await _grant(coordinator, terminal.id)
    store.calls.clear()

    outcome = await coordinator.write(_operator_input(terminal, generation, 1, payload="x"))

    assert isinstance(outcome, Delivered)
    assert runtime.write_log == [("input", b"x")]
    assert store.calls == []
    assert _unresolved(store, terminal.id) == {}


async def test_unattached_operator_input_reads_and_clears_on_worker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    coordinator, _runtime, store, terminal = _counting_coordinator()
    store.set_automatic_write_quarantine(terminal.id, "wake:older")
    loop_thread = threading.get_ident()
    original_get = store.get
    original_clear = store.clear_automatic_write_quarantine
    called: list[str] = []

    def worker_get(terminal_id: str) -> Terminal | None:
        assert threading.get_ident() != loop_thread
        called.append("get")
        return original_get(terminal_id)

    def worker_clear(terminal_id: str) -> Terminal:
        assert threading.get_ident() != loop_thread
        called.append("clear")
        return original_clear(terminal_id)

    monkeypatch.setattr(store, "get", worker_get)
    monkeypatch.setattr(store, "clear_automatic_write_quarantine", worker_clear)

    await coordinator.observe_operator_input_async(terminal.id)

    assert called == ["get", "clear"]
    assert terminal.automatic_write_quarantined_at is None


@pytest.mark.asyncio
async def test_operator_write_without_idempotency_key_never_latches() -> None:
    coordinator, runtime, store = _coordinator()
    terminal = next(iter(store.rows.values()))
    generation = await _grant(coordinator, terminal.id)
    runtime.outcome = IndeterminateWrite(detail="reply lost")

    outcome = await coordinator.write(
        WriteRequest(
            terminal_id=terminal.id,
            action_key="ws:att-1:1",
            origin="operator",
            kind="text",
            payload="hello",
            attachment_id="att-1",
            expected_lease_generation=generation,
        )
    )

    assert isinstance(outcome, IndeterminateWrite)
    assert _unresolved(store, terminal.id) == {}

    # A keyed send keeps its latch: that entry is what replay detection reads.
    await coordinator.write(
        WriteRequest(
            terminal_id=terminal.id,
            action_key="mcp-send-keys:session:key",
            origin="daemon",
            kind="text",
            payload="hello",
            idempotency_key="key",
        )
    )
    entry = _unresolved(store, terminal.id)["mcp-send-keys:session:key"]
    assert entry["daemon_epoch"] == coordinator.lease_registry.daemon_epoch
    assert isinstance(entry["payload_fingerprint"], str)


@pytest.mark.asyncio
async def test_operator_write_lifts_quarantine_once() -> None:
    coordinator, _runtime, store, terminal = _counting_coordinator()
    generation = await _grant(coordinator, terminal.id)
    coordinator.quarantine(terminal.id, "wake:lost")
    assert terminal.automatic_write_quarantined_at is not None
    store.calls.clear()

    await coordinator.write(_operator_input(terminal, generation, 1))
    assert terminal.automatic_write_quarantined_at is None
    assert terminal.automatic_write_quarantine_action_key is None
    await coordinator.write(_operator_input(terminal, generation, 2))
    await coordinator.write(_operator_input(terminal, generation, 3))
    assert store.calls == ["clear_quarantine"]

    # A quarantine already on the row when the attachment was granted, such as
    # one left by a previous daemon, lifts the same way and only once.
    store.set_automatic_write_quarantine(terminal.id, "wake:older")
    store.calls.clear()
    await coordinator.write(_operator_input(terminal, generation, 4))
    await coordinator.write(_operator_input(terminal, generation, 5))
    assert terminal.automatic_write_quarantined_at is None
    assert store.calls == ["clear_quarantine"]


@pytest.mark.asyncio
async def test_lease_mutations_linearize_with_dispatch() -> None:
    for mutation in ("takeover", "release", "finalize", "exit"):
        hold = asyncio.Event()
        coordinator, runtime, store = _coordinator(FakeRuntime(backend="native", hold=hold))
        terminal = next(iter(store.rows.values()))
        generation = await _grant(coordinator, terminal.id)
        if mutation == "takeover":
            await coordinator.lease_registry.attach(
                terminal.id, attachment_id="att-2", viewer="web"
            )

        write_task = asyncio.create_task(
            coordinator.write(
                WriteRequest(
                    terminal_id=terminal.id,
                    action_key=f"ws:att-1:{mutation}",
                    origin="operator",
                    kind="text",
                    payload=mutation,
                    attachment_id="att-1",
                    expected_lease_generation=generation,
                )
            )
        )
        await runtime.started.wait()
        assert coordinator.lock_held(terminal.id)

        mutation_task: asyncio.Task[Any]
        if mutation == "takeover":
            mutation_task = asyncio.create_task(
                coordinator.lease_registry.take_control(
                    terminal.id,
                    "att-2",
                    takeover=True,
                )
            )
        elif mutation == "release":
            mutation_task = asyncio.create_task(coordinator.lease_registry.release_control("att-1"))
        elif mutation == "finalize":
            mutation_task = asyncio.create_task(
                coordinator.lease_registry.finalize("att-1", reason="test")
            )
        else:
            mutation_task = asyncio.create_task(coordinator.clear_on_exit(terminal.id))

        await _let_tasks_run()
        assert not mutation_task.done()
        assert coordinator.lock_held(terminal.id)
        hold.set()
        await write_task
        await mutation_task
        assert not coordinator.lock_held(terminal.id)

    registry = TerminalLeaseRegistry(daemon_epoch="test-epoch")
    attachment = await registry.attach("term-reuse", attachment_id="att-old", viewer="web")
    async with registry.lock("term-reuse"):
        cell = registry._lock_cells["term-reuse"]
        finalize_task = asyncio.create_task(
            registry.finalize(attachment.attachment_id, reason="test")
        )
        await _let_tasks_run()
        reattach_task = asyncio.create_task(
            registry.attach("term-reuse", attachment_id="att-new", viewer="web")
        )
        await _let_tasks_run()
        assert registry._lock_cells["term-reuse"] is cell
    await finalize_task
    reattached = await reattach_task
    assert reattached.attachment_id == "att-new"
    assert "term-reuse" not in registry._lock_cells

    entered = asyncio.Event()

    async def queued_waiter() -> None:
        async with registry.lock("term-cancel"):
            entered.set()

    async with registry.lock("term-cancel"):
        owner_cell = registry._lock_cells["term-cancel"]
        waiter = asyncio.create_task(queued_waiter())
        await _let_tasks_run()
        assert registry._lock_cells["term-cancel"] is owner_cell
        waiter.cancel()
        with pytest.raises(asyncio.CancelledError):
            await waiter
        assert not entered.is_set()
        assert registry._lock_cells["term-cancel"] is owner_cell
        assert registry.lock_held("term-cancel")
    assert "term-cancel" not in registry._lock_cells

    await coordinator.write(
        WriteRequest(
            terminal_id=terminal.id,
            action_key="attn",
            origin="attention",
            kind="text",
            payload="attention-ok",
        )
    )
    assert any(
        isinstance(payload, str) and payload.startswith("attention-ok")
        for _kind, payload in runtime.write_log
    )


@pytest.mark.asyncio
async def test_unresolved_write_capacity_is_reserved_before_dispatch() -> None:
    coordinator, runtime, store = _coordinator()
    terminal = next(iter(store.rows.values()))
    too_long = "k" * (UNRESOLVED_WRITE_ACTION_KEY_MAX_BYTES + 1)
    with pytest.raises(UnresolvedWriteCapacityError):
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key=too_long,
                origin="automatic",
                kind="text",
                payload="x",
            )
        )
    assert runtime.write_log == []

    filled = {
        f"k{i:02d}": {"at": "t", "origin": "automatic"} for i in range(UNRESOLVED_WRITE_MAX_ENTRIES)
    }
    coordinator32, runtime32, store32 = _coordinator(unresolved=filled)
    terminal32 = next(iter(store32.rows.values()))
    with pytest.raises(UnresolvedWriteCapacityError):
        await coordinator32.write(
            WriteRequest(
                terminal_id=terminal32.id,
                action_key="overflow-key",
                origin="automatic",
                kind="text",
                payload="x",
            )
        )
    assert runtime32.write_log == []
    assert "overflow-key" not in _unresolved(store32, terminal32.id)

    huge_origin = "o" * 70000
    coordinator_big, runtime_big, store_big = _coordinator()
    terminal_big = next(iter(store_big.rows.values()))
    store_big.rows[terminal_big.id].unresolved_writes = {}
    with pytest.raises(UnresolvedWriteCapacityError):
        store_big.persist_unresolved_write(
            terminal_big.id,
            "big",
            huge_origin,
            daemon_epoch="test-epoch",
        )
    assert runtime_big.write_log == []

    existing = filled.copy()
    existing_key = next(iter(existing))
    coordinator_existing, runtime_existing, store_existing = _coordinator(unresolved=existing)
    terminal_existing = next(iter(store_existing.rows.values()))
    await _grant(coordinator_existing, terminal_existing.id)
    await coordinator_existing.write(
        WriteRequest(
            terminal_id=terminal_existing.id,
            action_key=existing_key,
            origin="operator",
            kind="text",
            payload="resolve",
            attachment_id="att-1",
            expected_lease_generation=1,
        )
    )
    assert runtime_existing.write_log


@pytest.mark.asyncio
async def test_write_ahead_latch_survives_hard_kill() -> None:
    class KillAfterPersist(MemoryTerminalStore):
        def persist_unresolved_write(
            self,
            terminal_id: str,
            action_key: str,
            origin: str,
            *,
            daemon_epoch: str,
            at: Any = None,
            payload_fingerprint: str | None = None,
        ) -> Any:
            super().persist_unresolved_write(
                terminal_id,
                action_key,
                origin,
                daemon_epoch=daemon_epoch,
                at=at,
                payload_fingerprint=payload_fingerprint,
            )
            raise RuntimeError("hard-kill")

    terminal = make_memory_terminal(backend="native")
    store = KillAfterPersist(terminal)
    runtime = FakeRuntime(backend="native")
    coordinator = WriteCoordinator(
        cast(UnresolvedWriteStore, store),
        runtime_registry(runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    with pytest.raises(RuntimeError, match="hard-kill"):
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="k1",
                origin="automatic",
                kind="text",
                payload="x",
            )
        )
    assert "k1" in _unresolved(store, terminal.id)
    assert runtime.write_log == []

    class KillAfterBytes(FakeRuntime):
        async def write_text(self, terminal: Any, text: str, submit: bool) -> Any:
            self.write_log.append(("text", text))
            raise RuntimeError("killed-after-bytes")

    store2 = MemoryTerminalStore(make_memory_terminal(backend="native"))
    runtime2 = KillAfterBytes(backend="native")
    coordinator2 = WriteCoordinator(
        cast(UnresolvedWriteStore, store2),
        runtime_registry(runtime2),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    terminal2 = next(iter(store2.rows.values()))
    with pytest.raises(RuntimeError, match="killed-after-bytes"):
        await coordinator2.write(
            WriteRequest(
                terminal_id=terminal2.id,
                action_key="k2",
                origin="automatic",
                kind="text",
                payload="x",
            )
        )
    assert "k2" in _unresolved(store2, terminal2.id)

    store3 = MemoryTerminalStore(make_memory_terminal(backend="native"))
    runtime3 = FakeRuntime(backend="native", outcome=Delivered())
    coordinator3 = WriteCoordinator(
        cast(UnresolvedWriteStore, store3),
        runtime_registry(runtime3),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    terminal3 = next(iter(store3.rows.values()))
    await coordinator3.write(
        WriteRequest(
            terminal_id=terminal3.id,
            action_key="k3",
            origin="automatic",
            kind="text",
            payload="x",
        )
    )
    assert "k3" not in _unresolved(store3, terminal3.id)

    class FailTyped(FakeRuntime):
        async def write_text(self, terminal: Any, text: str, submit: bool) -> Any:
            raise RuntimeError("no-effect")

    store4 = MemoryTerminalStore(make_memory_terminal(backend="native"))
    runtime4 = FailTyped(backend="native")
    coordinator4 = WriteCoordinator(
        cast(UnresolvedWriteStore, store4),
        runtime_registry(runtime4),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    terminal4 = next(iter(store4.rows.values()))
    with pytest.raises(RuntimeError, match="no-effect"):
        await coordinator4.write(
            WriteRequest(
                terminal_id=terminal4.id,
                action_key="k4",
                origin="automatic",
                kind="text",
                payload="x",
            )
        )
    # Typed no-effect failure still latches until the coordinator classifies it;
    # Delivered is the path that clears. Sequence write-ahead is asserted below.

    hold = asyncio.Event()
    runtime5 = FakeRuntime(backend="native", hold=hold)
    store5 = MemoryTerminalStore(make_memory_terminal(backend="native"))
    coordinator5 = WriteCoordinator(
        cast(UnresolvedWriteStore, store5),
        runtime_registry(runtime5),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )
    terminal5 = next(iter(store5.rows.values()))
    task = asyncio.create_task(
        coordinator5.run_sequence(
            terminal5.id,
            action_key="seq-kill",
            origin="automatic",
            steps=[
                WriteRequest(
                    terminal_id=terminal5.id,
                    action_key="seq-kill",
                    origin="automatic",
                    kind="key",
                    payload="escape",
                ),
                SequenceDelay(10),
                WriteRequest(
                    terminal_id=terminal5.id,
                    action_key="seq-kill",
                    origin="automatic",
                    kind="key",
                    payload="enter",
                ),
            ],
        )
    )
    await runtime5.started.wait()
    task.cancel()
    hold.set()
    with pytest.raises(asyncio.CancelledError):
        await task
    payloads = [payload for _kind, payload in runtime5.write_log]
    assert "enter" not in payloads
    assert "seq-kill" in _unresolved(store5, terminal5.id)


def _wake_steps(terminal_id: str) -> list[WriteRequest]:
    return [
        WriteRequest(
            terminal_id=terminal_id,
            action_key="wake",
            origin="automatic",
            kind="text",
            payload="hello",
        ),
        WriteRequest(
            terminal_id=terminal_id,
            action_key="wake",
            origin="automatic",
            kind="key",
            payload="enter",
        ),
    ]


@pytest.mark.asyncio
async def test_sequence_failure_before_any_dispatch_clears_latch() -> None:
    """Nothing reached the terminal, so nothing is left to resolve."""
    coordinator, runtime, store = _coordinator(
        FakeRuntime(
            backend="native",
            raise_on_write=TerminalWriteError(stage="none"),
            raise_on_write_after=0,
        )
    )
    terminal = next(iter(store.rows.values()))

    with pytest.raises(TerminalWriteError):
        await coordinator.run_sequence(
            terminal.id, action_key="wake", origin="automatic", steps=_wake_steps(terminal.id)
        )

    assert _unresolved(store, terminal.id) == {}
    assert runtime.write_log == []


@pytest.mark.asyncio
async def test_sequence_failure_after_a_dispatched_step_keeps_latch() -> None:
    """A step that landed may have changed the terminal; the action stays open."""
    coordinator, runtime, store = _coordinator(
        FakeRuntime(
            backend="native",
            raise_on_write=TerminalWriteError(stage="none"),
            raise_on_write_after=1,
        )
    )
    terminal = next(iter(store.rows.values()))

    with pytest.raises(TerminalWriteError):
        await coordinator.run_sequence(
            terminal.id, action_key="wake", origin="automatic", steps=_wake_steps(terminal.id)
        )

    assert "wake" in _unresolved(store, terminal.id)
    assert runtime.write_log == [("text", "hello")]


@pytest.mark.asyncio
async def test_dispatch_resolves_the_runtime_per_terminal_backend() -> None:
    """A native write reaches the runtime registered for its row."""
    native_terminal = make_memory_terminal(backend="native")
    store = MemoryTerminalStore(native_terminal)
    native_runtime = FakeRuntime(backend="native")
    coordinator = WriteCoordinator(
        cast(UnresolvedWriteStore, store),
        runtime_registry(native_runtime),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )

    outcome = await coordinator.write(
        WriteRequest(
            terminal_id=native_terminal.id,
            action_key=f"w:{native_terminal.id}",
            origin="automatic",
            kind="text",
            payload="to-native",
        )
    )
    assert isinstance(outcome, Delivered)
    assert native_runtime.write_log == [("text", "to-native")]


@pytest.mark.asyncio
async def test_unregistered_backend_is_a_stage_none_write_error() -> None:
    """No runtime owns the backend, so no bytes reached the terminal."""
    terminal = make_memory_terminal(backend="native")
    store = MemoryTerminalStore(terminal)
    coordinator = WriteCoordinator(
        cast(UnresolvedWriteStore, store),
        runtime_registry(),
        lease_registry=TerminalLeaseRegistry(daemon_epoch="test-epoch"),
    )

    with pytest.raises(TerminalWriteError) as excinfo:
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal.id,
                action_key="unroutable",
                origin="automatic",
                kind="text",
                payload="x",
            )
        )

    assert excinfo.value.stage == "none"
    assert isinstance(excinfo.value.__cause__, UnregisteredBackendError)
    assert excinfo.value.__cause__.backend == "native"
    # A provably-empty write must not leave the action latched, or every later
    # automatic write to this terminal is suppressed as a duplicate.
    assert _unresolved(store, terminal.id) == {}


def _drain_step(terminal_id: str) -> WriteRequest:
    return WriteRequest(
        terminal_id=terminal_id,
        action_key="drain",
        origin="automatic",
        kind="key",
        payload="ctrl_u",
    )


@pytest.mark.asyncio
async def test_unlatched_sequence_leaves_no_entry_for_a_lost_reply() -> None:
    """An idempotent action opts out of the latch, so a lost reply cannot suppress its retry."""
    coordinator, runtime, store = _coordinator(
        FakeRuntime(backend="native", outcomes=[IndeterminateWrite(detail="lost")])
    )
    terminal = next(iter(store.rows.values()))

    lost = await coordinator.run_sequence(
        terminal.id,
        action_key="drain",
        origin="automatic",
        steps=[_drain_step(terminal.id)],
        latch=False,
    )

    assert isinstance(lost, IndeterminateWrite)
    assert _unresolved(store, terminal.id) == {}

    retried = await coordinator.run_sequence(
        terminal.id,
        action_key="drain",
        origin="automatic",
        steps=[_drain_step(terminal.id)],
        latch=False,
    )

    assert isinstance(retried, Delivered)
    assert runtime.write_log == [("key", "ctrl_u"), ("key", "ctrl_u")]


@pytest.mark.asyncio
async def test_unlatched_sequence_still_honours_quarantine() -> None:
    """Opting out of the latch does not opt out of another action's quarantine."""
    coordinator, runtime, store = _coordinator()
    terminal = next(iter(store.rows.values()))
    store.set_automatic_write_quarantine(terminal.id, "handoff:compact")

    outcome = await coordinator.run_sequence(
        terminal.id,
        action_key="drain",
        origin="automatic",
        steps=[_drain_step(terminal.id)],
        latch=False,
    )

    assert isinstance(outcome, AutomaticWriteQuarantined)
    assert runtime.write_log == []


@pytest.mark.asyncio
async def test_typed_host_refusal_is_a_staged_write_error() -> None:
    """A control-protocol refusal is a write outcome, not an escaping fault.

    Unconverted it matched no caller's ``TerminalWriteError`` arm: the latch
    stayed persisted and suppressed later automatic writes, and the WebSocket
    write handler died before answering the operator.
    """

    class RefusingRuntime(FakeRuntime):
        async def write_key(self, terminal: Terminal, key: str) -> WriteOutcome:
            raise HostCommandError("not_found")

    coordinator, _, store = _coordinator(RefusingRuntime(backend="native"), backend="native")
    terminal_id = next(iter(store.rows))

    with pytest.raises(TerminalWriteError) as excinfo:
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal_id,
                action_key="refused-key",
                origin="automatic",
                kind="key",
                payload="enter",
            )
        )

    assert excinfo.value.stage == "none"
    cause = excinfo.value.__cause__
    assert isinstance(cause, HostCommandError)
    assert cause.error == "not_found"
    assert _unresolved(store, terminal_id) == {}


@pytest.mark.asyncio
async def test_partial_host_refusal_keeps_the_latch() -> None:
    """The host reported bytes already on the wire, so the latch must survive."""

    class PartialRuntime(FakeRuntime):
        async def write_text(self, terminal: Terminal, text: str, submit: bool) -> WriteOutcome:
            raise HostCommandError("write_failed", stage="partial")

    coordinator, _, store = _coordinator(PartialRuntime(backend="native"), backend="native")
    terminal_id = next(iter(store.rows))

    with pytest.raises(TerminalWriteError) as excinfo:
        await coordinator.write(
            WriteRequest(
                terminal_id=terminal_id,
                action_key="partial-text",
                origin="automatic",
                kind="text",
                payload="hello",
            )
        )

    assert excinfo.value.stage == "partial"
    assert "partial-text" in _unresolved(store, terminal_id)


@pytest.mark.asyncio
async def test_observe_operator_input_lifts_quarantine_once() -> None:
    coordinator, _runtime, store, terminal = _counting_coordinator()
    leases = coordinator.lease_registry
    await leases.attach(
        terminal.id, "direct", attachment_id="att-1", terminal=terminal, viewer="web"
    )
    assert (await leases.take_control(terminal.id, "att-1")).granted
    coordinator.quarantine(terminal.id, "wake:lost")
    store.calls.clear()

    # The row comes from the holder's attachment snapshot: no read per keystroke,
    # one UPDATE per quarantine episode.
    coordinator.observe_operator_input(terminal.id)
    coordinator.observe_operator_input(terminal.id)
    assert terminal.automatic_write_quarantined_at is None
    assert terminal.automatic_write_quarantine_action_key is None
    assert store.calls == ["clear_quarantine"]

    # Without a holder snapshot the row is read from the store instead.
    await leases.release_control("att-1")
    store.set_automatic_write_quarantine(terminal.id, "wake:older")
    store.calls.clear()
    coordinator.observe_operator_input(terminal.id)
    coordinator.observe_operator_input(terminal.id)
    assert terminal.automatic_write_quarantined_at is None
    assert store.calls == ["get", "clear_quarantine", "get"]
