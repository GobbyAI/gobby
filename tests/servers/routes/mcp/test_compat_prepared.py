"""Prepared compat calls: the decided tuple, its policy ticket and the concrete target.

Each case goes through the assembled app's compat endpoint with a ticket issued by
``issue_policy_ticket``. Every registry, tool, server, project and session is synthetic.
"""

from __future__ import annotations

import hashlib
import json
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
from fastapi import FastAPI
from mcp.types import CallToolResult, TextContent

import gobby.runner_backend as runner_backend
from gobby.config.app import DaemonConfig
from gobby.hooks.hook_manager import HookManager
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPError, MCPServerConfig
from gobby.mcp_proxy.server import GobbyDaemonTools
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.servers.auth_service import AuthService
from gobby.servers.http import HTTPServer
from gobby.servers.routes.mcp.endpoints import compat
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.mcp import LocalMCPManager
from gobby.storage.projects import GLOBAL_PROJECT_ID, LocalProjectManager
from gobby.storage.sessions import SessionManager
from tests.fixtures.isolated_checkout import install_isolated_checkout_project
from tests.fixtures.postgres import TEST_USER_ID
from tests.servers.conftest import create_http_server

pytestmark = [pytest.mark.integration, pytest.mark.asyncio]

SECRET = "compat-prepared-per-boot-secret"
MACHINE_ID = "21000000-0000-4000-8000-0000000000d1"
BASE_URL = "http://127.0.0.1:43210"
CALL_PATH = "/api/internal/mcp-compat/tools/call"
NOTES = "compat-prepared-notes"
ALIAS = "compat-prepared-alias"
TASKS = "gobby-tasks"
EXTERNAL = "compat-prepared-external"
RENAMED = "compat-prepared-renamed"
LOOKUP_SCHEMA = {
    "type": "object",
    "properties": {"query": {"type": "string"}},
    "required": ["query"],
}
TICKET_INVALID = {"compat": 1, "refusal": "prepared_call_refused", "reason": "ticket_invalid"}
TICKET_MISMATCH = {"compat": 1, "refusal": "prepared_call_refused", "reason": "ticket_mismatch"}


# ---------------------------------------------------------------------------
# The synthetic world
# ---------------------------------------------------------------------------


@dataclass
class Probes:
    """One record per handler call, per target."""

    notes: list[dict[str, Any]] = field(default_factory=list)
    replacement_notes: list[dict[str, Any]] = field(default_factory=list)
    create_task: list[dict[str, Any]] = field(default_factory=list)
    external: list[dict[str, Any]] = field(default_factory=list)
    checks: int = 0


@dataclass
class PreparedWorld:
    server: HTTPServer
    app: FastAPI
    db: HubDatabase
    service: Any
    internal: InternalRegistryManager
    manager: MCPClientManager
    storage: LocalMCPManager
    probes: Probes
    project_id: str
    other_project_id: str
    session_seq: int

    @property
    def pair(self) -> dict[str, str | None]:
        """The pair the endpoint derives for the operator identity below."""
        return {"session_id": None, "project_id": self.project_id}

    @property
    def operator(self) -> dict[str, str]:
        """The proof plus the private identity the front door forwards for an operator key."""
        return {
            "content-type": "application/json",
            "X-Gobby-Internal-Call": SECRET,
            "X-Gobby-Front-Door": SECRET,
            "X-Gobby-User-Id": TEST_USER_ID,
            "X-Gobby-Machine-Id": MACHINE_ID,
            "X-Gobby-Key-Id": "compat-prepared-operator-key",
            "X-Gobby-Project-Id": self.project_id,
        }

    def calls_to(self, config_id: str) -> int:
        return sum(1 for record in self.probes.external if record["server_id"] == config_id)


