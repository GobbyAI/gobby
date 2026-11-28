"""Integration coverage for inbound adapter message IDs."""

from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, Mock
from uuid import UUID

import pytest
from psycopg.errors import InvalidTextRepresentation

from gobby.communications.adapters import email
from gobby.communications.adapters.base import BaseChannelAdapter
from gobby.communications.adapters.discord import DiscordAdapter
from gobby.communications.adapters.email import EmailAdapter
from gobby.communications.adapters.gobby_chat import GobbyChatAdapter
from gobby.communications.adapters.slack import SlackAdapter
from gobby.communications.adapters.sms import SMSAdapter
from gobby.communications.adapters.teams import TeamsAdapter
from gobby.communications.adapters.telegram import TelegramAdapter
from gobby.communications.manager import CommunicationsManager
from gobby.communications.models import ChannelConfig, CommsMessage
from gobby.config.communications import CommunicationsConfig
from gobby.storage.communications import LocalCommunicationsStore
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.secrets import SecretStore
from gobby.storage.sessions import SessionManager

pytestmark = pytest.mark.integration


@pytest.fixture
def storage_channel(temp_db: HubDatabase) -> tuple[LocalCommunicationsStore, str]:
    store = LocalCommunicationsStore(temp_db, project_id="00000000-0000-0000-0000-000000000000")
    now = datetime.now(UTC)
    channel = store.create_channel(
        ChannelConfig(
            id="cccccccc-1111-4ccc-8ccc-cccccccc0004",
            channel_type="test",
            name="Inbound",
            enabled=True,
            config_json={},
            created_at=now,
            updated_at=now,
        )
    )
    return store, channel.id


def _assert_stored(
    storage_channel: tuple[LocalCommunicationsStore, str],
    deliveries: tuple[CommsMessage, CommsMessage],
    platform_id: str,
) -> None:
    store, channel_id = storage_channel
    first, duplicate = deliveries
    for message in deliveries:
        message.channel_id = channel_id
        message.identity_id = None

    error = None
    try:
        store.create_message(first)
    except InvalidTextRepresentation as exc:
        error = exc

    rows = store.list_messages(channel_id=channel_id)
    assert len(rows) == 1, f"Inbound message was not stored: {error}"
    assert UUID(rows[0].id).version == 4
    assert rows[0].platform_message_id == platform_id
    assert store.create_message(duplicate).id == rows[0].id
    assert len(store.list_messages(channel_id=channel_id)) == 1


@pytest.mark.parametrize(
    ("adapter_type", "payload", "platform_id"),
    [
        pytest.param(
            SlackAdapter,
            {
                "type": "event_callback",
                "event": {
                    "type": "message",
                    "text": "hello",
                    "channel": "C123",
                    "user": "U123",
                    "ts": "1700000001.000200",
                },
            },
            "1700000001.000200",
            id="slack-message",
        ),
        pytest.param(
            DiscordAdapter,
            {"id": "123456", "content": "hello", "channel_id": "42", "author": {"id": "1"}},
            "123456",
            id="discord-message",
        ),
        pytest.param(
            TeamsAdapter,
            {
                "type": "message",
                "id": "activity-1",
                "text": "hello",
                "from": {"id": "1"},
                "conversation": {"id": "channel-1"},
            },
            "activity-1",
            id="teams-message",
        ),
        pytest.param(
            SMSAdapter,
            b"From=%2B15005550006&To=%2B15005550009&Body=hello&MessageSid=SM1234",
            "SM1234",
            id="sms-message",
        ),
    ],
)
def test_webhook_message_gets_storage_id(
    storage_channel: tuple[LocalCommunicationsStore, str],
    adapter_type: type[BaseChannelAdapter],
    payload: dict[str, Any] | bytes,
    platform_id: str,
) -> None:
    adapter = adapter_type()
    (first,) = adapter.parse_webhook(payload, {})
    (duplicate,) = adapter.parse_webhook(payload, {})
    _assert_stored(storage_channel, (first, duplicate), platform_id)


@pytest.mark.asyncio
async def test_email_message_gets_storage_id(
    storage_channel: tuple[LocalCommunicationsStore, str], monkeypatch: pytest.MonkeyPatch
) -> None:
    adapter = EmailAdapter()
    imap = AsyncMock()
    imap.search.return_value = SimpleNamespace(result="OK", lines=[b"1"])
    rfc822 = (
        b"From: sender@example.com\r\nSubject: test\r\n"
        b"Message-ID: <mail-1@example.com>\r\n\r\nHello"
    )
    imap.fetch.return_value = SimpleNamespace(result="OK", lines=[b"1 (RFC822 {80})", rfc822, b")"])
    imap.store.return_value = SimpleNamespace(result="OK", lines=[])
    monkeypatch.setattr(email, "HAS_IMAP", True)
    monkeypatch.setattr(adapter, "_imap_client", imap)
    monkeypatch.setattr(adapter, "_ensure_imap_connected", AsyncMock())

    (first,) = await adapter.poll()
    (duplicate,) = await adapter.poll()
    assert first.content == "Hello"
    assert first.identity_id == "sender@example.com"
    _assert_stored(storage_channel, (first, duplicate), "<mail-1@example.com>")


