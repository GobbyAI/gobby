"""Loopback compatibility endpoint that gdaemon calls for Python-served MCP tools.

The endpoint is dormant until gdaemon's native MCP mount calls it. ``CompatGate`` admits
only a loopback peer that presents the per-boot secret, and the front door answers 404
for the prefix. Every admitted request still passes AuthMiddleware, except a
credential-free daemon-owned call, which AuthMiddleware binds without a user. The routes
run Python's own context derivation and dispatch with no policy pass and no offload.
"""

from __future__ import annotations

import asyncio
import hashlib
import hmac
import json
import logging
import secrets
import time
from collections.abc import AsyncIterator, Callable, Iterator
from contextlib import asynccontextmanager
from dataclasses import dataclass
from json.encoder import encode_basestring
from typing import TYPE_CHECKING, Any

from fastapi import APIRouter, HTTPException, Request
from mcp.types import CallToolResult
from starlette.requests import HTTPConnection
from starlette.responses import Response, StreamingResponse
from starlette.types import ASGIApp, Message, Receive, Scope, Send

from gobby import runner_backend
from gobby.config.bootstrap import is_loopback_host
from gobby.hub.caller_scope import bind_caller, reset_caller, unbind_caller
from gobby.mcp_proxy.models import ToolProxyErrorCode
from gobby.mcp_proxy.services.schema_guidance import build_invalid_arguments_response
from gobby.mcp_proxy.services.server_resolution import caller_project_id, resolve_server
from gobby.mcp_proxy.services.tool_execution import (
    ProxyOutcomeClass,
    _call_tool_impl,
    _CallToolOutcome,
    _connect_failure_cause,
    _execute_tool_dispatch,
    _inject_required_project_id_argument,
    _inject_required_session_id_argument,
    _server_is_dispatchable,
)
from gobby.servers.auth_service import request_path
from gobby.servers.responses import JSONResponse
from gobby.servers.routes._database import require_hub_database
from gobby.servers.routes.mcp.endpoints import request_context
from gobby.servers.routes.mcp.endpoints.compat_server_check import server_resolution
from gobby.servers.routes.mcp.endpoints.discovery import _mcp_call_timeout
from gobby.servers.routes.mcp.endpoints.execution import _http_request_scope
from gobby.utils.datetime import to_json_safe
from gobby.utils.session_context import (
    cli_internal_request,
    reset_pipeline_execution,
    reset_request_principal,
    reset_seeded_contexts,
    resolve_and_seed_contexts,
    set_daemon_execution,
    set_pipeline_execution,
    set_request_principal,
)

if TYPE_CHECKING:
    from gobby.mcp_proxy.tools.internal import InternalToolRegistry
    from gobby.servers.http import HTTPServer

logger = logging.getLogger(__name__)

COMPAT_PREFIX = "/api/internal/mcp-compat"
COMPAT_CALL_PATH = f"{COMPAT_PREFIX}/tools/call"
COMPAT_POLICY_PATH = f"{COMPAT_PREFIX}/tools/policy"
# Request bodies above this many bytes answer 413 before any parse.
COMPAT_BODY_MAX_BYTES = 16 * 1024 * 1024
# A tools/call reply whose JSON encoding passes this many bytes answers "ran, too large".
COMPAT_CALL_REPLY_MAX_BYTES = 512 * 1024 * 1024
# The context, list and schema replies answer 500 above this many bytes.
COMPAT_ROUTE_REPLY_MAX_BYTES = 16 * 1024 * 1024
REPLY_STRING_SLICE = 65_536
# Set by the gate on an admitted daemon-owned request; an inbound request cannot set it.
COMPAT_DAEMON_OWNED_SCOPE_KEY = "gobby.compat.daemon_owned"

_DAEMON_OWNED = "daemon_owned"
_PROOF_HEADER = b"x-gobby-internal-call"
_CALLER_CLASS_HEADER = b"x-gobby-caller-class"
_CREDENTIAL_HEADERS = frozenset({b"authorization", b"cookie", b"x-gobby-front-door"})
_AUTHORITY_KEYS = frozenset(
    {"class", "pipeline_execution_id", "launcher_bound", "launcher_user_id"}
)
_NOT_ALLOWED = {"error": "daemon_owned_not_allowed"}
_INVALID_REQUEST = {"error": "invalid request"}
_TOO_LARGE_BODY = {"error": "request body too large"}
_PREPARED_REFUSED = {"compat": 1, "refusal": "prepared_call_refused"}