def _notes_registry(sink: list[dict[str, Any]]) -> InternalToolRegistry:
    registry = InternalToolRegistry(NOTES)

    def note(**fields: Any) -> dict[str, Any]:
        sink.append(dict(fields))
        return {"noted": True}

    def other(value: str) -> dict[str, Any]:
        return {"other": value}

    string = {"type": "string"}
    registry.register(
        "note",
        "Record the arguments a synthetic tool received",
        {
            "type": "object",
            "properties": {"value": string, "session_id": string},
            "required": ["value"],
        },
        note,
    )
    registry.register(
        "other",
        "A second synthetic tool on the same registry",
        {"type": "object", "properties": {"value": string}, "required": ["value"]},
        other,
    )
    return registry


def _task_registry(sink: list[dict[str, Any]]) -> InternalToolRegistry:
    """A synthetic stand-in for the task server's create_task, recording every key it gets."""
    registry = InternalToolRegistry(TASKS)

    def create_task(**fields: Any) -> dict[str, Any]:
        sink.append(dict(fields))
        return {"id": "synthetic-task"}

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
    async def call_tool(self, tool_name: str, arguments: dict[str, Any]) -> CallToolResult:
        return CallToolResult(content=[TextContent(type="text", text=f"{tool_name} ran")])


def _record_external_calls(manager: MCPClientManager, probes: Probes) -> Any:
    """Wrap ``MCPClientManager.call_tool`` so each call records the config id it reached."""
    original = manager.call_tool

    async def recording(
        server_id: str,
        tool_name: str,
        arguments: dict[str, Any] | None = None,
        timeout: float | None = None,
        session_id: str | None = None,
    ) -> Any:
        config = manager.get_server_config(server_id)
        probes.external.append(
            {
                "server_id": server_id,
                "tool_name": tool_name,
                "arguments": dict(arguments or {}),
                "url": config.url if config is not None else None,
            }
        )
        return await original(
            server_id, tool_name, arguments, timeout=timeout, session_id=session_id
        )

    return recording


