"""The loopback compatibility endpoint, through the assembled app and its real middleware.

Every request goes through ``create_app``'s stack as raw ASGI, so a test controls the
transport peer, raw header bytes and each body message, and counts the body bytes the
app reads. Every tool, server, project, session and pipeline row is synthetic.
"""

from __future__ import annotations

import asyncio
import copy
import json
import math
import threading
import time
import uuid
from collections.abc import Iterator, Mapping
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock
from urllib.parse import urlsplit

import pytest
from fastapi import FastAPI
from fastapi.routing import APIRoute
from mcp.types import CallToolResult, ListToolsResult, TextContent, Tool
from starlette.middleware import Middleware
from starlette.requests import HTTPConnection
from starlette.types import ASGIApp, Message, Receive, Scope, Send

import gobby.runner_backend as runner_backend
from gobby.communications.models import ChannelConfig
from gobby.config.app import DaemonConfig
from gobby.hooks.hook_manager import HookManager
from gobby.hub.caller_scope import current_caller, require_machine_owned
from gobby.hub.node_client import NodeCommandError
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPServerConfig
from gobby.mcp_proxy.server import GobbyDaemonTools
from gobby.mcp_proxy.services import tool_execution
from gobby.mcp_proxy.services.output_repair import (
    DEVIATIONS_KEY,
    NULL_POLICY_DROP,
    get_schema_index,
    repair_call_result,
)
from gobby.mcp_proxy.services.server_resolution import manager_of
from gobby.mcp_proxy.tools.communications import create_communications_registry
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.mcp_proxy.wait_tools import (
    MCP_WRAPPER_PROTOCOL_VERSION,
    MCP_WRAPPER_PROTOCOL_VERSION_HEADER,
)
from gobby.servers.auth_service import AuthService
from gobby.servers.grant_auth import AuthDecision
from gobby.servers.http import HTTPServer
from gobby.servers.routes.mcp.endpoints import compat
from gobby.servers.routes.mcp.endpoints.request_context import bind_request_principal
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.auth import AuthStore
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.projects import LocalProjectManager
from gobby.storage.sessions import SessionManager
from gobby.utils.local_token import issue_agent_api_token
from gobby.utils.project_context import get_project_context
from gobby.utils.session_context import (
    current_pipeline_execution,
    get_current_session_id,
    get_request_principal,
    is_daemon_execution,
    reset_request_principal,
    reset_seeded_contexts,
)
from tests.fixtures.isolated_checkout import install_isolated_checkout_project
from tests.fixtures.postgres import TEST_USER_ID
from tests.servers.conftest import create_http_server

pytestmark = [pytest.mark.integration, pytest.mark.asyncio]

PREFIX = "/api/internal/mcp-compat"
SECRET = "compat-test-per-boot-secret"
MACHINE_ID = "21000000-0000-4000-8000-000000000001"
OTHER_MACHINE_ID = "21000000-0000-4000-8000-0000000000c2"
OTHER_USER_ID = "20000000-0000-4000-8000-0000000000c2"
FIXTURE_SERVER = "compat-fixture"
EXTERNAL_SERVER = "compat-external"
REPAIRED_SERVER = "compat-repaired"
LOOPBACK = ("127.0.0.1", 50000)
HOST = "127.0.0.1:43210"
PROOF = {"X-Gobby-Internal-Call": SECRET}
DAEMON_CLASS = {"X-Gobby-Caller-Class": "daemon_owned"}
HIDDEN = chr(0xE0061) + chr(0x202E)
E_ACUTE = chr(0xE9)
CJK = "".join(chr(code) for code in (0x6F22, 0x5B57, 0x304B, 0x306A))
NON_BMP = chr(0x1F600) + " " + chr(0x10348)
REPORT_CHANNEL = "compat-report-channel"
COMPOSE_ARGUMENTS = {
    "channel": REPORT_CHANNEL,
    "integration_branch": "0.9.0",
    "operator_timezone": "America/Chicago",
    "window_seconds": 1800,
    # Far above any real load so the test never depends on the machine it runs on.
    "load_threshold": 10_000.0,
}
_SALES_SPEC: dict[str, Any] = {
    "openapi": "3.0.3",
    "paths": {
        "/sales": {
            "get": {
                "operationId": "ListSales__get",
                "responses": {
                    "200": {
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "data": {
                                            "type": "array",
                                            "items": {
                                                "type": "object",
                                                "properties": {"id": {"type": "string"}},
                                            },
                                        }
                                    },
                                }
                            }
                        }
                    }
                },
            }
        }
    },
}


# ---------------------------------------------------------------------------
# Raw ASGI transport
# ---------------------------------------------------------------------------


@dataclass
class Reply:
    status: int
    headers: dict[str, str]
    body: bytes
    bytes_read: int
    messages_read: int

    def json(self) -> Any:
        return json.loads(self.body)


def _header_pairs(headers: Mapping[str, str | bytes]) -> list[tuple[bytes, bytes]]:
    pairs: list[tuple[bytes, bytes]] = []
    for name, value in headers.items():
        raw = value if isinstance(value, bytes) else value.encode("latin-1")
        pairs.append((name.lower().encode("latin-1"), raw))
    return pairs


async def _asgi(
    app: ASGIApp,
    path: str,
    *,
    headers: Mapping[str, str | bytes] | None = None,
    body: bytes | None = None,
    chunks: list[bytes] | None = None,
    method: str = "POST",
    client: tuple[str, int] = LOOPBACK,
) -> Reply:
    """Drive one HTTP request through ``app``, counting the body bytes it reads."""
    request_headers: dict[str, str | bytes] = {"host": HOST}
    if chunks is None:
        chunks = [body if body is not None else b""]
        request_headers["content-length"] = str(len(chunks[0]))
    request_headers.update(headers or {})
    pending = list(chunks)
    counts = {"bytes": 0, "messages": 0}
    done = asyncio.Event()
    started: dict[str, Any] = {}
    parts: list[bytes] = []

    async def receive() -> Message:
        if pending:
            chunk = pending.pop(0)
            counts["bytes"] += len(chunk)
            counts["messages"] += 1
            return {"type": "http.request", "body": chunk, "more_body": bool(pending)}
        await done.wait()
        return {"type": "http.disconnect"}

    async def send(message: Message) -> None:
        if message["type"] == "http.response.start":
            started.update(message)
        elif message["type"] == "http.response.body":
            parts.append(message.get("body", b""))
            if not message.get("more_body", False):
                done.set()

    path, _, query = path.partition("?")
    scope: Scope = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": method,
        "scheme": "http",
        "path": path,
        "raw_path": path.encode("latin-1"),
        "root_path": "",
        "query_string": query.encode("latin-1"),
        "headers": _header_pairs(request_headers),
        "client": client,
        "server": ("127.0.0.1", 43210),
    }
    await app(scope, receive, send)
    done.set()
    response_headers = {
        key.decode("latin-1"): value.decode("latin-1") for key, value in started.get("headers", [])
    }
    return Reply(
        status=int(started.get("status", 0)),
        headers=response_headers,
        body=b"".join(parts),
        bytes_read=counts["bytes"],
        messages_read=counts["messages"],
    )


def _json(payload: Any) -> bytes:
    return json.dumps(payload).encode("utf-8")


# ---------------------------------------------------------------------------
# The synthetic world
# ---------------------------------------------------------------------------


@dataclass
class Probes:
    """What the synthetic tools observed, one record per handler call."""

    echo: list[dict[str, Any]] = field(default_factory=list)
    machine: list[dict[str, Any]] = field(default_factory=list)
    payload: list[str] = field(default_factory=list)
    sync_threads: list[int] = field(default_factory=list)
    create_task: list[dict[str, Any]] = field(default_factory=list)
    external: list[str] = field(default_factory=list)
    between: list[dict[str, Any]] = field(default_factory=list)


