from dataclasses import asdict
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import pytest
from fastapi.testclient import TestClient

from gobby.communications.adapters.slack import SlackAdapter
from gobby.communications.models import (
    ChannelConfig,
    ChannelNotFoundError,
    CommsAttachment,
    CommsMessage,
)
from gobby.communications.redaction import MAX_LOG_ATTACHMENT_BYTES
from gobby.config.app import DaemonConfig
from gobby.config.communications import CommunicationsConfig
from gobby.servers.auth_service import AuthService
from gobby.servers.http import HTTPServer
from gobby.storage.hub.protocol import HubDatabase
from tests.servers.conftest import create_http_server

pytestmark = pytest.mark.unit


@pytest.fixture
def comms_manager() -> MagicMock:
    manager = MagicMock()
    manager.handle_inbound = AsyncMock(return_value=[])
    manager.add_channel = AsyncMock()
    manager.update_channel = AsyncMock()
    manager.remove_channel = AsyncMock()
    manager._store = MagicMock()

    def channel_to_dict(channel: ChannelConfig) -> dict[str, Any]:
        payload = asdict(channel)
        payload.pop("webhook_secret", None)
        payload["active"] = False
        payload["init_error"] = None
        return payload

    manager.channel_to_dict.side_effect = channel_to_dict

    # Mock some store methods
    manager.list_channels.return_value = []
    manager.get_channel_status.return_value = {"status": "active"}

    return manager


@pytest.fixture
def server(comms_manager: MagicMock, temp_db: HubDatabase) -> HTTPServer:
    """HTTPServer with mocked comms manager."""
    config = DaemonConfig()
    config.communications.enabled = True

    srv = create_http_server(config=config, database=temp_db)
    srv.services.communications_manager = comms_manager
    return srv


@pytest.fixture
def client(server: HTTPServer) -> TestClient:
    return TestClient(server.app)


@pytest.fixture
def ui_auth_client(server: HTTPServer, tmp_path: Path) -> TestClient:
    server.auth_service = AuthService(
        lambda: server.services.database,
        bootstrap_file=tmp_path / "missing-bootstrap",
        break_glass_file=tmp_path / "missing-break-glass",
    )
    return TestClient(server.app)


def test_receive_webhook_ok(client: TestClient, comms_manager: MagicMock) -> None:
    comms_manager.handle_inbound.return_value = [
        CommsMessage(
            id="msg1",
            channel_id="ch1",
            direction="inbound",
            content="hello",
            created_at="2023-01-01T00:00:00Z",
        )
    ]
    response = client.post("/api/comms/webhooks/slack", json={"text": "hello"})
    assert response.status_code == 200
    assert response.json() == {"status": "ok", "messages": 1}
    comms_manager.handle_inbound.assert_called_once()


def test_receive_webhook_bypasses_ui_auth(
    ui_auth_client: TestClient, comms_manager: MagicMock
) -> None:
    protected_response = ui_auth_client.get("/api/comms/channels")
    assert protected_response.status_code == 401

    response = ui_auth_client.post("/api/comms/webhooks/slack", json={"text": "hello"})

    assert response.status_code == 200
    assert response.json() == {"status": "ok", "messages": 0}
    comms_manager.handle_inbound.assert_called_once()


def test_receive_webhook_rejects_unverified_channel(
    client: TestClient, comms_manager: MagicMock
) -> None:
    comms_manager.handle_inbound.side_effect = ValueError("invalid webhook signature")

    response = client.post("/api/comms/webhooks/slack", json={"text": "unverified"})

    assert response.status_code == 400
    assert response.json()["detail"] == "invalid webhook signature"


def test_receive_webhook_url_verification(client: TestClient, comms_manager: MagicMock) -> None:
    adapter = SlackAdapter()

    async def parse_slack_webhook(
        _channel_name: str,
        payload: dict[str, Any] | bytes,
        headers: dict[str, str],
        raw_body: bytes | None = None,
    ) -> list[CommsMessage]:
        _ = raw_body
        return adapter.parse_webhook(payload, headers)

    comms_manager.handle_inbound.side_effect = parse_slack_webhook

    response = client.post(
        "/api/comms/webhooks/slack",
        json={"type": "url_verification", "challenge": "challenge_token"},
    )
    assert response.status_code == 200
    assert response.text == "challenge_token"


