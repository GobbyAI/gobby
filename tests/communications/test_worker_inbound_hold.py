"""The worker-form inbound hold: outbound starts before the barrier, inbound waits for open.

A held lifecycle initializes and publishes each adapter, so outbound sends can resolve it,
but starts no poll and lets no pushed delivery reach the inbound store until
``open_inbound()``. Without ``hold_inbound()`` (Python mode) nothing changes. Adapters are
fakes and the store is a mock; no daemon, network or database is used.
"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Callable, Coroutine
from dataclasses import dataclass, field
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.communications.manager import CommunicationsManager
from gobby.communications.models import ChannelConfig
from gobby.config.communications import CommunicationsConfig
from gobby.runner_lifecycle_startup import StartupTracker
from gobby.worker import services
from gobby.worker.gate import owner_scope

pytestmark = [pytest.mark.unit, pytest.mark.asyncio]

CHANNEL_TYPE = "synthetic-push"
POLL_INTERVAL = 7
# Long enough for a held delivery to show it is waiting, short enough to keep the test fast.
HELD_WINDOW_SECONDS = 0.05
SETTLE_TIMEOUT_SECONDS = 1.0


def _channel(name: str, channel_id: str) -> ChannelConfig:
    now = datetime.now(UTC)
    return ChannelConfig(
        id=channel_id,
        name=name,
        channel_type=CHANNEL_TYPE,
        enabled=True,
        config_json={"poll_interval": POLL_INTERVAL},
        created_at=now,
        updated_at=now,
    )


@dataclass
class InboundHarness:
    """One manager with fake polling adapters and a recording poll starter."""

    manager: CommunicationsManager
    store: MagicMock
    adapters: list[MagicMock]
    polls: list[tuple[str, object, int | None]] = field(default_factory=list)

    @property
    def lifecycle(self) -> Any:
        return self.manager._lifecycle

    async def activate(self, channel: ChannelConfig) -> MagicMock:
        adapter = await self.lifecycle.activate_channel(channel)
        assert isinstance(adapter, MagicMock)
        return adapter


def _build_harness(monkeypatch: pytest.MonkeyPatch) -> InboundHarness:
    store = MagicMock()
    store.list_channels.return_value = []
    session_store = MagicMock()
    manager = CommunicationsManager(CommunicationsConfig(), store, MagicMock(), session_store)
    monkeypatch.setattr(manager._lifecycle, "ensure_gobby_chat_channel", AsyncMock())
    harness = InboundHarness(manager=manager, store=store, adapters=[])

    def new_adapter() -> MagicMock:
        adapter = MagicMock()
        adapter.initialize = AsyncMock()
        adapter.shutdown = AsyncMock()
        adapter.poll = AsyncMock(return_value=[])
        adapter.supports_webhooks = False
        adapter.supports_polling = True
        harness.adapters.append(adapter)
        return adapter

    monkeypatch.setattr(
        "gobby.communications.lifecycle._get_adapter_class",
        lambda kind: MagicMock(side_effect=new_adapter),
    )

    def record_poll(channel_name: str, adapter: object, interval: int | None = None) -> None:
        harness.polls.append((channel_name, adapter, interval))

    monkeypatch.setattr(manager._polling_manager, "start_polling", record_poll)
    return harness


@pytest.fixture
async def make_harness(
    monkeypatch: pytest.MonkeyPatch,
) -> AsyncIterator[Callable[[], InboundHarness]]:
    built: list[InboundHarness] = []

    def make() -> InboundHarness:
        harness = _build_harness(monkeypatch)
        built.append(harness)
        return harness

    try:
        yield make
    finally:
        for harness in built:
            await harness.lifecycle.stop()


def _inbound_callback(adapter: MagicMock) -> Callable[[list[Any]], Coroutine[Any, Any, object]]:
    callback = adapter.set_inbound_callback.call_args.args[0]
    assert callable(callback)
    return cast(Callable[[list[Any]], Coroutine[Any, Any, object]], callback)


async def test_unheld_activation_polls_at_once_and_held_start_polls_nothing(
    make_harness: Callable[[], InboundHarness],
) -> None:
    unheld = make_harness()
    first = await unheld.activate(_channel("chan-a", "id-a"))
    assert unheld.polls == [("chan-a", first, POLL_INTERVAL)]

    held = make_harness()
    held.store.list_channels.return_value = [_channel("chan-b", "id-b")]
    held.lifecycle.hold_inbound()
    await held.lifecycle.start()

    assert len(held.adapters) == 1
    adapter = held.adapters[0]
    adapter.initialize.assert_awaited_once()
    assert held.manager._adapters["chan-b"] is adapter, "outbound cannot resolve the adapter"
    assert held.polls == [], "a held lifecycle started a poll"
    adapter.poll.assert_not_awaited()


async def test_held_push_delivery_waits_for_open_then_is_stored_once(
    make_harness: Callable[[], InboundHarness], monkeypatch: pytest.MonkeyPatch
) -> None:
    harness = make_harness()
    stored = AsyncMock(return_value=[])
    monkeypatch.setattr(harness.manager._inbound, "handle_messages", stored)
    harness.lifecycle.hold_inbound()
    adapter = await harness.activate(_channel("chan-a", "id-a"))
    message = MagicMock()

    delivery: asyncio.Task[object] = asyncio.create_task(_inbound_callback(adapter)([message]))
    done, _ = await asyncio.wait({delivery}, timeout=HELD_WINDOW_SECONDS)
    try:
        assert delivery not in done, "a held push delivery reached the inbound store"
        stored.assert_not_awaited()

        harness.lifecycle.open_inbound()
        await asyncio.wait_for(delivery, SETTLE_TIMEOUT_SECONDS)
    finally:
        delivery.cancel()
        await asyncio.gather(delivery, return_exceptions=True)

    stored.assert_awaited_once_with("chan-a", [message])


async def test_open_starts_each_recorded_poll_once_and_later_activations_poll_at_once(
    make_harness: Callable[[], InboundHarness],
) -> None:
    harness = make_harness()
    harness.lifecycle.hold_inbound()
    first = await harness.activate(_channel("chan-a", "id-a"))
    second = await harness.activate(_channel("chan-b", "id-b"))
    assert harness.polls == [], "a held lifecycle started a poll"

    harness.lifecycle.open_inbound()
    expected = [("chan-a", first, POLL_INTERVAL), ("chan-b", second, POLL_INTERVAL)]
    assert harness.polls == expected

    harness.lifecycle.open_inbound()
    assert harness.polls == expected, "a second open started a poll again"

    third = await harness.activate(_channel("chan-c", "id-c"))
    assert harness.polls == [*expected, ("chan-c", third, POLL_INTERVAL)]


@pytest.mark.parametrize("change", ["deactivated", "replaced"])
async def test_open_never_starts_a_poll_with_a_superseded_adapter(
    make_harness: Callable[[], InboundHarness], change: str
) -> None:
    harness = make_harness()
    harness.lifecycle.hold_inbound()
    channel = _channel("chan-a", "id-a")
    old = await harness.activate(channel)
    if change == "deactivated":
        await harness.lifecycle.deactivate_channel("chan-a", channel)
        current: MagicMock | None = None
    else:
        current = await harness.activate(channel)
        assert current is not old
    assert harness.polls == [], "a held lifecycle started a poll"

    harness.lifecycle.open_inbound()

    started = [adapter for _name, adapter, _interval in harness.polls]
    assert old not in started, "open started a poll with a superseded adapter"
    assert started == ([] if current is None else [current])


async def test_inbound_open_op_is_idempotent_and_a_missing_manager_is_a_no_op(
    make_harness: Callable[[], InboundHarness],
) -> None:
    with owner_scope(SimpleNamespace(communications_manager=None)):
        services.communications_inbound_open()

    harness = make_harness()
    harness.lifecycle.hold_inbound()
    adapter = await harness.activate(_channel("chan-a", "id-a"))
    assert harness.polls == [], "a held lifecycle started a poll"
    runner = SimpleNamespace(communications_manager=harness.manager)

    with owner_scope(runner):
        services.communications_inbound_open()
    assert harness.polls == [("chan-a", adapter, POLL_INTERVAL)]

    with owner_scope(runner):
        services.communications_inbound_open()
    assert harness.polls == [("chan-a", adapter, POLL_INTERVAL)]


async def test_inbound_open_op_records_a_failure_on_the_tracker_and_returns(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    tracker = StartupTracker()
    monkeypatch.setattr("gobby.runner_lifecycle._startup_tracker", tracker)
    failing = MagicMock(side_effect=RuntimeError("inbound open failed"))
    manager = SimpleNamespace(_lifecycle=SimpleNamespace(open_inbound=failing))

    with owner_scope(SimpleNamespace(communications_manager=manager)):
        services.communications_inbound_open()

    failing.assert_called_once_with()
    assert [error["error"] for error in tracker.errors] == ["inbound open failed"]
