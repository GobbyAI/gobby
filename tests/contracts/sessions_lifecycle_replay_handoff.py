"""set_handoff and web-chat replays for the sessions lifecycle corpus.

Every case calls the registered ``gobby-sessions:set_handoff`` tool as the ``caller`` session
(the MCP session context), with the case's ``handoff`` arguments, over ``handoff_world``:

- ``set_handoff``/``gate`` and ``stage``: one call; ``expect.tool_result`` is its result.
  ``shutdown`` closes this machine's handoff admission first.
- ``set_handoff``/``reuse``: two calls; the second finds the first attempt pending.
- ``set_handoff``/``claim``: one call, the gate the tool-completion observer arms from its
  result, then ``claims`` claims of the staged attempt; ``expect.claims`` holds each.
- ``set_handoff``/``restore``: one call, then the staged attempt restored from its marker.
- ``web_chat``/*: the session is a web-chat row served by the live web-chat registry (none
  for ``registry_unavailable``); ``chat`` scripts the live chat (``fail`` names the messages
  whose stream ends before its done event, ``precompact_status`` the status the provider's
  compact hook writes) and ``active_turn`` holds a running turn. A queued case records the
  state while its turn runs; ``queued_drain`` then ends the turn and records the drain.

Each answer carries the pane writes (``terminal_calls``) and ``handoff_state``.
"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Mapping
from dataclasses import asdict
from typing import Any, cast

import gobby.hooks.terminal_handoff_delivery as delivery_hook_module
import gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery as delivery_module
import gobby.servers.websocket.chat.session_registry as chat_registry_module
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.hooks.normalization import normalize_tool_fields
from gobby.llm.claude_models import DoneEvent
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.sessions._terminal import register_terminal_tools
from gobby.servers.chat_session_base import ChatSessionProtocol
from gobby.sessions import handoff as handoff_module
from gobby.sessions.handoff_shutdown import prepare_handoff_shutdown
from gobby.utils.session_context import SessionContext, reset_session_context, set_session_context
from gobby.workflows.observer_context_usage import detect_mid_turn_context_compact_guidance
from gobby.workflows.state_manager import SessionVariableManager
from tests.contracts.sessions_lifecycle_handoff_support import (
    HandoffWorld,
    handoff_state,
    handoff_world,
    pane_calls,
    run_replay,
)
from tests.contracts.sessions_lifecycle_seed import LOCAL_MACHINE_ID
from tests.contracts.sessions_lifecycle_support import CaseContext, Replay
from tests.contracts.vector_clock import FIXED_INSTANT

DEFAULT_HANDOFF = {"current_state": "synthetic state", "next_steps": ["synthetic next step"]}
CONVERSATION_ID = "synthetic-conversation"
# Production modules that bind a seam by name, imported before any reach check breaks one so
# their bindings are the real functions once the check restores them.
SEAM_BINDING_MODULES = (delivery_hook_module, delivery_module, chat_registry_module)


def tool_registry(hw: HandoffWorld, web_chat: Any | None = None) -> InternalToolRegistry:
    """The gobby-sessions terminal tools over the case's world."""
    registry = InternalToolRegistry("gobby-sessions")
    register_terminal_tools(
        registry,
        hw.seeded.manager,
        hw.db,
        web_chat_session_registry=web_chat,
        terminal_manager=hw.terminal_manager,
        terminal_runtime_registry=hw.runtime_registry,
    )
    return registry


async def call_set_handoff(
    registry: InternalToolRegistry, hw: HandoffWorld, case: Mapping[str, Any]
) -> dict[str, Any]:
    """One set_handoff call in the caller session's MCP context."""
    token = set_session_context(SessionContext(session_id=hw.session_id(str(case["caller"]))))
    try:
        result = await registry.call("set_handoff", dict(case.get("handoff", DEFAULT_HANDOFF)))
    finally:
        reset_session_context(token)
    return dict(result)


def completion_event(
    hw: HandoffWorld, caller: str, result: Mapping[str, Any], *, source: str
) -> HookEvent:
    """The AFTER_TOOL event the proxy hands the CLI for a set_handoff result."""
    data: dict[str, Any] = {
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-sessions",
            "tool_name": "set_handoff",
            "arguments": {},
        },
        "tool_output": {
            "success": True,
            "result": {key: value for key, value in result.items() if key != "success"},
        },
    }
    normalize_tool_fields(data)
    return HookEvent(
        event_type=HookEventType.AFTER_TOOL,
        session_id=caller,
        source=SessionSource(source),
        timestamp=FIXED_INSTANT,
        data=data,
        metadata={"_platform_session_id": hw.session_id(caller)},
    )