def test_verify_webhook_get(client: TestClient) -> None:
    response = client.get("/api/comms/webhooks/teams?validationToken=token123")
    assert response.status_code == 200
    assert response.text == "token123"

    response = client.get("/api/comms/webhooks/slack?challenge=chal123")
    assert response.status_code == 200
    assert response.text == "chal123"


def test_send_message(client: TestClient, comms_manager: MagicMock) -> None:
    message = CommsMessage(
        id="msg1",
        channel_id="ch1",
        direction="outbound",
        content="hello",
        created_at="2023-01-01T00:00:00Z",
    )
    comms_manager.send_message = AsyncMock(return_value=message)

    response = client.post(
        "/api/comms/send",
        json={
            "channel_name": "alerts",
            "content": "hello",
            "session_id": "session-1",
            "metadata": {"conversation_id": "chat-42"},
        },
    )

    assert response.status_code == 200
    assert response.json()["id"] == "msg1"
    assert response.json()["status"] == "sent"
    comms_manager.send_message.assert_awaited_once_with(
        "alerts",
        "hello",
        session_id="session-1",
        metadata={"conversation_id": "chat-42"},
    )


def test_send_message_reports_adapter_failure(
    client: TestClient,
    comms_manager: MagicMock,
) -> None:
    message = CommsMessage(
        id="msg1",
        channel_id="ch1",
        direction="outbound",
        content="hello",
        status="failed",
        error="Telegram rejected the destination",
        created_at="2023-01-01T00:00:00Z",
    )
    comms_manager.send_message = AsyncMock(return_value=message)

    response = client.post(
        "/api/comms/send",
        json={"channel_name": "alerts", "content": "hello"},
    )

    assert response.status_code == 502
    assert response.json() == {"detail": "Telegram rejected the destination"}


def test_send_message_unknown_channel(client: TestClient, comms_manager: MagicMock) -> None:
    comms_manager.send_message = AsyncMock(side_effect=ChannelNotFoundError("missing"))

    response = client.post("/api/comms/send", json={"channel_name": "missing", "content": "hello"})

    assert response.status_code == 404
    assert response.json() == {"detail": "Channel 'missing' not found or not active"}


def test_send_message_invalid_caller_input_is_400(
    client: TestClient, comms_manager: MagicMock
) -> None:
    detail = "Telegram callback_ttl_seconds must be between 1 and 3600 (got 86400)"
    comms_manager.send_message = AsyncMock(side_effect=ValueError(detail))

    response = client.post(
        "/api/comms/send",
        json={
            "channel_name": "telegram",
            "content": "Pick one",
            "metadata": {
                "inline_keyboard": [[{"text": "A", "value": "a"}]],
                "callback_ttl_seconds": 86400,
            },
        },
    )

    assert response.status_code == 400
    assert response.json() == {"detail": detail}


def test_list_channels(client: TestClient, comms_manager: MagicMock) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
        webhook_secret="$secret:COMMS_SLACK_WEBHOOK_SECRET_MYSLACK",
    )
    comms_manager.list_channels.return_value = [ch]

    response = client.get("/api/comms/channels")
    assert response.status_code == 200
    assert len(response.json()) == 1
    assert response.json()[0]["id"] == "ch1"
    assert "webhook_secret" not in response.json()[0]


def test_create_channel(client: TestClient, comms_manager: MagicMock) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={"foo": "bar"},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
        webhook_secret="$secret:COMMS_SLACK_WEBHOOK_SECRET_MYSLACK",
    )
    comms_manager.add_channel.return_value = ch

    response = client.post(
        "/api/comms/channels",
        json={"channel_type": "slack", "name": "myslack", "config": {"foo": "bar"}},
    )

    assert response.status_code == 200
    assert response.json()["id"] == "ch1"
    assert "webhook_secret" not in response.json()
    comms_manager.add_channel.assert_called_once()