@pytest.fixture(autouse=True)
def _empty_ticket_store(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(compat, "_POLICY_TICKETS", {})


@pytest.fixture
def world(temp_db: HubDatabase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> PreparedWorld:
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE_ID)
    monkeypatch.setattr(runner_backend, "_front_door_secret", SECRET)
    checkout = install_isolated_checkout_project(
        temp_db, tmp_path / "checkout", name="compat-prepared-project", machine_id=MACHINE_ID
    )
    project_id = checkout.project.id
    other = LocalProjectManager(temp_db).create(name="compat-prepared-other")
    sessions = SessionManager(temp_db)
    session = sessions.register(
        external_id="compat-prepared-session",
        machine_id=MACHINE_ID,
        source="codex",
        project_id=project_id,
        agent_depth=0,
    )
    seq = session.seq_num
    assert isinstance(seq, int)

    probes = Probes()
    internal = InternalRegistryManager()
    internal.add_registry(_notes_registry(probes.notes))
    internal.add_registry(_task_registry(probes.create_task))
    manager = MCPClientManager(server_configs=[], project_id=project_id)
    monkeypatch.setattr(
        manager, "get_client_session", AsyncMock(return_value=_FakeExternalSession())
    )
    monkeypatch.setattr(manager, "call_tool", _record_external_calls(manager, probes))
    hook_manager = cast(
        HookManager,
        SimpleNamespace(
            _database=temp_db, _session_manager=sessions, _workflow_handler=MagicMock()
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
    bootstrap.write_text(json.dumps({"api_key": "compat-prepared-operator-api-key"}))
    server.auth_service = AuthService(
        lambda: temp_db,
        bootstrap_file=bootstrap,
        break_glass_file=tmp_path / "absent-break-glass",
    )
    server.auth_service.bind_runtime(
        grant_service=None, local_machine_id=None, clock=None, front_door_secret=SECRET
    )
    return PreparedWorld(
        server=server,
        app=server.app,
        db=temp_db,
        service=tools.tool_proxy,
        internal=internal,
        manager=manager,
        storage=LocalMCPManager(temp_db),
        probes=probes,
        project_id=project_id,
        other_project_id=other.id,
        session_seq=seq,
    )


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _add_external(world: PreparedWorld, name: str, url: str) -> MCPServerConfig:
    """Store one external server row and load it into the manager, as a reload does."""
    row = world.storage.upsert(name=name, transport="http", project_id=world.project_id, url=url)
    config = MCPServerConfig(**row.to_config())
    world.manager.add_server_config(config)
    world.manager.cache_discovered_tools(
        config.id,
        [{"name": "lookup", "description": "Look up a value", "inputSchema": LOOKUP_SCHEMA}],
    )
    return config


def _remove_external(world: PreparedWorld, config: MCPServerConfig) -> None:
    assert world.storage.remove_server(config.name, world.project_id)
    world.manager.remove_server_config(config.id)


def _replace_registry(world: PreparedWorld) -> InternalToolRegistry:
    """Install a new registry object under the same name, with its own handler record."""
    replacement = _notes_registry(world.probes.replacement_notes)
    world.internal.add_registry(replacement)
    return replacement


def _notes_target(world: PreparedWorld) -> compat.InternalTarget:
    registry = world.internal.get_registry(NOTES)
    assert registry is not None
    return compat.InternalTarget(registry)


def _issue(
    world: PreparedWorld,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    target: compat.PolicyTarget,
    *,
    project_id: str | None = None,
) -> str:
    return compat.issue_policy_ticket(
        server_name=server_name,
        tool_name=tool_name,
        arguments=arguments,
        session_id=None,
        project_id=project_id or world.project_id,
        target=target,
    )


def _payload(
    world: PreparedWorld,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    ticket: str | None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "surface": "rest",
        "server_name": server_name,
        "tool_name": tool_name,
        "arguments": arguments,
        "cli_internal": False,
        "decided": world.pair,
    }
    if ticket is not None:
        payload["prepared"] = {"ticket": ticket}
    return payload


async def _post(world: PreparedWorld, payload: dict[str, Any]) -> httpx.Response:
    transport = httpx.ASGITransport(app=world.app, client=("127.0.0.1", 50000))
    async with httpx.AsyncClient(transport=transport, base_url=BASE_URL) as client:
        return await client.post(CALL_PATH, headers=world.operator, content=json.dumps(payload))


async def _prepared(
    world: PreparedWorld,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    ticket: str,
) -> httpx.Response:
    return await _post(world, _payload(world, server_name, tool_name, arguments, ticket))


def _assert_target_changed(reply: httpx.Response, *, replaced: bool) -> None:
    assert reply.status_code == 200, reply.text
    body = reply.json()
    assert body.get("error_code") == compat.PREPARED_TARGET_CHANGED, body
    assert body.get("dispatched") is False
    assert body.get("outcome_class") == "invalid_call"
    if replaced:
        assert body.get("reason") == "target_replaced"


def _wrap_checks(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch, effect: Callable[[], Any]
) -> None:
    """Run ``effect`` inside schema validation, then answer the original validation result."""
    original = world.service._check_arguments

    def checking(arguments: dict[str, Any], schema: dict[str, Any]) -> list[str]:
        world.probes.checks += 1
        effect()
        return cast("list[str]", original(arguments, schema))

    monkeypatch.setattr(world.service, "_check_arguments", checking)


@pytest.fixture
def external(world: PreparedWorld) -> MCPServerConfig:
    return _add_external(world, EXTERNAL, "https://external-a.example.test")


# ---------------------------------------------------------------------------
# The decided arguments reach the handler unchanged
# ---------------------------------------------------------------------------


async def test_a_rewritten_create_task_reaches_the_handler_without_a_project(
    world: PreparedWorld,
) -> None:
    arguments = {"title": "rewritten"}
    registry = world.internal.get_registry(TASKS)
    assert registry is not None
    ticket = _issue(world, TASKS, "create_task", arguments, compat.InternalTarget(registry))

    reply = await _prepared(world, TASKS, "create_task", arguments, ticket)

    assert reply.status_code == 200, reply.text
    body = reply.json()
    assert body["dispatched"] is True
    assert world.probes.create_task == [{"title": "rewritten"}]
    assert "project" not in body["arguments"]


async def test_a_direct_create_task_gets_the_pair_project_once(world: PreparedWorld) -> None:
    reply = await _post(world, _payload(world, TASKS, "create_task", {"title": "direct"}, None))

    assert reply.status_code == 200, reply.text
    assert reply.json()["dispatched"] is True
    assert world.probes.create_task == [{"title": "direct", "project": world.project_id}]


async def test_a_prepared_session_reference_reaches_the_handler_unresolved(
    world: PreparedWorld,
) -> None:
    arguments = {"value": "session", "session_id": f"#{world.session_seq}"}
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))

    reply = await _prepared(world, NOTES, "note", arguments, ticket)

    assert reply.status_code == 200, reply.text
    assert reply.json()["dispatched"] is True
    assert world.probes.notes == [arguments]


async def test_a_handler_that_changes_a_nested_argument_leaves_the_reply_decided(
    world: PreparedWorld,
) -> None:
    """The gateway refuses a reply whose arguments differ from the decided ones."""
    registry = world.internal.get_registry(NOTES)
    assert registry is not None

    def stamp(config: dict[str, Any]) -> dict[str, Any]:
        config["name"] = "stamped"
        return {"stamped": config["name"]}

    registry.register(
        "stamp",
        "Change a nested argument in place",
        {"type": "object", "properties": {"config": {"type": "object"}}, "required": ["config"]},
        stamp,
    )
    arguments = {"config": {"name": "given"}}
    ticket = _issue(world, NOTES, "stamp", arguments, _notes_target(world))

    reply = await _prepared(world, NOTES, "stamp", arguments, ticket)

    assert reply.status_code == 200, reply.text
    body = reply.json()
    assert body["dispatched"] is True
    assert body["result"]["stamped"] == "stamped"
    assert body["arguments"] == {"config": {"name": "given"}}


# ---------------------------------------------------------------------------
# The decided target is the dispatched target
# ---------------------------------------------------------------------------


async def test_a_prepared_alias_key_is_not_dispatched(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    aliases = {**world.service._SERVER_SUGGESTIONS, ALIAS: NOTES}
    monkeypatch.setattr(world.service, "_SERVER_SUGGESTIONS", aliases)
    arguments = {"value": "alias"}
    ticket = _issue(world, ALIAS, "note", arguments, _notes_target(world))

    reply = await _prepared(world, ALIAS, "note", arguments, ticket)

    _assert_target_changed(reply, replaced=False)
    assert world.probes.notes == []


async def test_a_prepared_proxy_namespace_is_not_dispatched(world: PreparedWorld) -> None:
    arguments = {"value": "namespace"}
    ticket = _issue(world, "gobby", "note", arguments, _notes_target(world))

    reply = await _prepared(world, "gobby", "note", arguments, ticket)

    _assert_target_changed(reply, replaced=False)
    assert world.probes.notes == []


async def test_a_removed_external_target_is_not_dispatched(
    world: PreparedWorld, external: MCPServerConfig
) -> None:
    arguments = {"query": "removed"}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(external.id))
    _remove_external(world, external)

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    _assert_target_changed(reply, replaced=False)
    assert world.probes.external == []


async def test_a_renamed_external_target_is_not_dispatched_on_either_name(
    world: PreparedWorld, external: MCPServerConfig
) -> None:
    arguments = {"query": "renamed"}
    target = compat.ExternalTarget(external.id)
    old_ticket = _issue(world, EXTERNAL, "lookup", arguments, target)
    new_ticket = _issue(world, RENAMED, "lookup", arguments, target)
    _remove_external(world, external)
    renamed = _add_external(world, RENAMED, external.url or "")

    old_reply = await _prepared(world, EXTERNAL, "lookup", arguments, old_ticket)
    new_reply = await _prepared(world, RENAMED, "lookup", arguments, new_ticket)

    _assert_target_changed(old_reply, replaced=False)
    _assert_target_changed(new_reply, replaced=False)
    assert world.calls_to(external.id) == 0
    assert world.calls_to(renamed.id) == 0


async def test_an_external_target_re_added_under_its_name_is_replaced(
    world: PreparedWorld, external: MCPServerConfig
) -> None:
    arguments = {"query": "re-added"}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(external.id))
    _remove_external(world, external)
    readded = _add_external(world, EXTERNAL, external.url or "")
    assert readded.id != external.id

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    _assert_target_changed(reply, replaced=True)
    assert world.calls_to(external.id) == 0
    assert world.calls_to(readded.id) == 0


