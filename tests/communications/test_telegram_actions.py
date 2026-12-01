from __future__ import annotations

import json
from collections.abc import Mapping
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.communications.models import ChannelConfig, CommsMessage
from gobby.communications.telegram_actions import TelegramActionController
from gobby.sessions.mailbox import MailboxSendResult
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.session_models import Session
from gobby.storage.sessions import SessionManager
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.agent_definitions import seed_seat

pytestmark = pytest.mark.asyncio

NOW = datetime(2026, 7, 30, 20, 0, tzinfo=UTC)
SESSION_ID = "11111111-1111-4111-8111-111111111111"
PROJECT_ID = "22222222-2222-4222-8222-222222222222"


def _channel() -> ChannelConfig:
    return ChannelConfig(
        id="33333333-3333-4333-8333-333333333333",
        channel_type="telegram",
        name="telegram-main",
        enabled=True,
        config_json={"allow_from": ["42"]},
        created_at=NOW,
        updated_at=NOW,
    )


def _message(
    *,
    content: str,
    content_type: str = "text",
    metadata: dict[str, object] | None = None,
    session_id: str = SESSION_ID,
) -> CommsMessage:
    return CommsMessage(
        id=f"message-{content_type}-{content}",
        channel_id=_channel().id,
        direction="inbound",
        content=content,
        content_type=content_type,
        platform_message_id=f"platform-{content_type}-{content}",
        session_id=session_id,
        identity_id="stored-identity",
        metadata_json={
            "chat_id": "chat-1",
            "conversation_type": "private",
            "external_user_id": "42",
            **(metadata or {}),
        },
        created_at=NOW,
    )


def _source_message() -> CommsMessage:
    return CommsMessage(
        id="source-message",
        channel_id=_channel().id,
        direction="outbound",
        content="Index docs - Paused",
        platform_message_id="900",
        session_id=SESSION_ID,
        metadata_json={
            "platform_destination": "chat-1",
        },
        created_at=NOW,
    )


def _controller() -> tuple[TelegramActionController, MagicMock, MagicMock, MagicMock]:
    channel = _channel()
    manager = MagicMock()
    manager.get_channel_by_name.return_value = channel
    manager.admit_inbound_message = AsyncMock(return_value=True)
    manager.send_message = AsyncMock(return_value=[])
    manager.store.get_message_by_platform_id.return_value = _source_message()
    session_manager = MagicMock()
    session_manager.get.return_value = SimpleNamespace(
        id=SESSION_ID,
        status="paused",
        project_id=PROJECT_ID,
    )
    mailbox = MagicMock()
    mailbox.send = AsyncMock(return_value=MailboxSendResult(wake_results=[]))
    return (
        TelegramActionController(
            manager,
            session_manager,
            mailbox,
        ),
        manager,
        session_manager,
        mailbox,
    )


def _seat_labels(manager: MagicMock, labels: Mapping[str, str]) -> None:
    """Supply the seat label the manager derives from each session's definition."""
    manager.session_seat_label.side_effect = lambda session_id: labels.get(session_id)


@pytest.mark.parametrize(
    "content_type,metadata",
    [
        ("text", {"reply_to_message_id": "ordinary-post"}),
        ("callback", {"callback_value": "approved", "callback_session_id": SESSION_ID}),
        ("text", {}),
    ],
)
async def test_live_session_inbound_uses_mailbox_without_responder_event(
    content_type: str, metadata: dict[str, object]
) -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(id=SESSION_ID, status="active", source="claude")
    manager.store.get_message_by_platform_id.return_value = (
        CommsMessage(
            id="ordinary-post",
            channel_id=_channel().id,
            direction="outbound",
            content="Original post",
            metadata_json={"platform_destination": "chat-1"},
            created_at=NOW,
        )
        if "reply_to_message_id" in metadata
        else None
    )
    message = _message(content="answer", content_type=content_type, metadata=metadata)

    assert await controller.handle(_channel().name, message) is True

    mailbox.send.assert_awaited_once()
    delivery = mailbox.send.await_args.kwargs
    assert delivery["target_id"] == SESSION_ID
    assert delivery["wake"] is True
    assert delivery["metadata"]["channel"] == _channel().name
    assert delivery["metadata"]["sender"] == "42"
    assert delivery["metadata"]["reply_to_message_id"] == metadata.get("reply_to_message_id")
    assert delivery["metadata"]["replied_to_post"] == (
        "Original post" if "reply_to_message_id" in metadata else None
    )
    assert delivery["metadata"]["callback_data"] == metadata.get("callback_value")
    manager.send_message.assert_not_awaited()


