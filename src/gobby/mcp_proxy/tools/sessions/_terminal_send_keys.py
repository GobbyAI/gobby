"""Authorization, idempotency, and delivery for the sessions ``send_keys`` and ``send_wake`` tools."""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, Any, Literal
from uuid import uuid4

from gobby.agents.team_communications import RECIPIENT_REFUSED, REFUSAL, recipient_policy
from gobby.events.wake_terminal_resolution import resolve_session_terminal_route
from gobby.mcp_proxy.tools.sessions._terminal_send_keys_gate import (
    ComposerCleared,
    send_keys_target_refusal,
)
from gobby.terminals.actor_scope import SESSION_ACTOR_PREFIX, ActorScopeError, resolve_actor_scope
from gobby.terminals.composer import COMPOSER_CLEAR_KEYS
from gobby.terminals.key_bytes import normalize_named_key
from gobby.terminals.runtime import Delivered, IndeterminateWrite, TerminalWriteError
from gobby.terminals.write_coordinator import IdempotencyConflictError, WriteRequest

if TYPE_CHECKING:
    from gobby.mcp_proxy.tools.internal import InternalToolRegistry
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.storage.session_models import Session
    from gobby.storage.sessions import SessionManager

_FORBIDDEN_SPEED_COMMANDS = frozenset({"/fast"})
_IDEMPOTENCY_KEY_PATTERN = re.compile(r"[A-Za-z0-9._:-]{1,128}\Z")
# The only text send_wake ever types; callers cannot change it.
WAKE_LINE = "continue: check your queued Gobby messages and proceed"

__all__ = [
    "_FORBIDDEN_SPEED_COMMANDS",
    "_authorize_send_keys_target",
    "_is_speed_command",
    "_wake_admission_refusal",
    "register_send_keys_tool",
]


def _is_speed_command(keys: str) -> bool:
    r"""Report whether a send_keys payload toggles provider speed mode.

    `/fast` is Claude Code's in-session speed switch and the only such toggle
    across the six supported CLIs; the constant is the seam for any that appear.
    Matching is on the first whitespace-separated token, casefolded, so `/fast\n`
    and `  /FAST  ` are caught while `/faster` passes through.
    """
    tokens = keys.split()
    return bool(tokens) and tokens[0].casefold() in _FORBIDDEN_SPEED_COMMANDS


def _resolve_caller(
    session_manager: SessionManager,
) -> tuple[Session | None, dict[str, Any] | None]:
    """Resolve the terminal tool caller from the current MCP session context."""
    from gobby.utils.session_context import get_current_session_id

    caller_ref = get_current_session_id()
    if not caller_ref:
        return None, {
            "success": False,
            "error": "send_keys requires current MCP SessionContext",
            "error_code": "send_keys_caller_required",
        }

    try:
        # Configured rules decide caller admission before dispatch.
        scope = resolve_actor_scope(
            session_manager, f"{SESSION_ACTOR_PREFIX}{caller_ref}", allow_autonomous=True
        )
    except ActorScopeError as exc:
        error = (
            f"Send_keys caller session {exc.caller_session_id} not found"
            if exc.reason == "caller_not_found"
            else f"Could not resolve send_keys caller: {exc.detail}"
        )
        return None, {
            "success": False,
            "error": error,
            "error_code": "send_keys_caller_not_found",
        }
    if scope.caller is None:
        return None, {
            "success": False,
            "error": f"Send_keys caller session {caller_ref} not found",
            "error_code": "send_keys_caller_not_found",
        }
    return scope.caller, None


def _resolve_target(
    session_ref: str,
    caller: Session,
    session_manager: SessionManager,
) -> tuple[str | None, dict[str, Any] | None]:
    """Resolve a terminal tool target within the caller's project."""
    try:
        target_id = session_manager.resolve_session_reference(session_ref, caller.project_id)
    except ValueError as exc:
        return None, {
            "success": False,
            "error": str(exc),
            "error_code": "send_keys_target_not_found",
        }

    if session_manager.get(target_id) is None:
        return None, {
            "success": False,
            "error": f"Session {session_ref} not found",
            "error_code": "send_keys_target_not_found",
        }
    return target_id, None