@dataclass
class World:
    server: HTTPServer
    app: FastAPI
    db: HubDatabase
    tools: GobbyDaemonTools
    probes: Probes
    workflow_handler: MagicMock
    metrics: MagicMock
    comms: MagicMock
    project_id: str
    other_project_id: str
    project_root: Path
    session_id: str
    session_seq: int
    run_id: str
    agent_token: str
    cron_session_id: str
    repaired_server_id: str

    @property
    def agent(self) -> dict[str, str]:
        return {
            "Authorization": f"Bearer {self.agent_token}",
            "X-Gobby-Session-Id": self.session_id,
            "X-Gobby-Project-Id": self.project_id,
            "X-Gobby-Agent-Run-Id": self.run_id,
        }

    @property
    def operator(self) -> dict[str, str]:
        """The private identity the front door forwards for a verified operator API key."""
        return {
            "X-Gobby-Front-Door": SECRET,
            "X-Gobby-User-Id": TEST_USER_ID,
            "X-Gobby-Machine-Id": MACHINE_ID,
            "X-Gobby-Key-Id": "compat-operator-key",
            "X-Gobby-Project-Id": self.project_id,
        }

    @property
    def operator_bare(self) -> dict[str, str]:
        """The operator identity with no project header, so a body project can apply."""
        return {
            name: value for name, value in self.operator.items() if name != "X-Gobby-Project-Id"
        }


def _ensure_user(db: HubDatabase, user_id: str, email: str) -> None:
    db.execute(
        """
        INSERT INTO users (id, email, name, password_hash)
        VALUES (%s, %s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (user_id, email, "Compat caller", "not-a-password"),
    )


def _fixture_registry(probes: Probes) -> InternalToolRegistry:
    registry = InternalToolRegistry(FIXTURE_SERVER)

    async def echo(value: str) -> dict[str, Any]:
        try:
            principal = "set" if await get_request_principal() is not None else "none"
        except LookupError:
            principal = "unset"
        caller = current_caller()
        project = get_project_context()
        probes.echo.append(
            {
                "value": value,
                "session": get_current_session_id(),
                "project": project.get("id") if project else None,
                "principal": principal,
                "daemon": is_daemon_execution(),
                "pipeline": current_pipeline_execution(),
                "caller_bound": caller is not None,
                "caller_user": caller.user_id if caller is not None else None,
            }
        )
        return {"value": value}

    def machine_probe(machine_id: str) -> dict[str, Any]:
        caller = current_caller()
        try:
            require_machine_owned(machine_id)
            outcome = "allowed"
        except NodeCommandError as exc:
            outcome = exc.code
        record = {
            "bound": caller is not None,
            "user_id": caller.user_id if caller is not None else None,
            "outcome": outcome,
        }
        probes.machine.append(record)
        return record

    def payload(kind: str, size: int) -> str:
        probes.payload.append(kind)
        return ("\x01" if kind == "control" else "a") * size

    def sync_probe() -> dict[str, int]:
        probes.sync_threads.append(threading.get_ident())
        return {"thread": threading.get_ident()}

    string = {"type": "string"}
    registry.register(
        "echo",
        "Echo a value and record the caller context",
        {"type": "object", "properties": {"value": string}, "required": ["value"]},
        echo,
    )
    registry.register(
        "machine_probe",
        "Check machine ownership for the bound caller",
        {"type": "object", "properties": {"machine_id": string}, "required": ["machine_id"]},
        machine_probe,
    )
    registry.register(
        "payload",
        "Return a string of the requested kind and size",
        {
            "type": "object",
            "properties": {"kind": string, "size": {"type": "integer"}},
            "required": ["kind", "size"],
        },
        payload,
    )
    registry.register(
        "sync_probe",
        "Record the thread a synchronous tool runs on",
        {"type": "object", "properties": {}},
        sync_probe,
    )
    return registry


def _task_registry(probes: Probes) -> InternalToolRegistry:
    """A synthetic stand-in for the task server's create_task."""
    registry = InternalToolRegistry("gobby-tasks")

    def create_task(title: str, project: str | None = None) -> dict[str, Any]:
        probes.create_task.append({"title": title, "project": project})
        return {"id": "synthetic-task", "project": project}

    registry.register(
        "create_task",
        "Record a synthetic task creation",
        {
            "type": "object",
            "properties": {"title": {"type": "string"}, "project": {"type": "string"}},
            "required": ["title"],
        },
        create_task,
    )
    return registry


class _FakeExternalSession:
    """One downstream MCP session for the two synthetic external servers."""

    def __init__(self, probes: Probes) -> None:
        self.probes = probes

    async def list_tools(self) -> ListToolsResult:
        # Pre-dispatch schema validation lists the server's tools before every call.
        schema = {"type": "object", "properties": {}}
        return ListToolsResult(
            tools=[Tool(name=name, inputSchema=schema) for name in ("ListSales", "fetch")]
        )

    async def call_tool(self, tool_name: str, arguments: dict[str, Any]) -> CallToolResult:
        self.probes.external.append(tool_name)
        if tool_name == "ListSales":
            payload = {"data": [{"id": 1}]}
            return CallToolResult(
                content=[TextContent(type="text", text=json.dumps(payload))],
                structuredContent=copy.deepcopy(payload),
                isError=False,
            )
        return CallToolResult(content=[TextContent(type="text", text=f"external{HIDDEN}")])


def _comms_manager() -> MagicMock:
    manager = MagicMock()
    manager.list_channels.return_value = []
    manager.resolve_operator_conversation.return_value = {
        "conversation_id": "dm:42",
        "session_id": None,
    }
    message = MagicMock(
        status="sent", id=str(uuid.uuid4()), error=None, platform_message_id="p1", content=None
    )
    attachment = MagicMock(
        id="att",
        message_id="delivered",
        filename="status-report.md",
        content_type="text/markdown",
        size_bytes=1,
        platform_url=None,
    )
    manager.send_attachment = AsyncMock(return_value=(message, attachment))
    return manager


class _CallerProbe:
    """Innermost middleware: records the caller scope between AuthMiddleware and the route."""

    def __init__(self, app: ASGIApp, sink: list[dict[str, Any]]) -> None:
        self.app = app
        self.sink = sink

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http" or not str(scope.get("path", "")).startswith(PREFIX):
            await self.app(scope, receive, send)
            return
        before = current_caller()
        await self.app(scope, receive, send)
        after = current_caller()
        self.sink.append(
            {
                "before_bound": before is not None,
                "before_user": before.user_id if before is not None else None,
                "after_bound": after is not None,
                "after_user": after.user_id if after is not None else None,
            }
        )


@pytest.fixture
def world(temp_db: HubDatabase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> World:
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE_ID)
    monkeypatch.setattr(runner_backend, "_front_door_secret", SECRET)
    checkout = install_isolated_checkout_project(
        temp_db, tmp_path / "checkout", name="compat-project", machine_id=MACHINE_ID
    )
    project_id = checkout.project.id
    other = LocalProjectManager(temp_db).create(name="compat-other-project")
    _ensure_user(temp_db, OTHER_USER_ID, "compat-other@example.test")
    temp_db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s) "
        "ON CONFLICT (id) DO NOTHING",
        (OTHER_MACHINE_ID, "compat-other-host", OTHER_USER_ID),
    )
    sessions = SessionManager(temp_db)
    session = sessions.register(
        external_id="compat-agent",
        machine_id=MACHINE_ID,
        source="codex",
        project_id=project_id,
        agent_depth=1,
    )
    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=session.id,
        child_session_id=session.id,
        provider="codex",
        prompt="compat endpoint test",
    )
    sessions.update_terminal_pickup_metadata(session.id, agent_run_id=run.id)
    cron = sessions.register(
        external_id=f"compat-cron-{uuid.uuid4()}",
        machine_id=MACHINE_ID,
        source="cron",
        project_id=project_id,
        agent_depth=0,
    )

    probes = Probes()
    internal = InternalRegistryManager()
    internal.add_registry(_fixture_registry(probes))
    internal.add_registry(_task_registry(probes))
    comms = _comms_manager()
    internal.add_registry(
        create_communications_registry(comms, db=temp_db, workspace_root=Path(checkout.root_path))
    )
    metrics = MagicMock()
    repaired = MCPServerConfig(
        name=REPAIRED_SERVER,
        project_id=project_id,
        transport="http",
        url="https://repaired.example.test",
        tools=[{"name": "ListSales", "description": "List sales"}],
    )
    manager = MCPClientManager(
        server_configs=[
            MCPServerConfig(
                name=EXTERNAL_SERVER,
                project_id=project_id,
                transport="http",
                url="https://external.example.test",
            ),
            repaired,
        ],
        project_id=project_id,
        metrics_manager=metrics,
    )
    monkeypatch.setattr(
        manager, "get_client_session", AsyncMock(return_value=_FakeExternalSession(probes))
    )
    workflow_handler = MagicMock()
    hook_manager = cast(
        HookManager,
        SimpleNamespace(
            _database=temp_db, _session_manager=sessions, _workflow_handler=workflow_handler
        ),
    )
    tools = GobbyDaemonTools(
        mcp_manager=manager,
        daemon_port=60887,
        websocket_port=60888,
        start_time=time.time(),
        internal_manager=internal,
        db=temp_db,
        startup_config=DaemonConfig(),
        session_manager=sessions,
        hook_manager_resolver=lambda: hook_manager,
    )
    server = create_http_server(
        database=temp_db,
        session_manager=sessions,
        project_id=project_id,
        authenticated_requests=False,
    )
    server.app.state.server = server
    server._internal_manager = internal
    server._tools_handler = tools
    bootstrap = tmp_path / "bootstrap.yaml"
    bootstrap.write_text(json.dumps({"api_key": "compat-operator-api-key"}))
    server.auth_service = AuthService(
        lambda: temp_db,
        bootstrap_file=bootstrap,
        break_glass_file=tmp_path / "absent-break-glass",
    )
    server.auth_service.bind_runtime(
        grant_service=None, local_machine_id=None, clock=None, front_door_secret=SECRET
    )
    token = issue_agent_api_token(
        cast(bytes, server.auth_service.managed_signing_key()),
        agent_run_id=run.id,
        session_id=session.id,
        project_id=project_id,
        machine_id=MACHINE_ID,
    )
    server.app.user_middleware.append(Middleware(_CallerProbe, sink=probes.between))
    seq = session.seq_num
    assert isinstance(seq, int)
    return World(
        server=server,
        app=server.app,
        db=temp_db,
        tools=tools,
        probes=probes,
        workflow_handler=workflow_handler,
        metrics=metrics,
        comms=comms,
        project_id=project_id,
        other_project_id=other.id,
        project_root=Path(checkout.root_path),
        session_id=session.id,
        session_seq=seq,
        run_id=run.id,
        agent_token=token,
        cron_session_id=cron.id,
        repaired_server_id=repaired.id,
    )