async def test_button_tap_addressed_by_hash_ref_reaches_the_live_session() -> None:
    """session_id #N is the ref Josh passes. The tap still reaches that live session."""
    controller, _manager, sessions, mailbox = _controller()
    live = SimpleNamespace(id=SESSION_ID, status="active", source="claude")
    sessions.resolve_session_reference.return_value = SESSION_ID

    def _get(session_id: str) -> SimpleNamespace | None:
        return live if session_id == SESSION_ID else None

    sessions.get.side_effect = _get
    message = _message(
        content="ship",
        content_type="callback",
        session_id="#14069",
        metadata={
            "callback_value": "ship",
            "callback_session_id": "#14069",
            "callback_project_id": PROJECT_ID,
        },
    )

    assert await controller.handle(_channel().name, message) is True

    sessions.resolve_session_reference.assert_called_once_with("#14069", PROJECT_ID)
    mailbox.send.assert_awaited_once()
    assert mailbox.send.await_args.kwargs["target_id"] == SESSION_ID
    assert mailbox.send.await_args.kwargs["content"] == "ship"


@pytest.mark.parametrize(
    ("filename", "content_type", "media_type"),
    [
        pytest.param("notes.txt", "text/plain", "document", id="document"),
        pytest.param("photo.jpg", "image/jpeg", "photo", id="photo"),
    ],
)
async def test_inbound_attachment_reaches_the_live_session_with_its_file(
    filename: str, content_type: str, media_type: str
) -> None:
    """A photo or document is stored on disk. The live session gets that path."""
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(id=SESSION_ID, status="active", source="claude")
    manager.store.list_attachments.return_value = [
        SimpleNamespace(
            filename=filename,
            content_type=content_type,
            local_path=f"/files/{filename}",
        )
    ]
    message = _message(
        content="see this",
        content_type="attachment",
        metadata={"telegram_attachment": {"file_id": "file-1", "media_type": media_type}},
    )

    assert await controller.handle(_channel().name, message) is True

    manager.store.list_attachments.assert_called_once_with(message.id)
    delivery = mailbox.send.await_args.kwargs
    assert delivery["target_id"] == SESSION_ID
    assert delivery["content"] == "see this"
    assert delivery["metadata"]["attachments"] == [
        {
            "filename": filename,
            "content_type": content_type,
            "local_path": f"/files/{filename}",
        }
    ]


async def test_comms_session_inbound_remains_for_responder() -> None:
    controller, _, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(id=SESSION_ID, status="active", source="comms")

    assert await controller.handle(_channel().name, _message(content="plain")) is False
    mailbox.send.assert_not_awaited()


@pytest.mark.parametrize(
    "reason",
    ["debounced", "composer_occupied", "composer_unconfirmed", "paused", "awaiting_approval"],
)
async def test_attached_dm_queued_wake_does_not_send_operator_notice(reason: str) -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(
        id=SESSION_ID, seq_num=7, status="paused", source="claude"
    )
    mailbox.send.return_value = MailboxSendResult(
        wake_results=[{"session_id": SESSION_ID, "delivered": False, "skipped": reason}]
    )
    message = _message(content="Status?", metadata={"session_route": "attached"})

    assert await controller.handle(_channel().name, message) is True

    mailbox.send.assert_awaited_once()
    assert mailbox.send.await_args.kwargs["content"] == "Status?"
    assert mailbox.send.await_args.kwargs["wake"] is True
    manager.send_message.assert_not_awaited()


_EXPIRED_REPLY = "Session #7 is no longer active; this message was not delivered to it."