async def test_an_external_row_edited_in_place_dispatches_to_the_edited_row(
    world: PreparedWorld, external: MCPServerConfig
) -> None:
    arguments = {"query": "edited"}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(external.id))
    edited = _add_external(world, EXTERNAL, "https://external-b.example.test")
    assert edited.id == external.id

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    assert reply.status_code == 200, reply.text
    assert reply.json()["dispatched"] is True
    assert world.probes.external == [
        {
            "server_id": external.id,
            "tool_name": "lookup",
            "arguments": arguments,
            "url": "https://external-b.example.test",
        }
    ]


async def test_prepared_validation_uses_the_decided_config_schema(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    decided = MCPServerConfig(
        name=EXTERNAL, project_id=GLOBAL_PROJECT_ID, transport="stdio", command="unused"
    )
    world.manager.add_server_config(decided)
    world.manager.cache_discovered_tools(
        decided.id, [{"name": "lookup", "inputSchema": LOOKUP_SCHEMA}]
    )
    # This payload fits the new project definition but violates the decided schema.
    arguments = {"query": True}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(decided.id))
    get_schema = cast(ToolProxyService, world.service).get_tool_schema

    async def add_nearer_definition(
        server_name: str, tool_name: str, **scope: str | None
    ) -> dict[str, Any]:
        nearer = _add_external(world, EXTERNAL, "https://nearer.example.test")
        nearer_schema = {**LOOKUP_SCHEMA, "properties": {"query": {"type": "boolean"}}}
        world.manager.cache_discovered_tools(
            nearer.id, [{"name": "lookup", "inputSchema": nearer_schema}]
        )
        return await get_schema(server_name, tool_name, **scope)

    monkeypatch.setattr(world.service, "get_tool_schema", add_nearer_definition)

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    assert reply.status_code == 200, reply.text
    body = reply.json()
    assert body["dispatched"] is False, body
    assert body["error_code"] == "INVALID_ARGUMENTS"
    assert world.probes.external == []