def arm_gate(hw: HandoffWorld, event: HookEvent) -> None:
    """Persist what the tool-completion observer writes for this event."""
    session_id = str(event.metadata["_platform_session_id"])
    manager = SessionVariableManager(hw.db)
    variables = dict(manager.get_variables(session_id))
    detect_mid_turn_context_compact_guidance(event, variables, session_id, hw.seeded.manager)
    manager.merge_variables(session_id, variables)


def _source(hw: HandoffWorld, caller: str) -> str:
    session = hw.seeded.manager.get(hw.session_id(caller))
    return str(getattr(session, "source", "claude"))


def _claim(hw: HandoffWorld, caller: str, attempt_id: str) -> dict[str, Any] | None:
    claimed = handoff_module.claim_staged_handoff_delivery(hw.db, hw.session_id(caller), attempt_id)
    return None if claimed is None else asdict(claimed)


def replay_set_handoff(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    operation = str(case["operation"])
    caller = str(case["caller"])
    with handoff_world(case, context) as hw:
        if case.get("shutdown"):
            prepare_handoff_shutdown(hw.db, LOCAL_MACHINE_ID)
        registry = tool_registry(hw)
        answer: dict[str, Any] = {}

        async def main() -> None:
            if operation == "reuse":
                answer["first_result"] = await call_set_handoff(registry, hw, case)
            result = await call_set_handoff(registry, hw, case)
            answer["tool_result"] = result
            attempt_id = str(result.get("attempt_id"))
            if operation == "claim":
                arm_gate(hw, completion_event(hw, caller, result, source=_source(hw, caller)))
                answer["claims"] = [
                    _claim(hw, caller, attempt_id) for _ in range(int(case.get("claims", 1)))
                ]
            if operation == "restore":
                answer["restored"] = handoff_module.restore_staged_handoff(
                    hw.db, hw.session_id(caller), attempt_id
                )

        run_replay(main)
        answer["terminal_calls"] = pane_calls(hw)
        answer["state"] = handoff_state(hw)
        return hw.normalize(answer)


class ChatDouble:
    """A live web-chat session: each message streams to a done event unless scripted to fail."""

    def __init__(self, hw: HandoffWorld, session_name: str, script: Mapping[str, Any]) -> None:
        self.conversation_id = CONVERSATION_ID
        self.db_session_id = hw.session_id(session_name)
        self._hw = hw
        self._fail = {str(message) for message in script.get("fail", [])}
        self._precompact_status = script.get("precompact_status")
        self.messages: list[str] = []

    async def _stream(self, message: str) -> AsyncIterator[Any]:
        if message.startswith("/compact") and self._precompact_status is not None:
            await asyncio.to_thread(
                self._hw.seeded.manager.update_status,
                str(self.db_session_id),
                str(self._precompact_status),
            )
        if message in self._fail:
            return
        yield DoneEvent(tool_calls_count=0)

    def send_message(self, message: str) -> AsyncIterator[Any]:
        self.messages.append(message)
        return self._stream(message)


def replay_web_chat(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    operation = str(case["operation"])
    caller = str(case["caller"])
    with handoff_world(case, context) as hw:
        chat: ChatDouble | None = None
        web_chat = None
        if operation != "registry_unavailable":
            web_chat = chat_registry_module.WebChatSessionRegistry()
            web_chat.bind_handoff_storage(db=hw.db)
            chat = ChatDouble(hw, caller, case.get("chat", {}))
            web_chat.register(CONVERSATION_ID, cast(ChatSessionProtocol, chat))
        registry = tool_registry(hw, web_chat)
        answer: dict[str, Any] = {}

        async def main() -> None:
            turn_end = asyncio.Event()

            async def running_turn() -> None:
                await turn_end.wait()

            if web_chat is not None and case.get("active_turn"):
                web_chat.track_active_task(CONVERSATION_ID, asyncio.create_task(running_turn()))
            try:
                answer["tool_result"] = await call_set_handoff(registry, hw, case)
                if case.get("active_turn"):
                    answer["queued_state"] = await asyncio.to_thread(handoff_state, hw)
            finally:
                # The held turn ends even when the call fails, so the drain never waits on it.
                turn_end.set()

        run_replay(main)
        if chat is not None:
            answer["chat_messages"] = chat.messages
        if operation != "compact" or not case.get("active_turn"):
            answer["state"] = handoff_state(hw)
        return hw.normalize(answer)


HANDOFF_REPLAYS: dict[tuple[str, str], Replay] = {
    **{
        ("set_handoff", operation): replay_set_handoff
        for operation in ("gate", "reuse", "stage", "claim", "restore")
    },
    **{
        ("web_chat", operation): replay_web_chat
        for operation in ("registry_unavailable", "compact", "queued_drain")
    },
}
