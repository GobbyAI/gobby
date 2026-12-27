"""A cut-off notice leaves durable wake latches across a worker restart."""

from __future__ import annotations

import asyncio
import socket
from collections.abc import AsyncIterator, Iterator
from contextlib import asynccontextmanager
from typing import Any
from uuid import uuid4

import pytest

from gobby.events.live_wake import TerminalActivity
from gobby.events.wake import CONTINUE_WAKE_MESSAGE, NativeWakeTarget, WakeDispatcher
from gobby.events.wake_batch import notice_dispatch, wake_dispatch_timeout_seconds
from gobby.events.wake_recovery import WakeReplayCoordinator
from gobby.runner_init import orchestration
from gobby.sessions.mailbox import MailboxSendResult, MailboxService
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.storage.sessions import SessionManager
from gobby.storage.terminal_locators import native_locator_key
from gobby.storage.terminals import TerminalManager
from gobby.terminals.composer_ledger import (
    ComposerLedger,
    WriteReceipt,
    bind_composer_ledger,
    release_composer,
)
from gobby.terminals.composer_lock import bind_composer_coordinator
from gobby.terminals.host_client import (
    HostBatchOperation,
    HostBatchTarget,
    HostClient,
    HostUnavailableError,
    decode_control_line,
    encode_control_line,
)
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.native_runtime import NativeTerminalRuntime
from gobby.terminals.runtime import Delivered, TerminalWriteError
from gobby.terminals.write_coordinator import WriteCoordinator, WriteRequest
from tests.terminals.fakes import runtime_registry

pytestmark = [pytest.mark.unit, pytest.mark.asyncio]


