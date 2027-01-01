"""The ``mcp_tool_policy`` worker op: the gateway's before and after phases.

The before phase runs Python's pre-dispatch steps and the before pass for one call and
never dispatches it. The after phase runs the after pass and the outcome tracker for a
call the gateway already dispatched. Both phases read only the typed ``authority`` and
the decided pair as scope: a ``session_id`` or ``project_id`` inside the tool arguments is
tool input.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
from collections.abc import AsyncIterator, Mapping
from contextlib import asynccontextmanager
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, cast

from mcp.types import CallToolResult

from gobby.hooks.tool_error_tracker import track_proxy_outcome
from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.mcp_proxy.models import ToolProxyErrorCode
from gobby.mcp_proxy.services.result_handling import build_after_tool_event
from gobby.mcp_proxy.services.server_resolution import caller_project_id, resolve_server
from gobby.mcp_proxy.services.tool_execution import (
    ProxyOutcomeClass,
    _call_tool_impl,
    _CallToolOutcome,
    _identity_arguments,
    _track_proxy_outcome_in_worker,
    _tracking_variable_manager,
    _unknown_server_result,
)
from gobby.servers.routes.mcp.endpoints import compat
from gobby.sessions.clear_run_lineage import current_run_session_id
from gobby.utils.project_context import (
    get_project_context,
    reset_project_context,
    set_project_context,
    set_project_context_from_ref,
)
from gobby.utils.session_context import cli_internal_request

if TYPE_CHECKING:
    from gobby.hooks.hook_manager import HookManager
    from gobby.mcp_proxy.services.tool_proxy import ToolProxyService

logger = logging.getLogger(__name__)

# The channel's 16 MiB frame bound less 1 MiB of frame headroom (worker/channel.py).
OP_REPLY_MAX_BYTES = 15 * 1024 * 1024

_MISSING = "caller_authority_missing"
_CONFLICT = "caller_authority_conflict"
_USER_FIELDS = frozenset({"class", "scope_user_id"})
_AGENT_FIELDS = frozenset(
    {"class", "session_id", "agent_run_id", "project_id", "machine_id", "scope_user_id"}
)
# The tag selects the field set only; every decision below reads fields.
_FIELDS_BY_TAG = {"api_key": _USER_FIELDS, "browser": _USER_FIELDS, "agent": _AGENT_FIELDS}
_IDENTITY_FIELDS = frozenset({"server_name", "tool_name", "arguments"})
_RESULT_TYPES = frozenset({"call_tool_result", "dict", "other"})

type _Pair = tuple[str | None, str | None]


@dataclass(frozen=True)
class PolicyContext:
    """What one phase runs against: the tool proxy service, its hook manager and hub."""

    service: ToolProxyService
    hook_manager: HookManager
    database: Any


@dataclass(frozen=True, slots=True)
class _Authority:
    """The fields of a decoded ``authority``; a non-null ``session_id`` makes it bound."""

    scope_user_id: str | None
    session_id: str | None
    agent_run_id: str | None
    project_id: str | None


class _Refusal(Exception):
    """An authority the op refuses before any evaluation, tracker call or write."""

    def __init__(self, reason: str) -> None:
        super().__init__(reason)
        self.reason = reason


class _PassAllowed(BaseException):
    """Raised from the probe when the before pass allows, so dispatch is never reached."""

    def __init__(
        self, server_name: str, tool_name: str, arguments: dict[str, Any], session_id: str | None
    ) -> None:
        super().__init__(server_name)
        self.server_name = server_name
        self.tool_name = tool_name
        self.arguments = arguments
        self.session_id = session_id


class _ProbeService:
    """The real service, except that an allowing before pass raises ``_PassAllowed``.

    The instance attributes are mirrored because ``manager_of`` reads ``__dict__``; every
    other attribute, method and property is the real service's.
    """

    def __init__(self, service: Any) -> None:
        vars(self).update(vars(service))
        self._probe_target = service

    def __getattr__(self, name: str) -> Any:
        return getattr(self._probe_target, name)

    async def _apply_before_tool_enforcement(
        self,
        server_name: str,
        tool_name: str,
        arguments: dict[str, Any],
        session_id: str | None,
        completion_input: dict[str, Any] | None = None,
    ) -> Any:
        outcome = await self._probe_target._apply_before_tool_enforcement(
            server_name=server_name,
            tool_name=tool_name,
            arguments=arguments,
            session_id=session_id,
            completion_input=completion_input,
        )
        if outcome[3] is None:
            raise _PassAllowed(outcome[0], outcome[1], outcome[2], session_id)
        return outcome


# ---------------------------------------------------------------------------
# Request decoding and the authority rules
# ---------------------------------------------------------------------------


def _optional_str(req: Mapping[str, object], key: str) -> str | None:
    value = req.get(key)
    if value is None or isinstance(value, str):
        return value
    raise ValueError(f"mcp_tool_policy request field {key!r} must be a string or null")


def _identity(req: Mapping[str, object], key: str) -> dict[str, Any]:
    value = req.get(key)
    if (
        not isinstance(value, dict)
        or set(value) != _IDENTITY_FIELDS
        or not isinstance(value["server_name"], str)
        or not isinstance(value["tool_name"], str)
        or not isinstance(value["arguments"], dict)
    ):
        raise ValueError(f"mcp_tool_policy request field {key!r} is not a tool identity")
    return cast("dict[str, Any]", value)


def _flag(req: Mapping[str, object], key: str) -> bool:
    value = req.get(key)
    if not isinstance(value, bool):
        raise ValueError(f"mcp_tool_policy request field {key!r} must be a boolean")
    return value


def _decode_authority(value: object) -> _Authority:
    """Strictly decode ``authority``; any other shape is ``caller_authority_missing``."""
    if not isinstance(value, dict):
        raise _Refusal(_MISSING)
    tag = value.get("class")
    fields = _FIELDS_BY_TAG.get(tag) if isinstance(tag, str) else None
    if fields is None or set(value) != fields:
        raise _Refusal(_MISSING)
    user = value["scope_user_id"]
    if fields is _USER_FIELDS:
        if not isinstance(user, str):
            raise _Refusal(_MISSING)
        return _Authority(user, None, None, None)
    session, run = value["session_id"], value["agent_run_id"]
    project, machine = value["project_id"], value["machine_id"]
    if not all(item is None or isinstance(item, str) for item in (user, session, run)) or not (
        isinstance(project, str) and isinstance(machine, str)
    ):
        raise _Refusal(_MISSING)
    return _Authority(user, session, run, project)


async def _authorize(ctx: PolicyContext, value: object, decided_session: str | None) -> _Authority:
    """Apply the authority rules to the decided session, before anything is evaluated."""
    authority = _decode_authority(value)
    bound = authority.session_id
    if bound is None or decided_session == bound:
        return authority
    if decided_session is None or authority.agent_run_id is None or authority.project_id is None:
        raise _Refusal(_CONFLICT)
    successor = await asyncio.to_thread(
        current_run_session_id,
        ctx.database,
        agent_run_id=authority.agent_run_id,
        session_id=bound,
        project_id=authority.project_id,
    )
    if decided_session != successor:
        raise _Refusal(_CONFLICT)
    return authority


def _project_context(project_id: str, database: Any) -> dict[str, Any]:
    """The project context Python's request path seeds for an explicit project."""
    try:
        token = set_project_context_from_ref(project_id, database)
    except Exception as exc:
        logger.debug("mcp_tool_policy project context for %s degraded: %s", project_id, exc)
        token = None
    if token is None:
        return {"id": project_id}
    try:
        return dict(get_project_context() or {"id": project_id})
    finally:
        reset_project_context(token)