def test_create_channel_reports_init_error(client: TestClient, comms_manager: MagicMock) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={"foo": "bar"},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.add_channel.return_value = ch
    comms_manager.channel_to_dict.return_value = {
        **asdict(ch),
        "active": False,
        "init_error": "bad token",
    }
    comms_manager.channel_to_dict.side_effect = None

    response = client.post(
        "/api/comms/channels",
        json={"channel_type": "slack", "name": "myslack", "config": {"foo": "bar"}},
    )

    assert response.status_code == 200
    assert response.json()["active"] is False
    assert response.json()["init_error"] == "bad token"


def test_update_channel(client: TestClient, comms_manager: MagicMock) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
        webhook_secret="$secret:COMMS_SLACK_WEBHOOK_SECRET_MYSLACK",
    )
    comms_manager.get_channel.return_value = ch
    comms_manager.update_channel.return_value = ch

    response = client.put(
        "/api/comms/channels/ch1",
        json={"name": "renamed-slack", "config": {"foo": "baz"}, "enabled": False},
    )

    assert response.status_code == 200
    assert response.json()["id"] == "ch1"
    assert "webhook_secret" not in response.json()
    comms_manager.update_channel.assert_called_once_with(ch, secrets=None)
    assert ch.config_json == {"foo": "baz"}
    assert ch.enabled is False
    assert ch.name == "renamed-slack"


def test_update_channel_preserves_secret_refs_when_editing_non_secret_config(
    client: TestClient, comms_manager: MagicMock
) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={
            "channel_id": "C123",
            "bot_token": "$secret:COMMS_SLACK_BOT_TOKEN_MYSLACK",
        },
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.get_channel.return_value = ch
    comms_manager.update_channel.return_value = ch

    response = client.put(
        "/api/comms/channels/ch1",
        json={"config": {"channel_id": "C999"}},
    )

    assert response.status_code == 200
    assert ch.config_json == {
        "channel_id": "C999",
        "bot_token": "$secret:COMMS_SLACK_BOT_TOKEN_MYSLACK",
    }
    comms_manager.update_channel.assert_called_once_with(ch, secrets=None)


def test_update_channel_forwards_secret_changes(
    client: TestClient, comms_manager: MagicMock
) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.get_channel.return_value = ch
    comms_manager.update_channel.return_value = ch

    response = client.put("/api/comms/channels/ch1", json={"secrets": {"bot_token": "new-token"}})

    assert response.status_code == 200
    comms_manager.update_channel.assert_called_once_with(ch, secrets={"bot_token": "new-token"})


def test_update_channel_partial_config_only(client: TestClient, comms_manager: MagicMock) -> None:
    """Test that partial updates (only config, not enabled) don't overwrite with None."""
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={"old": "value"},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.get_channel.return_value = ch
    comms_manager.update_channel.return_value = ch

    response = client.put("/api/comms/channels/ch1", json={"config": {"new": "config"}})

    assert response.status_code == 200
    assert ch.config_json == {"new": "config"}
    assert ch.enabled is True  # Not overwritten to None


def test_update_channel_partial_enabled_only(client: TestClient, comms_manager: MagicMock) -> None:
    """Test that partial updates (only enabled, not config) don't overwrite with None."""
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={"keep": "this"},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.get_channel.return_value = ch
    comms_manager.update_channel.return_value = ch

    response = client.put("/api/comms/channels/ch1", json={"enabled": False})

    assert response.status_code == 200
    assert ch.enabled is False
    assert ch.config_json == {"keep": "this"}  # Not overwritten to None


def test_update_channel_not_found(client: TestClient, comms_manager: MagicMock) -> None:
    comms_manager.get_channel.return_value = None

    response = client.put("/api/comms/channels/ch1", json={"enabled": False})
    assert response.status_code == 404