async def test_prepared_lookup_connect_failure_uses_one_retry_budget(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    config = MCPServerConfig(
        name=EXTERNAL, project_id=world.project_id, transport="stdio", command="unused"
    )
    world.manager.add_server_config(config)
    monkeypatch.delattr(world.manager, "call_tool")
    monkeypatch.delattr(world.manager, "get_client_session")
    get_client_session = AsyncMock(wraps=world.manager.get_client_session)
    monkeypatch.setattr(world.manager, "get_client_session", get_client_session)
    monkeypatch.setattr(world.manager._lazy_connector.retry_config, "initial_delay", 0.0)
    attempts: list[str] = []

    async def refuse_start(server: MCPServerConfig) -> None:
        attempts.append(server.id)
        raise MCPError("server process exited before the handshake")

    monkeypatch.setattr(world.manager, "_connect_server", refuse_start)
    arguments = {"query": "hello"}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(config.id))

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    assert reply.status_code == 200, reply.text
    body = reply.json()
    assert body["result"]["error"] == f"Failed to connect to '{EXTERNAL}' after 4 attempts"
    assert attempts == [config.id] * 4
    get_client_session.assert_awaited_once_with(config.id)


async def test_a_replaced_internal_registry_is_not_dispatched(world: PreparedWorld) -> None:
    arguments = {"value": "replaced"}
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))
    _replace_registry(world)

    reply = await _prepared(world, NOTES, "note", arguments, ticket)

    _assert_target_changed(reply, replaced=True)
    assert world.probes.notes == []
    assert world.probes.replacement_notes == []