# ---------------------------------------------------------------------------
# The gate
# ---------------------------------------------------------------------------


def _under_prefix(path: str) -> bool:
    return path == COMPAT_PREFIX or path.startswith(f"{COMPAT_PREFIX}/")


def _header_values(scope: Scope, name: bytes) -> list[bytes]:
    return [bytes(value) for key, value in scope.get("headers", []) if bytes(key).lower() == name]


def _proof_holds(scope: Scope) -> bool:
    """A loopback peer presenting exactly one copy of the per-boot secret."""
    client = scope.get("client")
    if not client or not is_loopback_host(str(client[0])):
        return False
    secret = runner_backend.front_door_secret()
    if not secret:
        return False
    presented = _header_values(scope, _PROOF_HEADER)
    if len(presented) != 1:
        return False
    return hmac.compare_digest(presented[0], secret.encode("utf-8"))


def _declared_over(scope: Scope, limit: int) -> bool:
    for raw in _header_values(scope, b"content-length"):
        try:
            if int(raw) > limit:
                return True
        except ValueError:
            continue
    return False


def _daemon_owned_admission(scope: Scope) -> bool | None:
    """True for an admissible daemon-owned call, False for an ordinary one, None to refuse."""
    classes = _header_values(scope, _CALLER_CLASS_HEADER)
    if not classes:
        return False
    if classes != [_DAEMON_OWNED.encode("ascii")]:
        return None
    path = request_path(HTTPConnection(scope))
    if scope.get("method") != "POST" or path not in {COMPAT_CALL_PATH, COMPAT_POLICY_PATH}:
        return None
    if any(bytes(key).lower() in _CREDENTIAL_HEADERS for key, _ in scope.get("headers", [])):
        return None
    return True


class CompatGate:
    """Proof-first admission and body bound for the compatibility prefix.

    Before any cookie, credential or body is read, a request without the proof answers an
    empty 404. A body over ``COMPAT_BODY_MAX_BYTES`` answers 413 as soon as the bound is
    passed. A body within it is replayed downstream as one message.
    """

    def __init__(self, app: ASGIApp, server: HTTPServer) -> None:
        self.app = app
        self.server = server

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http" or not _under_prefix(request_path(HTTPConnection(scope))):
            await self.app(scope, receive, send)
            return
        if not _proof_holds(scope):
            await Response(status_code=404)(scope, receive, send)
            return
        limit = COMPAT_BODY_MAX_BYTES
        if _declared_over(scope, limit):
            await JSONResponse(status_code=413, content=_TOO_LARGE_BODY)(scope, receive, send)
            return
        chunks: list[bytes] = []
        size = 0
        while True:
            message = await receive()
            if message["type"] != "http.request":
                return
            chunk = bytes(message.get("body", b""))
            size += len(chunk)
            if size > limit:
                await JSONResponse(status_code=413, content=_TOO_LARGE_BODY)(scope, receive, send)
                return
            chunks.append(chunk)
            if not message.get("more_body", False):
                break
        daemon_owned = _daemon_owned_admission(scope)
        if daemon_owned is None:
            await JSONResponse(status_code=400, content=_NOT_ALLOWED)(scope, receive, send)
            return
        if daemon_owned:
            scope[COMPAT_DAEMON_OWNED_SCOPE_KEY] = True
        replayed = False

        async def replay() -> Message:
            nonlocal replayed
            if not replayed:
                replayed = True
                return {"type": "http.request", "body": b"".join(chunks), "more_body": False}
            return await receive()

        await self.app(scope, replay, send)


# ---------------------------------------------------------------------------
# Bounded wire encoding
# ---------------------------------------------------------------------------


def _iter_json(value: Any) -> Iterator[bytes]:
    """Yield the compact UTF-8 JSON encoding of ``value`` in bounded chunks.

    The bytes equal ``json.dumps(value, ensure_ascii=False, separators=(",", ":"))``
    encoded to UTF-8. No chunk holds more than one string slice of escaped text.
    """
    return _walk(value)


def _json_key(key: Any) -> str:
    if isinstance(key, str):
        return key
    if key is True:
        return "true"
    if key is False:
        return "false"
    if key is None:
        return "null"
    if isinstance(key, int | float):
        return json.dumps(key)
    raise TypeError(f"keys must be str, int, float, bool or None, not {type(key).__name__}")


