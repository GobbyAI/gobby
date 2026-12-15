"""A surviving terminal host supplies input evidence to a fresh daemon."""

from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.terminals import composer_ledger
from gobby.terminals.composer_ledger import ComposerLedger, load_ledger, read_composer, write_ledger
from gobby.terminals.host_client import HostClient, HostManagerStopped
from gobby.terminals.host_event_reader import apply_host_event, event_reader_loop
from gobby.terminals.host_events import (
    ControlWriteEvent,
    HostEventStream,
    HostInventorySnapshot,
    InputActivityEvent,
    decode_host_event,
)

pytestmark = pytest.mark.unit


@pytest.fixture
def restored(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> ComposerLedger:
    original = ComposerLedger()
    for terminal in ("idle", "draft", "missed", "interrupted", "held"):
        original.record_spawn(terminal, "e")
    original.observe_write("held", origin="automatic", kind="paste", payload="pending")
    original.observe_host_event(InputActivityEvent("draft", "h", "a", "input", 1, None, "e", 1))
    original.block("interrupted", "interrupt")
    path = tmp_path / "ledger.json"
    write_ledger(original, path)
    ledger = load_ledger(path)
    monkeypatch.setattr(composer_ledger, "_bound", ledger)
    return ledger


def test_saved_empty_is_unavailable_until_replay_catches_up(restored: ComposerLedger) -> None:
    assert read_composer("idle").state == "unknown"
    assert read_composer("held").state == "unknown"
    restored.resume_host("e", 3, since=1, gap=False, composer_floor=0)
    restored.observe_host_event(InputActivityEvent("other", "h", "a", "input", 1, None, "e", 2))
    assert read_composer("idle").state == "unknown"
    assert read_composer("held").state == "unknown"
    restored.observe_host_event(InputActivityEvent("missed", "h", "a", "input", 1, None, "e", 3))
    assert read_composer("idle").state == "empty"
    assert read_composer("missed").state == "draft"
    assert read_composer("draft").state == "draft"
    assert read_composer("held").state == "held"
    assert read_composer("held").unsubmitted


def test_replay_that_skips_input_cannot_authorize_a_wake(restored: ComposerLedger) -> None:
    restored.resume_host("e", 3, since=1, gap=False, composer_floor=0)
    restored.observe_host_event(InputActivityEvent("other", "h", "a", "input", 1, None, "e", 3))
    assert read_composer("idle").reason == "gap"
    assert read_composer("held").state == "unknown"


def test_replacement_host_cannot_certify_an_old_composer(restored: ComposerLedger) -> None:
    restored.resume_host("new", 400, since=1, gap=True, composer_gap=frozenset())
    assert read_composer("idle").reason == "untracked"
    assert read_composer("held").state == "unknown"


def test_viewer_only_gap_preserves_all_confirmed_composers(restored: ComposerLedger) -> None:
    restored.resume_host("e", 400, since=1, gap=True, composer_gap=frozenset(), composer_floor=0)
    assert read_composer("idle").state == "empty"
    assert read_composer("draft").state == "draft"
    assert read_composer("interrupted").reason == "interrupt"


def test_invalid_saved_cursor_cannot_be_coerced_into_a_match(restored: ComposerLedger) -> None:
    state = restored.to_state()
    state["host"] = ["e", True]
    with pytest.raises(ValueError, match="host cursor"):
        ComposerLedger.from_state(state)


@pytest.mark.parametrize("floor", [None, 2], ids=["old-host", "incomplete-handover"])
def test_no_replay_cannot_certify_unjournaled_writes(
    restored: ComposerLedger, floor: int | None
) -> None:
    restored.resume_host("e", 1, since=1, gap=False, composer_floor=floor)
    assert read_composer("idle").reason == "gap"
    assert read_composer("held").state == "unknown"


def test_live_reconnect_waits_through_the_last_replayed_write(restored: ComposerLedger) -> None:
    restored.resume_host("e", 1, since=1, gap=False, composer_floor=0)
    assert read_composer("idle").state == "empty"
    restored.await_subscription()
    assert read_composer("idle").state == "unknown"
    restored.resume_host("e", 3, since=1, gap=False, composer_floor=0)
    assert read_composer("held").state == "unknown"
    restored.observe_host_event(
        ControlWriteEvent("missed", "h", "e:0:7", "e", 2), writer_connection="e:1:7"
    )
    assert read_composer("idle").state == "unknown"
    restored.observe_host_event(
        ControlWriteEvent("held", "h2", "e:1:7", "e", 3), writer_connection="e:1:7"
    )
    assert read_composer("idle").state == "empty"
    assert read_composer("missed").reason == "gap"
    assert read_composer("held").reason == "gap"


@pytest.mark.parametrize("floor", [None, 4], ids=["absent", "handover"])
def test_live_handover_cannot_trust_a_carried_connection(
    restored: ComposerLedger, floor: int | None
) -> None:
    restored.resume_host("e", 1, since=1, gap=False, composer_floor=0)
    assert read_composer("idle").state == "empty"
    restored.resume_host("e", 3, since=1, gap=False, composer_floor=floor)
    restored.observe_host_event(InputActivityEvent("other", "h2", "a", "input", 1, None, "e", 2))
    assert read_composer("idle").state == "unknown"
    restored.observe_host_event(
        ControlWriteEvent("idle", "h", "e:0:1", "e", 3), writer_connection="e:1:1"
    )
    assert read_composer("idle").reason == "gap"
    assert read_composer("held").reason == "gap"


@pytest.mark.asyncio
async def test_live_control_echo_preserves_accounted_writes_and_blocks_other_writers(
    restored: ComposerLedger,
) -> None:
    client = AsyncMock(spec=HostClient)
    stream = HostEventStream(client, epoch="e", seq=1, gap=False, composer_floor=0)
    host = MagicMock()
    host.composer_ledger = restored
    host.host_epoch = host.last_event_epoch = "e"
    host.last_event_seq = 1
    host._client.connection_id = "e:1:7"
    host._event_connector = AsyncMock(return_value=stream)
    host._stop_requested = False
    restored.observe_write("idle", origin="automatic", kind="text", payload="local")
    common = {"event": "control_write", "epoch": "e", "host_terminal_id": "h"}
    client._next_event_payload.side_effect = [
        {**common, "terminal_id": "idle", "connection_id": "e:1:7", "seq": 2},
        {**common, "terminal_id": "missed", "connection_id": "e:0:7", "seq": 3},
        HostManagerStopped(),
    ]
    await event_reader_loop(host)
    assert restored.host_cursor == ("e", 3)
    assert read_composer("idle").state == "held"
    assert read_composer("missed").reason == "gap"
    host.input_activity_sink.assert_not_called()
    host.terminal_manager.settle_exit.assert_not_called()


@pytest.mark.asyncio
async def test_control_replay_blocks_only_the_written_panes_across_another_restart(
    restored: ComposerLedger, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    restored.resume_host("e", 3, since=1, gap=False, composer_floor=0)
    manager = MagicMock()
    manager.last_event_epoch = "e"
    manager.last_event_seq = 1
    for seq, terminal in enumerate(("missed", "held"), start=2):
        event = decode_host_event(
            {
                "event": "control_write",
                "connection_id": "e:0:7",
                "terminal_id": terminal,
                "host_terminal_id": f"host-{terminal}",
                "epoch": "e",
                "seq": seq,
            }
        )
        # A connection number alone is never authority during restored replay.
        restored.observe_host_event(event, writer_connection="e:0:7")
        await apply_host_event(manager, event)
    assert manager.last_event_seq == 3
    manager.input_activity_sink.assert_not_called()
    manager.terminal_manager.settle_exit.assert_not_called()
    assert read_composer("idle").state == "empty"
    assert read_composer("missed").reason == "gap"
    assert read_composer("held").reason == "gap"
    path = tmp_path / "again.json"
    write_ledger(restored, path)
    again = load_ledger(path)
    monkeypatch.setattr(composer_ledger, "_bound", again)
    assert again.host_cursor == ("e", 3)
    again.resume_host("e", 3, since=3, gap=False, composer_floor=0)
    assert read_composer("idle").state == "empty"
    assert read_composer("missed").state == "unknown"
    assert read_composer("held").state == "unknown"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("proof", "idle"),
    [
        ({"since": 1, "through": 400, "changed": ["missed"]}, "empty"),
        (None, "unknown"),
        ({"since": 2, "through": 400, "changed": []}, "unknown"),
        ({"since": 1, "through": 399, "changed": []}, "unknown"),
        ({"since": 1, "through": 400, "changed": [None]}, "unknown"),
    ],
    ids=["complete", "legacy", "wrong-start", "wrong-end", "malformed"],
)
async def test_gap_restores_only_proven_unchanged_composers(
    restored: ComposerLedger,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    proof: object,
    idle: str,
) -> None:
    client = AsyncMock(spec=HostClient)
    client.subscribe_events.return_value = {
        "epoch": "e",
        "seq": 400,
        "gap": True,
        "composer_floor": 0,
        "composer_gap": proof,
    }
    monkeypatch.setattr(HostClient, "connect", AsyncMock(return_value=client))
    host = MagicMock()
    host.composer_ledger = restored
    host.host_epoch = "e"
    host.last_event_epoch = None
    host._stop_requested = False

    async def connect(since: int | None) -> HostEventStream:
        return await HostClient.open_event_stream(tmp_path / "test.sock", "token", since=since)

    host._event_connector = connect
    host._client.list_inventory = AsyncMock(return_value=HostInventorySnapshot((), "e", 400))
    client._next_event_payload.side_effect = HostManagerStopped()
    await event_reader_loop(host)
    client.subscribe_events.assert_awaited_once_with(1)
    assert restored.host_cursor == ("e", 400)
    assert read_composer("idle").state == idle
    assert read_composer("missed").state == "unknown"
    assert read_composer("interrupted").state == "unknown"
    assert read_composer("untracked").state == "unknown"
    if idle == "empty":
        assert read_composer("draft").state == "draft"
        assert read_composer("held").state == "held"
    else:
        assert read_composer("held").state == "unknown"