@pytest.mark.parametrize("route", ["attached", "reply", "callback"])
async def test_attached_operator_dm_marks_shared_comms_wake_policy(route: str) -> None:
    controller, manager, _sessions, mailbox = _controller()
    _sessions.get.return_value.source = "claude"
    manager.resolve_operator_conversation.return_value = {
        "conversation_id": "dm:chat-1",
        "session_id": SESSION_ID,
        "identity_id": "stored-identity",
    }
    assert (
        await controller.handle(
            _channel().name, _message(content="Status?", metadata={"session_route": route})
        )
        is True
    )
    assert mailbox.send.await_args.kwargs.get("replace_composer") is True


async def test_active_turn_comms_queue_is_silent() -> None:
    controller, manager, _sessions, mailbox = _controller()
    _sessions.get.return_value.source = "claude"
    mailbox.send.return_value = MailboxSendResult(
        wake_results=[{"session_id": SESSION_ID, "delivered": False, "skipped": "session_active"}]
    )
    assert await controller.handle(_channel().name, _message(content="Status?")) is True
    manager.send_message.assert_not_awaited()


@pytest.mark.parametrize("field", ["identity_id", "session_id", "conversation_id"])
async def test_other_sender_or_attachment_cannot_request_composer_replacement(field: str) -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value.source = "claude"
    operator = {
        "conversation_id": "dm:chat-1",
        "session_id": SESSION_ID,
        "identity_id": "stored-identity",
    }
    operator[field] = "another-recipient"
    manager.resolve_operator_conversation.return_value = operator

    assert await controller.handle(_channel().name, _message(content="Status?")) is True

    assert mailbox.send.await_args.kwargs.get("replace_composer") is False


@pytest.mark.parametrize("route", ["reply", "attached", "callback"])
async def test_explicit_route_to_an_expired_session_says_so_instead_of_the_responder(
    route: str,
) -> None:
    """A message aimed at one session never silently reaches the responder instead (#23292)."""
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(
        id=SESSION_ID, seq_num=7, status="expired", source="claude"
    )
    manager.responder.will_respond.return_value = True

    message = _message(content="still there?", metadata={"session_route": route})
    assert await controller.handle(_channel().name, message) is True

    manager.send_message.assert_awaited_once()
    assert manager.send_message.await_args.args[1] == _EXPIRED_REPLY
    assert manager.send_message.await_args.kwargs["session_id"] is None
    mailbox.send.assert_not_awaited()


async def test_identity_route_to_an_expired_session_falls_through_to_the_responder() -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(
        id=SESSION_ID, seq_num=7, status="expired", source="claude"
    )
    manager.responder.will_respond.return_value = True

    assert await controller.handle(_channel().name, _message(content="hello")) is False

    manager.send_message.assert_not_awaited()
    mailbox.send.assert_not_awaited()


async def test_identity_route_to_an_expired_session_says_so_when_no_responder_turn_runs() -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(
        id=SESSION_ID, seq_num=7, status="expired", source="claude"
    )
    manager.responder.will_respond.return_value = False
    message = _message(content="hello")

    assert await controller.handle(_channel().name, message) is True

    manager.responder.will_respond.assert_called_once_with(message)
    manager.send_message.assert_awaited_once()
    assert manager.send_message.await_args.args[1] == _EXPIRED_REPLY
    mailbox.send.assert_not_awaited()


async def test_reaction_on_an_expired_session_gets_no_reply() -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(
        id=SESSION_ID, seq_num=7, status="expired", source="claude"
    )
    manager.responder.will_respond.return_value = False
    message = _message(content="👍", content_type="reaction", metadata={"session_route": "reply"})

    assert await controller.handle(_channel().name, message) is False

    manager.send_message.assert_not_awaited()
    mailbox.send.assert_not_awaited()


async def test_mailbox_failure_cannot_start_responder_turn() -> None:
    controller, manager, sessions, mailbox = _controller()
    sessions.get.return_value = SimpleNamespace(id=SESSION_ID, status="active", source="codex")
    mailbox.send.side_effect = RuntimeError("mailbox unavailable")

    assert await controller.handle(_channel().name, _message(content="reply")) is True
    manager.send_message.assert_awaited_once()
    assert "send your message again" in manager.send_message.await_args.args[1]