def _walk_string(text: str) -> Iterator[bytes]:
    yield b'"'
    for start in range(0, len(text), REPLY_STRING_SLICE):
        yield encode_basestring(text[start : start + REPLY_STRING_SLICE])[1:-1].encode("utf-8")
    yield b'"'


def _walk(value: Any) -> Iterator[bytes]:
    if isinstance(value, str):
        yield from _walk_string(value)
    elif value is None or isinstance(value, bool | int | float):
        yield json.dumps(value).encode("utf-8")
    elif isinstance(value, dict):
        yield b"{"
        for index, (key, item) in enumerate(value.items()):
            if index:
                yield b","
            yield from _walk_string(_json_key(key))
            yield b":"
            yield from _walk(item)
        yield b"}"
    elif isinstance(value, list | tuple):
        yield b"["
        for index, item in enumerate(value):
            if index:
                yield b","
            yield from _walk(item)
        yield b"]"
    else:
        raise TypeError(f"Object of type {type(value).__name__} is not JSON serializable")


def _measure(reply: Any, cap: int) -> tuple[int, bool]:
    """Count the encoded reply, stopping at the first chunk that passes ``cap``."""
    size = 0
    for chunk in _iter_json(reply):
        size += len(chunk)
        if size > cap:
            return size, True
    return size, False


def _encode_reply(reply: Any, cap: int) -> tuple[int, Callable[[], Iterator[bytes]]] | None:
    """Count the encoded reply up to ``cap``; return its size and a re-encoder, or None."""
    size, over = _measure(reply, cap)
    if over:
        return None
    return size, lambda: _iter_json(reply)


def _streamed(encoded: tuple[int, Callable[[], Iterator[bytes]]]) -> Response:
    size, body = encoded
    return StreamingResponse(
        body(), media_type="application/json", headers={"content-length": str(size)}
    )


def _route_reply(reply: Any) -> Response:
    encoded = _encode_reply(reply, COMPAT_ROUTE_REPLY_MAX_BYTES)
    if encoded is None:
        return JSONResponse(status_code=500, content={"error": "reply too large"})
    return _streamed(encoded)


# ---------------------------------------------------------------------------
# Request fields
# ---------------------------------------------------------------------------


class _Refused(Exception):
    """A refusal answered as ``status`` with ``content``, before any dispatch."""

    def __init__(self, status: int, content: dict[str, Any]) -> None:
        super().__init__(status)
        self.status = status
        self.content = content


async def _read_payload(request: Request) -> dict[str, Any]:
    try:
        payload = json.loads(await request.body())
    except (ValueError, UnicodeError, RecursionError) as exc:
        raise _Refused(400, _INVALID_REQUEST) from exc
    if not isinstance(payload, dict):
        raise _Refused(400, _INVALID_REQUEST)
    return payload


def _str_field(payload: dict[str, Any], key: str) -> str | None:
    value = payload.get(key)
    if value is not None and not isinstance(value, str):
        raise _Refused(400, _INVALID_REQUEST)
    return value


def _name_field(payload: dict[str, Any], key: str) -> str:
    value = payload.get(key)
    if not isinstance(value, str) or not value:
        raise _Refused(400, _INVALID_REQUEST)
    return value


def _object_field(payload: dict[str, Any], key: str) -> dict[str, Any]:
    value = payload.get(key)
    if value is None:
        return {}
    if not isinstance(value, dict):
        raise _Refused(400, _INVALID_REQUEST)
    return value


@dataclass(frozen=True, slots=True)
class _Authority:
    pipeline_execution_id: str | None
    launcher_bound: bool
    launcher_user_id: str | None


def _authority(value: Any) -> _Authority:
    """The typed daemon-owned authority, or a 400 for any other shape."""
    if not isinstance(value, dict) or set(value) != _AUTHORITY_KEYS:
        raise _Refused(400, _NOT_ALLOWED)
    pipeline = value["pipeline_execution_id"]
    bound = value["launcher_bound"]
    user = value["launcher_user_id"]
    if (
        value["class"] != _DAEMON_OWNED
        or not isinstance(bound, bool)
        or not (pipeline is None or isinstance(pipeline, str))
        or not (user is None or isinstance(user, str))
        or (not bound and user is not None)
    ):
        raise _Refused(400, _NOT_ALLOWED)
    return _Authority(pipeline, bound, user)


