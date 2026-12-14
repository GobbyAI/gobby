"""Transcript mirror worker calls resolve the facade's current owner."""

from __future__ import annotations

import json
from types import SimpleNamespace
from typing import cast

import pytest

from gobby.communications import transcript_order
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import owner_scope, phase_scope
from gobby.worker.phase_ids import InitPhase

pytestmark = pytest.mark.unit


@pytest.mark.asyncio
async def test_mirror_worker_ops_bind_current_owner_and_preserve_call_shape(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[tuple[object, ...]] = []

    class Manager:
        async def mirror_session_message(
            self,
            session_id: str,
            message_id: str,
            content: str,
            metadata: dict[str, object] | None = None,
        ) -> None:
            calls.append(("mirror", self, session_id, message_id, content, metadata))

        async def retry_transcript_deliveries(self, session_id: str) -> None:
            calls.append(("retry", self, session_id))

        def transcript_mirror_start_offset(self, session_id: str) -> int:
            calls.append(("floor", self, session_id))
            return 41

        def get_transcript_delivery(self, session_id: str, message_id: str) -> object | None:
            calls.append(("lookup", self, session_id, message_id))
            # A falsey row proves the contract checks presence.
            return {} if message_id == "turn" else None

    async def hold_transcript_message(
        manager: Manager,
        session_id: str,
        message_id: str,
        content: str,
        metadata: dict[str, object],
    ) -> None:
        calls.append(("hold", manager, session_id, message_id, content, metadata))

    monkeypatch.setattr(transcript_order, "hold_transcript_message", hold_transcript_message)
    manager = Manager()
    runner = SimpleNamespace(communications_manager=manager)
    unrelated = SimpleNamespace(communications_manager=Manager())

    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        return runner

    credential = "synthetic-worker-credential"
    facade = WorkerFacade(credential=credential, create=create)
    sequence = 0

    async def request(command: str, body: dict[str, object]) -> dict[str, object]:
        nonlocal sequence
        sequence += 1
        raw = json.dumps(
            {
                "protocol_version": 1,
                "generation": 1,
                "operation_id": f"1:{sequence}",
                "command": command,
                "body": body,
            }
        ).encode()
        return cast(dict[str, object], json.loads(await facade.handle(raw)))

    assert "result" in await request("handshake", {"credential": credential})
    for phase in InitPhase:
        reply = await request("initialize", {"phase": phase.value})
        result = reply.get("result")
        assert isinstance(result, dict) and result.get("status") == "ready", reply

    session: dict[str, object] = {"session_id": "session"}
    block = {**session, "message_id": "turn#0", "content": "first block"}
    metadata = {"transcript_turn_id": "turn", "transcript_block_index": 0}
    lookup = {**session, "message_id": "turn"}
    cases: list[tuple[str, dict[str, object], object, object]] = [
        ("mirror_session_message", {**block, "metadata": metadata}, None, None),
        ("mirror_session_message", {**block, "metadata": None}, None, None),
        ("retry_transcript_deliveries", session, None, None),
        ("transcript_mirror_start_offset", session, 41, 0),
        ("hold_transcript_message", {**block, "metadata": metadata}, None, None),
        ("get_transcript_delivery", lookup, True, False),
        ("get_transcript_delivery", {**lookup, "message_id": "missing"}, False, False),
    ]

    async def expect(name: str, params: dict[str, object], expected: object) -> None:
        reply = await request("invoke", {"op": f"communications.{name}", "params": params})
        assert "result" in reply, (name, reply)
        assert type(reply["result"]) is type(expected), (name, reply)
        assert reply["result"] == expected, (name, reply)

    with owner_scope(unrelated):
        for name, params, expected, _ in cases:
            await expect(name, params, expected)

        assert calls == [
            ("mirror", manager, "session", "turn#0", "first block", metadata),
            ("mirror", manager, "session", "turn#0", "first block", None),
            ("retry", manager, "session"),
            ("floor", manager, "session"),
            ("hold", manager, "session", "turn#0", "first block", metadata),
            ("lookup", manager, "session", "turn"),
            ("lookup", manager, "session", "missing"),
        ]

        calls.clear()
        runner.communications_manager = None
        for name, params, _, expected in cases:
            await expect(name, params, expected)
        assert calls == []