async def test_agent_command_lists_live_agents_and_marks_current_target() -> None:
    controller, manager, sessions, _ = _controller()
    other_id = "44444444-4444-4444-8444-444444444444"
    sessions.list.return_value = [
        SimpleNamespace(id=SESSION_ID, status="active", source="claude"),
        SimpleNamespace(id=other_id, status="paused", source="codex"),
    ]
    _seat_labels(manager, {SESSION_ID: "Alpha Seat", other_id: "Lane Bravo"})
    manager.attached_session.return_value = SESSION_ID

    consumed = await controller.handle(_channel().name, _message(content="/agent"))

    assert consumed is True
    menu = manager.send_message.await_args
    keyboard = menu.kwargs["metadata"]["inline_keyboard"]
    assert [button["text"] for row in keyboard for button in row] == [
        "✓ Alpha Seat",
        "Lane Bravo",
    ]
    assert all("#" not in button["text"] for row in keyboard for button in row)
    assert menu.kwargs["metadata"]["callback_action"] == "agent_target"
    assert menu.kwargs["session_id"] is None


async def test_agent_menu_fits_ten_agents_without_next_button() -> None:
    controller, manager, sessions, _ = _controller()
    agents = [
        SimpleNamespace(
            id=f"00000000-0000-4000-8000-{index:012d}",
            status="active",
            source="codex",
        )
        for index in range(10)
    ]
    sessions.list.return_value = agents
    _seat_labels(manager, {agent.id: f"Agent {index}" for index, agent in enumerate(agents)})
    manager.attached_session.return_value = agents[0].id

    await controller.handle(_channel().name, _message(content="/agent list"))

    keyboard = manager.send_message.await_args.kwargs["metadata"]["inline_keyboard"]
    assert len(keyboard) == 5
    assert all(len(row) == 2 for row in keyboard)
    assert keyboard[0][0]["text"] == "✓ Agent 0"
    assert all(button["text"] not in {"Next", "Previous"} for row in keyboard for button in row)


async def test_agent_menu_shortens_and_disambiguates_duplicate_titles() -> None:
    controller, manager, sessions, _ = _controller()
    label = "A very long Telegram agent label " * 4
    other_id = "44444444-4444-4444-8444-444444444444"
    sessions.list.return_value = [
        SimpleNamespace(id=SESSION_ID, seq_num=12, status="active", source="codex"),
        SimpleNamespace(id=other_id, seq_num=13, status="active", source="codex"),
    ]
    _seat_labels(manager, {SESSION_ID: label, other_id: label})

    await controller.handle(_channel().name, _message(content="/agent"))

    keyboard = manager.send_message.await_args.kwargs["metadata"]["inline_keyboard"]
    labels = [button["text"] for row in keyboard for button in row]
    assert labels[0] != labels[1]
    assert labels[0].endswith("#12")
    assert labels[1].endswith("#13")
    assert all(len(label) <= 48 for label in labels)