async def _compat(
    world: World,
    route: str,
    payload: Any,
    credential: Mapping[str, str | bytes],
    *,
    proof: Mapping[str, str | bytes] = PROOF,
) -> Reply:
    headers: dict[str, str | bytes] = {"content-type": "application/json"}
    headers.update(proof)
    headers.update(credential)
    return await _asgi(world.app, f"{PREFIX}/{route}", headers=headers, body=_json(payload))


async def _python_route(world: World, payload: Any, credential: Mapping[str, str]) -> Reply:
    """Python's own REST tool route, the oracle for refusal shapes."""
    headers: dict[str, str | bytes] = {"content-type": "application/json"}
    headers.update(credential)
    return await _asgi(world.app, "/api/mcp/tools/call", headers=headers, body=_json(payload))


def _call(
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    **fields: Any,
) -> dict[str, Any]:
    return {
        "surface": "rest",
        "server_name": server_name,
        "tool_name": tool_name,
        "arguments": arguments,
        "cli_internal": False,
        **fields,
    }


def _authority(**fields: Any) -> dict[str, Any]:
    return {
        "class": "daemon_owned",
        "pipeline_execution_id": None,
        "launcher_bound": False,
        "launcher_user_id": None,
        **fields,
    }


def _browser_cookie(world: World) -> str:
    """A class-A browser cookie: the operator user's ordinary signed-in session."""
    token, _expires = AuthStore(world.db).create_session(TEST_USER_ID)
    return f"gobby_session={token}"


async def _confined_cookie(world: World) -> str:
    """A confined browser cookie scoped to the world's project, minted by its agent.

    It is BrowserConfined, not class A: it has no outbound form, so gdaemon relays its
    requests whole and never presents it to the compat endpoint.
    """
    minted = await _asgi(world.app, "/api/auth/sign-in-link", headers=world.agent)
    assert minted.status == 200, minted.body
    link = urlsplit(minted.json()["url"])
    consumed = await _asgi(world.app, f"{link.path}?{link.query}", method="GET")
    assert consumed.status == 303, consumed.body
    cookie = consumed.headers["set-cookie"].split(";", 1)[0]
    assert cookie.startswith("gobby_session=")
    return cookie


def _tool_results_rows(db: HubDatabase) -> int:
    row = db.fetchone("SELECT COUNT(*) AS n FROM tool_results")
    assert row is not None
    return int(row["n"])


# ---------------------------------------------------------------------------
# Bounded wire encoding
# ---------------------------------------------------------------------------


