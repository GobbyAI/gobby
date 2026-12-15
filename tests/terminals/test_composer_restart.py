"""A surviving terminal host supplies input evidence to a fresh daemon."""

from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.terminals import composer_ledger
from gobby.terminals.composer_ledger import ComposerLedger, load_ledger, read_composer, write_ledger
from gobby.terminals.host_client import HostClient, HostManagerStopped
from gobby.terminals.host_event_reader import event_reader_loop
from gobby.terminals.host_events import HostEventStream, HostInventorySnapshot, InputActivityEvent

pytestmark = pytest.mark.unit


@pytest.fixture
def restored(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> ComposerLedger:
    original = ComposerLedger()
    for terminal in ("idle", "draft", "missed", "interrupted"):
        original.record_spawn(terminal, "e")
    original.observe_host_event(InputActivityEvent("draft", "h", "a", "input", 1, None, "e", 1))
    original.block("interrupted", "interrupt")
    path = tmp_path / "ledger.json"
    write_ledger(original, path)
    ledger = load_ledger(path)
    monkeypatch.setattr(composer_ledger, "_bound", ledger)
    return ledger


def test_saved_empty_is_unavailable_until_replay_catches_up(restored: ComposerLedger) -> None:
    assert read_composer("idle").state == "unknown"
    restored.resume_host("e", 3, since=1, gap=False)
    restored.observe_host_event(InputActivityEvent("other", "h", "a", "input", 1, None, "e", 2))
    assert read_composer("idle").state == "unknown"
    restored.observe_host_event(InputActivityEvent("missed", "h", "a", "input", 1, None, "e", 3))
    assert read_composer("idle").state == "empty"
    assert read_composer("missed").state == "draft"
    assert read_composer("draft").state == "draft"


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