@pytest.mark.parametrize(
    ("adapter_type", "message_payload", "reaction_payload"),
    [
        pytest.param(
            SlackAdapter,
            {
                "type": "event_callback",
                "event": {
                    "type": "message",
                    "text": "hello",
                    "channel": "C123",
                    "user": "U123",
                    "ts": "1700000001.000200",
                },
            },
            {
                "type": "event_callback",
                "event": {
                    "type": "reaction_added",
                    "user": "U456",
                    "reaction": "thumbsup",
                    "item": {"type": "message", "channel": "C123", "ts": "1700000001.000200"},
                },
            },
            id="slack",
        ),
        pytest.param(
            DiscordAdapter,
            {"id": "123456", "content": "hello", "channel_id": "42", "author": {"id": "1"}},
            {
                "t": "MESSAGE_REACTION_ADD",
                "d": {
                    "message_id": "123456",
                    "channel_id": "42",
                    "user_id": "2",
                    "emoji": {"name": "👍"},
                },
            },
            id="discord",
        ),
    ],
)
@pytest.mark.asyncio
async def test_reaction_is_stored_separately_from_its_target(
    storage_channel: tuple[LocalCommunicationsStore, str],
    temp_db: HubDatabase,
    adapter_type: type[BaseChannelAdapter],
    message_payload: dict[str, Any],
    reaction_payload: dict[str, Any],
) -> None:
    store, channel_id = storage_channel
    channel = store.get_channel(channel_id)
    assert channel is not None
    manager = CommunicationsManager(
        CommunicationsConfig(), store, Mock(spec=SecretStore), SessionManager(temp_db)
    )
    manager._channel_by_name[channel.name] = channel
    adapter = adapter_type()

    (message,) = await manager.handle_inbound_messages(
        channel.name, adapter.parse_webhook(message_payload, {})
    )
    (reaction,) = await manager.handle_inbound_messages(
        channel.name, adapter.parse_webhook(reaction_payload, {})
    )
    rows = store.list_messages(channel_id=channel_id)
    assert len(rows) == 2, "The reaction was deduplicated against its target message"
    assert {row.id for row in rows} == {message.id, reaction.id}
    assert UUID(reaction.id).version == 4
    assert reaction.content_type == "reaction"
    assert reaction.platform_message_id != message.platform_message_id
    assert reaction.metadata_json["reaction_target_message_id"] == message.platform_message_id

    (duplicate,) = await manager.handle_inbound_messages(
        channel.name, adapter.parse_webhook(reaction_payload, {})
    )
    assert duplicate.id == reaction.id
    assert len(store.list_messages(channel_id=channel_id)) == 2


@pytest.mark.parametrize(
    ("payload", "platform_id"),
    [
        pytest.param(
            {
                "update_id": 51,
                "message": {
                    "message_id": 42,
                    "chat": {"id": 21, "type": "private"},
                    "from": {"id": 21},
                    "text": "hello",
                },
            },
            "42",
            id="message",
        ),
        pytest.param(
            {
                "update_id": 52,
                "message_reaction": {
                    "chat": {"id": 21, "type": "private"},
                    "message_id": 42,
                    "user": {"id": 21},
                    "old_reaction": [],
                    "new_reaction": [{"type": "emoji", "emoji": "👍"}],
                },
            },
            "reaction:52:42",
            id="reaction",
        ),
        pytest.param(
            {
                "update_id": 53,
                "message_reaction_count": {
                    "chat": {"id": 21, "type": "private"},
                    "message_id": 42,
                    "reactions": [{"type": {"type": "emoji", "emoji": "👍"}, "total_count": 1}],
                },
            },
            "reaction-count:53:42",
            id="reaction-count",
        ),
    ],
)
def test_telegram_message_gets_storage_id(
    storage_channel: tuple[LocalCommunicationsStore, str],
    payload: dict[str, Any],
    platform_id: str,
) -> None:
    adapter = TelegramAdapter()
    (first,) = adapter.parse_webhook(payload, {})
    (duplicate,) = adapter.parse_webhook(payload, {})
    _assert_stored(storage_channel, (first, duplicate), platform_id)


def test_chat_keeps_client_id_separate_from_storage_id(
    storage_channel: tuple[LocalCommunicationsStore, str],
) -> None:
    adapter = GobbyChatAdapter()
    payload = {"content": "hello", "user_id": "user-1", "message_id": "client-message-1"}
    first = adapter.parse_inbound(payload)
    duplicate = adapter.parse_inbound(payload)
    assert first is not None
    assert duplicate is not None
    _assert_stored(storage_channel, (first, duplicate), "client-message-1")