def test_remove_channel(client: TestClient, comms_manager: MagicMock) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.get_channel.return_value = ch

    response = client.delete("/api/comms/channels/ch1")
    assert response.status_code == 200
    assert response.json()["status"] == "ok"
    comms_manager.remove_channel.assert_called_once_with("myslack")


def test_get_channel_status(client: TestClient, comms_manager: MagicMock) -> None:
    ch = ChannelConfig(
        id="ch1",
        channel_type="slack",
        name="myslack",
        enabled=True,
        config_json={},
        created_at="2023-01-01T00:00:00Z",
        updated_at="2023-01-01T00:00:00Z",
    )
    comms_manager.get_channel.return_value = ch
    comms_manager.get_channel_status.return_value = {"name": "myslack", "status": "active"}

    response = client.get("/api/comms/channels/ch1/status")
    assert response.status_code == 200
    assert response.json()["status"] == "active"


def test_list_messages(client: TestClient, comms_manager: MagicMock) -> None:
    from datetime import UTC, datetime

    msg = CommsMessage(
        id="msg1",
        channel_id="ch1",
        direction="outbound",
        content="test",
        created_at=datetime(2023, 1, 1, tzinfo=UTC),
    )
    comms_manager.list_messages.return_value = [msg]

    response = client.get("/api/comms/messages?channel_id=ch1")
    assert response.status_code == 200
    data = response.json()
    assert len(data) == 1
    assert data[0]["id"] == "msg1"
    comms_manager.list_messages.assert_called_once_with(
        channel_id="ch1", session_id=None, direction=None, limit=50, offset=0
    )


def _attachment_pair(status: str = "sent") -> tuple[CommsMessage, CommsAttachment]:
    message = CommsMessage(
        id="msg-doc",
        channel_id="ch1",
        direction="outbound",
        content="errors.log new lines",
        content_type="attachment",
        status=status,
        error=None if status == "sent" else "sendDocument failed",
        created_at=datetime(2023, 1, 1, tzinfo=UTC),
    )
    attachment = CommsAttachment(
        id="att-1",
        message_id="msg-doc",
        filename="errors-new.txt",
        content_type="text/plain",
        size_bytes=5,
        machine_id="machine-1",
    )
    return message, attachment


def test_send_attachment_writes_content_to_temp_document(
    client: TestClient, comms_manager: MagicMock
) -> None:
    seen: dict[str, Any] = {}

    async def capture(channel_name: str, path: Path, **kwargs: Any) -> Any:
        seen["channel"] = channel_name
        seen["path"] = path
        seen["bytes"] = path.read_bytes()
        seen["kwargs"] = kwargs
        return _attachment_pair()

    comms_manager.send_attachment = AsyncMock(side_effect=capture)

    response = client.post(
        "/api/comms/attachment",
        json={
            "channel_name": "gobby-telegram",
            "filename": "errors-new.txt",
            "content": "boom ✓\n",
            "caption": "errors.log new lines",
        },
    )

    assert response.status_code == 200
    assert response.json()["attachment"]["filename"] == "errors-new.txt"
    assert seen["channel"] == "gobby-telegram"
    assert seen["bytes"] == "boom ✓\n".encode()
    assert seen["path"].name == "errors-new.txt"
    assert not seen["path"].exists()
    assert seen["kwargs"] == {
        "filename": "errors-new.txt",
        "content_type": "text/plain",
        "content": "errors.log new lines",
    }


@pytest.mark.parametrize(
    "filename",
    ["../etc/passwd", "a/b.txt", ".hidden.txt", "", "x" * 61 + ".txt", "payload.sh", "notes"],
)
def test_send_attachment_rejects_non_bare_filename(
    client: TestClient, comms_manager: MagicMock, filename: str
) -> None:
    comms_manager.send_attachment = AsyncMock()

    response = client.post(
        "/api/comms/attachment",
        json={"channel_name": "gobby-telegram", "filename": filename, "content": "x"},
    )

    assert response.status_code == 400
    comms_manager.send_attachment.assert_not_awaited()