def _authorize_send_keys_target(
    session_ref: str,
    session_manager: SessionManager,
) -> tuple[str | None, dict[str, Any] | None]:
    """Resolve the send_keys caller and target.

    Configured rules decide target scope before dispatch.
    """
    caller, error = _resolve_caller(session_manager)
    if caller is None:
        return None, error
    return _resolve_target(session_ref, caller, session_manager)


def _wake_admission_refusal(
    caller_id: str,
    target_id: str,
    db: HubDatabase,
) -> dict[str, Any] | None:
    """Refuse a wake the target's definition does not admit from this caller.

    Direct sends persist through the same recipient_policy, so a wake and a
    send_message to the same seat are admitted or refused identically.
    """
    if target_id not in recipient_policy(db, caller_id, [target_id]).withheld:
        return None
    return {"success": False, "error": REFUSAL, "error_code": RECIPIENT_REFUSED}


def register_send_keys_tool(
    registry: InternalToolRegistry,
    session_manager: SessionManager,
    *,
    terminal_manager: Any | None = None,
    terminal_runtime_registry: Any | None = None,
    write_coordinator: Any | None = None,
) -> None:
    """Register coordinator-backed terminal input with the sessions tool registry."""

    async def _deliver(
        resolved_session_id: str,
        keys: str,
        *,
        literal: bool,
        clear_held: bool,
        composer_gate: bool,
        resolved_key: str,
    ) -> dict[str, Any]:
        """Gate the target's terminal, then write keys through the coordinator."""
        target_session = session_manager.get(resolved_session_id)
        refusal = await send_keys_target_refusal(
            resolved_session_id,
            terminal_manager,
            terminal_runtime_registry,
            terminal_context=getattr(target_session, "terminal_context", None),
            clear_held=clear_held,
            composer_gate=composer_gate,
        )
        if isinstance(refusal, ComposerCleared):
            return {"success": True, "cleared": True, "idempotency_key": resolved_key}
        if refusal is not None:
            return {
                "success": False,
                "error": refusal.message,
                "error_code": refusal.code,
                "recovery": refusal.recovery,
                "idempotency_key": resolved_key,
            }
        if (
            write_coordinator is not None
            and terminal_manager is not None
            and target_session is not None
        ):
            terminal = resolve_session_terminal_route(
                target_session,
                terminal_manager,
            ).managed_terminal
            if terminal is not None:
                kind: Literal["text", "key", "paste"] = "text"
                payload = keys
                submit = False
                if literal and keys.endswith("\n"):
                    payload = keys.rstrip("\n")
                    submit = True
                elif not literal:
                    named_key = normalize_named_key(keys)
                    if named_key is None:
                        return {
                            "success": False,
                            "error": f"Unsupported named key for managed terminal: {keys}",
                            "error_code": "send_keys_named_key_unsupported",
                            "idempotency_key": resolved_key,
                        }
                    kind = "key"
                    payload = named_key
                try:
                    outcome = await write_coordinator.write(
                        WriteRequest(
                            terminal_id=terminal.id,
                            action_key=f"mcp-send-keys:{resolved_session_id}:{resolved_key}",
                            origin="daemon",
                            kind=kind,
                            payload=payload,
                            submit=submit,
                            idempotency_key=resolved_key,
                        )
                    )
                except TerminalWriteError as exc:
                    return {
                        "success": False,
                        "error": str(exc),
                        "error_code": "terminal_write_failed",
                        "stage": exc.stage,
                        "indeterminate": exc.stage == "partial",
                        "idempotency_key": resolved_key,
                    }
                except IdempotencyConflictError as exc:
                    return {
                        "success": False,
                        "error": str(exc),
                        "error_code": exc.code,
                        "idempotency_key": resolved_key,
                    }
                if isinstance(outcome, IndeterminateWrite):
                    return {
                        "success": False,
                        "indeterminate": True,
                        "error": outcome.detail or "send_keys write was indeterminate",
                        "idempotency_key": resolved_key,
                    }
                if not isinstance(outcome, Delivered):
                    return {
                        "success": False,
                        "error": "send_keys failed",
                        "idempotency_key": resolved_key,
                    }
                return {"success": True, "idempotency_key": resolved_key}

        return {
            "success": False,
            "error": f"No live managed terminal for session {resolved_session_id}",
            "error_code": "terminal_target_unavailable",
            "idempotency_key": resolved_key,
        }

    @registry.tool(
        name="send_keys",
        terminal_control=True,
        description=(
            "Send keystrokes to a session's terminal. This is for terminal control; use "
            "`gobby-agents:send_message` for direct cross-session agent communication. "
            "Autonomous agent-run sessions cannot use this tool. Targets must be the caller, "
            "in the same project, or in the same agent tree. Use literal=true (default) to "
            "paste text — one or more trailing \\n characters produce exactly one Enter after "
            "the literal paste settles. Use literal=false for native key names "
            "(for example ctrl_u); unsupported names "
            "fail on managed panes instead of becoming text. An optional "
            "idempotency_key is 1 to 128 characters from "
            "[A-Za-z0-9._:-]; retries preserve indeterminate outcomes without redispatch."
        ),
    )
    async def send_keys(
        session_id: str,
        keys: str,
        literal: bool = True,
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        if (
            idempotency_key is not None
            and _IDEMPOTENCY_KEY_PATTERN.fullmatch(idempotency_key) is None
        ):
            return {
                "success": False,
                "error": "idempotency_key must be 1 to 128 characters from [A-Za-z0-9._:-]",
                "error_code": "invalid_idempotency_key",
            }
        resolved_key = idempotency_key or uuid4().hex
        resolved_session_id, authorization_error = _authorize_send_keys_target(
            session_id,
            session_manager,
        )
        if authorization_error is not None:
            return {**authorization_error, "idempotency_key": resolved_key}
        if _is_speed_command(keys):
            return {
                "success": False,
                "error": "send_keys cannot toggle provider speed mode; ask the user to run it",
                "error_code": "send_keys_speed_command_forbidden",
                "idempotency_key": resolved_key,
            }

        assert resolved_session_id is not None
        # Only a single clear key may drain a held daemon draft; text or Enter never does.
        clear_held = not literal and normalize_named_key(keys) in COMPOSER_CLEAR_KEYS
        return await _deliver(
            resolved_session_id,
            keys,
            literal=literal,
            clear_held=clear_held,
            # Workflow rules decide whether keys may go over an occupied composer.
            composer_gate=False,
            resolved_key=resolved_key,
        )

    @registry.tool(
        name="send_wake",
        description=(
            "Wake a session whose agent is stuck at its prompt by typing one fixed line into "
            f"its terminal: `{WAKE_LINE}`, then Enter. Takes only session_id; no text can be "
            "supplied. The target must admit the caller under its message_sender_capabilities, "
            "the same admission gobby-agents:send_message applies, and its terminal must show an "
            "idle agent composer. Use gobby-agents:send_message for any other message."
        ),
    )
    async def send_wake(session_id: str) -> dict[str, Any]:
        resolved_key = uuid4().hex
        caller, error = _resolve_caller(session_manager)
        if error is not None:
            return {**error, "idempotency_key": resolved_key}
        assert caller is not None
        target_id, error = _resolve_target(session_id, caller, session_manager)
        if error is not None:
            return {**error, "idempotency_key": resolved_key}
        assert target_id is not None
        refusal = _wake_admission_refusal(caller.id, target_id, session_manager.db)
        if refusal is not None:
            return {**refusal, "idempotency_key": resolved_key}
        return await _deliver(
            target_id,
            f"{WAKE_LINE}\n",
            literal=True,
            clear_held=False,
            composer_gate=True,
            resolved_key=resolved_key,
        )