async def test_an_external_target_replaced_during_validation_is_not_invoked(
    world: PreparedWorld, external: MCPServerConfig, monkeypatch: pytest.MonkeyPatch
) -> None:
    arguments = {"query": "late"}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(external.id))
    readded: list[MCPServerConfig] = []

    def replace() -> None:
        _remove_external(world, external)
        readded.append(_add_external(world, EXTERNAL, external.url or ""))

    _wrap_checks(world, monkeypatch, replace)

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    assert world.probes.checks == 1
    _assert_target_changed(reply, replaced=True)
    assert world.calls_to(external.id) == 0
    assert world.calls_to(readded[0].id) == 0


async def test_an_internal_registry_replaced_during_validation_is_not_invoked(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    arguments = {"value": "late"}
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))
    _wrap_checks(world, monkeypatch, lambda: _replace_registry(world))

    reply = await _prepared(world, NOTES, "note", arguments, ticket)

    assert world.probes.checks == 1
    _assert_target_changed(reply, replaced=True)
    assert world.probes.notes == []
    assert world.probes.replacement_notes == []


async def test_an_external_call_reaches_the_ticket_config_id(
    world: PreparedWorld, external: MCPServerConfig, monkeypatch: pytest.MonkeyPatch
) -> None:
    arguments = {"query": "carried"}
    ticket = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(external.id))
    _wrap_checks(world, monkeypatch, lambda: None)

    reply = await _prepared(world, EXTERNAL, "lookup", arguments, ticket)

    assert world.probes.checks == 1
    assert reply.status_code == 200, reply.text
    assert reply.json()["dispatched"] is True
    assert [record["server_id"] for record in world.probes.external] == [external.id]


async def test_an_internal_call_invokes_the_ticket_registry(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    arguments = {"value": "carried"}
    target = _notes_target(world)
    ticket = _issue(world, NOTES, "note", arguments, target)
    invoked: list[InternalToolRegistry] = []
    original = target.registry.call

    async def recording(name: str, call_arguments: dict[str, Any]) -> Any:
        invoked.append(target.registry)
        return await original(name, call_arguments)

    monkeypatch.setattr(target.registry, "call", recording)
    _wrap_checks(world, monkeypatch, lambda: None)

    reply = await _prepared(world, NOTES, "note", arguments, ticket)

    assert world.probes.checks == 1
    assert reply.status_code == 200, reply.text
    assert reply.json()["dispatched"] is True
    assert len(invoked) == 1
    assert invoked[0] is target.registry
    assert world.probes.notes == [arguments]


# ---------------------------------------------------------------------------
# The policy ticket
# ---------------------------------------------------------------------------


async def test_an_issued_ticket_holds_the_decided_tuple_digest_and_target(
    world: PreparedWorld, external: MCPServerConfig
) -> None:
    arguments = {"query": "digest é", "limit": 2}
    internal_target = _notes_target(world)
    external_id = _issue(world, EXTERNAL, "lookup", arguments, compat.ExternalTarget(external.id))
    internal_id = _issue(world, NOTES, "note", {"value": "v"}, internal_target)

    taken = compat._take_policy_ticket(external_id)
    taken_internal = compat._take_policy_ticket(internal_id)

    assert taken is not None, "an issued ticket is redeemable once"
    assert taken_internal is not None, "an issued ticket is redeemable once"
    canonical = json.dumps(arguments, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    assert (taken.server_name, taken.tool_name, taken.session_id, taken.project_id) == (
        EXTERNAL,
        "lookup",
        None,
        world.project_id,
    )
    assert taken.args_digest == hashlib.sha256(canonical.encode("utf-8")).hexdigest()
    assert taken.target == compat.ExternalTarget(external.id)
    assert isinstance(taken_internal.target, compat.InternalTarget)
    assert taken_internal.target.registry is internal_target.registry
    assert taken.expires_at > time.monotonic()
    assert compat._take_policy_ticket(external_id) is None


async def test_an_absent_ticket_is_refused(world: PreparedWorld) -> None:
    reply = await _prepared(world, NOTES, "note", {"value": "absent"}, "absent-ticket-id")

    assert reply.status_code == 409, reply.text
    assert reply.json() == TICKET_INVALID
    assert world.probes.notes == []


async def test_an_expired_ticket_is_refused(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(compat, "POLICY_TICKET_TTL_SECONDS", 0.0)
    arguments = {"value": "expired"}
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))

    reply = await _prepared(world, NOTES, "note", arguments, ticket)

    assert reply.status_code == 409, reply.text
    assert reply.json() == TICKET_INVALID
    assert world.probes.notes == []


async def test_a_used_ticket_is_refused(world: PreparedWorld) -> None:
    arguments = {"value": "once"}
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))

    first = await _prepared(world, NOTES, "note", arguments, ticket)
    second = await _prepared(world, NOTES, "note", arguments, ticket)

    assert first.status_code == 200, first.text
    assert second.status_code == 409, second.text
    assert second.json() == TICKET_INVALID
    assert world.probes.notes == [arguments]