class Peer:
    """A synthetic control socket. Retain only operation kinds and counts."""

    def __init__(self, pause: str | None = None, *, disconnect: bool = False) -> None:
        self.pause = pause
        self.disconnect = disconnect
        self.received = asyncio.Event()
        self.release = asyncio.Event()
        self.operations: list[str] = []
        self.paused_at: float | None = None
        self.paused_delay_seconds = 0.0

    async def serve(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        while line := await reader.readline():
            request = decode_control_line(line)
            targets = request.get("targets", [request])
            kinds = [op["kind"] for target in targets for op in target.get("operations", [target])]
            self.operations.extend(kinds)
            if self.disconnect:
                self.received.set()
                writer.close()
                return
            phase = "single" if request["method"] == "write" else kinds[0]
            if phase == self.pause:
                self.paused_at = asyncio.get_running_loop().time()
                self.paused_delay_seconds = (
                    max(
                        sum(op.get("delay_ms", 0) for op in target.get("operations", [target]))
                        for target in targets
                    )
                    / 1000
                )
                self.received.set()
                await self.release.wait()
            reply: dict[str, Any] = {"id": request["id"], "ok": True, "written": True}
            if request["method"] == "write_batch":
                reply["results"] = [
                    {
                        "recipient_id": target["recipient_id"],
                        "host_terminal_id": target["host_terminal_id"],
                        "ok": True,
                        "written": True,
                    }
                    for target in targets
                ]
            writer.write(encode_control_line(reply))
            await writer.drain()

    @asynccontextmanager
    async def connect(self) -> AsyncIterator[HostClient]:
        left, right = socket.socketpair()
        reader, writer = await asyncio.open_connection(sock=left)
        remote_reader, remote_writer = await asyncio.open_connection(sock=right)
        server = asyncio.create_task(self.serve(remote_reader, remote_writer))
        client = HostClient(reader, writer)
        client.host_epoch = "epoch"
        try:
            yield client
        finally:
            server.cancel()
            await asyncio.gather(server, return_exceptions=True)
            remote_writer.close()
            await remote_writer.wait_closed()
            await client.close()


class Restart:
    def __init__(self, db: HubDatabase, sessions: SessionManager, project: str) -> None:
        self.db = db
        self.sessions = sessions
        self.project = project
        self.messages = InterSessionMessageManager(db)
        self.sender = self.register("sender")
        self.seats: dict[str, str] = {}
        terminals = TerminalManager(db)
        for name in ("first", "second"):
            seat = self.register(name)
            terminal = str(uuid4())
            terminals.create_pending(
                terminal, project, "native", "gobby", terminal, session_id=seat
            )
            terminals.promote_to_live(
                terminal,
                locator={"host_terminal_id": name},
                locator_key=native_locator_key("epoch", name),
                host_epoch="epoch",
            )
            sessions.update(seat, status="paused", terminal_context={"gobby_terminal_id": terminal})
            self.seats[seat] = terminal

    def register(self, name: str) -> str:
        return self.sessions.register(
            external_id=name, source="codex", project_id=self.project, machine_id=None
        ).id

    async def probe(self, session: object, terminal: Any) -> TerminalActivity:
        return TerminalActivity(self.ledger.read_for_delivery(terminal.id))

    def start(
        self,
        client: HostClient,
        patch: pytest.MonkeyPatch,
        ledger: ComposerLedger | None = None,
    ) -> None:
        self.terminals = TerminalManager(self.db)
        if ledger is None:
            ledger = ComposerLedger()
            for terminal in self.seats.values():
                ledger.record_spawn(terminal, "epoch")
        self.ledger = ledger
        runtime = NativeTerminalRuntime(client, composer_ledger=ledger)
        self.coordinator = WriteCoordinator(
            self.terminals,
            runtime_registry(runtime),
            lease_registry=TerminalLeaseRegistry(daemon_epoch=str(uuid4())),
            composer_ledger=ledger,
        )
        patch.setattr(
            orchestration, "wake_write_services", lambda: (self.terminals, self.coordinator)
        )
        bind_composer_coordinator(self.coordinator)
        self.dispatcher = WakeDispatcher(
            session_manager=self.sessions,
            ism_manager=self.messages,
            terminal_sender=orchestration._send_terminal_session_wake,
            terminal_manager=self.terminals,
            native_batch_sender=orchestration._send_native_wake_batch,
            activity_probe=self.probe,
        )
        self.mailbox = MailboxService(
            db=self.db,
            message_manager=self.messages,
            session_manager=self.sessions,
            wake_dispatcher=self.dispatcher,
        )

    def latched(self) -> set[str]:
        result = set()
        for seat, terminal in self.seats.items():
            row = self.terminals.get(terminal)
            assert row is not None
            if f"wake:{terminal}" in row.unresolved_writes:
                result.add(seat)
        return result

    def notice(self, content: str) -> MailboxSendResult:
        return self.mailbox.persist(
            from_session_id=self.sender, target="project", content=content, wake=True
        )

    async def dispatch(self, notice: MailboxSendResult) -> list[dict[str, Any]]:
        with notice_dispatch():
            return await self.mailbox.dispatch_wakes(notice)

    async def direct(self, seat: str, *, wake: bool) -> MailboxSendResult:
        return await self.mailbox.send(
            from_session_id=self.sender,
            target="session",
            target_id=seat,
            content="direct" if wake else "queued",
            wake=wake,
        )

    async def replay(self) -> None:
        recovery = WakeReplayCoordinator(
            message_manager=self.messages,
            session_manager=self.sessions,
            dispatcher=self.dispatcher,
            run_db=asyncio.to_thread,
        )
        recovery.bind_owner_loop(asyncio.get_running_loop())
        try:
            await recovery.open()
        finally:
            await recovery.close()

    def assert_unlocked(self) -> None:
        for seat, terminal in self.seats.items():
            lock = self.dispatcher._live_wake_locks.get(seat)
            assert lock is None or not lock.locked()
            assert not self.coordinator.logical_action_lock(terminal).locked()
            assert not self.coordinator.lock_held(terminal)


@pytest.fixture
def restart(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> Iterator[Restart]:
    async def foreground(*args: object) -> None:
        return None

    monkeypatch.setattr(
        "gobby.mcp_proxy.tools.sessions._terminal_send_keys_gate.wake_target_refusal", foreground
    )
    try:
        yield Restart(temp_db, session_manager, sample_project["id"])
    finally:
        bind_composer_coordinator(None)
        bind_composer_ledger(None)


async def cut_off_hold(restart: Restart, monkeypatch: pytest.MonkeyPatch) -> None:
    peer = Peer("text")
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        hold = restart.notice("hold")
        assert set(hold.wake_session_ids) == set(restart.seats)
        task = asyncio.create_task(restart.dispatch(hold))
        try:
            await asyncio.wait_for(peer.received.wait(), 5)
            assert restart.latched() == set(restart.seats)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            if not task.done():
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
        assert peer.operations == ["text", "text"]
        held_locks = []
        for seat, terminal in restart.seats.items():
            lock = restart.dispatcher._live_wake_locks.get(seat)
            assert lock is not None and lock.locked()
            assert restart.coordinator.logical_action_lock(terminal).locked()
            held_locks.append(lock)
        async with asyncio.timeout(3):
            await client.close()
            for lock in held_locks:
                async with lock:
                    pass
        assert restart.latched() == set(restart.seats)
        restart.assert_unlocked()


async def test_restart_after_cut_off_hold_with_responsive_peer(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    await cut_off_hold(restart, monkeypatch)
    peer = Peer()
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        assert restart.latched() == set(restart.seats)
        back = restart.notice("back")
        async with asyncio.timeout(8):
            await asyncio.gather(restart.replay(), restart.dispatch(back))
        assert peer.operations.count("key") == len(restart.seats)
        assert restart.latched() == set()
        restart.assert_unlocked()
        for seat in restart.seats:
            messages = restart.messages.get_undelivered_messages(seat)
            assert sorted(message.content for message in messages) == ["back", "hold"]


def suspended_calls() -> list[str]:
    """Expose only function names, never frame locals or wire payloads."""
    calls = []
    for task in asyncio.all_tasks():
        coroutine: Any = task.get_coro()
        chain = []
        while coroutine is not None:
            code = getattr(coroutine, "cr_code", None)
            if code is not None:
                chain.append(code.co_name)
            coroutine = getattr(coroutine, "cr_await", None)
        if "_roundtrip" in chain or "dispatch_live_wake" in chain or "dispatch_live_wakes" in chain:
            calls.append(" / ".join(chain))
    return sorted(calls)


@pytest.mark.parametrize("phase", ["text", "key", "single"])
async def test_restart_bounds_unanswered_host_write(
    restart: Restart, monkeypatch: pytest.MonkeyPatch, phase: str
) -> None:
    await cut_off_hold(restart, monkeypatch)
    peer = Peer(phase)
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        aborted = asyncio.Event()
        abort_generation = client._abort_generation

        def observe_abort(generation: int) -> None:
            abort_generation(generation)
            aborted.set()

        native_owner: asyncio.Task[Any] | None = None
        native_send = restart.dispatcher._native_batch_sender
        assert native_send is not None

        async def observe_native(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
            nonlocal native_owner
            if native_owner is None:
                native_owner = asyncio.current_task()
            return await native_send(targets)

        replay_outcomes: list[dict[str, Any]] = []
        observe_task = WakeReplayCoordinator._observe_task

        def observe_replay(
            recovery: WakeReplayCoordinator,
            session_id: str,
            task: asyncio.Task[dict[str, Any] | None],
        ) -> None:
            observe_task(recovery, session_id, task)
            if not task.cancelled() and task.exception() is None:
                result = task.result()
                if result is not None:
                    replay_outcomes.append(result)

        monkeypatch.setattr(client, "_abort_generation", observe_abort)
        monkeypatch.setattr(restart.dispatcher, "_native_batch_sender", observe_native)
        monkeypatch.setattr(WakeReplayCoordinator, "_observe_task", observe_replay)
        back = restart.notice("back")
        seat = next(iter(restart.seats))

        async def initial_wake() -> list[dict[str, Any]]:
            if phase == "single":
                await restart.replay()
                outcomes = replay_outcomes.copy()
            else:
                outcomes = await restart.dispatch(back)
            assert client._pending and not aborted.is_set()
            assert restart.latched() == set(restart.seats)
            return outcomes

        initial = asyncio.create_task(initial_wake())
        tasks: list[asyncio.Task[Any]] = [initial]
        settlement: asyncio.Task[None] | None = None
        try:
            await asyncio.wait_for(peer.received.wait(), 5)
            assert peer.paused_at is not None
            # The host gives the written frame its own delay plus the ACK timeout.
            settle_by = (
                peer.paused_at + peer.paused_delay_seconds + client.write_ack_timeout_seconds + 1
            )
            first_native_owner = native_owner
            if phase != "single":
                assert first_native_owner is not None and not first_native_owner.done()
            held_locks = [
                lock
                for candidate in restart.seats
                if (lock := restart.dispatcher._live_wake_locks.get(candidate)) is not None
                and lock.locked()
            ]
            assert held_locks

            async def await_settlement() -> None:
                async with asyncio.timeout_at(settle_by):
                    await aborted.wait()
                    if first_native_owner is not None:
                        await asyncio.shield(first_native_owner)
                    for lock in held_locks:
                        async with lock:
                            pass
                    assert asyncio.get_running_loop().time() <= settle_by

            settlement = asyncio.create_task(await_settlement())
            if phase == "single":
                tasks.append(asyncio.create_task(restart.dispatch(back)))
            else:
                tasks.append(asyncio.create_task(restart.replay()))
            direct = asyncio.create_task(restart.direct(seat, wake=True))
            tasks.append(direct)
            queued = await asyncio.wait_for(restart.direct(seat, wake=False), 3)
            assert queued.success and not queued.wake_results
            _, pending = await asyncio.wait(tasks, timeout=8)
            messages = restart.messages.get_undelivered_messages(seat)
            assert sorted(message.content for message in messages) == [
                "back",
                "direct",
                "hold",
                "queued",
            ]
            assert len({message.id for message in messages}) == len(messages)
            assert not pending, (
                f"phase={phase} unfinished={len(pending)} pending_replies={len(client._pending)} "
                f"operation_lock={client._operation_lock.locked()} latches={len(restart.latched())} "
                f"operations={peer.operations} calls={suspended_calls()}"
            )
            await asyncio.gather(*tasks)
            await settlement
            assert client.closed and not client._pending
            assert not client._operation_lock.locked()
            assert (
                peer.operations
                == {
                    "text": ["text", "text"],
                    "key": ["text", "text", "key", "key"],
                    "single": ["paste"],
                }[phase]
            )
            assert direct.result().success
            outcomes = initial.result()
            assert sorted(outcome["session_id"] for outcome in outcomes) == sorted(restart.seats)
            assert all(outcome.get("indeterminate") is True for outcome in outcomes)
            assert restart.latched()
            restart.assert_unlocked()
        finally:
            peer.release.set()
            if settlement is not None:
                if not settlement.done():
                    settlement.cancel()
                tasks.append(settlement)
            await asyncio.gather(*tasks, return_exceptions=True)


@pytest.mark.parametrize("batch", [False, True], ids=["single", "batch"])
@pytest.mark.parametrize(
    "write_error", [None, ConnectionResetError, RuntimeError], ids=["eof", "socket", "runtime"]
)
async def test_lost_text_ack_withholds_the_next_wake_even_on_a_fresh_connection(
    restart: Restart,
    monkeypatch: pytest.MonkeyPatch,
    batch: bool,
    write_error: type[Exception] | None,
) -> None:
    ledger = ComposerLedger()
    for terminal in restart.seats.values():
        ledger.record_spawn(terminal, "epoch")

    seat = next(iter(restart.seats))
    lost = Peer(disconnect=True)
    async with lost.connect() as client:
        restart.start(client, monkeypatch, ledger)
        if write_error is not None:
            write = client._writer.write

            def fail_after_write(data: bytes) -> None:
                write(data)
                raise write_error("synthetic synchronous write failure")

            monkeypatch.setattr(client._writer, "write", fail_after_write)
        outcomes = (
            await restart.dispatch(restart.notice("hold"))
            if batch
            else (await restart.direct(seat, wake=True)).wake_results
        )
        assert all(outcome.get("indeterminate") for outcome in outcomes)
        await asyncio.wait_for(lost.received.wait(), 2)
        assert lost.operations == (["text", "text"] if batch else ["paste"])
        assert client.closed and not client._pending and client.next_seq == 1
        assert restart.latched() == (set(restart.seats) if batch else {seat})
        restart.assert_unlocked()

    bind_composer_ledger(ledger)
    fresh = Peer()
    async with fresh.connect() as client:
        restart.start(client, monkeypatch, ledger)
        result = await restart.direct(seat, wake=True)
        assert result.success
        [outcome] = result.wake_results
        assert outcome["delivered"] is False
        assert fresh.operations == []
        assert seat in restart.latched()
        assert ledger.read_for_delivery(restart.seats[seat]).reason == "gap"
        restart.assert_unlocked()
        assert (
            release_composer(restart.terminals, seat, caller_session_id=restart.sender)
            == restart.seats[seat]
        )
        assert seat in restart.latched()
        assert (await restart.dispatcher.dispatch_live_wake(seat))["delivered"] is True
        assert fresh.operations == ["paste", "key"]
        assert seat not in restart.latched()
        restart.assert_unlocked()


@pytest.mark.parametrize("batch", [False, True], ids=["single", "batch"])
async def test_closed_transport_refuses_before_receipt(batch: bool) -> None:
    peer = Peer()
    async with peer.connect() as client:
        writer = client._writer
        assert isinstance(writer, asyncio.StreamWriter)
        wrote_receipt = False

        def record_dispatch() -> None:
            nonlocal wrote_receipt
            wrote_receipt = True

        writer.close()
        with pytest.raises(HostUnavailableError):
            if batch:
                await client.write_batch(
                    [
                        HostBatchTarget(
                            "seat", "host", (HostBatchOperation(kind="key", data=b"enter"),)
                        )
                    ],
                    on_dispatch=record_dispatch,
                )
            else:
                await client.write(
                    host_terminal_id="host", kind="key", data=b"enter", on_dispatch=record_dispatch
                )
        assert not wrote_receipt
        assert not peer.operations and not client._pending and client.next_seq == 1


@pytest.mark.parametrize("batch", [False, True], ids=["single", "batch"])
async def test_refused_before_dispatch_does_not_mark_a_composer_gap(
    restart: Restart, monkeypatch: pytest.MonkeyPatch, batch: bool
) -> None:
    ledger = ComposerLedger()
    for terminal in restart.seats.values():
        ledger.record_spawn(terminal, "epoch")
    peer = Peer()
    async with peer.connect() as client:
        restart.start(client, monkeypatch, ledger)
        seat = next(iter(restart.seats))
        before = ledger.to_state()
        monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.1, raising=False)
        async with client._operation_lock:
            async with asyncio.timeout(2):
                outcomes = (
                    await restart.dispatch(restart.notice("hold"))
                    if batch
                    else (await restart.direct(seat, wake=True)).wake_results
                )
        assert outcomes and all(outcome.get("error_code") for outcome in outcomes)
        assert not peer.operations
        assert not client.closed
        assert not restart.latched()
        assert ledger.to_state() == before
        for terminal in restart.seats.values():
            assert ledger.read_for_delivery(terminal).reason != "gap"
        restart.assert_unlocked()
        assert (await restart.dispatcher.dispatch_live_wake(seat))["delivered"] is True
        assert peer.operations == ["paste", "key"]


async def test_operator_queue_refusal_does_not_create_a_draft(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    peer = Peer()
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        terminal = next(iter(restart.seats.values()))
        leases = restart.coordinator.lease_registry
        await leases.attach(terminal, attachment_id="viewer", viewer="web")
        grant = await leases.take_control(terminal, "viewer")
        assert grant.granted
        before = restart.ledger.to_state()
        monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.1, raising=False)
        async with client._operation_lock:
            with pytest.raises(TerminalWriteError) as error:
                await asyncio.wait_for(
                    restart.coordinator.write(
                        WriteRequest(
                            terminal_id=terminal,
                            action_key="operator",
                            origin="operator",
                            kind="input",
                            payload="a",
                            attachment_id="viewer",
                            expected_lease_generation=grant.lease_generation,
                        )
                    ),
                    2,
                )
        assert error.value.stage == "none"
        assert restart.ledger.to_state() == before
        assert not peer.operations
        restart.assert_unlocked()


async def test_delivered_operator_submit_confirms_paste_before_enter(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    peer = Peer()
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        terminal = next(iter(restart.seats.values()))
        leases = restart.coordinator.lease_registry
        await leases.attach(terminal, attachment_id="viewer", viewer="web")
        grant = await leases.take_control(terminal, "viewer")
        assert grant.granted
        confirmed: list[list[str]] = []
        confirm = restart.ledger.confirm_write

        def observe_confirmation(receipt: WriteReceipt | None) -> None:
            assert receipt is not None
            assert receipt.entry == receipt.expected
            confirm(receipt)
            assert receipt.entry.human_seq == receipt.human_seq
            confirmed.append(peer.operations.copy())

        monkeypatch.setattr(restart.ledger, "confirm_write", observe_confirmation)
        result = await restart.coordinator.write(
            WriteRequest(
                terminal_id=terminal,
                action_key="operator",
                origin="operator",
                kind="text",
                payload="a",
                submit=True,
                attachment_id="viewer",
                expected_lease_generation=grant.lease_generation,
            )
        )
        assert isinstance(result, Delivered)
        assert confirmed == [["paste"], ["paste", "key"]]
        assert restart.ledger.unconsumed_submit_at(terminal) is not None
        assert restart.ledger.read_for_delivery(terminal).state == "draft"
        restart.assert_unlocked()


async def test_refused_enter_keeps_delivered_paste_unsubmitted(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    peer = Peer("single")
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        seat = next(iter(restart.seats))
        terminal = restart.seats[seat]
        task = asyncio.create_task(
            restart.coordinator.write(
                WriteRequest(
                    terminal_id=terminal,
                    action_key=f"wake:{terminal}",
                    origin="automatic",
                    kind="text",
                    payload=CONTINUE_WAKE_MESSAGE,
                    submit=True,
                )
            )
        )
        try:
            await asyncio.wait_for(peer.received.wait(), 5)
            monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.1, raising=False)
            peer.release.set()
            async with client._operation_lock:
                with pytest.raises(TerminalWriteError) as error:
                    await asyncio.wait_for(task, 4)
            assert error.value.stage == "partial"
            assert peer.operations == ["paste"]
            assert restart.latched() == {seat}
            read = restart.ledger.read_for_delivery(terminal)
            assert read.state == "held" and read.unsubmitted
            assert read.holds_payload(CONTINUE_WAKE_MESSAGE)
            restart.assert_unlocked()
        finally:
            peer.release.set()
            await asyncio.gather(task, return_exceptions=True)


async def test_stranded_text_submits_only_enter_after_admission(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    peer = Peer()
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        seat = next(iter(restart.seats))
        restart.ledger.observe_write(
            restart.seats[seat], origin="daemon", kind="text", payload=CONTINUE_WAKE_MESSAGE
        )
        result = await restart.direct(seat, wake=True)
        assert result.wake_results[0]["delivered"] is True
        assert peer.operations == ["key"]
        restart.assert_unlocked()


async def test_late_receipt_cannot_clear_newer_operator_text(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    peer = Peer("single")
    async with peer.connect() as client:
        restart.start(client, monkeypatch)
        terminal = next(iter(restart.seats.values()))
        ledger = restart.ledger
        ledger.observe_write(terminal, origin="operator", kind="text", payload="a")
        task = asyncio.create_task(
            restart.coordinator.write(
                WriteRequest(
                    terminal_id=terminal,
                    action_key="erase",
                    origin="attention",
                    kind="input",
                    payload="\x7f",
                )
            )
        )
        try:
            await asyncio.wait_for(peer.received.wait(), 5)
            ledger.observe_write(terminal, origin="operator", kind="text", payload="b")
            peer.release.set()
            assert isinstance(await task, Delivered)
            assert ledger.read_for_delivery(terminal).state == "draft"
            assert peer.operations == ["input"]
            restart.assert_unlocked()
        finally:
            peer.release.set()
            await asyncio.gather(task, return_exceptions=True)


async def test_cancelled_text_fences_a_concurrent_wake_before_lock_release(
    restart: Restart, monkeypatch: pytest.MonkeyPatch
) -> None:
    seat = next(iter(restart.seats))
    terminal = restart.seats[seat]
    ledger = ComposerLedger()
    ledger.record_spawn(terminal, "epoch")

    peer = Peer("single")
    async with peer.connect() as client:
        restart.start(client, monkeypatch, ledger)
        writer = client._writer
        assert isinstance(writer, asyncio.StreamWriter)
        abort = writer.transport.abort
        recorded = []

        def observe_abort() -> None:
            recorded.append((client.closed, client._operation_lock.locked(), len(client._pending)))
            abort()

        monkeypatch.setattr(writer.transport, "abort", observe_abort)
        first = asyncio.create_task(restart.direct(seat, wake=True))
        second: asyncio.Task[MailboxSendResult] | None = None
        try:
            await asyncio.wait_for(peer.received.wait(), 5)
            settle_by = asyncio.get_running_loop().time() + client.write_ack_timeout_seconds + 1
            session_lock = restart.dispatcher._live_wake_locks[seat]
            composer_lock = restart.coordinator.logical_action_lock(terminal)
            with monkeypatch.context() as patch:
                patch.setattr(writer, "wait_closed", asyncio.Event().wait)
                first.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await asyncio.wait_for(first, 2)
                assert session_lock.locked()
                assert composer_lock.locked()
                timeout = wake_dispatch_timeout_seconds(restart.dispatcher)
                with pytest.raises(TimeoutError):
                    async with asyncio.timeout(timeout), session_lock:
                        pytest.fail("the session lock released before the host ACK timeout")
                assert composer_lock.locked()
                assert recorded == []
                second = asyncio.create_task(restart.direct(seat, wake=True))
                await asyncio.sleep(0)
                assert not second.done()
                async with asyncio.timeout_at(settle_by):
                    result = await second
            assert recorded == [(True, True, 0)]
            assert result.success
            assert not any(outcome["delivered"] for outcome in result.wake_results)
            assert peer.operations == ["paste"]
            assert restart.latched() == {seat}
            assert ledger.read_for_delivery(terminal).reason == "gap"
            restart.assert_unlocked()
        finally:
            peer.release.set()
            await asyncio.gather(first, *([second] if second else []), return_exceptions=True)
