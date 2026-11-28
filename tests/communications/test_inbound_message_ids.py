"""Integration coverage for inbound adapter message IDs."""

from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock
from uuid import UUID

import pytest
from psycopg.errors import InvalidTextRepresentation

from gobby.communications.adapters import email
from gobby.communications.adapters.base import BaseChannelAdapter
from gobby.communications.adapters.discord import DiscordAdapter
from gobby.communications.adapters.email import EmailAdapter
from gobby.communications.adapters.slack import SlackAdapter
from gobby.communications.adapters.sms import SMSAdapter
from gobby.communications.adapters.teams import TeamsAdapter
from gobby.communications.models import ChannelConfig, CommsMessage
from gobby.storage.communications import LocalCommunicationsStore
from gobby.storage.hub.protocol import HubDatabase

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
            SlackAdapter,
            {
                "type": "event_callback",
                "event": {
                    "type": "reaction_added",
                    "user": "U123",
                    "reaction": "thumbsup",
                    "item": {"type": "message", "channel": "C123", "ts": "1700000001.000200"},
                },
            },
            "1700000001.000200",
            id="slack-reaction",
        ),
        pytest.param(
            DiscordAdapter,
            {"id": "123456", "content": "hello", "channel_id": "42", "author": {"id": "1"}},
            "123456",
            id="discord-message",
        ),
        pytest.param(
            DiscordAdapter,
            {
                "t": "MESSAGE_REACTION_ADD",
                "d": {
                    "message_id": "123456",
                    "channel_id": "42",
                    "user_id": "1",
                    "emoji": {"name": "thumbsup"},
                },
            },
            "123456",
            id="discord-reaction",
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