@asynccontextmanager
async def _phase_scope(
    ctx: PolicyContext, authority: _Authority, project_id: str | None, cli_internal: bool
) -> AsyncIterator[None]:
    """Bind the scope user, the decided project and the CLI-internal marker for a phase."""
    project = (
        await asyncio.to_thread(_project_context, project_id, ctx.database)
        if project_id is not None
        else None
    )
    caller_token = bind_caller(authority.scope_user_id, ctx.database)
    project_token = set_project_context(project) if project is not None else None
    cli_token = cli_internal_request.set(cli_internal)
    try:
        yield
    finally:
        cli_internal_request.reset(cli_token)
        if project_token is not None:
            reset_project_context(project_token)
        reset_caller(caller_token)


# ---------------------------------------------------------------------------
# Before phase
# ---------------------------------------------------------------------------


async def _dispatch_project(service: Any, session_id: str | None, project_id: str | None) -> str:
    """The project ``_call_tool_impl`` dispatches under: the session's, then the decided."""
    session_project = await asyncio.to_thread(compat._session_project, service, session_id)
    return caller_project_id(
        service, session_project_id=session_project, project_id=project_id, scope=None
    )


def _resolve_target(
    service: Any, server_name: str, dispatch_project: str
) -> tuple[str, compat.PolicyTarget] | None:
    """Resolve a decided name as Python's post-pass block does; None when it does not."""
    internal = service._internal_manager
    if internal is not None and internal.is_internal(server_name):
        registry = internal.get_registry(server_name)
        return None if registry is None else (server_name, compat.InternalTarget(registry))
    config = resolve_server(service, server_name, project_id=dispatch_project)
    return None if config is None else (config.name, compat.ExternalTarget(config.id))