def _compact(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


_SLICE = compat.REPLY_STRING_SLICE
_CORPUS = [
    pytest.param({"a": [1, {"b": [True, False, None]}, 2.5], "c": {}}, id="nested"),
    pytest.param({7: "int", 2.5: "float", False: "bool", None: "none"}, id="non-string-keys"),
    pytest.param([math.nan, math.inf, -math.inf], id="nan-and-infinities"),
    pytest.param(f"{CJK} {NON_BMP}", id="cjk-and-non-bmp"),
    pytest.param("".join(chr(c) for c in range(32)) + '"\\', id="c0-quote-backslash"),
    pytest.param("\x01" * _SLICE, id="slice-exact"),
    pytest.param(E_ACUTE * (_SLICE - 1), id="slice-one-under"),
    pytest.param("\n" * (_SLICE + 1), id="slice-one-over"),
]


@pytest.mark.parametrize("value", _CORPUS)
async def test_iter_json_equals_compact_json_dumps(value: Any) -> None:
    assert b"".join(compat._iter_json(value)) == _compact(value)


async def test_compat_reply_streams_nested_json_in_bounded_chunks() -> None:
    value = {
        "result": {
            "properties": {
                f"setting-{index}": {"default": [E_ACUTE, CJK, NON_BMP, 'line\n\t"', False]}
                for index in range(256)
            },
            "escaped": "\x01" * _SLICE,
        },
    }
    expected = _compact(value)
    response = compat._route_reply(value)
    sizes: list[int] = []

    async def app(scope: Scope, receive: Receive, send: Send) -> None:
        async def capture(message: Message) -> None:
            if message["type"] == "http.response.body" and (body := message.get("body")):
                sizes.append(len(body))
            await send(message)

        await response(scope, receive, capture)

    reply = await _asgi(app, f"{PREFIX}/tools/call")

    assert reply.status == 200
    assert reply.body == expected
    assert reply.headers["content-length"] == str(len(expected))
    chunk_limit = 64 * 1024
    assert max(sizes) <= chunk_limit
    assert len(sizes) <= (len(expected) + chunk_limit - 1) // chunk_limit


async def test_iter_json_lone_surrogate_raises_as_utf8_encoding_does() -> None:
    value = {"text": "lone \ud800 surrogate"}
    with pytest.raises(UnicodeEncodeError):
        _compact(value)
    with pytest.raises(UnicodeEncodeError):
        b"".join(compat._iter_json(value))


async def test_iter_json_chunks_stay_bounded_where_iterencode_does_not() -> None:
    value = "\x01" * 1_000_000
    encoder = json.JSONEncoder(ensure_ascii=False, separators=(",", ":"))
    # The control: iterencode yields the whole escaped string as one chunk.
    assert max(len(chunk) for chunk in encoder.iterencode(value)) == 6_000_002
    chunks = list(compat._iter_json(value))
    assert b"".join(chunks) == _compact(value)
    assert max(len(chunk) for chunk in chunks) <= 6 * compat.REPLY_STRING_SLICE


async def test_encode_reply_pass_one_stops_at_the_first_chunk_past_the_cap(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    original = compat._iter_json
    pulled: list[int] = []

    def counting(value: Any) -> Iterator[bytes]:
        for chunk in original(value):
            pulled.append(len(chunk))
            yield chunk

    monkeypatch.setattr(compat, "_iter_json", counting)
    reply = {"items": ["a" * 100 for _ in range(100)]}
    cap = 1_000

    encoded = compat._encode_reply(reply, cap)

    assert sum(pulled) > cap
    assert sum(pulled) - pulled[-1] <= cap
    assert encoded is None


async def test_encode_reply_counts_the_whole_reply_and_re_encodes_it() -> None:
    reply = {"compat": 1, "text": CJK + "\x01", "items": [1, 2.5, None]}

    encoded = compat._encode_reply(reply, 1_000)

    assert encoded is not None
    size, body = encoded
    assert size == len(_compact(reply))
    assert b"".join(body()) == _compact(reply)


# ---------------------------------------------------------------------------
# Proof-first admission and the body bound (assembled app)
# ---------------------------------------------------------------------------


async def test_assembled_app_registers_exact_compat_post_routes(world: World) -> None:
    routes = {
        (route.path, method)
        for route in world.app.routes
        if isinstance(route, APIRoute) and route.path.startswith(PREFIX)
        for method in route.methods
    }
    # Nothing else answers under the prefix: no mount, websocket or plain route.
    assert [
        route
        for route in world.app.routes
        if not isinstance(route, APIRoute) and str(getattr(route, "path", "")).startswith(PREFIX)
    ] == []
    assert routes == {
        (f"{PREFIX}/tools/context", "POST"),
        (f"{PREFIX}/tools/list", "POST"),
        (f"{PREFIX}/tools/schema", "POST"),
        (f"{PREFIX}/tools/call", "POST"),
        (f"{PREFIX}/tools/policy", "POST"),
    }


_BAD_PROOFS: list[Any] = [
    pytest.param(PROOF, ("192.168.1.20", 50000), id="non-loopback-peer"),
    pytest.param({}, LOOPBACK, id="missing"),
    pytest.param({"X-Gobby-Internal-Call": ""}, LOOPBACK, id="empty"),
    pytest.param({"X-Gobby-Internal-Call": "wrong-secret"}, LOOPBACK, id="wrong"),
    pytest.param(
        {"X-Gobby-Internal-Call": SECRET.encode("utf-8") + E_ACUTE.encode("utf-8")},
        LOOPBACK,
        id="non-ascii",
    ),
    pytest.param({"X-Gobby-Front-Door": SECRET}, LOOPBACK, id="front-door-in-place-of-proof"),
]


@pytest.mark.parametrize("credential_kind", ["cookie", "confined-cookie", "bearer", "none"])
@pytest.mark.parametrize(("proof", "peer"), _BAD_PROOFS)
async def test_without_the_proof_every_request_answers_an_empty_404_reading_no_body(
    world: World,
    proof: dict[str, str | bytes],
    peer: tuple[str, int],
    credential_kind: str,
) -> None:
    credential: dict[str, str | bytes] = {}
    if credential_kind == "cookie":
        credential = {"cookie": _browser_cookie(world)}
    elif credential_kind == "confined-cookie":
        credential = {"cookie": await _confined_cookie(world)}
    elif credential_kind == "bearer":
        credential = dict(world.agent)
    body = _json({"surface": "rest", "arguments": {}, "body": {"project_id": world.project_id}})

    reply = await _asgi(
        world.app,
        f"{PREFIX}/tools/context",
        headers={"content-type": "application/json", **proof, **credential},
        body=body,
        client=peer,
    )

    assert reply.status == 404
    assert reply.body == b""
    assert reply.bytes_read == 0


async def test_a_content_length_over_the_bound_answers_413_reading_no_body(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(compat, "COMPAT_BODY_MAX_BYTES", 1_024)

    reply = await _asgi(
        world.app,
        f"{PREFIX}/tools/context",
        headers={"content-type": "application/json", "content-length": "4096", **PROOF},
        chunks=[b"x" * 1_024] * 4,
    )

    assert reply.status == 413
    assert reply.json() == {"error": "request body too large"}
    assert reply.bytes_read == 0


async def test_a_chunked_body_over_the_bound_answers_413_after_at_most_one_more_message(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(compat, "COMPAT_BODY_MAX_BYTES", 1_024)
    chunk = b"x" * 256

    reply = await _asgi(
        world.app,
        f"{PREFIX}/tools/context",
        headers={"content-type": "application/json", **PROOF, **world.operator},
        chunks=[chunk] * 40,
    )

    assert reply.status == 413
    assert reply.json() == {"error": "request body too large"}
    assert reply.bytes_read <= 1_024 + len(chunk)
    assert reply.messages_read < 40


async def test_a_chunked_body_within_the_bound_reaches_auth_and_the_endpoint_whole(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(compat, "COMPAT_BODY_MAX_BYTES", 4_096)
    headers: dict[str, str | bytes] = {
        "content-type": "application/json",
        "cookie": _browser_cookie(world),
    }
    headers.update(PROOF)

    def chunked(project_id: str) -> list[bytes]:
        # The REST surface reads the caller's project from the forwarded route body.
        raw = _json({"surface": "rest", "arguments": {}, "body": {"project_id": project_id}})
        return [raw[index : index + 7] for index in range(0, len(raw), 7)]

    matched = await _asgi(
        world.app, f"{PREFIX}/tools/context", headers=headers, chunks=chunked(world.project_id)
    )
    assert matched.status == 200, matched.body
    assert matched.json()["project_id"] == world.project_id
    assert matched.json()["dispatch_project_id"] == world.project_id

    # AuthMiddleware checks body selectors only for a confined cookie, so a class-A cookie's
    # other project reaches the endpoint as it reaches Python's own routes.
    other = await _asgi(
        world.app,
        f"{PREFIX}/tools/context",
        headers=headers,
        chunks=chunked(world.other_project_id),
    )
    assert other.status == 200, other.body
    assert other.json()["project_id"] == world.other_project_id

    # A confined cookie may POST no route, so AuthMiddleware refuses it before its body
    # checks, exactly as it refuses Python's own tool route.
    confined = {"cookie": await _confined_cookie(world)}
    refused = await _asgi(
        world.app,
        f"{PREFIX}/tools/context",
        headers={**headers, **confined},
        chunks=chunked(world.project_id),
    )
    python = await _python_route(world, _call(FIXTURE_SERVER, "echo", {"value": "x"}), confined)
    assert python.status == 403
    assert refused.status == 403
    assert refused.json() == python.json()


async def test_a_chunked_operator_body_within_the_bound_reaches_the_endpoint_whole(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(compat, "COMPAT_BODY_MAX_BYTES", 4_096)
    headers: dict[str, str | bytes] = {"content-type": "application/json"}
    headers.update(PROOF)
    headers.update(world.operator_bare)
    raw = _json(
        {"surface": "rest", "arguments": {}, "body": {"project_id": world.other_project_id}}
    )

    reply = await _asgi(
        world.app,
        f"{PREFIX}/tools/context",
        headers=headers,
        chunks=[raw[index : index + 5] for index in range(0, len(raw), 5)],
    )

    assert reply.status == 200, reply.body
    assert reply.json()["project_id"] == world.other_project_id
    assert reply.bytes_read == len(raw)


async def test_a_valid_proof_without_a_credential_gets_auth_middlewares_401(
    world: World,
) -> None:
    context = {"surface": "rest", "arguments": {}, "body": {}}
    admitted = await _compat(world, "tools/context", context, world.operator)
    assert admitted.status == 200, admitted.body

    refused = await _compat(world, "tools/context", context, {})
    python = await _python_route(world, _call(FIXTURE_SERVER, "echo", {"value": "x"}), {})
    assert refused.status == 401
    assert python.status == 401
    assert refused.json() == python.json()


async def test_a_valid_proof_during_shutdown_answers_503(world: World) -> None:
    context = {"surface": "rest", "arguments": {}, "body": {}}
    admitted = await _compat(world, "tools/context", context, world.operator)
    assert admitted.status == 200, admitted.body

    world.server.services.http_admission_closed = True
    refused = await _compat(world, "tools/context", context, world.operator)
    assert refused.status == 503
    assert refused.json() == {"error": "Daemon is shutting down", "code": "shutdown_in_progress"}


# ---------------------------------------------------------------------------
# Caller context
# ---------------------------------------------------------------------------


async def test_context_on_rest_answers_the_agent_callers_pair(world: World) -> None:
    reply = await _compat(
        world, "tools/context", {"surface": "rest", "arguments": {}, "body": {}}, world.agent
    )

    assert reply.status == 200, reply.body
    assert reply.json() == {
        "compat": 1,
        "session_id": world.session_id,
        "project_id": world.project_id,
        "dispatch_project_id": world.project_id,
    }


async def test_context_on_rest_seeds_a_sessionless_callers_explicit_project(world: World) -> None:
    payload = {
        "surface": "rest",
        "arguments": {},
        "body": {"project_id": world.other_project_id},
    }
    # The oracle: Python's own route seeds the same body project for this caller.
    oracle = _call(FIXTURE_SERVER, "echo", {"value": "oracle"})
    oracle["project_id"] = world.other_project_id
    python = await _python_route(world, oracle, world.operator_bare)
    assert python.status == 200, python.body
    assert world.probes.echo[-1]["project"] == world.other_project_id

    reply = await _compat(world, "tools/context", payload, world.operator_bare)

    assert reply.status == 200, reply.body
    assert reply.json() == {
        "compat": 1,
        "session_id": None,
        "project_id": world.other_project_id,
        "dispatch_project_id": world.other_project_id,
    }


async def test_context_dispatch_project_prefers_the_sessions_project(world: World) -> None:
    payload = {
        "surface": "rest",
        "arguments": {},
        "body": {"project_id": world.other_project_id},
    }

    reply = await _compat(world, "tools/context", payload, world.agent)

    assert reply.status == 200, reply.body
    assert reply.json()["session_id"] == world.session_id
    assert reply.json()["dispatch_project_id"] == world.project_id


async def test_context_on_rest_carries_the_call_routes_server_checks(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A REST body naming a server and tool gets the call route's two server checks, each
    the one Python's own route makes for that body, which is the oracle."""
    service = world.tools.tool_proxy
    world.server.mcp_manager = manager_of(service)

    async def checks(body: dict[str, Any], credential: Mapping[str, str]) -> Any:
        payload = {"surface": "rest", "arguments": {}, "body": body}
        reply = await _compat(world, "tools/context", payload, credential)
        assert reply.status == 200, reply.body
        return reply.json().get("server_resolution")

    # The caller's global scope resolves no project server: the route answers unknown.
    global_body = {"server_name": EXTERNAL_SERVER, "tool_name": "x", "scope": "global"}
    assert await checks(global_body, world.operator_bare) == {"route": None, "unresolved": None}
    oracle = await _python_route(world, {**global_body, "arguments": {}}, world.operator_bare)
    assert oracle.json() == {
        "success": False,
        "error": f"Unknown MCP server: '{EXTERNAL_SERVER}'",
    }

    # The route resolves a name by its config, and holds an internal server as known.
    upper = {"server_name": EXTERNAL_SERVER.upper(), "tool_name": "x"}
    assert await checks(upper, world.agent) == {"route": EXTERNAL_SERVER, "unresolved": None}
    internal = {"server_name": FIXTURE_SERVER, "tool_name": "echo"}
    assert await checks(internal, world.agent) == {"route": FIXTURE_SERVER, "unresolved": None}

    # The route resolves the server but the service, aliasing it first, does not.
    monkeypatch.setattr(service, "_SERVER_SUGGESTIONS", {EXTERNAL_SERVER: "compat-missing"})
    aliased = {"server_name": EXTERNAL_SERVER, "tool_name": "x"}
    missed = tool_execution._unknown_server_result(
        service, "compat-missing", "x", project_id=world.project_id
    )
    assert await checks(aliased, world.agent) == {"route": EXTERNAL_SERVER, "unresolved": missed}
    oracle = await _python_route(world, {**aliased, "arguments": {}}, world.agent)
    assert oracle.json()["error"] == missed["error"]
    assert oracle.json()["error_code"] == missed["error_code"]

    # A null or empty server id names no server, as on the route: the name is checked.
    for absent in (None, ""):
        unknown = {**global_body, "server_id": absent}
        assert await checks(unknown, world.operator_bare) == {"route": None, "unresolved": None}
        oracle = await _python_route(world, {**unknown, "arguments": {}}, world.operator_bare)
        assert oracle.json()["error"] == f"Unknown MCP server: '{EXTERNAL_SERVER}'"
        unresolved = {**aliased, "server_id": absent}
        assert await checks(unresolved, world.agent) == {
            "route": EXTERNAL_SERVER,
            "unresolved": missed,
        }

    # A body naming a server id, or no tool, carries no checks.
    assert await checks({"server_id": "an-id", "tool_name": "x"}, world.agent) is None
    assert await checks({"server_name": EXTERNAL_SERVER}, world.agent) is None


async def test_context_on_mcp_resolves_the_session_reference_with_the_principal_bound(
    world: World,
) -> None:
    payload = {
        "surface": "mcp",
        "arguments": {},
        "session_id": f"#{world.session_seq}",
        "project_id": world.project_id,
    }

    # The operator may act as any session on /mcp, but only once its principal is bound:
    # an unseeded principal speaks for no session and would answer a refusal instead.
    reply = await _compat(world, "tools/context", payload, world.operator)
    called = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "echo", {"value": "mcp"}, surface="mcp", session_id=world.session_id),
        world.operator,
    )

    assert reply.status == 200, reply.body
    assert reply.json()["session_id"] == world.session_id
    assert reply.json()["project_id"] == world.project_id
    assert called.status == 200, called.body
    assert called.json()["effective_session_id"] == world.session_id
    assert world.probes.echo[-1]["principal"] != "unset"


async def test_context_on_mcp_answers_the_not_found_refusal_text(world: World) -> None:
    missing = "#987654"
    tokens = await world.tools._seed_call_context(missing, world.project_id)
    try:
        expected = await world.tools._caller_session_refusal(missing, tokens)
    finally:
        reset_seeded_contexts(tokens)
    assert expected is not None

    reply = await _compat(
        world,
        "tools/context",
        {"surface": "mcp", "arguments": {}, "session_id": missing, "project_id": world.project_id},
        world.operator,
    )

    assert reply.status == 200, reply.body
    assert reply.json() == {"compat": 1, "refusal": expected}


async def test_context_on_mcp_answers_the_caller_session_refusal_text(world: World) -> None:
    # A managed agent speaks only for its own session; naming another is refused.
    scope: Scope = {
        "type": "http",
        "method": "POST",
        "path": "/mcp",
        "headers": _header_pairs({"host": HOST, **world.agent}),
        "client": LOOPBACK,
    }
    principal = bind_request_principal(world.server, HTTPConnection(scope))
    try:
        tokens = await world.tools._seed_call_context(world.cron_session_id, world.project_id)
        try:
            expected = await world.tools._caller_session_refusal(world.cron_session_id, tokens)
        finally:
            reset_seeded_contexts(tokens)
    finally:
        reset_request_principal(principal)
    assert expected is not None

    reply = await _compat(
        world,
        "tools/context",
        {
            "surface": "mcp",
            "arguments": {},
            "session_id": world.cron_session_id,
            "project_id": world.project_id,
        },
        world.agent,
    )

    assert reply.status == 200, reply.body
    assert reply.json() == {"compat": 1, "refusal": expected}


async def test_context_on_rest_answers_pythons_409_session_required(world: World) -> None:
    credential = {
        **world.operator,
        MCP_WRAPPER_PROTOCOL_VERSION_HEADER: MCP_WRAPPER_PROTOCOL_VERSION,
    }
    python = await _python_route(world, _call(FIXTURE_SERVER, "echo", {"value": "x"}), credential)
    assert python.status == 409, python.body

    reply = await _compat(
        world, "tools/context", {"surface": "rest", "arguments": {}, "body": {}}, credential
    )

    assert reply.status == 409
    assert reply.json() == python.json()


async def test_context_on_rest_answers_pythons_403_agent_run_identity(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    # AuthService screens run headers for real credentials, so an allowed decision is
    # stubbed to reach the request-context check behind it.
    monkeypatch.setattr(
        world.server.auth_service,
        "authenticate",
        lambda _request: AuthDecision(allowed=True, user_id=TEST_USER_ID),
    )
    credential = {
        "X-Gobby-Agent-Run-Id": "not-a-run-identity",
        "X-Gobby-Project-Id": world.project_id,
    }
    python = await _python_route(world, _call(FIXTURE_SERVER, "echo", {"value": "x"}), credential)
    assert python.status == 403, python.body
    assert b"Invalid agent run identity" in python.body

    reply = await _compat(
        world, "tools/context", {"surface": "rest", "arguments": {}, "body": {}}, credential
    )

    assert reply.status == 403
    assert reply.json() == python.json()


async def test_a_second_request_sees_no_context_from_the_first(world: World) -> None:
    first = await _compat(
        world, "tools/call", _call(FIXTURE_SERVER, "echo", {"value": "first"}), world.agent
    )
    second = await _compat(
        world,
        "tools/call",
        _call(
            FIXTURE_SERVER, "echo", {"value": "second"}, body={"project_id": world.other_project_id}
        ),
        world.operator_bare,
    )

    assert first.status == 200, first.body
    assert second.status == 200, second.body
    assert [record["value"] for record in world.probes.echo] == ["first", "second"]
    assert world.probes.echo[0]["session"] == world.session_id
    seen = world.probes.echo[1]
    assert seen["session"] is None
    assert seen["project"] == world.other_project_id
    # The agent's principal resolved to a capability; the operator's resolves to none.
    assert seen["principal"] != "set"
    assert seen["daemon"] is False
    assert seen["pipeline"] is None
    assert second.json()["effective_session_id"] is None


# ---------------------------------------------------------------------------
# tools/call: no pass, repair, Python's dispatch
# ---------------------------------------------------------------------------


async def test_a_differing_decided_pair_answers_409_and_dispatches_nothing(world: World) -> None:
    decided = {"session_id": None, "project_id": world.project_id}
    matched = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "echo", {"value": "decided"}, decided=decided),
        world.operator,
    )
    assert matched.status == 200, matched.body
    assert matched.json()["dispatched"] is True
    assert len(world.probes.echo) == 1

    changed = await _compat(
        world,
        "tools/call",
        _call(
            FIXTURE_SERVER,
            "echo",
            {"value": "changed"},
            decided={"session_id": None, "project_id": world.other_project_id},
        ),
        world.operator,
    )
    assert changed.status == 409
    assert changed.json() == {"error": "caller_context_changed"}
    assert len(world.probes.echo) == 1


async def test_create_task_under_a_decided_project_lands_in_it(world: World) -> None:
    decided = {"session_id": None, "project_id": world.other_project_id}
    reply = await _compat(
        world,
        "tools/call",
        _call(
            "gobby-tasks",
            "create_task",
            {"title": "synthetic"},
            body={"project_id": world.other_project_id},
            decided=decided,
        ),
        world.operator_bare,
    )

    assert reply.status == 200, reply.body
    assert reply.json()["dispatched"] is True
    assert world.probes.create_task == [{"title": "synthetic", "project": world.other_project_id}]
    assert reply.json()["project_id"] == world.other_project_id


async def test_an_external_result_is_repaired_under_the_dispatched_config_id(
    world: World, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    spec_file = tmp_path / "compat-sales-spec.json"
    spec_file.write_text(json.dumps(_SALES_SPEC), encoding="utf-8")
    seen: list[tuple[str, str | None]] = []

    async def repairing(
        *,
        service: Any,
        server_name: str,
        tool_name: str,
        result: Any,
        project_id: str | None,
        dispatch_id: str | None = None,
    ) -> Any:
        """A synthetic repairer: the real schema repair, keyed by the dispatched config id."""
        seen.append((server_name, dispatch_id))
        if dispatch_id != world.repaired_server_id:
            return result
        index = await get_schema_index(str(spec_file))
        assert index is not None
        repaired, _deviations = repair_call_result(
            result, index.tools[tool_name], index, null_policy=NULL_POLICY_DROP
        )
        return repaired

    monkeypatch.setattr(tool_execution, "maybe_repair_output", repairing)

    reply = await _compat(
        world, "tools/call", _call(REPAIRED_SERVER, "ListSales", {}), world.operator
    )

    assert reply.status == 200, reply.body
    assert seen == [(REPAIRED_SERVER, world.repaired_server_id)]
    body = reply.json()
    assert body["result_type"] == "call_tool_result"
    assert body["result"]["structuredContent"] == {
        "data": [{"id": "1"}],
        DEVIATIONS_KEY: [
            {"path": "$.data[0].id", "expected": "string", "actual": "integer", "action": "coerced"}
        ],
    }


async def test_a_gobby_namespace_call_dispatches_to_the_owning_server(world: World) -> None:
    reply = await _compat(
        world, "tools/call", _call("gobby", "echo", {"value": "ns"}), world.operator
    )

    assert reply.status == 200, reply.body
    body = reply.json()
    assert body["dispatched"] is True
    assert body["server_name"] == FIXTURE_SERVER
    assert body["tool_name"] == "echo"
    assert [record["value"] for record in world.probes.echo] == ["ns"]


async def test_an_external_call_answers_cleaned_and_records_one_metric(world: World) -> None:
    reply = await _compat(world, "tools/call", _call(EXTERNAL_SERVER, "fetch", {}), world.operator)

    assert reply.status == 200, reply.body
    body = reply.json()
    assert body["result_type"] == "call_tool_result"
    assert body["result"]["content"][0]["text"] == "external"
    assert world.probes.external == ["fetch"]
    assert world.metrics.record_call.call_count == 1


async def test_list_and_schema_answer_pythons_dicts(world: World) -> None:
    expected_schema = await world.tools.tool_proxy.get_tool_schema(
        FIXTURE_SERVER, "echo", project_id=world.project_id
    )
    listed = await _compat(
        world,
        "tools/list",
        {"server_name": FIXTURE_SERVER, "project_id": world.project_id, "brief": False},
        world.operator,
    )
    schema = await _compat(
        world,
        "tools/schema",
        {"server_name": FIXTURE_SERVER, "tool_name": "echo", "project_id": world.project_id},
        world.operator,
    )

    assert listed.status == 200, listed.body
    names = {tool["name"] for tool in listed.json()["tools"]}
    assert names == {"echo", "machine_probe", "payload", "sync_probe"}
    assert schema.status == 200, schema.body
    assert schema.json() == json.loads(json.dumps(expected_schema))


async def test_list_reads_brief_and_answers_pythons_one_list_form_for_either_value(
    world: World,
) -> None:
    expected = await world.tools.tool_proxy.list_tools(FIXTURE_SERVER, project_id=world.project_id)
    request = {"server_name": FIXTURE_SERVER, "project_id": world.project_id}

    replies = [
        await _compat(world, "tools/list", {**request, **extra}, world.operator)
        for extra in ({"brief": True}, {"brief": False}, {})
    ]
    refused = [
        await _compat(world, "tools/list", {**request, "brief": brief}, world.operator)
        for brief in (None, "true", 1)
    ]

    for reply in replies:
        assert reply.status == 200, reply.body
        assert reply.json() == json.loads(json.dumps(expected))
    for reply in refused:
        assert reply.status == 400
        assert reply.json() == {"error": "invalid request"}


async def test_an_over_threshold_result_answers_inline_and_writes_no_tool_results_row(
    world: World,
) -> None:
    size = 50_000
    call = _call(FIXTURE_SERVER, "payload", {"kind": "plain", "size": size})
    # The control: Python's own route offloads this result into one tool_results row.
    control_before = _tool_results_rows(world.db)
    control = await _python_route(world, call, world.operator)
    assert control.status == 200, control.body
    assert control.json()["result"]["offloaded"] is True
    assert _tool_results_rows(world.db) == control_before + 1
    before = _tool_results_rows(world.db)

    reply = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "payload", {"kind": "plain", "size": size}),
        world.operator,
    )

    assert reply.status == 200, reply.body
    assert reply.json()["result"] == "a" * size
    assert _tool_results_rows(world.db) == before


async def test_an_invalid_call_is_not_dispatched(world: World) -> None:
    reply = await _compat(world, "tools/call", _call(FIXTURE_SERVER, "echo", {}), world.operator)

    assert reply.status == 200, reply.body
    body = reply.json()
    assert body["dispatched"] is False
    assert body["outcome_class"] == "invalid_call"
    assert world.probes.echo == []


async def test_the_reply_project_is_the_dispatch_project(world: World) -> None:
    reply = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "echo", {"value": "p"}, body={"project_id": world.other_project_id}),
        world.agent,
    )

    assert reply.status == 200, reply.body
    assert reply.json()["project_id"] == world.project_id
    assert reply.json()["effective_session_id"] == world.session_id


async def test_prepared_arguments_reach_the_handler_and_the_reply_unchanged(world: World) -> None:
    arguments = {"value": f"unchanged {E_ACUTE} {NON_BMP}"}

    reply = await _compat(
        world, "tools/call", _call(FIXTURE_SERVER, "echo", arguments), world.operator
    )

    assert reply.status == 200, reply.body
    assert reply.json()["arguments"] == arguments
    assert world.probes.echo[0]["value"] == arguments["value"]


async def test_a_sync_tool_runs_off_the_event_loop(world: World) -> None:
    loop_thread = threading.get_ident()

    reply = await _compat(
        world, "tools/call", _call(FIXTURE_SERVER, "sync_probe", {}), world.operator
    )

    assert reply.status == 200, reply.body
    assert len(world.probes.sync_threads) == 1
    assert world.probes.sync_threads[0] != loop_thread


async def test_no_route_runs_a_workflow_handler(world: World) -> None:
    replies = [
        await _compat(
            world, "tools/context", {"surface": "rest", "arguments": {}, "body": {}}, world.operator
        ),
        await _compat(
            world,
            "tools/list",
            {"server_name": FIXTURE_SERVER, "brief": True},
            world.operator,
        ),
        await _compat(
            world,
            "tools/schema",
            {"server_name": FIXTURE_SERVER, "tool_name": "echo"},
            world.operator,
        ),
        await _compat(
            world, "tools/call", _call(FIXTURE_SERVER, "echo", {"value": "w"}), world.operator
        ),
    ]

    assert [reply.status for reply in replies] == [200, 200, 200, 200]
    assert replies[-1].json()["dispatched"] is True
    assert world.workflow_handler.mock_calls == []


async def test_an_unexpected_exception_answers_500_without_its_text(
    world: World, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    def explode(arguments: Any) -> Any:
        raise RuntimeError("compat-private-detail-7f3e")

    monkeypatch.setattr(world.tools.tool_proxy, "_prepare_arguments", explode)

    reply = await _compat(
        world, "tools/call", _call(FIXTURE_SERVER, "echo", {"value": "x"}), world.operator
    )

    assert reply.status == 500
    assert reply.json() == {"error": "internal error"}
    assert b"compat-private-detail-7f3e" not in reply.body
    assert "compat-private-detail-7f3e" in caplog.text


async def test_a_missing_tool_proxy_answers_503(world: World) -> None:
    world.server._tools_handler = None

    reply = await _compat(
        world, "tools/call", _call(FIXTURE_SERVER, "echo", {"value": "x"}), world.operator
    )

    assert reply.status == 503
    assert reply.json() == {"error": "tool proxy unavailable"}


# ---------------------------------------------------------------------------
# Bounded replies
# ---------------------------------------------------------------------------


async def test_an_escape_heavy_reply_over_the_bound_answers_too_large_after_one_effect(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    size = 4_000
    # Plain text fits under the cap; the same length of C0 controls is six times larger.
    monkeypatch.setattr(compat, "COMPAT_CALL_REPLY_MAX_BYTES", 3 * size)

    plain = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "payload", {"kind": "plain", "size": size}),
        world.operator,
    )
    control = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "payload", {"kind": "control", "size": size}),
        world.operator,
    )

    assert plain.status == 200, plain.body
    assert plain.json()["result"] == "a" * size
    assert int(plain.headers["content-length"]) == len(plain.body)
    assert control.status == 200, control.body
    body = control.json()
    assert body["dispatched"] is True
    assert body["outcome_class"] == "executed"
    assert body["result_type"] == "too_large"
    assert body["result_bytes"] > 3 * size
    assert "result" not in body
    assert world.probes.payload == ["plain", "control"]