def _decided_pair(payload: dict[str, Any]) -> tuple[str | None, str | None] | None:
    if "decided" not in payload:
        return None
    decided = payload["decided"]
    if not isinstance(decided, dict) or set(decided) != {"session_id", "project_id"}:
        raise _Refused(400, _INVALID_REQUEST)
    session = decided["session_id"]
    project = decided["project_id"]
    if not (session is None or isinstance(session, str)) or not (
        project is None or isinstance(project, str)
    ):
        raise _Refused(400, _INVALID_REQUEST)
    return session, project


# ---------------------------------------------------------------------------
# Caller context
# ---------------------------------------------------------------------------


@dataclass(frozen=True, slots=True)
class _Caller:
    """The derived pair (the effective session and the scope project), or a refusal."""

    session_id: str | None
    project_id: str | None
    refusal: str | None = None


def _service(server: HTTPServer) -> Any:
    service = server.tool_proxy
    if service is None:
        raise _Refused(503, {"error": "tool proxy unavailable"})
    return service


async def _effective_session(service: Any, session_id: str | None) -> str | None:
    try:
        return await asyncio.to_thread(service._get_effective_session_id, session_id)
    except ValueError:
        return session_id


def _session_project(service: Any, session_id: str | None) -> str | None:
    """The session's project, read as Python's dispatch reads it."""
    if not session_id:
        return None
    session_manager = getattr(service, "session_manager", None)
    if session_manager is None:
        hook_manager = service._resolve_hook_manager()
        session_manager = getattr(hook_manager, "_session_manager", None) if hook_manager else None
    if session_manager is None:
        return None
    project = getattr(session_manager.get(session_id), "project_id", None)
    return project if isinstance(project, str) and project else None


async def _dispatch_project(service: Any, caller: _Caller) -> str:
    """The project Python's dispatch uses: global scope, session, explicit, then fallback."""
    session_project = await asyncio.to_thread(_session_project, service, caller.session_id)
    return caller_project_id(
        service, session_project_id=session_project, project_id=caller.project_id, scope=None
    )


@asynccontextmanager
async def _bound_caller(
    server: HTTPServer, request: Request, payload: dict[str, Any], service: Any
) -> AsyncIterator[_Caller]:
    """Bind the caller context for the payload's surface, as Python's own route binds it."""
    surface = payload.get("surface")
    if surface == "rest":
        arguments = _object_field(payload, "arguments")
        body = _object_field(payload, "body")
        tokens = await request_context._set_context_for_request(server, arguments, request)
        try:
            project = _http_request_scope(request, server, tokens, body)
            session = await _effective_session(service, tokens.resolved_session_id)
            yield _Caller(session, project)
        finally:
            request_context._reset_context(tokens)
    elif surface == "mcp":
        tools = server._tools_handler
        if tools is None:
            raise _Refused(503, {"error": "tool proxy unavailable"})
        session_ref = _str_field(payload, "session_id")
        project_ref = _str_field(payload, "project_id")
        principal_token = request_context.bind_request_principal(server, request)
        try:
            tokens = await tools._seed_call_context(session_ref, project_ref)
            try:
                refusal = await tools._caller_session_refusal(session_ref, tokens)
                mcp_project = project_ref or tools._caller_project_ref()
                session = await _effective_session(service, tokens.resolved_session_id)
                yield _Caller(session, mcp_project, refusal)
            finally:
                reset_seeded_contexts(tokens)
        finally:
            reset_request_principal(principal_token)
    else:
        raise _Refused(400, _INVALID_REQUEST)


async def _daemon_principal() -> None:
    """A daemon-owned call has no request principal."""
    return None


@asynccontextmanager
async def _daemon_caller(
    server: HTTPServer, payload: dict[str, Any], authority: _Authority, service: Any
) -> AsyncIterator[_Caller]:
    """Bind a daemon-owned call as a pipeline MCP step binds, under its launcher's scope."""
    session_ref = _str_field(payload, "session_id")
    project_ref = _str_field(payload, "project_id")
    database = require_hub_database(getattr(server.services, "database", None))
    if authority.launcher_bound:
        caller_token = bind_caller(authority.launcher_user_id, database)
    else:
        # No launcher, or a break-glass one: run unbound, as Python's own pipeline does.
        caller_token = unbind_caller()
    try:
        session_manager = server.session_manager
        tokens = await resolve_and_seed_contexts(
            session_ref=session_ref,
            session_manager=session_manager,
            project_ref=project_ref,
            session_ref_origin="ambient",
            project_ref_is_fallback=True,
            db=getattr(session_manager, "db", None),
        )
        tokens.principal_token = set_request_principal(_daemon_principal)
        tokens.daemon_execution_token = set_daemon_execution()
        pipeline_token = (
            set_pipeline_execution(authority.pipeline_execution_id)
            if authority.pipeline_execution_id is not None
            else None
        )
        try:
            session = await _effective_session(service, tokens.resolved_session_id)
            yield _Caller(session, project_ref)
        finally:
            reset_seeded_contexts(tokens)
            if pipeline_token is not None:
                reset_pipeline_execution(pipeline_token)
    finally:
        reset_caller(caller_token)