async def test_agent_command_lists_a_real_clear_successor(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    sessions = SessionManager(temp_db)
    predecessor = sessions.register(
        external_id="telegram-clear-predecessor",
        machine_id=None,
        source="codex",
        project_id=sample_project["id"],
    )
    successor = sessions.register(
        external_id="telegram-clear-successor",
        machine_id=None,
        source="codex",
        project_id=sample_project["id"],
        parent_session_id=predecessor.id,
        agent_depth=0,
    )
    controller, manager, _, _ = _controller()
    controller._session_manager = sessions
    _seat_labels(manager, {successor.id: "Lane 4"})
    manager.attached_session.return_value = successor.id

    await controller.handle(_channel().name, _message(content="/agent"))

    labels = [
        button["text"]
        for row in manager.send_message.await_args.kwargs["metadata"]["inline_keyboard"]
        for button in row
    ]
    assert "✓ Lane 4" in labels


def _spawned_seat(
    sessions: SessionManager, project_id: str, external_id: str, definition: str, title: str
) -> Session:
    seat = sessions.register(external_id, None, "codex", project_id, agent_depth=1)
    spawner = sessions.register(f"{external_id}-spawner", None, "codex", project_id)
    run = LocalAgentRunManager(sessions.db).create(
        parent_session_id=spawner.id,
        child_session_id=seat.id,
        provider="codex",
        prompt=title,
    )
    sessions.update_terminal_pickup_metadata(seat.id, agent_run_id=run.id)
    SessionVariableManager(sessions.db).set_variable(seat.id, "_agent_type", definition)
    return seat


async def test_agent_menu_follows_the_definition_grant_for_spawned_seats(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    seed_seat(temp_db, "granted-inbox", capabilities=["auto_attach_operator_conversations"])
    seed_seat(temp_db, "plain-worker", capabilities=[])
    sessions = SessionManager(temp_db)
    project_id = sample_project["id"]
    top_level = sessions.register("menu-top-level", None, "codex", project_id)
    granted = _spawned_seat(sessions, project_id, "menu-granted", "granted-inbox", "Granted seat")
    plain = _spawned_seat(sessions, project_id, "menu-plain", "plain-worker", "Plain worker")
    controller, manager, _, _ = _controller()
    controller._session_manager = sessions
    _seat_labels(
        manager,
        {
            top_level.id: "Top level terminal",
            granted.id: "Granted seat",
            plain.id: "Plain worker",
        },
    )

    await controller.handle(_channel().name, _message(content="/agent"))

    labels = [
        button["text"]
        for row in manager.send_message.await_args.kwargs["metadata"]["inline_keyboard"]
        for button in row
    ]
    assert "Top level terminal" in labels
    assert "Granted seat" in labels
    assert "Plain worker" not in labels


@pytest.mark.parametrize("granted", [True, False])
async def test_agent_button_follows_the_definition_grant_for_spawned_seats(
    temp_db: HubDatabase, sample_project: dict[str, Any], granted: bool
) -> None:
    definition = "granted-inbox" if granted else "plain-worker"
    seed_seat(
        temp_db,
        definition,
        capabilities=["auto_attach_operator_conversations"] if granted else [],
    )
    sessions = SessionManager(temp_db)
    target = _spawned_seat(sessions, sample_project["id"], "button-seat", definition, "Button seat")
    controller, manager, _, _ = _controller()
    controller._session_manager = sessions
    manager.edit_message = AsyncMock()
    source = _source_message()
    source.metadata_json.update(
        {"callback_action": "agent_target", "agent_channel_id": _channel().id}
    )
    manager.store.get_message_by_platform_id.return_value = source
    callback = _message(
        content="select",
        content_type="callback",
        metadata={
            "callback_action": "agent_target",
            "callback_source_message_id": "900",
            "callback_value": json.dumps(
                {"op": "set", "channel_id": _channel().id, "session_id": target.id}
            ),
        },
    )

    consumed = await controller.handle(_channel().name, callback)

    assert consumed is True
    if granted:
        manager.switch_conversation.assert_called_once_with(_channel().name, "dm:chat-1", target.id)
    else:
        manager.switch_conversation.assert_not_called()
        manager.send_message.assert_awaited_once_with(
            _channel().name,
            "This agent is no longer running.",
            session_id=None,
            metadata={"platform_destination": "chat-1"},
        )


async def test_agent_command_is_published_in_telegram_menu() -> None:
    from gobby.communications.commands import telegram_bot_commands

    commands = {item["command"] for item in telegram_bot_commands()}
    assert "agent" in commands
    assert "subscriptions" not in commands


async def test_agent_command_reports_when_no_agents_are_running() -> None:
    controller, manager, sessions, _ = _controller()
    sessions.list.return_value = []
    manager.attached_session.return_value = None

    await controller.handle(_channel().name, _message(content="/agent"))

    assert manager.send_message.await_args.args[1] == "No agents are running."
    assert manager.send_message.await_args.kwargs["metadata"]["inline_keyboard"] == []


async def test_agent_command_rejects_wildcard_only_sender_allowlist() -> None:
    controller, manager, _, _ = _controller()
    channel = _channel()
    channel.config_json["allow_from"] = ["*"]
    manager.get_channel_by_name.return_value = channel

    await controller.handle(channel.name, _message(content="/agent"))

    assert "authorized private chat" in manager.send_message.await_args.args[1]
    assert "inline_keyboard" not in manager.send_message.await_args.kwargs["metadata"]
    assert manager.send_message.await_args.kwargs["session_id"] is None


async def test_agent_button_switches_the_chat_target() -> None:
    controller, manager, sessions, _ = _controller()
    manager.edit_message = AsyncMock()
    target_id = "44444444-4444-4444-8444-444444444444"
    sessions.get.side_effect = lambda session_id: SimpleNamespace(
        id=session_id, status="active", source="codex"
    )
    sessions.list.return_value = [SimpleNamespace(id=target_id, status="active", source="codex")]
    _seat_labels(manager, {target_id: "Lane Bravo"})
    manager.attached_session.return_value = target_id
    source = _source_message()
    source.metadata_json.update(
        {"callback_action": "agent_target", "agent_channel_id": _channel().id}
    )
    manager.store.get_message_by_platform_id.return_value = source
    callback = _message(
        content="select",
        content_type="callback",
        metadata={
            "callback_action": "agent_target",
            "callback_source_message_id": "900",
            "callback_value": json.dumps(
                {"op": "set", "channel_id": _channel().id, "session_id": target_id}
            ),
        },
    )

    consumed = await controller.handle(_channel().name, callback)

    assert consumed is True
    manager.switch_conversation.assert_called_once_with(_channel().name, "dm:chat-1", target_id)
    manager.send_message.assert_awaited_once_with(
        _channel().name,
        "Active agent: Lane Bravo",
        session_id=None,
        metadata={"platform_destination": "chat-1"},
    )
    manager.edit_message.assert_awaited_once_with(
        _channel().name,
        "900",
        "Active agent: Lane Bravo\nChoose an agent:",
        "chat-1",
        inline_keyboard=[
            [
                {
                    "text": "✓ Lane Bravo",
                    "value": json.dumps(
                        {
                            "op": "set",
                            "channel_id": _channel().id,
                            "session_id": target_id,
                            "page": 0,
                        }
                    ),
                }
            ]
        ],
    )


async def test_agent_switch_sends_fresh_menu_when_edit_fails() -> None:
    controller, manager, sessions, _ = _controller()
    manager.edit_message = AsyncMock(side_effect=RuntimeError("edit failed"))
    target_id = "44444444-4444-4444-8444-444444444444"
    target = SimpleNamespace(id=target_id, status="active", source="codex")
    sessions.get.return_value = target
    sessions.list.return_value = [target]
    _seat_labels(manager, {target_id: "Lane Bravo"})
    manager.attached_session.return_value = target_id
    source = _source_message()
    source.metadata_json.update(
        {"callback_action": "agent_target", "agent_channel_id": _channel().id}
    )
    manager.store.get_message_by_platform_id.return_value = source
    callback = _message(
        content="select",
        content_type="callback",
        metadata={
            "callback_action": "agent_target",
            "callback_source_message_id": "900",
            "callback_value": json.dumps(
                {"op": "set", "channel_id": _channel().id, "session_id": target_id}
            ),
        },
    )

    await controller.handle(_channel().name, callback)

    assert manager.send_message.await_count == 2
    assert "inline_keyboard" in manager.send_message.await_args_list[0].kwargs["metadata"]
    assert "Active agent: Lane Bravo" in manager.send_message.await_args_list[1].args[1]
    assert "new menu" in manager.send_message.await_args_list[1].args[1]


async def test_agent_button_rejects_wildcard_only_sender_allowlist() -> None:
    controller, manager, _, _ = _controller()
    channel = _channel()
    channel.config_json["allow_from"] = ["*"]
    manager.get_channel_by_name.return_value = channel
    callback = _message(
        content="select",
        content_type="callback",
        metadata={"callback_action": "agent_target"},
    )

    assert await controller.handle(channel.name, callback)

    manager.switch_conversation.assert_not_called()
    assert "authorized private chat" in manager.send_message.await_args.args[1]
    assert manager.send_message.await_args.kwargs["session_id"] is None
