"""Typed gterm control-client failure behavior."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from typing import Any

import pytest

from gobby.terminals import host_client
from gobby.terminals.host_client import (
    CommitTransportError,
    HostBatchOperation,
    HostBatchTarget,
    HostClient,
    HostCommandError,
    HostUnavailableError,
)

pytestmark = pytest.mark.unit


class _Writer:
    def __init__(self, *, write_error: Exception | None = None) -> None:
        self.write_error = write_error
        self.writes: list[bytes] = []
        self.write_queue: asyncio.Queue[bytes] = asyncio.Queue()
        self.closed = False

    def write(self, data: bytes) -> object:
        self.writes.append(data)
        self.write_queue.put_nowait(data)
        if self.write_error is not None:
            raise self.write_error
        return None

    async def drain(self) -> object:
        return None

    def close(self) -> object:
        self.closed = True
        return None

    async def wait_closed(self) -> object:
        return None

    async def next_write(self) -> dict[str, object]:
        decoded: object = json.loads(await asyncio.wait_for(self.write_queue.get(), timeout=1.0))
        assert isinstance(decoded, dict)
        return {str(key): value for key, value in decoded.items()}


@pytest.mark.asyncio
@pytest.mark.parametrize("batch", [False, True], ids=["single", "batch"])
async def test_failed_receipt_callback_prevents_dispatch(batch: bool) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)

    def refuse() -> None:
        raise RuntimeError("receipt unavailable")

    try:
        with pytest.raises(RuntimeError, match="receipt unavailable"):
            if batch:
                await client.write_batch([batch_target()], on_dispatch=refuse)
            else:
                await client.write(
                    host_terminal_id="one", kind="key", data=b"enter", on_dispatch=refuse
                )
        assert not writer.writes and not client._pending
        assert not client.closed and client.next_seq == 1
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_write_deadline_includes_queue_without_fencing_active_writer(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    first = asyncio.create_task(client.write(host_terminal_id="one", kind="text", data=b"first"))
    try:
        request = await writer.next_write()
        monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.05, raising=False)
        with pytest.raises(HostUnavailableError):
            await asyncio.wait_for(
                client.write(host_terminal_id="two", kind="text", data=b"second"), 1
            )
        assert not client.closed
        assert not first.done()
        assert len(writer.writes) == 1
        reader.feed_data(host_client.encode_control_line({"id": request["id"], "ok": True}))
        await first
        assert client.next_seq == 2
    finally:
        await client.close()
        await asyncio.gather(first, return_exceptions=True)


@pytest.mark.asyncio
@pytest.mark.parametrize("batch", [False, True], ids=["write", "write_batch"])
@pytest.mark.parametrize("boundary", ["reply", "drain", "cancel", "eof", "drain_error"])
async def test_dispatched_write_fences_generation_before_unlock(
    monkeypatch: pytest.MonkeyPatch, boundary: str, batch: bool
) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    generation = client._generation
    pending = asyncio.create_task(client._roundtrip({"method": "ping"}))
    await writer.next_write()
    monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.1, raising=False)
    if boundary == "drain":
        monkeypatch.setattr(writer, "drain", asyncio.Event().wait)
    elif boundary == "drain_error":

        async def broken_drain() -> None:
            raise ConnectionResetError("synthetic socket failure")

        monkeypatch.setattr(writer, "drain", broken_drain)
    send = asyncio.create_task(
        client.write_batch([batch_target()])
        if batch
        else client.write(host_terminal_id="one", kind="text", data=b"once")
    )
    try:
        request = await writer.next_write()
        if boundary == "eof":
            reader.feed_eof()
        if boundary == "cancel":
            send.cancel()
            with pytest.raises(asyncio.CancelledError):
                await send
        else:
            with pytest.raises(ConnectionError):
                await asyncio.wait_for(send, 1)
        assert client.closed and writer.closed
        assert client._generation != generation
        assert not client._operation_lock.locked()
        assert not client._pending
        with pytest.raises(host_client.HostConnectionLost):
            await asyncio.wait_for(pending, 1)
        if boundary != "eof":
            reader.feed_data(host_client.encode_control_line({"id": request["id"], "ok": True}))
        await asyncio.sleep(0)
        assert client.next_seq == 1
        with pytest.raises(HostUnavailableError):
            await client.write(host_terminal_id="two", kind="key", data=b"enter")
        with pytest.raises(HostUnavailableError):
            await client.write_batch([batch_target()])
        assert len(writer.writes) == 2
    finally:
        await client.close()
        await asyncio.gather(send, pending, return_exceptions=True)


def batch_target(delay_ms: int = 0, count: int = 1) -> HostBatchTarget:
    return HostBatchTarget(
        recipient_id="seat",
        host_terminal_id="one",
        operations=(HostBatchOperation(kind="text", data=b"once", delay_ms=delay_ms),) * count,
    )


@pytest.mark.asyncio
async def test_write_batch_ack_budget_includes_scheduled_delay(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.05, raising=False)
    task = asyncio.create_task(client.write_batch([batch_target(1_000, count=5)]))
    try:
        request = await writer.next_write()
        done, _ = await asyncio.wait({task}, timeout=0.1)
        assert not done
        reader.feed_data(
            host_client.encode_control_line(
                {
                    "id": request["id"],
                    "ok": True,
                    "results": [
                        {
                            "recipient_id": "seat",
                            "host_terminal_id": "one",
                            "ok": True,
                            "written": True,
                        }
                    ],
                }
            )
        )
        assert (await task)[0]["written"]
        assert client.next_seq == 2
    finally:
        await client.close()
        await asyncio.gather(task, return_exceptions=True)


@pytest.mark.asyncio
@pytest.mark.parametrize("verb", ["kill", "spawn", "resize", "ping"])
async def test_earlier_host_operation_cannot_hold_a_write_forever(
    monkeypatch: pytest.MonkeyPatch, verb: str
) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.1, raising=False)
    first: asyncio.Task[object]
    if verb == "ping":
        monkeypatch.setattr(writer, "drain", asyncio.Event().wait)
        first = asyncio.create_task(client.ping())
    else:
        first = asyncio.create_task(client._mutating_roundtrip({"method": verb}))
    try:
        await writer.next_write()
        with pytest.raises(HostUnavailableError):
            await asyncio.wait_for(
                client.write(host_terminal_id="two", kind="text", data=b"queued"), 1
            )
        outcomes = await asyncio.wait_for(asyncio.gather(first, return_exceptions=True), 1)
        assert isinstance(outcomes[0], (ConnectionError, HostUnavailableError))
        assert client.closed and not client._pending
        assert not client._operation_lock.locked()
        assert not client._lifecycle_lock.locked()
        assert len(writer.writes) == 1
    finally:
        first.cancel()
        await asyncio.gather(first, return_exceptions=True)
        await client.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("respond", [True, False], ids=["reaped", "unanswered"])
async def test_kill_ack_budget_includes_grace_and_reaping(respond: bool) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer, write_ack_timeout_seconds=0.05)
    generation = client._generation
    kill = asyncio.create_task(client.kill("one", grace_ms=100))
    try:
        request = await writer.next_write()
        assert request["method"] == "kill" and request["grace_ms"] == 100
        done, _ = await asyncio.wait({kill}, timeout=0.2)
        assert not done, "the host still has time to reap after the grace period"
        if respond:
            reader.feed_data(host_client.encode_control_line({"id": request["id"], "ok": True}))
            await kill
            assert not client.closed and client._generation == generation and client.next_seq == 2
        else:
            with pytest.raises(HostUnavailableError):
                await asyncio.wait_for(kill, 3)
            assert client.closed and writer.closed and client._generation != generation
            assert not client._pending and not client._operation_lock.locked()
    finally:
        await client.close()
        await asyncio.gather(kill, return_exceptions=True)


@pytest.mark.asyncio
async def test_reconnect_admission_timeout_keeps_running_kill_active(tmp_path: Path) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer, write_ack_timeout_seconds=0.05)
    generation = client._generation
    kill = asyncio.create_task(client.kill("one", grace_ms=100))
    try:
        request = await writer.next_write()
        with pytest.raises(HostUnavailableError):
            await asyncio.wait_for(client.reconnect(tmp_path / "control.sock"), 1)
        assert not client.closed and client._generation == generation
        assert not writer.closed and not kill.done()
        reader.feed_data(host_client.encode_control_line({"id": request["id"], "ok": True}))
        await kill
        assert client.next_seq == 2
    finally:
        await client.close()
        await asyncio.gather(kill, return_exceptions=True)


@pytest.mark.asyncio
@pytest.mark.parametrize("cancel", [False, True], ids=["deadline", "cancel"])
async def test_reconnect_retires_unanswered_hello_and_allows_recovery(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, cancel: bool
) -> None:
    client = HostClient(asyncio.StreamReader(), _Writer(), write_ack_timeout_seconds=0.3)
    client._control_token = "synthetic"
    stalled_reader, fresh_reader = asyncio.StreamReader(), asyncio.StreamReader()
    stalled_writer, fresh_writer = _Writer(), _Writer()
    connections = iter(((stalled_reader, stalled_writer), (fresh_reader, fresh_writer)))

    async def open_connection(*, path: str, limit: int) -> tuple[asyncio.StreamReader, _Writer]:
        return next(connections)

    monkeypatch.setattr(asyncio, "open_unix_connection", open_connection)
    endpoint = tmp_path / "control.sock"
    reconnect = asyncio.create_task(client.reconnect(endpoint, "epoch"))
    fresh: asyncio.Task[str] | None = None
    try:
        stalled = await stalled_writer.next_write()
        assert stalled["method"] == "hello"
        generation = client._generation
        assert client._operation_lock.locked() and client._lifecycle_lock.locked()
        monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.05)
        dispatched = asyncio.Event()
        with pytest.raises(HostUnavailableError):
            await client.write(
                host_terminal_id="one", kind="key", data=b"enter", on_dispatch=dispatched.set
            )
        assert not dispatched.is_set() and len(stalled_writer.writes) == 1
        if cancel:
            reconnect.cancel()
            with pytest.raises(asyncio.CancelledError):
                await reconnect
        else:
            done, _ = await asyncio.wait({reconnect}, timeout=1)
            assert reconnect in done, "the handshake must have its own deadline"
            with pytest.raises(HostUnavailableError):
                await reconnect

        assert client.closed and stalled_writer.closed and client._generation != generation
        assert not client._pending
        assert not client._operation_lock.locked() and not client._lifecycle_lock.locked()

        monkeypatch.setattr(client, "write_ack_timeout_seconds", 1.0)
        fresh = asyncio.create_task(client.reconnect(endpoint, "epoch"))
        for method in ("hello", "ping"):
            request = await fresh_writer.next_write()
            assert request["method"] == method
            fresh_reader.feed_data(
                host_client.encode_control_line(
                    {
                        "id": request["id"],
                        "ok": True,
                        "host_epoch": "epoch",
                        "host_pid": 42,
                        "version": "test",
                        "protocol_version": host_client.CONTROL_PROTOCOL_VERSION,
                    }
                )
            )
        assert await fresh == "epoch"
        assert not client.closed
    finally:
        reconnect.cancel()
        if fresh is not None:
            fresh.cancel()
        await asyncio.gather(
            reconnect, *([fresh] if fresh is not None else []), return_exceptions=True
        )
        await client.close()


@pytest.mark.asyncio
async def test_write_timeout_does_not_shorten_spawn_commit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    monkeypatch.setattr(client, "write_ack_timeout_seconds", 0.02, raising=False)
    task = asyncio.create_task(client.spawn_commit("one", "spawn", 30_000))
    try:
        request = await writer.next_write()
        done, _ = await asyncio.wait({task}, timeout=0.05)
        assert not done
        reader.feed_data(host_client.encode_control_line({"id": request["id"], "ok": True}))
        await task
        assert not client.closed
    finally:
        await client.close()
        await asyncio.gather(task, return_exceptions=True)


@pytest.mark.asyncio
async def test_reader_task_correlates_and_fails_pending_on_loss() -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    first = asyncio.create_task(client._roundtrip({"method": "first"}))
    second = asyncio.create_task(client._roundtrip({"method": "second"}))
    tasks = [first, second]

    try:
        await writer.next_write()
        await writer.next_write()
        assert len(writer.writes) == 2
        requests = [json.loads(line) for line in writer.writes]
        assert requests[0]["id"] != requests[1]["id"]

        reader.feed_data(
            host_client.encode_control_line(
                {"ok": True, "id": requests[1]["id"], "result": "second"}
            )
        )
        reader.feed_data(
            host_client.encode_control_line(
                {"ok": True, "id": requests[0]["id"], "result": "first"}
            )
        )
        assert (await first)["result"] == "first"
        assert (await second)["result"] == "second"

        lost_one = asyncio.create_task(client._roundtrip({"method": "lost-one"}))
        lost_two = asyncio.create_task(client._roundtrip({"method": "lost-two"}))
        tasks.extend((lost_one, lost_two))
        await writer.next_write()
        await writer.next_write()
        reader.feed_eof()
        with pytest.raises(host_client.HostConnectionLost):
            await lost_one
        with pytest.raises(host_client.HostConnectionLost):
            await lost_two
    finally:
        for task in tasks:
            if not task.done():
                task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        await client.close()


@pytest.mark.asyncio
async def test_reconnect_replaces_reader_generation_atomically(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    old_reader = asyncio.StreamReader(limit=host_client.MAX_CONTROL_LINE + 1)
    old_writer = _Writer()
    client = HostClient(old_reader, old_writer)

    hello_task = asyncio.create_task(client.hello(host_client.CONTROL_PROTOCOL_VERSION, "token"))
    hello_request = await old_writer.next_write()
    old_reader.feed_data(
        host_client.encode_control_line(
            {
                "id": hello_request["id"],
                "ok": True,
                "host_epoch": "epoch-1",
                "version": "test",
                "protocol_version": host_client.CONTROL_PROTOCOL_VERSION,
            }
        )
    )
    await hello_task

    pending = asyncio.create_task(client._roundtrip({"method": "old-generation"}))
    await old_writer.next_write()
    old_reader_task = client._reader_task

    new_reader = asyncio.StreamReader(limit=host_client.MAX_CONTROL_LINE + 1)
    new_writer = _Writer()

    async def open_connection(*, path: str, limit: int) -> tuple[asyncio.StreamReader, _Writer]:
        assert path == str(tmp_path / "control.sock")
        assert limit == host_client.MAX_CONTROL_LINE + 1
        return new_reader, new_writer

    monkeypatch.setattr(asyncio, "open_unix_connection", open_connection)
    reconnect = asyncio.create_task(client.reconnect(tmp_path / "control.sock", "epoch-1"))

    with pytest.raises(host_client.HostConnectionLost):
        await pending
    hello_request = await new_writer.next_write()
    new_reader.feed_data(
        host_client.encode_control_line(
            {
                "id": hello_request["id"],
                "ok": True,
                "host_epoch": "epoch-1",
                "version": "test",
                "protocol_version": host_client.CONTROL_PROTOCOL_VERSION,
            }
        )
    )
    ping_request = await new_writer.next_write()
    new_reader.feed_data(
        host_client.encode_control_line(
            {
                "id": ping_request["id"],
                "ok": True,
                "host_epoch": "epoch-1",
                "version": "test",
                "host_pid": 42,
            }
        )
    )
    assert await reconnect == "epoch-1"
    assert old_reader_task is not None and old_reader_task.done()
    assert old_writer.closed is True

    current = asyncio.create_task(client._roundtrip({"method": "current-generation"}))
    current_request = await new_writer.next_write()
    old_reader.feed_data(
        host_client.encode_control_line({"id": current_request["id"], "ok": True, "stale": True})
    )
    new_reader.feed_data(
        host_client.encode_control_line({"id": current_request["id"], "ok": True, "current": True})
    )
    assert (await current)["current"] is True

    cancelled = asyncio.create_task(client._roundtrip({"method": "cancelled-caller"}))
    cancelled_request = await new_writer.next_write()
    survivor = asyncio.create_task(client._roundtrip({"method": "surviving-caller"}))
    survivor_request = await new_writer.next_write()
    cancelled.cancel()
    with pytest.raises(asyncio.CancelledError):
        await cancelled
    assert str(cancelled_request["id"]) not in client._pending
    new_reader.feed_data(
        host_client.encode_control_line(
            {"id": survivor_request["id"], "ok": True, "survived": True}
        )
    )
    new_reader.feed_data(
        host_client.encode_control_line({"id": cancelled_request["id"], "ok": True, "late": True})
    )
    assert (await survivor)["survived"] is True
    await client.close()


@pytest.mark.asyncio
async def test_reader_decodes_large_reply_and_fails_over_cap(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    connections = [
        (asyncio.StreamReader(limit=host_client.MAX_CONTROL_LINE + 1), _Writer()) for _ in range(3)
    ]

    async def open_connection(*, path: str, limit: int) -> tuple[asyncio.StreamReader, _Writer]:
        assert path == str(tmp_path / "control.sock")
        assert limit == host_client.MAX_CONTROL_LINE + 1
        return connections.pop(0)

    def one_mebibyte_reply(payload: dict[str, Any]) -> bytes:
        fixed = host_client.encode_control_line({**payload, "blob": ""})
        encoded = host_client.encode_control_line(
            {**payload, "blob": "x" * (1024 * 1024 - len(fixed))}
        )
        assert len(encoded) == 1024 * 1024
        return encoded

    monkeypatch.setattr(asyncio, "open_unix_connection", open_connection)
    initial_reader, initial_writer = connections[0]
    client = await HostClient.connect(tmp_path / "control.sock")
    initial = asyncio.create_task(client._roundtrip({"method": "initial-large"}))
    initial_request = await initial_writer.next_write()
    initial_reader.feed_data(one_mebibyte_reply({"id": initial_request["id"], "ok": True}))
    assert len((await initial)["blob"]) > 1_000_000

    replacement_reader, replacement_writer = connections[0]
    reconnect = asyncio.create_task(client.reconnect(tmp_path / "control.sock"))
    ping_request = await replacement_writer.next_write()
    replacement_reader.feed_data(
        one_mebibyte_reply(
            {
                "id": ping_request["id"],
                "ok": True,
                "host_epoch": "epoch-large",
                "host_pid": 42,
                "version": "test",
            }
        )
    )
    assert await reconnect == "epoch-large"

    event_reader, event_writer = connections[0]
    opening_stream = asyncio.create_task(
        HostClient.open_event_stream(tmp_path / "control.sock", "token")
    )
    hello_request = await event_writer.next_write()
    event_reader.feed_data(
        host_client.encode_control_line(
            {
                "id": hello_request["id"],
                "ok": True,
                "host_epoch": "epoch-large",
                "protocol_version": host_client.CONTROL_PROTOCOL_VERSION,
                "version": "test",
            }
        )
    )
    subscribe_request = await event_writer.next_write()
    event_reader.feed_data(
        host_client.encode_control_line(
            {
                "id": subscribe_request["id"],
                "ok": True,
                "epoch": "epoch-large",
                "seq": 0,
                "gap": False,
            }
        )
    )
    event_stream = await opening_stream
    event_reader.feed_data(
        one_mebibyte_reply(
            {
                "event": "terminal_exited",
                "terminal_id": "terminal-1",
                "host_terminal_id": "host-terminal-1",
                "exit_code": 0,
                "epoch": "epoch-large",
                "seq": 1,
            }
        )
    )
    assert (await anext(event_stream)).seq == 1
    await event_stream.aclose()

    over_one = asyncio.create_task(client._roundtrip({"method": "over-one"}))
    over_two = asyncio.create_task(client._roundtrip({"method": "over-two"}))
    over_request = await replacement_writer.next_write()
    await replacement_writer.next_write()
    fixed = host_client.encode_control_line({"id": over_request["id"], "ok": True, "blob": ""})
    encoded = host_client.encode_control_line(
        {
            "id": over_request["id"],
            "ok": True,
            "blob": "x" * (host_client.MAX_CONTROL_LINE - len(fixed) + 1),
        }
    )
    assert len(encoded) == host_client.MAX_CONTROL_LINE + 1
    replacement_reader.feed_data(encoded)
    with pytest.raises(host_client.HostConnectionLost):
        await over_one
    with pytest.raises(host_client.HostConnectionLost):
        await over_two
    assert client.closed is True
    await client.close()


@pytest.mark.asyncio
async def test_commit_transport_error_reports_written_state() -> None:
    writer = _Writer()
    write_client = HostClient(asyncio.StreamReader(), writer)
    await write_client.close()
    with pytest.raises(CommitTransportError) as before_write:
        await write_client.spawn_commit("terminal-1", "spawn-1", 30_000)
    assert before_write.value.request_written is False
    assert not writer.writes

    reader = asyncio.StreamReader()
    read_writer = _Writer()
    read_client = HostClient(reader, read_writer)
    commit = asyncio.create_task(read_client.spawn_commit("terminal-2", "spawn-2", 30_000))
    request = await read_writer.next_write()
    assert request["method"] == "spawn_commit"
    reader.feed_eof()
    with pytest.raises(CommitTransportError) as after_write:
        await commit
    assert after_write.value.request_written is True
    assert b'"commit_deadline_ms":30000' in read_writer.writes[0]

    other_reader = asyncio.StreamReader()
    other_reader.feed_eof()
    with pytest.raises(HostUnavailableError):
        await HostClient(other_reader, _Writer()).ping()


@pytest.mark.asyncio
async def test_synchronous_commit_loss_is_marked_written() -> None:
    writer = _Writer(write_error=BrokenPipeError("synthetic synchronous write failure"))
    client = HostClient(asyncio.StreamReader(), writer)
    try:
        with pytest.raises(CommitTransportError) as error:
            await client.spawn_commit("terminal-1", "spawn-1", 30_000)
        assert (await writer.next_write())["method"] == "spawn_commit"
        assert client.closed and not client._pending and not client._commit_write_states
        assert error.value.request_written is True
    finally:
        await client.close()


def test_raise_for_payload_preserves_structured_error() -> None:
    with pytest.raises(HostCommandError) as raised:
        HostClient.raise_for_payload(
            {
                "ok": False,
                "error": "exec_failed",
                "code": "ENOENT",
                "detail": "No such file or directory",
                "stage": "exec",
            }
        )

    assert raised.value.error == "exec_failed"
    assert raised.value.code == "ENOENT"
    assert raised.value.detail == "No such file or directory"
    assert raised.value.stage == "exec"


async def test_ledger_error_advances_seq_so_kill_does_not_conflict() -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        write_task = asyncio.create_task(
            client.write(host_terminal_id="ht-1", kind="text", data=b"ECHO gone")
        )
        write_req = await writer.next_write()
        assert write_req["operation_seq"] == 1
        reader.feed_data(
            host_client.encode_control_line(
                {"ok": False, "error": "not_found", "id": write_req["id"]}
            )
        )
        with pytest.raises(HostCommandError) as raised:
            await write_task
        assert raised.value.error == "not_found"
        assert client.next_seq == 2

        kill_task = asyncio.create_task(client.kill("ht-1", grace_ms=200))
        kill_req = await writer.next_write()
        assert kill_req["method"] == "kill"
        assert kill_req["operation_seq"] == 2
        reader.feed_data(
            host_client.encode_control_line({"ok": True, "killed": False, "id": kill_req["id"]})
        )
        await kill_task
        assert client.next_seq == 3
    finally:
        await client.close()


async def test_operation_gap_does_not_advance_seq() -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        write_task = asyncio.create_task(
            client.write(host_terminal_id="ht-1", kind="text", data=b"x")
        )
        write_req = await writer.next_write()
        reader.feed_data(
            host_client.encode_control_line(
                {"ok": False, "error": "operation_gap", "id": write_req["id"]}
            )
        )
        with pytest.raises(HostCommandError) as raised:
            await write_task
        assert raised.value.error == "operation_gap"
        assert client.next_seq == 1
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_snapshot_requires_the_host_to_echo_the_requested_mode() -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        for reply, answered in (
            ({"ok": True, "mode": "ansi", "text": "\x1b[31mred"}, "'ansi'"),
            ({"ok": True, "text": "red"}, "None"),
        ):
            task = asyncio.create_task(client.snapshot("ht-1", mode="text"))
            request = await writer.next_write()
            assert request["mode"] == "text"
            reader.feed_data(host_client.encode_control_line(reply | {"id": request["id"]}))
            with pytest.raises(HostCommandError) as refused:
                await task
            assert refused.value.error == "snapshot_mode_mismatch"
            assert refused.value.detail is not None
            assert answered in refused.value.detail

        task = asyncio.create_task(client.snapshot("ht-1", mode="ansi"))
        request = await writer.next_write()
        assert request["mode"] == "ansi"
        reader.feed_data(
            host_client.encode_control_line(
                {"ok": True, "mode": "ansi", "text": "\x1b[31mred", "id": request["id"]}
            )
        )
        assert (await task)["text"] == "\x1b[31mred"
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_concurrent_mutating_requests_never_share_an_operation_seq() -> None:
    """Overlapping writes must not both take the sequence the host executes once.

    The sequence space is per connection while the write coordinator locks per
    terminal, so two terminals writing at once used to read the same ``next_seq``
    and the host refused the loser ``operation_conflict``.
    """
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        first = asyncio.create_task(
            client.write(host_terminal_id="ht-1", kind="key", data=b"enter")
        )
        first_req = await writer.next_write()
        assert first_req["operation_seq"] == 1

        second = asyncio.create_task(client.resize("ht-2", rows=40, cols=120))
        await asyncio.sleep(0)
        # The second request waits for the first reply rather than pipelining
        # behind it against a sequence the host has not recorded yet.
        assert writer.write_queue.empty()

        reader.feed_data(
            host_client.encode_control_line({"ok": True, "written": True, "id": first_req["id"]})
        )
        await first
        assert client.next_seq == 2

        second_req = await writer.next_write()
        assert second_req["method"] == "resize"
        assert second_req["operation_seq"] == 2
        reader.feed_data(host_client.encode_control_line({"ok": True, "id": second_req["id"]}))
        await second
        assert client.next_seq == 3
    finally:
        await client.close()


class _LedgerHost:
    """The gterm host's per-connection operation ledger, answered over a fake socket.

    Mirrors ``OperationLedger::decide`` (``crates/gterminal/src/host/ledger.rs``)
    and the single ordered dispatch queue ``handle_connection`` feeds for mutating
    methods (``crates/gterminal/src/host/control.rs``): one decision at a time
    against a monotonic sequence, and a sequence replayed under a different
    request fingerprint is refused ``operation_conflict``.
    """

    _MUTATING = frozenset({"spawn", "kill", "resize", "write", "write_batch"})

    def __init__(self, reader: asyncio.StreamReader, writer: _Writer) -> None:
        self._reader = reader
        self._writer = writer
        self.high_seq = 0
        self.entries: dict[int, tuple[str, dict[str, Any]]] = {}
        self.executed: list[str] = []
        self.errors: list[str] = []
        self.task = asyncio.create_task(self._serve())

    async def aclose(self) -> None:
        self.task.cancel()
        await asyncio.gather(self.task, return_exceptions=True)

    @staticmethod
    def _fingerprint(request: dict[str, Any]) -> str:
        extra = {k: v for k, v in request.items() if k not in {"id", "method", "operation_seq"}}
        return json.dumps(extra, sort_keys=True)

    async def _serve(self) -> None:
        try:
            while True:
                request = json.loads(await self._writer.write_queue.get())
                reply = (
                    self._decide(request)
                    if request.get("method") in self._MUTATING
                    else {"ok": True}
                )
                self._reader.feed_data(
                    host_client.encode_control_line({**reply, "id": request["id"]})
                )
        except asyncio.CancelledError:
            raise
        except Exception:
            # Nothing awaits this task, so a fault here would leave every
            # roundtrip pending forever. EOF fails them and the test reports
            # the fault instead of hanging.
            self._reader.feed_eof()
            raise

    def _decide(self, request: dict[str, Any]) -> dict[str, Any]:
        seq = request["operation_seq"]
        fingerprint = self._fingerprint(request)
        recorded = self.entries.get(seq)
        if recorded is not None:
            if recorded[0] != fingerprint:
                self.errors.append("operation_conflict")
                return {"ok": False, "error": "operation_conflict"}
            return recorded[1]
        if seq > self.high_seq + 1:
            self.errors.append("operation_gap")
            return {"ok": False, "error": "operation_gap"}
        if seq <= self.high_seq:
            self.errors.append("operation_expired")
            return {"ok": False, "error": "operation_expired"}
        outcome: dict[str, Any] = {"ok": True}
        self.entries[seq] = (fingerprint, outcome)
        self.high_seq = seq
        self.executed.append(f"{request['method']}:{seq}")
        return outcome


@pytest.mark.asyncio
async def test_a_spawn_in_flight_does_not_block_a_snapshot() -> None:
    """Read-only calls stay concurrent; only the ledger's methods serialize.

    The Codex composer readiness poll snapshots while other terminals write, and
    the host dispatches non-mutating methods off its ordered queue.
    """
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        spawn = asyncio.create_task(client.spawn(terminal_id="t-1", spawn_key="k-1"))
        spawn_request = await writer.next_write()
        assert spawn_request["operation_seq"] == 1

        snapshot = asyncio.create_task(client.snapshot("ht-1", mode="text"))
        snapshot_request = await writer.next_write()
        assert snapshot_request["method"] == "snapshot"
        assert "operation_seq" not in snapshot_request
        reader.feed_data(
            host_client.encode_control_line(
                {"ok": True, "mode": "text", "text": "› Ask Codex", "id": snapshot_request["id"]}
            )
        )
        assert (await snapshot)["text"] == "› Ask Codex"

        reader.feed_data(host_client.encode_control_line({"ok": True, "id": spawn_request["id"]}))
        await spawn
    finally:
        await client.close()


@pytest.mark.asyncio
async def test_spawn_and_writes_share_the_connection_without_conflicting() -> None:
    """The reported failure: a spawn and other terminals' writes raced the ledger.

    Every caller shares one control connection, so a spawn prompt write, another
    terminal's periodic Enter and a resize all read the same unadvanced
    ``next_seq``; the host executed one and refused the rest.
    """
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    host = _LedgerHost(reader, writer)
    try:
        results = await asyncio.gather(
            client.spawn(terminal_id="t-1", spawn_key="k-1", argv=["codex"]),
            client.write(host_terminal_id="ht-1", kind="text", data=b"prompt", submit=False),
            client.write(host_terminal_id="ht-2", kind="key", data=b"enter"),
            client.resize("ht-3", 24, 80),
            return_exceptions=True,
        )
        assert [result for result in results if isinstance(result, BaseException)] == []
        assert host.errors == []
        assert host.executed == ["spawn:1", "write:2", "write:3", "resize:4"]
        assert client.next_seq == 5
    finally:
        await host.aclose()
        await client.close()


@pytest.mark.asyncio
async def test_hello_reads_the_host_capabilities() -> None:
    """Advertised features are kept; an older host's reply advertises none."""
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        for extra, expected in (
            ({"capabilities": ["terminal_theme", 7]}, ("terminal_theme",)),
            ({}, ()),
            ({"capabilities": "terminal_theme"}, ()),
        ):
            task = asyncio.create_task(client.hello(host_client.CONTROL_PROTOCOL_VERSION, "t"))
            request = await writer.next_write()
            reply = {"ok": True, "host_epoch": "epoch-1", "id": request["id"]} | extra
            reader.feed_data(host_client.encode_control_line(reply))
            assert (await task).capabilities == expected
    finally:
        await client.close()


@pytest.mark.parametrize("frame_version", [1, 2, None])
async def test_hello_reads_the_frame_protocol(frame_version: int | None) -> None:
    reader = asyncio.StreamReader()
    writer = _Writer()
    client = HostClient(reader, writer)
    try:
        task = asyncio.create_task(client.hello(host_client.CONTROL_PROTOCOL_VERSION, "t"))
        request = await writer.next_write()
        reply: dict[str, object] = {"ok": True, "host_epoch": "epoch-1", "id": request["id"]}
        if frame_version is not None:
            reply["frame_protocol_version"] = frame_version
        reader.feed_data(host_client.encode_control_line(reply))
        assert (await task).frame_protocol_version == frame_version
    finally:
        await client.close()