# ---------------------------------------------------------------------------
# Prepared calls and policy tickets
# ---------------------------------------------------------------------------

# A policy ticket is redeemable for this many seconds after it is issued.
POLICY_TICKET_TTL_SECONDS = 60.0
# Issuing fails closed while this many unexpired tickets are held.
POLICY_TICKET_MAX = 4096
# The error_code of a prepared call whose decided target no longer resolves to its ticket's.
PREPARED_TARGET_CHANGED = "PREPARED_TARGET_CHANGED"


@dataclass(frozen=True, slots=True)
class ExternalTarget:
    """An external server, by the ``MCPServerConfig.id`` Python's dispatch keys on."""

    config_id: str


@dataclass(frozen=True, slots=True, eq=False)
class InternalTarget:
    """An internal server, by its registry object; a replaced registry is another target."""

    registry: InternalToolRegistry


type PolicyTarget = ExternalTarget | InternalTarget


@dataclass(frozen=True, slots=True)
class PolicyTicket:
    """One allowed decision: the decided tuple, the decided pair and the concrete target."""

    server_name: str
    tool_name: str
    args_digest: str
    session_id: str | None
    project_id: str | None
    target: PolicyTarget
    expires_at: float


# Tickets by id. They live only in the worker process that issued them, so a replacement
# generation starts with none.
_POLICY_TICKETS: dict[str, PolicyTicket] = {}