def _allow(
    decided: _PassAllowed, server_name: str, project_id: str | None, dispatch_project: str
) -> dict[str, object]:
    return {
        "decision": "allow",
        "server_name": server_name,
        "tool_name": decided.tool_name,
        "arguments": decided.arguments,
        "effective_session_id": decided.session_id,
        "project_id": project_id,
        "dispatch_project_id": dispatch_project,
    }


def _resolved_allow(
    service: Any, decided: _PassAllowed, project_id: str | None, dispatch_project: str
) -> dict[str, object]:
    """An allow for a decided tuple, with a ticket for its target or ``unresolved``."""
    resolved = _resolve_target(service, decided.server_name, dispatch_project)
    if resolved is None:
        reply = _allow(decided, decided.server_name, project_id, dispatch_project)
        reply["unresolved"] = _unknown_server_result(
            service, decided.server_name, decided.tool_name, project_id=dispatch_project
        )
        return reply
    canonical, target = resolved
    reply = _allow(decided, canonical, project_id, dispatch_project)
    reply["ticket"] = compat.issue_policy_ticket(
        server_name=canonical,
        tool_name=decided.tool_name,
        arguments=decided.arguments,
        session_id=decided.session_id,
        project_id=project_id,
        target=target,
    )
    return reply


async def _refusal_reply(
    service: Any, caller: dict[str, Any], outcome: _CallToolOutcome
) -> dict[str, object]:
    """Answer a refusal or a denial and track it under the caller identity."""
    sv_mgr = _tracking_variable_manager(service)
    if sv_mgr is not None:
        try:
            await asyncio.to_thread(
                _track_proxy_outcome_in_worker,
                sv_mgr,
                caller["server_name"],
                caller["tool_name"],
                caller["arguments"],
                outcome,
            )
        except Exception as exc:
            logger.debug("mcp_tool_policy failed to track a refused call: %s", exc, exc_info=True)
    invalid = outcome.outcome_class is ProxyOutcomeClass.INVALID_CALL
    return {
        "decision": "invalid" if invalid else "deny",
        "server_name": outcome.server_name,
        "tool_name": outcome.tool_name,
        "arguments": outcome.arguments,
        "effective_session_id": outcome.effective_session_id,
        "payload": outcome.result,
        "outcome_class": outcome.outcome_class.value,
    }


async def _before_resolved(
    service: Any, req: Mapping[str, object], caller: dict[str, Any], pair: _Pair
) -> dict[str, object]:
    session_id, project_id = pair
    try:
        outcome = await _call_tool_impl(
            _ProbeService(service),
            cast("str", req["server_name"]),
            cast("str", req["tool_name"]),
            cast("Any", req.get("arguments")),
            session_id=session_id,
            enforce_workflow=True,
            project_id=project_id,
            scope=None,
            offload=False,
            completion_input=caller,
        )
    except _PassAllowed as decided:
        dispatch_project = await _dispatch_project(service, decided.session_id, project_id)
        return _resolved_allow(service, decided, project_id, dispatch_project)
    if outcome.outcome_class is ProxyOutcomeClass.EXECUTED:
        raise RuntimeError("mcp_tool_policy reached dispatch")
    return await _refusal_reply(service, caller, outcome)