async def test_a_ticket_from_an_emptied_store_is_refused(
    world: PreparedWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    arguments = {"value": "replaced generation"}
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))
    # A replacement worker generation is a new process with no tickets.
    monkeypatch.setattr(compat, "_POLICY_TICKETS", {})

    reply = await _prepared(world, NOTES, "note", arguments, ticket)

    assert reply.status_code == 409, reply.text
    assert reply.json() == TICKET_INVALID
    assert world.probes.notes == []


@pytest.mark.parametrize(
    ("ticket_tool", "ticket_arguments", "other_pair"),
    [
        pytest.param("note", {"value": "issued"}, False, id="other-arguments"),
        pytest.param("other", {"value": "called"}, False, id="other-tool"),
        pytest.param("note", {"value": "called"}, True, id="other-pair"),
    ],
)
async def test_a_ticket_for_another_call_is_refused(
    world: PreparedWorld,
    ticket_tool: str,
    ticket_arguments: dict[str, Any],
    other_pair: bool,
) -> None:
    ticket = _issue(
        world,
        NOTES,
        ticket_tool,
        ticket_arguments,
        _notes_target(world),
        project_id=world.other_project_id if other_pair else None,
    )

    reply = await _prepared(world, NOTES, "note", {"value": "called"}, ticket)

    assert reply.status_code == 409, reply.text
    assert reply.json() == TICKET_MISMATCH
    assert world.probes.notes == []


async def test_an_unrewritten_prepared_call_answers_as_the_unprepared_call(
    world: PreparedWorld,
) -> None:
    arguments = {"value": "same"}
    unprepared = await _post(world, _payload(world, NOTES, "note", arguments, None))
    after_unprepared = len(world.probes.notes)
    ticket = _issue(world, NOTES, "note", arguments, _notes_target(world))
    prepared = await _prepared(world, NOTES, "note", arguments, ticket)

    assert unprepared.status_code == prepared.status_code == 200, prepared.text
    plain, fenced = unprepared.json(), prepared.json()
    assert fenced["outcome_class"] == plain["outcome_class"] == "executed"
    assert fenced["arguments"] == plain["arguments"] == arguments
    assert sorted(fenced) == sorted(plain)
    assert after_unprepared == 1
    assert world.probes.notes == [arguments, arguments]