def _args_digest(arguments: dict[str, Any]) -> str:
    canonical = json.dumps(arguments, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def issue_policy_ticket(
    *,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    session_id: str | None,
    project_id: str | None,
    target: PolicyTarget,
) -> str:
    """Store a single-use ticket for one allowed decision and return its id.

    Raises ``RuntimeError`` while ``POLICY_TICKET_MAX`` unexpired tickets are held, so a
    decision that cannot be fenced fails closed.
    """
    now = time.monotonic()
    tickets = _POLICY_TICKETS
    for expired in [key for key, held in tickets.items() if held.expires_at <= now]:
        del tickets[expired]
    if len(tickets) >= POLICY_TICKET_MAX:
        raise RuntimeError("policy ticket store is full")
    ticket_id = secrets.token_urlsafe(32)
    tickets[ticket_id] = PolicyTicket(
        server_name=server_name,
        tool_name=tool_name,
        args_digest=_args_digest(arguments),
        session_id=session_id,
        project_id=project_id,
        target=target,
        expires_at=now + POLICY_TICKET_TTL_SECONDS,
    )
    return ticket_id


def _take_policy_ticket(ticket_id: str) -> PolicyTicket | None:
    """Remove and return the ticket, or None when it is absent or expired."""
    ticket = _POLICY_TICKETS.pop(ticket_id, None)
    if ticket is None or ticket.expires_at <= time.monotonic():
        return None
    return ticket


def _prepared_ticket_id(payload: dict[str, Any]) -> str:
    prepared = payload["prepared"]
    if not isinstance(prepared, dict) or set(prepared) != {"ticket"}:
        raise _Refused(400, _INVALID_REQUEST)
    ticket_id = prepared["ticket"]
    if not isinstance(ticket_id, str):
        raise _Refused(400, _INVALID_REQUEST)
    return ticket_id


def _redeem_policy_ticket(
    ticket_id: str,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    decided: tuple[str | None, str | None],
) -> PolicyTicket:
    """Steps 1 and 2: take the ticket and refuse one issued for another call or pair."""
    ticket = _take_policy_ticket(ticket_id)
    if ticket is None:
        raise _Refused(409, {**_PREPARED_REFUSED, "reason": "ticket_invalid"})
    if (
        ticket.server_name != server_name
        or ticket.tool_name != tool_name
        or ticket.args_digest != _args_digest(arguments)
        or (ticket.session_id, ticket.project_id) != decided
    ):
        raise _Refused(409, {**_PREPARED_REFUSED, "reason": "ticket_mismatch"})
    return ticket


@dataclass(frozen=True, slots=True)
class _PreparedCall:
    """A redeemed prepared call: the decided tuple, its ticket and the dispatch settings."""

    ticket: PolicyTicket
    arguments: dict[str, Any]
    timeout: float


def _target_changed(
    server_name: str, tool_name: str, arguments: dict[str, Any], *, replaced: bool
) -> _CallToolOutcome:
    result: dict[str, Any] = {
        "success": False,
        "error": f"The decided target of '{server_name}/{tool_name}' changed after its decision",
        "error_code": PREPARED_TARGET_CHANGED,
        "server_name": server_name,
        "tool_name": tool_name,
    }
    if replaced:
        result["reason"] = "target_replaced"
    return _CallToolOutcome(
        result, ProxyOutcomeClass.INVALID_CALL, None, server_name, tool_name, arguments
    )


def _resolves_to_ticket(service: Any, ticket: PolicyTicket, project_id: str) -> bool | None:
    """Steps 4 and 4a: True for the ticket's target, False when replaced, None when gone."""
    name = ticket.server_name
    internal_manager = service._internal_manager
    if internal_manager is not None and internal_manager.is_internal(name):
        if not _server_is_dispatchable(service, name):
            return None
        target = ticket.target
        return isinstance(target, InternalTarget) and (
            internal_manager.get_registry(name) is target.registry
        )
    config = resolve_server(service, name, project_id=project_id)
    if config is None or config.name != name:
        return None
    return isinstance(ticket.target, ExternalTarget) and config.id == ticket.target.config_id


def _target_still_live(service: Any, ticket: PolicyTicket) -> bool:
    """Step 7a: the ticket's target is still the live one under its name, checked with no await."""
    name = ticket.server_name
    target = ticket.target
    internal_manager = service._internal_manager
    if isinstance(target, InternalTarget):
        return internal_manager is not None and internal_manager.get_registry(name) is (
            target.registry
        )
    if internal_manager is not None and internal_manager.is_internal(name):
        return False
    config = service._mcp_manager.get_server_config(target.config_id)
    return config is not None and config.name == name


async def _call_prepared_impl(
    service: Any, request: _PreparedCall, caller: _Caller, dispatch_project: str
) -> _CallToolOutcome:
    """Dispatch a prepared call on its decided tuple, fenced by its policy ticket.

    Python's pre-pass steps (alias, the create_task default, session references and
    namespace re-entry) already ran before the decision and never run again here.
    """
    ticket = request.ticket
    server_name, tool_name = ticket.server_name, ticket.tool_name
    arguments = dict(request.arguments)
    if server_name == "gobby":
        return _target_changed(server_name, tool_name, arguments, replaced=False)
    resolved = _resolves_to_ticket(service, ticket, dispatch_project)
    if resolved is not True:
        return _target_changed(server_name, tool_name, arguments, replaced=resolved is False)
    try:
        session_id = await asyncio.to_thread(service._get_effective_session_id, caller.session_id)
    except ValueError as exc:
        result = {
            "success": False,
            "error": f"Invalid session reference {caller.session_id!r}: {exc}",
            "error_code": ToolProxyErrorCode.INVALID_ARGUMENTS.value,
            "server_name": server_name,
            "tool_name": tool_name,
        }
        return _CallToolOutcome(
            result, ProxyOutcomeClass.INVALID_CALL, None, server_name, tool_name, arguments
        )
    target = ticket.target
    dispatch_id = target.config_id if isinstance(target, ExternalTarget) else None
    connect_failure = None
    # Schema pre-validation with injection, as _call_tool_impl runs it (parity-tested).
    if service._validate_arguments:
        schema_result: dict[str, Any] | None = None
        try:
            schema_result = await service.get_tool_schema(
                server_name, tool_name, project_id=dispatch_project, server_id=dispatch_id
            )
        except Exception as schema_error:
            connect_failure = _connect_failure_cause(schema_error)
            if connect_failure is None:
                logger.debug("Could not fetch schema for pre-validation: %s", schema_error)
        if schema_result and schema_result.get("success"):
            input_schema = schema_result.get("tool", {}).get("inputSchema", {})
            if input_schema:
                _inject_required_session_id_argument(arguments, input_schema, session_id)
                _inject_required_project_id_argument(arguments, input_schema, dispatch_project)
                validation_errors = service._check_arguments(arguments, input_schema)
                if validation_errors:
                    result = await asyncio.to_thread(
                        build_invalid_arguments_response,
                        server_name=server_name,
                        tool_name=tool_name,
                        validation_errors=validation_errors,
                        input_schema=input_schema,
                        error_message=None,
                    )
                    return _CallToolOutcome(
                        result,
                        ProxyOutcomeClass.INVALID_CALL,
                        session_id,
                        server_name,
                        tool_name,
                        arguments,
                    )
    # Steps 7a and 7b, with no await between them: the checked target is the invoked one.
    if not _target_still_live(service, ticket):
        return _target_changed(server_name, tool_name, arguments, replaced=True)
    result = await _execute_tool_dispatch(
        service=service,
        server_name=server_name,
        tool_name=tool_name,
        arguments=arguments,
        effective_session_id=session_id,
        project_id=dispatch_project,
        emit_after_workflow=False,
        timeout=request.timeout,
        wrapper_originated=False,
        intent=None,
        offload=False,
        dispatch_id=dispatch_id,
        connect_failure=connect_failure,
        registry=target.registry if isinstance(target, InternalTarget) else None,
    )
    return _CallToolOutcome(
        result, ProxyOutcomeClass.EXECUTED, session_id, server_name, tool_name, arguments
    )


# ---------------------------------------------------------------------------
# Routes
# ---------------------------------------------------------------------------


def _result_value(result: Any) -> tuple[str, Any]:
    if isinstance(result, CallToolResult):
        return "call_tool_result", result.model_dump(mode="json", by_alias=True)
    if isinstance(result, dict):
        return "dict", to_json_safe(result)
    return "other", to_json_safe(result)


def _call_timeout(server: HTTPServer, payload: dict[str, Any]) -> float:
    timeout = payload.get("timeout")
    if isinstance(timeout, int | float) and not isinstance(timeout, bool) and timeout > 0:
        return float(timeout)
    return _mcp_call_timeout(server)


async def _call(server: HTTPServer, request: Request) -> Response:
    payload = await _read_payload(request)
    daemon_owned = request.scope.get(COMPAT_DAEMON_OWNED_SCOPE_KEY) is True
    if daemon_owned != ("authority" in payload) or daemon_owned != (
        payload.get("surface") == "daemon"
    ):
        raise _Refused(400, _NOT_ALLOWED)
    server_name = _name_field(payload, "server_name")
    tool_name = _name_field(payload, "tool_name")
    arguments = _object_field(payload, "arguments")
    cli_internal = payload.get("cli_internal", False)
    if not isinstance(cli_internal, bool):
        raise _Refused(400, _INVALID_REQUEST)
    service = _service(server)
    decided: tuple[str | None, str | None] | None = None
    prepared: _PreparedCall | None = None
    if daemon_owned:
        authority = _authority(payload["authority"])
        if "decided" in payload or "prepared" in payload:
            raise _Refused(400, _NOT_ALLOWED)
        bound = _daemon_caller(server, payload, authority, service)
    else:
        decided = _decided_pair(payload)
        if "prepared" in payload:
            if decided is None:
                raise _Refused(400, {"error": "prepared_requires_decided"})
            ticket = _redeem_policy_ticket(
                _prepared_ticket_id(payload), server_name, tool_name, arguments, decided
            )
            prepared = _PreparedCall(ticket, arguments, _call_timeout(server, payload))
        bound = _bound_caller(server, request, payload, service)
    async with bound as caller:
        if caller.refusal is not None:
            return _route_reply({"compat": 1, "refusal": caller.refusal})
        if decided is not None and decided != (caller.session_id, caller.project_id):
            raise _Refused(409, {"error": "caller_context_changed"})
        cli_token = cli_internal_request.set(cli_internal)
        try:
            if prepared is not None:
                dispatch_project = await _dispatch_project(service, caller)
                outcome = await _call_prepared_impl(service, prepared, caller, dispatch_project)
            else:
                outcome = await _call_tool_impl(
                    service,
                    server_name,
                    tool_name,
                    arguments,
                    session_id=caller.session_id,
                    enforce_workflow=False,
                    timeout=_call_timeout(server, payload),
                    wrapper_originated=False,
                    project_id=caller.project_id,
                    offload=False,
                )
                dispatch_project = await _dispatch_project(service, caller)
        finally:
            cli_internal_request.reset(cli_token)
    executed = outcome.outcome_class == ProxyOutcomeClass.EXECUTED
    result_type, result = _result_value(outcome.result)
    reply: dict[str, Any] = {
        "compat": 1,
        "dispatched": executed,
        "outcome_class": outcome.outcome_class.value,
        "server_name": outcome.server_name,
        "tool_name": outcome.tool_name,
        "arguments": outcome.arguments,
        "effective_session_id": caller.session_id,
        "project_id": dispatch_project,
        "result_type": result_type,
        "result": result,
    }
    if isinstance(result, dict) and isinstance(result.get("error_code"), str):
        reply["error_code"] = result["error_code"]
        # Only the prepared branch's own refusal (never a handler's result) carries a reason.
        if (
            prepared is not None
            and not executed
            and result["error_code"] == PREPARED_TARGET_CHANGED
            and "reason" in result
        ):
            reply["reason"] = result["reason"]
    size, over = _measure(reply, COMPAT_CALL_REPLY_MAX_BYTES)
    if not over:
        return _streamed((size, lambda: _iter_json(reply)))
    # The handler ran once; only its result is withheld, and the count is a lower bound.
    return _route_reply(
        {
            "compat": 1,
            "dispatched": executed,
            "outcome_class": outcome.outcome_class.value,
            "result_type": "too_large",
            "result_bytes": size,
        }
    )


async def _context(server: HTTPServer, request: Request) -> Response:
    payload = await _read_payload(request)
    service = _service(server)
    async with _bound_caller(server, request, payload, service) as caller:
        if caller.refusal is not None:
            return _route_reply({"compat": 1, "refusal": caller.refusal})
        dispatch_project = await _dispatch_project(service, caller)
        reply: dict[str, Any] = {
            "compat": 1,
            "session_id": caller.session_id,
            "project_id": caller.project_id,
            "dispatch_project_id": dispatch_project,
        }
        if payload.get("surface") == "rest" and caller.project_id is not None:
            body = _object_field(payload, "body")
            checks = server_resolution(
                server,
                service,
                body,
                scope_project=caller.project_id,
                dispatch_project=dispatch_project,
            )
            if checks is not None:
                reply["server_resolution"] = checks
    return _route_reply(reply)


async def _list(server: HTTPServer, request: Request) -> Response:
    payload = await _read_payload(request)
    if not isinstance(payload.get("brief", True), bool):
        raise _Refused(400, _INVALID_REQUEST)
    # Python's list_tools has one form, already brief, so either value answers that dict.
    service = _service(server)
    listed = await service.list_tools(
        _str_field(payload, "server_name") or "gobby",
        session_id=_str_field(payload, "session_id"),
        project_id=_str_field(payload, "project_id"),
        enforce_workflow=False,
    )
    return _route_reply(to_json_safe(listed))


async def _schema(server: HTTPServer, request: Request) -> Response:
    payload = await _read_payload(request)
    service = _service(server)
    schema = await service.get_tool_schema(
        _name_field(payload, "server_name"),
        _name_field(payload, "tool_name"),
        project_id=_str_field(payload, "project_id"),
    )
    return _route_reply(to_json_safe(schema))


async def _answer(
    route: str,
    handler: Callable[[HTTPServer, Request], Any],
    server: HTTPServer,
    request: Request,
) -> Response:
    """Run one route, answering refusals and hiding unexpected exception text."""
    try:
        response: Response = await handler(server, request)
        return response
    except _Refused as refused:
        return JSONResponse(status_code=refused.status, content=refused.content)
    except HTTPException:
        # Python's own refusals (403 agent-run identity, 409 SESSION_REQUIRED) keep its shape.
        raise
    except Exception as exc:
        logger.exception("Compat %s failed: %s", route, exc)
        return JSONResponse(status_code=500, content={"error": "internal error"})


def create_compat_router(server: HTTPServer) -> APIRouter:
    """Create the compatibility router: tools/context, tools/list, tools/schema, tools/call."""
    router = APIRouter(prefix=COMPAT_PREFIX)

    @router.post("/tools/context")
    async def tools_context(request: Request) -> Response:
        return await _answer("tools/context", _context, server, request)

    @router.post("/tools/list")
    async def tools_list(request: Request) -> Response:
        return await _answer("tools/list", _list, server, request)

    @router.post("/tools/schema")
    async def tools_schema(request: Request) -> Response:
        return await _answer("tools/schema", _schema, server, request)

    @router.post("/tools/call")
    async def tools_call(request: Request) -> Response:
        return await _answer("tools/call", _call, server, request)

    return router