async def _before_native(
    service: Any, req: Mapping[str, object], caller: dict[str, Any], pair: _Pair
) -> dict[str, object]:
    session_id, project_id = pair
    server_name, tool_name = cast("str", req["server_name"]), cast("str", req["tool_name"])
    arguments = req.get("arguments")
    if not isinstance(arguments, dict):
        raise ValueError("mcp_tool_policy native arguments must be an object")
    try:
        sid = await asyncio.to_thread(service._get_effective_session_id, session_id)
    except ValueError as exc:
        invalid = {
            "success": False,
            "error": f"Invalid session reference {session_id!r}: {exc}",
            "error_code": ToolProxyErrorCode.INVALID_ARGUMENTS.value,
            "server_name": server_name,
            "tool_name": tool_name,
        }
        outcome = _CallToolOutcome(
            invalid, ProxyOutcomeClass.INVALID_CALL, None, server_name, tool_name, arguments
        )
        return await _refusal_reply(service, caller, outcome)
    dispatch_project = await _dispatch_project(service, sid, project_id)
    (
        decided_server,
        decided_tool,
        decided_arguments,
        error,
        before_outcome,
    ) = await service._apply_before_tool_enforcement(
        server_name=server_name,
        tool_name=tool_name,
        arguments=dict(arguments),
        session_id=sid,
        completion_input=caller,
    )
    if error is not None:
        if before_outcome is None:
            raise RuntimeError("before-tool failure missing outcome class")
        outcome = _CallToolOutcome(
            error,
            ProxyOutcomeClass(before_outcome),
            sid,
            decided_server,
            decided_tool,
            decided_arguments,
        )
        return await _refusal_reply(service, caller, outcome)
    decided = _PassAllowed(decided_server, decided_tool, decided_arguments, sid)
    if (decided_server, decided_tool, decided_arguments) == (server_name, tool_name, arguments):
        # No endpoint call follows an unchanged Native allow, so no ticket is issued.
        return _allow(decided, server_name, project_id, dispatch_project)
    return _resolved_allow(service, decided, project_id, dispatch_project)


async def run_before(ctx: PolicyContext, req: Mapping[str, object]) -> dict[str, object]:
    """Run the before phase for one call."""
    session_id = _optional_str(req, "session_id")
    try:
        authority = await _authorize(ctx, req.get("authority"), session_id)
    except _Refusal as refusal:
        return {"decision": "refused", "reason": refusal.reason}
    project_id = _optional_str(req, "project_id")
    caller = _identity(req, "caller")
    resolve = _flag(req, "resolve")
    if not isinstance(req.get("server_name"), str) or not isinstance(req.get("tool_name"), str):
        raise ValueError("mcp_tool_policy before request needs server_name and tool_name")
    async with _phase_scope(ctx, authority, project_id, _flag(req, "cli_internal")):
        phase = _before_resolved if resolve else _before_native
        return await phase(ctx.service, req, caller, (session_id, project_id))


# ---------------------------------------------------------------------------
# After phase
# ---------------------------------------------------------------------------


def _tracked_identity(identity: dict[str, Any]) -> tuple[str, str, dict[str, Any]]:
    return (
        identity["server_name"],
        identity["tool_name"],
        _identity_arguments(identity["arguments"]),
    )


async def run_after(ctx: PolicyContext, req: Mapping[str, object]) -> dict[str, object]:
    """Run the after phase for one dispatched call."""
    sid = _optional_str(req, "effective_session_id")
    try:
        authority = await _authorize(ctx, req.get("authority"), sid)
    except _Refusal as refusal:
        return {"after_ran": False, "tracked": False, "refused": refusal.reason}
    caller, final = _identity(req, "caller"), _identity(req, "final")
    result_type = req.get("result_type")
    if result_type not in _RESULT_TYPES:
        raise ValueError("mcp_tool_policy after request has an unknown result_type")
    result: Any = req.get("result")
    if result_type == "call_tool_result":
        result = CallToolResult.model_validate(result)
    service: Any = ctx.service
    reply: dict[str, object] = {"after_ran": True, "tracked": False}
    project_id = _optional_str(req, "project_id")
    async with _phase_scope(ctx, authority, project_id, _flag(req, "cli_internal")):
        event = None
        if sid:
            event = await asyncio.to_thread(
                build_after_tool_event,
                service,
                sid,
                final["server_name"],
                final["tool_name"],
                final["arguments"],
                None,
            )
            if event is not None:
                event.metadata["_mcp_proxy_completion_input"] = caller
        try:
            await service._apply_after_tool_workflow(
                server_name=final["server_name"],
                tool_name=final["tool_name"],
                arguments=final["arguments"],
                session_id=sid,
                tool_output=result,
                completion_event=event,
            )
        except Exception as exc:
            logger.exception("mcp_tool_policy after pass failed; the result is kept")
            reply["after_error"] = f"after-tool workflow failed ({type(exc).__name__})"
        reply["direct_completion"] = (
            event is not None and event.metadata.get("_mcp_proxy_direct_completion") is True
        )
        sv_mgr = _tracking_variable_manager(service)
        if sv_mgr is not None:
            try:
                await asyncio.to_thread(
                    track_proxy_outcome,
                    sv_mgr,
                    sid,
                    _tracked_identity(caller),
                    _tracked_identity(final),
                    result,
                    ProxyOutcomeClass.EXECUTED.value,
                )
                reply["tracked"] = True
            except Exception as exc:
                logger.debug("mcp_tool_policy failed to track an outcome: %s", exc, exc_info=True)
    return reply