def test_send_attachment_rejects_content_over_cap(
    client: TestClient, comms_manager: MagicMock
) -> None:
    comms_manager.send_attachment = AsyncMock()

    response = client.post(
        "/api/comms/attachment",
        json={
            "channel_name": "gobby-telegram",
            "filename": "errors-new.txt",
            "content": "x" * (MAX_LOG_ATTACHMENT_BYTES + 1),
        },
    )

    assert response.status_code == 413
    comms_manager.send_attachment.assert_not_awaited()


def test_send_attachment_unknown_channel_is_404(
    client: TestClient, comms_manager: MagicMock
) -> None:
    comms_manager.send_attachment = AsyncMock(side_effect=ChannelNotFoundError("missing"))

    response = client.post(
        "/api/comms/attachment",
        json={"channel_name": "missing", "filename": "errors-new.txt", "content": "x"},
    )

    assert response.status_code == 404
    assert response.json() == {"detail": "Channel 'missing' not found or not active"}


def test_send_attachment_reports_adapter_failure(
    client: TestClient, comms_manager: MagicMock
) -> None:
    comms_manager.send_attachment = AsyncMock(return_value=_attachment_pair(status="failed"))

    response = client.post(
        "/api/comms/attachment",
        json={"channel_name": "gobby-telegram", "filename": "errors-new.txt", "content": "x"},
    )

    assert response.status_code == 502
    assert response.json() == {"detail": "sendDocument failed"}


def test_send_attachment_cap_is_the_configured_attachment_max_bytes(
    comms_manager: MagicMock, temp_db: HubDatabase
) -> None:
    """`communications.attachment_max_bytes` defaults to 65536, and the route enforces the
    configured value: one byte over it answers 413 naming it, and exactly the cap passes."""
    assert CommunicationsConfig().model_dump().get("attachment_max_bytes") == 65536

    config = DaemonConfig()
    config.communications = CommunicationsConfig.model_validate(
        {"enabled": True, "attachment_max_bytes": 16}
    )
    srv = create_http_server(config=config, database=temp_db)
    srv.services.communications_manager = comms_manager
    comms_manager.send_attachment = AsyncMock(return_value=_attachment_pair())
    client = TestClient(srv.app)

    over = client.post(
        "/api/comms/attachment",
        json={"channel_name": "gobby-telegram", "filename": "errors-new.txt", "content": "x" * 17},
    )
    assert over.status_code == 413
    assert over.json() == {"detail": "content exceeds 16 bytes"}
    comms_manager.send_attachment.assert_not_awaited()

    exact = client.post(
        "/api/comms/attachment",
        json={"channel_name": "gobby-telegram", "filename": "errors-new.txt", "content": "x" * 16},
    )
    assert exact.status_code == 200
    comms_manager.send_attachment.assert_awaited_once()


@pytest.mark.parametrize(
    ("cap", "size", "status"),
    [
        (32 * 1024 * 1024, 17 * 1024 * 1024, 200),
        (32 * 1024 * 1024, 32 * 1024 * 1024 + 1, 413),
        (65536, 17 * 1024 * 1024, 413),
    ],
)
def test_send_attachment_bodies_past_sixteen_mib_follow_the_configured_cap(
    comms_manager: MagicMock, temp_db: HubDatabase, cap: int, size: int, status: int
) -> None:
    """Only the configured cap bounds the content: the native route answers these the same."""
    config = DaemonConfig()
    config.communications = CommunicationsConfig.model_validate(
        {"enabled": True, "attachment_max_bytes": cap}
    )
    srv = create_http_server(config=config, database=temp_db)
    srv.services.communications_manager = comms_manager
    comms_manager.send_attachment = AsyncMock(return_value=_attachment_pair())

    response = TestClient(srv.app).post(
        "/api/comms/attachment",
        json={"channel_name": "gobby-telegram", "filename": "a.txt", "content": "x" * size},
    )

    assert response.status_code == status
    if status == 413:
        assert response.json() == {"detail": f"content exceeds {cap} bytes"}
    assert comms_manager.send_attachment.await_count == (1 if status == 200 else 0)
