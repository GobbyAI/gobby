"""Adapter sends cross the worker boundary as one op with a tagged outcome."""

from __future__ import annotations

import json
from collections.abc import Awaitable, Callable
from dataclasses import asdict
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any

import pytest

from gobby.communications.models import ChannelNotFoundError, CommsMessage
from gobby.worker.encode import encode_value
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.phase_ids import InitPhase

pytestmark = pytest.mark.unit

Request = Callable[[str, dict[str, object]], Awaitable[dict[str, Any]]]

CHANNEL = "synthetic-channel-4829"
SESSION = "48290000-0000-4000-8000-000000000001"


def _message(status: str = "sent", error: str | None = None) -> CommsMessage:
    return CommsMessage(
        id="48290000-0000-4000-8000-000000000002",
        channel_id="48290000-0000-4000-8000-000000000003",
        direction="outbound",
        content="hello",
        created_at=datetime(2026, 12, 17, 22, 0, tzinfo=UTC),
        platform_message_id="platform-1",
        session_id=SESSION,
        status=status,
        error=error,
        metadata_json={"thread_id": "t-1"},
    )


class FakeManager:
    """Records each manager call and answers or raises what the test sets."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, object]]] = []
        self.answer: CommsMessage | Exception = _message()

    def _reply(self) -> CommsMessage:
        if isinstance(self.answer, Exception):
            raise self.answer
        return self.answer

    async def send_message(
        self,
        channel_name: str,
        content: str,
        session_id: str | None = None,
        metadata: dict[str, Any] | None = None,
    ) -> CommsMessage:
        self.calls.append(
            (
                "send_message",
                {
                    "channel_name": channel_name,
                    "content": content,
                    "session_id": session_id,
                    "metadata": metadata,
                },
            )
        )
        return self._reply()

    async def send_proactive(
        self,
        channel_name: str,
        conversation_id: str,
        content: str,
        content_type: str = "text",
    ) -> CommsMessage:
        self.calls.append(
            (
                "send_proactive",
                {
                    "channel_name": channel_name,
                    "conversation_id": conversation_id,
                    "content": content,
                    "content_type": content_type,
                },
            )
        )
        return self._reply()


async def _worker(runner: object) -> Request:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        return runner

    credential = "synthetic-worker-credential"
    facade = WorkerFacade(credential=credential, create=create)
    sequence = 0

    async def request(command: str, body: dict[str, object]) -> dict[str, Any]:
        nonlocal sequence
        sequence += 1
        envelope = json.dumps(
            {
                "protocol_version": 1,
                "generation": 1,
                "operation_id": f"1:{sequence}",
                "command": command,
                "body": body,
            }
        ).encode()
        reply: dict[str, Any] = json.loads(await facade.handle(envelope))
        return reply

    assert "result" in await request("handshake", {"credential": credential})
    for phase in InitPhase:
        reply = await request("initialize", {"phase": phase.value})
        assert reply.get("result", {}).get("status") == "ready", reply
    return request


def _send(**overrides: object) -> dict[str, object]:
    params: dict[str, object] = {
        "mode": "message",
        "channel_name": CHANNEL,
        "content": "hello",
        "session_id": None,
        "metadata": None,
        "conversation_id": None,
        "content_type": None,
    }
    params.update(overrides)
    return {"op": "communications.send", "params": params}


def _wire(message: CommsMessage) -> object:
    return encode_value(asdict(message))


@pytest.mark.asyncio
async def test_message_mode_calls_send_message_and_tags_the_status() -> None:
    manager = FakeManager()
    request = await _worker(SimpleNamespace(communications_manager=manager))
    metadata = {"thread_id": "t-1", "content_type": "markdown"}

    sent = await request("invoke", _send(session_id=SESSION, metadata=metadata))
    assert sent.get("result") == {
        "outcome": "sent",
        "message": _wire(_message()),
        "error": None,
        "error_type": None,
    }, sent

    manager.answer = _message("failed", "platform refused")
    failed = await request("invoke", _send())
    assert failed.get("result") == {
        "outcome": "failed",
        "message": _wire(_message("failed", "platform refused")),
        "error": "platform refused",
        "error_type": None,
    }, failed

    assert manager.calls == [
        (
            "send_message",
            {
                "channel_name": CHANNEL,
                "content": "hello",
                "session_id": SESSION,
                "metadata": metadata,
            },
        ),
        (
            "send_message",
            {"channel_name": CHANNEL, "content": "hello", "session_id": None, "metadata": None},
        ),
    ]


@pytest.mark.asyncio
async def test_proactive_mode_calls_send_proactive() -> None:
    manager = FakeManager()
    request = await _worker(SimpleNamespace(communications_manager=manager))

    typed = await request(
        "invoke",
        _send(mode="proactive", conversation_id="conversation-1", content_type="markdown"),
    )
    assert typed.get("result", {}).get("outcome") == "sent", typed
    plain = await request("invoke", _send(mode="proactive", conversation_id="conversation-1"))
    assert plain.get("result", {}).get("outcome") == "sent", plain

    assert manager.calls == [
        (
            "send_proactive",
            {
                "channel_name": CHANNEL,
                "conversation_id": "conversation-1",
                "content": "hello",
                "content_type": "markdown",
            },
        ),
        (
            "send_proactive",
            {
                "channel_name": CHANNEL,
                "conversation_id": "conversation-1",
                "content": "hello",
                "content_type": "text",
            },
        ),
    ]


@pytest.mark.asyncio
async def test_value_errors_become_tagged_refusals() -> None:
    manager = FakeManager()
    request = await _worker(SimpleNamespace(communications_manager=manager))

    manager.answer = ChannelNotFoundError(CHANNEL)
    missing = await request("invoke", _send())
    assert missing.get("result") == {
        "outcome": "not_found",
        "message": None,
        "error": f"Channel {CHANNEL!r} not found or not active",
        "error_type": "ChannelNotFoundError",
    }, missing

    manager.answer = ValueError("session_id must identify the caller")
    invalid = await request("invoke", _send(session_id=SESSION))
    assert invalid.get("result") == {
        "outcome": "invalid",
        "message": None,
        "error": "session_id must identify the caller",
        "error_type": "ValueError",
    }, invalid


@pytest.mark.asyncio
async def test_other_faults_fail_the_op_with_their_text() -> None:
    manager = FakeManager()
    manager.answer = RuntimeError("synthetic owner fault 4829")
    request = await _worker(SimpleNamespace(communications_manager=manager))

    reply = await request("invoke", _send())
    error = reply.get("error", {})
    assert error.get("code") == "op_failed", reply
    assert "synthetic owner fault 4829" in error.get("message", ""), reply


@pytest.mark.asyncio
async def test_without_a_manager_the_send_is_unavailable() -> None:
    request = await _worker(SimpleNamespace(communications_manager=None))

    reply = await request("invoke", _send())
    assert reply.get("result") == {
        "outcome": "unavailable",
        "message": None,
        "error": None,
        "error_type": None,
    }, reply


@pytest.mark.asyncio
async def test_any_other_mode_is_refused_before_the_manager() -> None:
    manager = FakeManager()
    request = await _worker(SimpleNamespace(communications_manager=manager))

    for mode in ("attachment", "MESSAGE", ""):
        reply = await request("invoke", _send(mode=mode))
        assert reply.get("error", {}).get("code") == "invalid_request", reply
    missing = await request("invoke", _send(mode="proactive"))
    assert missing.get("result", {}).get("outcome") == "invalid", missing
    assert manager.calls == []