# ---------------------------------------------------------------------------
# The registered op
# ---------------------------------------------------------------------------


async def mcp_tool_policy(request: dict[str, object]) -> dict[str, object]:
    """The registered op: route ``request`` to its phase under the worker's context."""
    reply = await run_policy(request)
    encode_policy_reply(reply)
    return reply


async def run_policy(
    request: dict[str, object], *, compact_before: bool = False
) -> dict[str, object]:
    """Run the policy phase under the caller's worker owner scope."""
    ctx = _context()
    if getattr(ctx.hook_manager, "_workflow_handler", None) is None:
        raise RuntimeError("mcp_tool_policy has no workflow handler")
    phase = request.get("phase")
    if phase == "before":
        if compact_before:
            request = {**request, **_identity(request, "caller")}
        return await run_before(ctx, request)
    if phase == "after":
        return await run_after(ctx, request)
    raise ValueError("mcp_tool_policy request has an unknown phase")


def encode_policy_reply(reply: dict[str, object]) -> bytes:
    """Encode the reply once and enforce the policy operation's reply bound."""
    encoded = json.dumps(reply, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    if len(encoded) > OP_REPLY_MAX_BYTES:
        raise RuntimeError("mcp_tool_policy reply exceeds the op reply bound")
    return encoded


def mcp_internal_inventory() -> dict[str, dict[str, dict[str, Any]]]:
    """Capture internal registry metadata for this generation before dispatch opens."""
    from gobby.worker.gate import current_owner

    server = getattr(current_owner(), "http_server", None)
    service = getattr(server, "tool_proxy", None)
    manager = getattr(service, "internal_manager", None)
    if manager is None:
        raise RuntimeError("MCP internal inventory is unavailable")
    # An older daemon can restart this worker before cutover. Send position only
    # when the daemon launches us with support for stripping it from tool schemas.
    ordered = os.environ.get("GOBBY_MCP_INVENTORY_ORDER") == "1"
    inventory: dict[str, dict[str, dict[str, Any]]] = {}
    for registry in manager.get_all_registries():
        tools: dict[str, dict[str, Any]] = {}
        for position, entry in enumerate(registry.list_tools()):
            name = entry["name"]
            metadata = {**entry, **(registry.get_schema(name) or {})}
            if ordered:
                metadata["_gobby_registration_position"] = position
            tools[name] = metadata
        inventory[registry.name] = tools
    return inventory


def _context() -> PolicyContext:
    """Resolve policy services from the app that belongs to this worker invocation."""
    from gobby.worker.gate import current_owner

    try:
        owner = current_owner()
    except RuntimeError as exc:
        raise RuntimeError("mcp_tool_policy context unbound") from exc

    app = getattr(getattr(owner, "http_server", None), "app", None)
    state = getattr(app, "state", None)
    server = getattr(state, "server", None)
    service = getattr(server, "tool_proxy", None)
    hook_manager = getattr(state, "hook_manager", None)
    database = getattr(getattr(server, "services", None), "database", None)
    if service is None or hook_manager is None or database is None:
        raise RuntimeError("mcp_tool_policy context unbound")
    if getattr(hook_manager, "_workflow_handler", None) is None:
        raise RuntimeError("mcp_tool_policy has no workflow handler")
    return PolicyContext(service=service, hook_manager=hook_manager, database=database)