async def test_an_oversized_result_answers_too_large_with_one_effect(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(compat, "COMPAT_CALL_REPLY_MAX_BYTES", 2_048)

    reply = await _compat(
        world,
        "tools/call",
        _call(FIXTURE_SERVER, "payload", {"kind": "plain", "size": 10_000}),
        world.operator,
    )

    assert reply.status == 200, reply.body
    assert reply.json()["result_type"] == "too_large"
    assert reply.json()["dispatched"] is True
    assert world.probes.payload == ["plain"]
    assert int(reply.headers["content-length"]) == len(reply.body)


# ---------------------------------------------------------------------------
# Daemon-owned calls
# ---------------------------------------------------------------------------


def _daemon_call(world: World, tool_name: str, arguments: dict[str, Any], **authority: Any) -> Any:
    return _call(
        FIXTURE_SERVER,
        tool_name,
        arguments,
        surface="daemon",
        session_id=world.cron_session_id,
        project_id=world.project_id,
        authority=_authority(**authority),
    )


async def test_a_daemon_owned_call_runs_under_its_body_pair_with_daemon_scope_set_and_reset(
    world: World,
) -> None:
    execution = LocalPipelineExecutionManager(world.db, world.project_id).create_execution(
        pipeline_name="compat-synthetic-run",
        session_id=world.cron_session_id,
        definition_json=json.dumps({"name": "compat-synthetic-run"}),
        project_id=world.project_id,
    )
    daemon = await _compat(
        world,
        "tools/call",
        _daemon_call(world, "echo", {"value": "daemon"}, pipeline_execution_id=str(execution.id)),
        DAEMON_CLASS,
    )
    ordinary = await _compat(
        world, "tools/call", _call(FIXTURE_SERVER, "echo", {"value": "ordinary"}), world.operator
    )

    assert daemon.status == 200, daemon.body
    assert ordinary.status == 200, ordinary.body
    under_daemon, after = world.probes.echo
    assert under_daemon["session"] == world.cron_session_id
    assert under_daemon["project"] == world.project_id
    assert under_daemon["daemon"] is True
    assert under_daemon["pipeline"] == str(execution.id)
    assert under_daemon["principal"] == "none"
    assert after["daemon"] is False
    assert after["pipeline"] is None
    assert is_daemon_execution() is False


@pytest.mark.parametrize("credential_kind", ["api-key", "browser", "agent"])
async def test_an_authority_from_an_ordinary_caller_answers_400_with_no_handler_call(
    world: World, credential_kind: str
) -> None:
    credential: dict[str, str] = {
        "api-key": world.operator,
        "agent": world.agent,
    }.get(credential_kind, {})
    if credential_kind == "browser":
        credential = {"cookie": _browser_cookie(world)}
    payload = _call(
        FIXTURE_SERVER,
        "echo",
        {"value": "forged"},
        project_id=world.project_id,
        authority=_authority(),
    )

    reply = await _compat(world, "tools/call", payload, credential)

    assert reply.status == 400
    assert reply.json() == {"error": "daemon_owned_not_allowed"}
    assert world.probes.echo == []


_MALFORMED_AUTHORITY: list[Any] = [
    pytest.param(None, id="missing"),
    pytest.param(_authority(**{"class": "api_key"}), id="other-class"),
    pytest.param(_authority(extra="field"), id="unknown-key"),
    pytest.param(_authority(launcher_user_id=TEST_USER_ID), id="unbound-launcher-with-user"),
]


@pytest.mark.parametrize("authority", _MALFORMED_AUTHORITY)
async def test_a_daemon_owned_call_with_a_malformed_authority_answers_400(
    world: World, authority: dict[str, Any] | None
) -> None:
    payload = _call(
        FIXTURE_SERVER,
        "echo",
        {"value": "malformed"},
        surface="daemon",
        session_id=world.cron_session_id,
        project_id=world.project_id,
    )
    if authority is not None:
        payload["authority"] = authority

    reply = await _compat(world, "tools/call", payload, DAEMON_CLASS)

    assert reply.status == 400
    assert reply.json() == {"error": "daemon_owned_not_allowed"}
    assert world.probes.echo == []


@pytest.mark.parametrize(
    "extra",
    [
        pytest.param({"decided": {"session_id": None, "project_id": None}}, id="decided"),
        pytest.param({"prepared": {"ticket": "synthetic"}}, id="prepared"),
    ],
)
async def test_a_daemon_owned_call_never_carries_decided_or_prepared(
    world: World, extra: dict[str, Any]
) -> None:
    payload = {**_daemon_call(world, "echo", {"value": "x"}), **extra}

    reply = await _compat(world, "tools/call", payload, DAEMON_CLASS)

    assert reply.status == 400
    assert world.probes.echo == []


@pytest.mark.parametrize("route", ["tools/context", "tools/list", "tools/schema"])
async def test_the_daemon_owned_class_is_refused_on_other_routes(world: World, route: str) -> None:
    reply = await _compat(world, route, {"surface": "rest", "arguments": {}}, DAEMON_CLASS)

    assert reply.status == 400
    assert reply.json() == {"error": "daemon_owned_not_allowed"}


@pytest.mark.parametrize("credential_header", ["authorization", "cookie", "x-gobby-front-door"])
async def test_the_daemon_owned_class_is_refused_with_a_credential_header(
    world: World, credential_header: str
) -> None:
    credential = {**DAEMON_CLASS, credential_header: "anything"}

    reply = await _compat(
        world, "tools/call", _daemon_call(world, "echo", {"value": "x"}), credential
    )

    assert reply.status == 400
    assert reply.json() == {"error": "daemon_owned_not_allowed"}
    assert world.probes.echo == []


_LAUNCHERS: list[Any] = [
    pytest.param(
        {"launcher_bound": True, "launcher_user_id": TEST_USER_ID},
        {"bound": True, "user_id": TEST_USER_ID},
        {MACHINE_ID: "allowed", OTHER_MACHINE_ID: "machine_not_owned"},
        id="bound-launcher-user",
    ),
    pytest.param(
        {"launcher_bound": True, "launcher_user_id": None},
        {"bound": True, "user_id": None},
        {MACHINE_ID: "machine_not_owned", OTHER_MACHINE_ID: "machine_not_owned"},
        id="bound-without-user",
    ),
    pytest.param(
        {"launcher_bound": False, "launcher_user_id": None},
        {"bound": False, "user_id": None},
        # Parity with Python: no launcher runs unbound, so every machine is allowed.
        {MACHINE_ID: "allowed", OTHER_MACHINE_ID: "allowed"},
        id="unbound-launcher",
    ),
]


@pytest.mark.parametrize(("launcher", "scope", "outcomes"), _LAUNCHERS)
async def test_the_launcher_scope_binds_the_daemon_owned_tool_and_is_reset(
    world: World,
    launcher: dict[str, Any],
    scope: dict[str, Any],
    outcomes: dict[str, str],
) -> None:
    replies = [
        await _compat(
            world,
            "tools/call",
            _daemon_call(world, "machine_probe", {"machine_id": machine_id}, **launcher),
            DAEMON_CLASS,
        )
        for machine_id in outcomes
    ]

    assert [reply.status for reply in replies] == [200] * len(outcomes)
    assert world.probes.machine == [{**scope, "outcome": outcome} for outcome in outcomes.values()]
    # AuthMiddleware's outer binding is bound without a user, before and after the endpoint.
    assert world.probes.between == [
        {"before_bound": True, "before_user": None, "after_bound": True, "after_user": None}
    ] * len(outcomes)


# ---------------------------------------------------------------------------
# The daemon-run report tools
# ---------------------------------------------------------------------------


def _report_channel(project_id: str) -> ChannelConfig:
    return ChannelConfig(
        id=f"channel-{REPORT_CHANNEL}",
        channel_type="telegram",
        name=REPORT_CHANNEL,
        enabled=True,
        config_json={
            "operator_project_id": project_id,
            "responder": {"project_id": "chat-project"},
        },
        created_at=datetime.now(UTC),
        updated_at=datetime.now(UTC),
    )


def _granted_execution(world: World) -> str:
    """A synthetic pipeline run whose definition snapshot grants operator messaging."""
    execution = LocalPipelineExecutionManager(world.db, world.project_id).create_execution(
        pipeline_name="compat-synthetic-report-run",
        session_id=world.cron_session_id,
        definition_json=json.dumps(
            {"name": "compat-synthetic-report-run", "operator_messaging": True}
        ),
        project_id=world.project_id,
    )
    return str(execution.id)


def _report_call(world: World, tool: str, arguments: dict[str, Any], execution: str) -> Any:
    return _call(
        "gobby-communications",
        tool,
        arguments,
        surface="daemon",
        session_id=world.cron_session_id,
        project_id=world.project_id,
        authority=_authority(pipeline_execution_id=execution),
    )


async def test_compose_status_report_refuses_outside_daemon_execution(world: World) -> None:
    reply = await _compat(
        world,
        "tools/call",
        _call("gobby-communications", "compose_status_report", COMPOSE_ARGUMENTS),
        world.operator,
    )

    assert reply.status == 200, reply.body
    result = reply.json()["result"]
    assert result["success"] is False
    assert result["code"] == "forbidden"


async def test_a_daemon_owned_report_is_composed_and_delivered_through_deliver_artifact(
    world: World,
) -> None:
    world.comms.list_channels.return_value = [_report_channel(world.project_id)]
    execution = _granted_execution(world)

    composed = await _compat(
        world,
        "tools/call",
        _report_call(world, "compose_status_report", COMPOSE_ARGUMENTS, execution),
        DAEMON_CLASS,
    )
    assert composed.status == 200, composed.body
    report = composed.json()["result"]
    assert Path(report["file_path"]).parent == world.project_root / ".gobby" / "reports"

    delivered = await _compat(
        world,
        "tools/call",
        _report_call(
            world,
            "send_operator_attachment",
            {"channel": REPORT_CHANNEL, "file_path": report["file_path"]},
            execution,
        ),
        DAEMON_CLASS,
    )
    assert delivered.status == 200, delivered.body
    assert "error" not in delivered.json()["result"]
    world.comms.send_attachment.assert_awaited_once()
    receipt = world.db.fetchone(
        "SELECT delivered_at FROM status_report_runs WHERE id = %s", (report["run_id"],)
    )
    assert receipt is not None and receipt["delivered_at"] is not None


async def test_a_daemon_owned_attachment_outside_the_reports_directory_is_refused(
    world: World,
) -> None:
    world.comms.list_channels.return_value = [_report_channel(world.project_id)]
    outside = world.project_root / "not-a-report.md"
    outside.write_text("outside\n", encoding="utf-8")

    reply = await _compat(
        world,
        "tools/call",
        _report_call(
            world,
            "send_operator_attachment",
            {"channel": REPORT_CHANNEL, "file_path": str(outside)},
            _granted_execution(world),
        ),
        DAEMON_CLASS,
    )

    assert reply.status == 200, reply.body
    assert reply.json()["result"] == {
        "success": False,
        "code": "forbidden",
        "error": "Operator reports must be inside the project reports directory",
    }
    world.comms.send_attachment.assert_not_awaited()
