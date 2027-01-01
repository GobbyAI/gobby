"""The ``mcp_tool_policy`` op: before and after phases, typed authority and policy tickets.

Each case calls ``run_before`` or ``run_after`` with a ``PolicyContext`` over a real tool
proxy service on the isolated test hub, or goes through ``mcp_tool_policy`` with an
injected context. Every registry, tool, server, rule, project and session is synthetic:
the rule is a scripted workflow handler, so no bundled definition is read.
"""

from __future__ import annotations

import ast
import json
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock

import pytest
from mcp.types import CallToolResult, TextContent

import gobby
from gobby.config.app import DaemonConfig
from gobby.hooks.events import HookEvent, HookEventType, HookResponse
from gobby.hooks.hook_manager import HookManager
from gobby.hooks.tool_error_tracker import load_open_tool_errors
from gobby.hub.caller_scope import current_caller, require_machine_owned
from gobby.hub.node_client import NodeCommandError
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPServerConfig, ToolProxyErrorCode
from gobby.mcp_proxy.server import GobbyDaemonTools
from gobby.mcp_proxy.services.server_resolution import caller_project_id
from gobby.mcp_proxy.services.tool_execution import _unknown_server_result
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.servers.routes.mcp.endpoints import compat
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.mcp import LocalMCPManager
from gobby.storage.projects import PERSONAL_PROJECT_ID, LocalProjectManager
from gobby.storage.sessions import SessionManager
from gobby.utils.session_context import cli_internal_request
from gobby.worker import mcp_policy
from gobby.worker.decode import JsonObject
from gobby.worker.gate import owner_scope
from gobby.worker.ops import DomainOp
from gobby.workflows.state_manager import SessionVariableManager
from gobby.workflows.tool_context import WorkflowToolContextMixin
from tests.fixtures.isolated_checkout import install_isolated_checkout_project
from tests.fixtures.postgres import TEST_USER_ID
from tests.worker.test_worker_facade import invoke_bytes, ready_facade, send

pytestmark = [pytest.mark.integration, pytest.mark.asyncio]

MACHINE_ID = "21000000-0000-4000-8000-0000000000e1"
OTHER_USER_ID = "20000000-0000-4000-8000-0000000000e2"
UNKNOWN_MACHINE_ID = "21000000-0000-4000-8000-0000000000e3"
NOTES = "policy-op-notes"
ALIAS = "policy-op-alias"
TASKS = "gobby-tasks"
EXTERNAL = "policy-op-external"
EXTERNAL_ALIAS = "policy-op-external-alias"
NATIVE = "policy-op-native"
PROBE = "policy_op_probe"
LOOKUP_SCHEMA = {
    "type": "object",
    "properties": {"query": {"type": "string"}},
    "required": ["query"],
}
MISSING = "caller_authority_missing"
CONFLICT = "caller_authority_conflict"
OP_TABLE = {
    "mcp_tool_policy": DomainOp(
        "mcp_tool_policy", "gobby.worker.mcp_policy:mcp_tool_policy", {"request": JsonObject()}
    )
}

Rule = Callable[[HookEvent], HookResponse]


# ---------------------------------------------------------------------------
# The synthetic rule: a scripted workflow handler
# ---------------------------------------------------------------------------


def _allow(_event: HookEvent) -> HookResponse:
    return HookResponse(decision="allow")


def _deny(_event: HookEvent) -> HookResponse:
    return HookResponse(decision="block", reason="synthetic rule denied")


def _rewrite(server_name: str, tool_name: str, arguments: dict[str, Any]) -> Rule:
    def rule(_event: HookEvent) -> HookResponse:
        return HookResponse(
            decision="allow",
            modified_input={
                "server_name": server_name,
                "tool_name": tool_name,
                "arguments": dict(arguments),
            },
        )

    return rule


class ScriptedHandler:
    """A workflow handler whose before and after rules are plain functions.

    It records every event it evaluates, every pending-context probe, the
    ``cli_internal`` marker and the caller scope bound while it ran.
    """

    def __init__(self) -> None:
        self.before_rule: Rule = _allow
        self.after_rule: Rule = _allow
        self.before: list[HookEvent] = []
        self.after: list[HookEvent] = []
        self.pending: list[dict[str, Any]] = []
        self.cli_internal: list[bool] = []
        self.scope_users: list[str | None] = []
        self.scope_bound: list[bool] = []

    def has_pending_tool_context(
        self, _source: object, _session_id: str, data: dict[str, Any]
    ) -> bool:
        self.pending.append(dict(data))
        return False

    def evaluate(self, event: HookEvent) -> HookResponse:
        scope = current_caller()
        self.scope_bound.append(scope is not None)
        self.scope_users.append(None if scope is None else scope.user_id)
        self.cli_internal.append(cli_internal_request.get())
        if event.event_type == HookEventType.AFTER_TOOL:
            self.after.append(event)
            return self.after_rule(event)
        self.before.append(event)
        return self.before_rule(event)


@dataclass
class Probes:
    notes: list[dict[str, Any]] = field(default_factory=list)
    create_task: list[dict[str, Any]] = field(default_factory=list)
    external: list[str] = field(default_factory=list)


@dataclass
class PolicyWorld:
    db: HubDatabase
    service: Any
    hook_manager: Any
    handler: ScriptedHandler
    internal: InternalRegistryManager
    manager: MCPClientManager
    storage: LocalMCPManager
    probes: Probes
    project_id: str
    other_project_id: str
    cli_session: str
    other_session: str
    projectless_session: str
    spawned_session: str
    run_id: str

    @property
    def ctx(self) -> mcp_policy.PolicyContext:
        return mcp_policy.PolicyContext(
            service=self.service,
            hook_manager=cast(HookManager, self.hook_manager),
            database=self.db,
        )

    def variables(self, session_id: str) -> dict[str, Any]:
        return SessionVariableManager(self.db).get_variables(session_id)

    def open_errors(self, session_id: str) -> list[str]:
        return [record["tool"] for record in load_open_tool_errors(self.db, session_id)]


def _notes_registry(sink: list[dict[str, Any]]) -> InternalToolRegistry:
    registry = InternalToolRegistry(NOTES)

    def note(**fields: Any) -> dict[str, Any]:
        sink.append(dict(fields))
        return {"noted": True}

    string = {"type": "string"}
    registry.register(
        "note",
        "Record the arguments a synthetic tool received",
        {
            "type": "object",
            "properties": {"value": string, "session_id": string, "project_id": string},
            "required": ["value"],
        },
        note,
    )
    return registry


async def test_internal_inventory_only_marks_order_for_a_supporting_daemon(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    registry = _notes_registry([])

    def annotate() -> dict[str, bool]:
        return {"annotated": True}

    registry.register("annotate", "Annotate a synthetic note", {"type": "object"}, annotate)
    manager = InternalRegistryManager()
    manager.add_registry(registry)
    owner = SimpleNamespace(
        http_server=SimpleNamespace(tool_proxy=SimpleNamespace(internal_manager=manager))
    )
    legacy = {
        name: {**entry, **(registry.get_schema(name) or {})}
        for name, entry in zip(("note", "annotate"), registry.list_tools(), strict=True)
    }

    monkeypatch.delenv("GOBBY_MCP_INVENTORY_ORDER", raising=False)
    with owner_scope(owner):
        assert mcp_policy.mcp_internal_inventory() == {NOTES: legacy}
        monkeypatch.setenv("GOBBY_MCP_INVENTORY_ORDER", "1")
        assert mcp_policy.mcp_internal_inventory() == {
            NOTES: {
                "note": {**legacy["note"], "_gobby_registration_position": 0},
                "annotate": {**legacy["annotate"], "_gobby_registration_position": 1},
            }
        }


def _task_registry(sink: list[dict[str, Any]]) -> InternalToolRegistry:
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


@pytest.fixture(autouse=True)
def _empty_ticket_store(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(compat, "_POLICY_TICKETS", {})


@pytest.fixture
def world(temp_db: HubDatabase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> PolicyWorld:
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE_ID)
    checkout = install_isolated_checkout_project(
        temp_db, tmp_path / "checkout", name="policy-op-project", machine_id=MACHINE_ID
    )
    project_id = checkout.project.id
    other = LocalProjectManager(temp_db).create(name="policy-op-other")
    sessions = SessionManager(temp_db)

    def register(external_id: str, *, project: str | None = project_id) -> str:
        session = sessions.register(
            external_id=external_id,
            machine_id=MACHINE_ID,
            source="codex",
            project_id=project,
            agent_depth=0,
        )
        return str(session.id)

    cli_session = register("policy-op-cli")
    other_session = register("policy-op-other")
    projectless_session = register("policy-op-projectless", project=None)
    spawned_session = register("policy-op-spawned")
    runs = LocalAgentRunManager(temp_db)
    created = runs.create(
        parent_session_id=cli_session,
        provider="codex",
        prompt="Synthetic spawned run.",
        child_session_id=spawned_session,
    )
    run = runs.start(created.id)
    assert run is not None
    temp_db.execute(
        "UPDATE sessions SET agent_run_id = %s WHERE id = %s", (run.id, spawned_session)
    )

    probes = Probes()
    internal = InternalRegistryManager()
    internal.add_registry(_notes_registry(probes.notes))
    internal.add_registry(_task_registry(probes.create_task))
    manager = MCPClientManager(server_configs=[], project_id=project_id)
    monkeypatch.setattr(
        manager, "get_client_session", AsyncMock(return_value=_FakeExternalSession())
    )
    original_call = manager.call_tool

    async def recording_call(server_id: str, *args: Any, **kwargs: Any) -> Any:
        probes.external.append(server_id)
        return await original_call(server_id, *args, **kwargs)

    monkeypatch.setattr(manager, "call_tool", recording_call)
    handler = ScriptedHandler()
    hook_manager = SimpleNamespace(
        _database=temp_db, _session_manager=sessions, _workflow_handler=handler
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
        hook_manager_resolver=lambda: cast(HookManager, hook_manager),
    )
    return PolicyWorld(
        db=temp_db,
        service=tools.tool_proxy,
        hook_manager=hook_manager,
        handler=handler,
        internal=internal,
        manager=manager,
        storage=LocalMCPManager(temp_db),
        probes=probes,
        project_id=project_id,
        other_project_id=other.id,
        cli_session=cli_session,
        other_session=other_session,
        projectless_session=projectless_session,
        spawned_session=spawned_session,
        run_id=run.id,
    )


# ---------------------------------------------------------------------------
# Request builders and helpers
# ---------------------------------------------------------------------------


def _api_key(user_id: str | None = TEST_USER_ID) -> dict[str, Any]:
    return {"class": "api_key", "scope_user_id": user_id}


def _browser(user_id: str = TEST_USER_ID) -> dict[str, Any]:
    return {"class": "browser", "scope_user_id": user_id}


def _agent(
    world: PolicyWorld,
    session_id: str | None,
    *,
    agent_run_id: str | None = None,
    scope_user_id: str | None = TEST_USER_ID,
) -> dict[str, Any]:
    return {
        "class": "agent",
        "session_id": session_id,
        "agent_run_id": agent_run_id,
        "project_id": world.project_id,
        "machine_id": MACHINE_ID,
        "scope_user_id": scope_user_id,
    }


def _identity(server_name: str, tool_name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    return {"server_name": server_name, "tool_name": tool_name, "arguments": dict(arguments)}


def _before(
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    *,
    authority: object,
    session_id: str | None = None,
    project_id: str | None = None,
    resolve: bool = True,
    cli_internal: bool = False,
    caller: dict[str, Any] | None = None,
) -> dict[str, Any]:
    request: dict[str, Any] = {
        "phase": "before",
        "server_name": server_name,
        "tool_name": tool_name,
        "arguments": dict(arguments),
        "caller": caller or _identity(server_name, tool_name, arguments),
        "cli_internal": cli_internal,
        "resolve": resolve,
    }
    if authority is not None:
        request["authority"] = authority
    if session_id is not None:
        request["session_id"] = session_id
    if project_id is not None:
        request["project_id"] = project_id
    return request


def _after(
    caller: dict[str, Any],
    final: dict[str, Any],
    result: object,
    *,
    authority: object,
    session_id: str | None,
    project_id: str | None,
    result_type: str = "dict",
) -> dict[str, Any]:
    request: dict[str, Any] = {
        "phase": "after",
        "caller": caller,
        "final": final,
        "cli_internal": False,
        "result_type": result_type,
        "result": result,
    }
    if authority is not None:
        request["authority"] = authority
    if session_id is not None:
        request["effective_session_id"] = session_id
    if project_id is not None:
        request["project_id"] = project_id
        request["dispatch_project_id"] = project_id
    return request


def _set_variable_rule(world: PolicyWorld) -> Rule:
    def rule(event: HookEvent) -> HookResponse:
        assert event.session_id is not None
        SessionVariableManager(world.db).set_variable(event.session_id, PROBE, "written")
        return HookResponse(decision="allow")

    return rule


def _machine_rule(machine_id: str, outcomes: list[str]) -> Rule:
    """A synthetic rule effect gated on machine ownership under the bound caller."""

    def rule(_event: HookEvent) -> HookResponse:
        try:
            require_machine_owned(machine_id)
        except NodeCommandError as exc:
            outcomes.append(exc.code)
            return HookResponse(decision="block", reason=exc.code)
        outcomes.append("owned")
        return HookResponse(decision="allow")

    return rule


def _add_external(world: PolicyWorld, name: str, url: str) -> MCPServerConfig:
    row = world.storage.upsert(name=name, transport="http", project_id=world.project_id, url=url)
    config = MCPServerConfig(**row.to_config())
    world.manager.add_server_config(config)
    world.manager.cache_discovered_tools(
        config.id,
        [{"name": "lookup", "description": "Look up a value", "inputSchema": LOOKUP_SCHEMA}],
    )
    return config


def _redeem(reply: dict[str, object]) -> compat.PolicyTicket | None:
    ticket = reply.get("ticket")
    assert isinstance(ticket, str) and ticket, reply
    return compat._take_policy_ticket(ticket)


def _assert_wrote_nothing(world: PolicyWorld, *session_ids: str) -> None:
    assert world.handler.before == []
    assert world.handler.after == []
    for session_id in session_ids:
        assert world.variables(session_id) == {}
        assert world.open_errors(session_id) == []
    assert compat._POLICY_TICKETS == {}


@pytest.fixture
def injected(world: PolicyWorld, monkeypatch: pytest.MonkeyPatch) -> PolicyWorld:
    """Bind ``_context`` to the synthetic world, as the worker's owner binding does."""
    monkeypatch.setattr(mcp_policy, "_context", lambda: world.ctx)
    return world


async def _through_facade(request: dict[str, Any]) -> dict[str, Any]:
    """Send one ``mcp_tool_policy`` invoke through a ready facade with a one-row table."""
    facade, _trace = await ready_facade(ops=OP_TABLE)
    return await send(facade, invoke_bytes("mcp_tool_policy", {"request": request}))


def _error_code(reply: dict[str, Any]) -> object:
    error = reply.get("error")
    return error.get("code") if isinstance(error, dict) else None


# ---------------------------------------------------------------------------
# Before phase: allow, deny, invalid and no dispatch
# ---------------------------------------------------------------------------


async def test_an_allowed_call_answers_its_decided_tuple_and_pair(world: PolicyWorld) -> None:
    arguments = {"value": "allowed"}

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            arguments,
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert (reply.get("server_name"), reply.get("tool_name")) == (NOTES, "note")
    assert reply.get("arguments") == arguments
    assert reply.get("effective_session_id") == world.cli_session
    assert reply.get("project_id") == world.project_id
    assert reply.get("dispatch_project_id") == world.project_id
    assert len(world.handler.before) == 1


async def test_a_denying_rule_answers_deny_with_its_payload(world: PolicyWorld) -> None:
    world.handler.before_rule = _deny

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES, "note", {"value": "denied"}, authority=_api_key(), session_id=world.cli_session
        ),
    )

    assert reply.get("decision") == "deny", reply
    assert reply.get("outcome_class") == "policy_denied"
    payload = reply.get("payload")
    assert isinstance(payload, dict)
    assert payload.get("error_code") == ToolProxyErrorCode.TOOL_BLOCKED.value
    assert payload.get("error") == "synthetic rule denied"
    assert world.probes.notes == []


@pytest.mark.parametrize(
    ("server_name", "arguments", "error_code"),
    [
        pytest.param(
            "policy-op-missing",
            {"value": "x"},
            ToolProxyErrorCode.SERVER_NOT_FOUND.value,
            id="unknown-server",
        ),
        pytest.param(
            NOTES, "not json", ToolProxyErrorCode.INVALID_ARGUMENTS.value, id="bad-arguments"
        ),
    ],
)
async def test_a_pre_dispatch_refusal_answers_invalid(
    world: PolicyWorld, server_name: str, arguments: Any, error_code: str
) -> None:
    request = _before(server_name, "note", {}, authority=_api_key(), session_id=world.cli_session)
    request["arguments"] = arguments

    reply = await mcp_policy.run_before(world.ctx, request)

    assert reply.get("decision") == "invalid", reply
    assert reply.get("outcome_class") == "invalid_call"
    payload = reply.get("payload")
    assert isinstance(payload, dict)
    assert payload.get("error_code") == error_code
    assert world.handler.before == []


async def test_an_allow_dispatches_nothing_on_an_internal_tool(world: PolicyWorld) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES, "note", {"value": "kept"}, authority=_api_key(), session_id=world.cli_session
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert world.probes.notes == []


async def test_an_allow_dispatches_nothing_on_an_external_tool(world: PolicyWorld) -> None:
    config = _add_external(world, EXTERNAL, "https://policy-op-external.example.test")

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            EXTERNAL,
            "lookup",
            {"query": "q"},
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("server_name") == config.name
    assert world.probes.external == []


async def test_an_allow_dispatches_nothing_through_the_proxy_namespace(
    world: PolicyWorld,
) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            "gobby", "note", {"value": "ns"}, authority=_api_key(), session_id=world.cli_session
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("server_name") == NOTES
    assert world.probes.notes == []


async def test_a_project_keyed_rule_matches_under_the_decided_project(
    world: PolicyWorld,
) -> None:
    def project_rule(event: HookEvent) -> HookResponse:
        if event.project_id == world.other_project_id:
            return HookResponse(decision="block", reason="decided project matched")
        return HookResponse(decision="allow")

    world.handler.before_rule = project_rule

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "p"},
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.other_project_id,
        ),
    )

    assert reply.get("decision") == "deny", reply
    assert [event.project_id for event in world.handler.before] == [world.other_project_id]


async def test_the_pending_context_check_sees_the_completion_input(world: PolicyWorld) -> None:
    caller = _identity("gobby", "note", {"value": "pending"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "pending"},
            authority=_api_key(),
            session_id=world.cli_session,
            caller=caller,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert [probe.get("tool_input") for probe in world.handler.pending] == [caller]


# ---------------------------------------------------------------------------
# Before phase: tracker identities
# ---------------------------------------------------------------------------


async def test_a_policy_denial_tracks_nothing(world: PolicyWorld) -> None:
    world.handler.before_rule = _deny

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(NOTES, "note", {"value": "d"}, authority=_api_key(), session_id=world.cli_session),
    )

    assert reply.get("outcome_class") == "policy_denied", reply
    assert world.open_errors(world.cli_session) == []


async def test_a_failed_pre_dispatch_tracks_under_the_caller_identity(
    world: PolicyWorld,
) -> None:
    def failing(_event: HookEvent) -> HookResponse:
        raise RuntimeError("synthetic evaluation failure")

    world.handler.before_rule = failing
    caller = _identity("gobby", "note", {"value": "f"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "f"},
            authority=_api_key(),
            session_id=world.cli_session,
            caller=caller,
        ),
    )

    assert reply.get("decision") == "deny", reply
    assert reply.get("outcome_class") == "failed_pre_dispatch"
    assert world.open_errors(world.cli_session) == ["gobby/note"]


# ---------------------------------------------------------------------------
# After phase
# ---------------------------------------------------------------------------


async def test_the_after_pass_runs_once_then_tracks_caller_and_final_identities(
    world: PolicyWorld,
) -> None:
    sid = world.spawned_session
    caller = _identity(NOTES, "note", {"value": "a"})
    final = _identity(TASKS, "create_task", {"title": "b"})
    failure = {"success": False, "error": "synthetic failure"}

    first = await mcp_policy.run_after(
        world.ctx,
        _after(
            caller,
            caller,
            failure,
            authority=_api_key(),
            session_id=sid,
            project_id=world.project_id,
        ),
    )
    assert first.get("after_ran") is True, first
    assert world.open_errors(sid) == [f"{NOTES}/note"]

    second = await mcp_policy.run_after(
        world.ctx,
        _after(
            caller,
            final,
            failure,
            authority=_api_key(),
            session_id=sid,
            project_id=world.project_id,
        ),
    )

    assert second.get("after_ran") is True, second
    assert second.get("tracked") is True
    assert len(world.handler.after) == 2
    event = world.handler.after[-1]
    assert event.data["tool_input"]["server_name"] == TASKS
    assert event.metadata.get("_mcp_proxy_completion_input") == caller
    assert world.open_errors(sid) == [f"{TASKS}/create_task"]


async def test_a_raising_after_pass_still_tracks(world: PolicyWorld) -> None:
    def failing(_event: HookEvent) -> HookResponse:
        raise RuntimeError("synthetic after failure")

    world.handler.after_rule = failing
    sid = world.spawned_session
    identity = _identity(NOTES, "note", {"value": "r"})

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            {"success": False, "error": "ran and failed"},
            authority=_api_key(),
            session_id=sid,
            project_id=world.project_id,
        ),
    )

    assert reply.get("tracked") is True, reply
    assert len(world.handler.after) == 1
    assert world.open_errors(sid) == [f"{NOTES}/note"]


@pytest.mark.parametrize(
    ("source", "spawned", "outcome", "expected"),
    [
        pytest.param("codex", True, "processed", True, id="marked"),
        pytest.param("codex", True, "stale", False, id="stale-write"),
        pytest.param("pipeline", False, "processed", False, id="pipeline-source"),
        pytest.param("unknown", False, "processed", False, id="unknown-source"),
        pytest.param("codex", True, "raises", False, id="swallowed-after-failure"),
        pytest.param("codex", False, "processed", False, id="non-spawned-session"),
        pytest.param("git", True, "processed", False, id="non-cli-source"),
    ],
)
async def test_the_after_reply_reports_whether_the_direct_completion_was_marked(
    world: PolicyWorld,
    monkeypatch: pytest.MonkeyPatch,
    source: str,
    spawned: bool,
    outcome: str,
    expected: bool,
) -> None:
    sid = str(
        SessionManager(world.db)
        .register(
            external_id=f"policy-op-direct-{source}-{spawned}-{outcome}",
            machine_id=MACHINE_ID,
            source=source,
            project_id=world.project_id,
            agent_depth=0,
        )
        .id
    )
    if spawned:
        world.db.execute("UPDATE sessions SET agent_run_id = %s WHERE id = %s", (world.run_id, sid))
    marks = WorkflowToolContextMixin()
    marks._initialize_tool_context_tracking()
    monkeypatch.setattr(
        world.handler,
        "mark_direct_tool_completed",
        marks.mark_direct_tool_completed,
        raising=False,
    )

    def step_completion(event: HookEvent) -> HookResponse:
        if outcome == "raises":
            raise RuntimeError("synthetic after failure")
        event.metadata["_step_after_tool_processed"] = True
        if outcome == "stale":
            event.metadata["_step_completion_stale"] = True
        return _allow(event)

    world.handler.after_rule = step_completion
    identity = _identity(NOTES, "note", {"value": f"direct-{source}"})

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            {"success": True, "result": "ok"},
            authority=_api_key(),
            session_id=sid,
            project_id=world.project_id,
        ),
    )

    assert reply.get("after_ran") is True, reply
    assert "direct_completion" in reply, reply
    assert reply["direct_completion"] is expected, reply
    assert bool(marks._direct_tool_completions) is expected


async def test_a_raising_tracker_keeps_after_ran_and_no_error_in_the_reply(
    world: PolicyWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    def broken(*_args: object, **_kwargs: object) -> None:
        raise RuntimeError("synthetic tracker outage")

    monkeypatch.setattr(SessionVariableManager, "upsert_open_tool_error", broken)
    sid = world.spawned_session
    identity = _identity(NOTES, "note", {"value": "t"})

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            {"success": False, "error": "failed"},
            authority=_api_key(),
            session_id=sid,
            project_id=world.project_id,
        ),
    )

    assert reply.get("after_ran") is True, reply
    assert "after_error" not in reply
    assert "synthetic tracker outage" not in json.dumps(reply)
    assert len(world.handler.after) == 1


async def test_a_cli_session_calls_the_after_pass_as_a_no_op(world: PolicyWorld) -> None:
    identity = _identity(NOTES, "note", {"value": "cli"})

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            {"success": True},
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("tracked") is True, reply
    assert "after_error" not in reply
    assert world.handler.after == []


async def test_the_after_project_binds_the_project_context(world: PolicyWorld) -> None:
    identity = _identity(NOTES, "note", {"value": "project"})

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            {"success": True},
            authority=_api_key(),
            session_id=world.spawned_session,
            project_id=world.other_project_id,
        ),
    )

    assert reply.get("after_ran") is True, reply
    assert [event.project_id for event in world.handler.after] == [world.other_project_id]


async def test_an_after_request_without_authority_is_refused_and_writes_nothing(
    world: PolicyWorld,
) -> None:
    identity = _identity(NOTES, "note", {"value": "none"})

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            {"success": False, "error": "x"},
            authority=None,
            session_id=world.spawned_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("refused") == MISSING, reply
    assert reply.get("after_ran") is False
    assert reply.get("tracked") is False
    _assert_wrote_nothing(world, world.spawned_session)


async def test_a_one_mebibyte_output_reaches_the_after_pass(world: PolicyWorld) -> None:
    text = "o" * (1024 * 1024)
    identity = _identity(NOTES, "note", {"value": "big"})
    result = CallToolResult(content=[TextContent(type="text", text=text)]).model_dump(
        mode="json", by_alias=True
    )

    reply = await mcp_policy.run_after(
        world.ctx,
        _after(
            identity,
            identity,
            result,
            authority=_api_key(),
            session_id=world.spawned_session,
            project_id=world.project_id,
            result_type="call_tool_result",
        ),
    )

    assert reply.get("after_ran") is True, reply
    output = world.handler.after[0].data["tool_output"]
    assert isinstance(output, CallToolResult)
    block = output.content[0]
    assert isinstance(block, TextContent)
    assert block.text == text


# ---------------------------------------------------------------------------
# Both phases: context, cli_internal and bounds
# ---------------------------------------------------------------------------


async def test_an_unbound_context_answers_op_failed(world: PolicyWorld) -> None:
    reply = await _through_facade(
        _before(NOTES, "note", {"value": "u"}, authority=_api_key(), session_id=world.cli_session)
    )

    assert _error_code(reply) == "op_failed", reply
    assert "context unbound" in json.dumps(reply)
    assert world.handler.before == []


@pytest.mark.parametrize("phase", ["before", "after"])
async def test_no_workflow_handler_answers_op_failed(injected: PolicyWorld, phase: str) -> None:
    injected.hook_manager._workflow_handler = None
    identity = _identity(NOTES, "note", {"value": "h"})
    request = (
        _before(
            NOTES, "note", {"value": "h"}, authority=_api_key(), session_id=injected.cli_session
        )
        if phase == "before"
        else _after(
            identity,
            identity,
            {"success": True},
            authority=_api_key(),
            session_id=injected.spawned_session,
            project_id=injected.project_id,
        )
    )

    reply = await _through_facade(request)

    assert _error_code(reply) == "op_failed", reply
    assert injected.open_errors(injected.spawned_session) == []


async def test_a_no_session_call_allows_with_no_evaluation(world: PolicyWorld) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(NOTES, "note", {"value": "s"}, authority=_api_key(), project_id=world.project_id),
    )

    assert reply.get("decision") == "allow", reply
    assert "effective_session_id" not in reply or reply["effective_session_id"] is None
    assert world.handler.before == []


async def test_cli_internal_is_set_for_the_pass_and_reset_after(world: PolicyWorld) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "c"},
            authority=_api_key(),
            session_id=world.cli_session,
            cli_internal=True,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert world.handler.cli_internal == [True]
    assert world.handler.before[0].metadata.get("_cli_internal_request") is True
    assert cli_internal_request.get() is False


async def test_a_non_discovery_rule_still_denies_under_cli_internal(world: PolicyWorld) -> None:
    world.handler.before_rule = _deny

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "c"},
            authority=_api_key(),
            session_id=world.cli_session,
            cli_internal=True,
        ),
    )

    assert reply.get("decision") == "deny", reply
    assert world.handler.cli_internal == [True]


async def test_a_one_hundred_kibibyte_argument_reaches_the_pass(world: PolicyWorld) -> None:
    value = "a" * (100 * 1024)

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES, "note", {"value": value}, authority=_api_key(), session_id=world.cli_session
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("arguments") == {"value": value}
    assert world.handler.before[0].data["tool_input"]["arguments"] == {"value": value}


async def test_a_reply_over_the_bound_answers_op_failed(
    injected: PolicyWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(mcp_policy, "OP_REPLY_MAX_BYTES", 4096)
    small = await _through_facade(
        _before(
            NOTES, "note", {"value": "s"}, authority=_api_key(), session_id=injected.cli_session
        )
    )
    large = await _through_facade(
        _before(
            NOTES,
            "note",
            {"value": "l" * 8192},
            authority=_api_key(),
            session_id=injected.cli_session,
        )
    )

    result = small.get("result")
    assert isinstance(result, dict) and result.get("decision") == "allow", small
    assert _error_code(large) == "op_failed", large


async def test_no_production_code_assigns_the_tool_filter() -> None:
    """The tool-filter branches stay inert: only the constructor stores its parameter."""
    src = Path(gobby.__file__).resolve().parent
    offenders: list[str] = []
    for path in sorted(src.rglob("*.py")):
        tree = ast.parse(path.read_text(encoding="utf-8"))
        allowed: set[int] = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.ClassDef) and node.name == "ToolProxyService":
                for item in node.body:
                    if isinstance(item, ast.FunctionDef) and item.name == "__init__":
                        allowed.update(id(sub) for sub in ast.walk(item))
        for node in ast.walk(tree):
            if isinstance(node, (ast.Assign, ast.AnnAssign, ast.AugAssign)):
                targets = node.targets if isinstance(node, ast.Assign) else [node.target]
                for target in targets:
                    if (
                        isinstance(target, ast.Attribute)
                        and target.attr == "_tool_filter"
                        and id(node) not in allowed
                    ):
                        offenders.append(f"{path.relative_to(src)}:{node.lineno}")
            if isinstance(node, ast.Call):
                for keyword in node.keywords:
                    if keyword.arg == "tool_filter" and not (
                        isinstance(keyword.value, ast.Constant) and keyword.value.value is None
                    ):
                        offenders.append(f"{path.relative_to(src)}:{node.lineno}")

    assert offenders == []


# ---------------------------------------------------------------------------
# Typed authority
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "authority",
    [
        pytest.param(None, id="absent"),
        pytest.param("api_key", id="not-an-object"),
        pytest.param({"scope_user_id": TEST_USER_ID}, id="no-class"),
        pytest.param({"class": "operator", "scope_user_id": TEST_USER_ID}, id="unknown-class"),
        pytest.param(
            {"class": "api_key", "scope_user_id": TEST_USER_ID, "token": "x"}, id="unknown-key"
        ),
        pytest.param({"class": "api_key"}, id="api-key-without-scope-user"),
        pytest.param({"class": "api_key", "scope_user_id": None}, id="api-key-null-scope-user"),
        pytest.param(
            {"class": "api_key", "scope_user_id": TEST_USER_ID, "session_id": "s"},
            id="api-key-with-session",
        ),
        pytest.param(
            {
                "class": "daemon_owned",
                "pipeline_execution_id": None,
                "launcher_bound": False,
                "launcher_user_id": None,
            },
            id="daemon-owned",
        ),
    ],
)
async def test_a_missing_or_malformed_authority_is_refused_and_writes_nothing(
    world: PolicyWorld, authority: object
) -> None:
    world.handler.before_rule = _set_variable_rule(world)

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(NOTES, "note", {"value": "m"}, authority=authority, session_id=world.cli_session),
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == MISSING
    _assert_wrote_nothing(world, world.cli_session)


async def test_an_agent_authority_missing_its_machine_is_refused(world: PolicyWorld) -> None:
    authority = _agent(world, world.cli_session)
    del authority["machine_id"]

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(NOTES, "note", {"value": "m"}, authority=authority, session_id=world.cli_session),
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == MISSING
    _assert_wrote_nothing(world, world.cli_session)


async def test_a_session_bound_authority_without_a_decided_session_is_refused(
    world: PolicyWorld,
) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "n"},
            authority=_agent(world, world.cli_session),
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == CONFLICT
    _assert_wrote_nothing(world, world.cli_session)


async def test_an_agent_authority_without_a_session_answers_like_an_unbound_one(
    world: PolicyWorld,
) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "n"},
            authority=_agent(world, None),
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert world.handler.before == []


async def test_a_foreign_decided_session_is_refused_and_writes_nothing(
    world: PolicyWorld,
) -> None:
    world.handler.before_rule = _set_variable_rule(world)

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "f"},
            authority=_agent(world, world.cli_session, agent_run_id=world.run_id),
            session_id=world.other_session,
        ),
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == CONFLICT
    _assert_wrote_nothing(world, world.other_session, world.cli_session)


async def test_a_run_without_an_id_accepts_only_its_own_session(world: PolicyWorld) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "f"},
            authority=_agent(world, world.cli_session),
            session_id=world.spawned_session,
        ),
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == CONFLICT
    _assert_wrote_nothing(world, world.spawned_session)


async def test_the_runs_clear_successor_session_is_accepted(world: PolicyWorld) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "successor"},
            authority=_agent(world, world.cli_session, agent_run_id=world.run_id),
            session_id=world.spawned_session,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("effective_session_id") == world.spawned_session


@pytest.mark.parametrize(
    "projectless", [False, True], ids=["session-project", "stored-personal-project"]
)
async def test_a_foreign_decided_project_is_accepted_with_its_dispatch_project(
    world: PolicyWorld, projectless: bool
) -> None:
    """The session's project precedes the decided one, as in Python's dispatch.

    Session storage gives a session registered without a project the personal project,
    so a stored session always has one.
    """
    session = world.projectless_session if projectless else world.cli_session

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "p"},
            authority=_agent(world, session),
            session_id=session,
            project_id=world.other_project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    expected = PERSONAL_PROJECT_ID if projectless else world.project_id
    assert reply.get("project_id") == world.other_project_id
    assert reply.get("dispatch_project_id") == expected


@pytest.mark.parametrize(
    ("scope_user_id", "machine_id", "decision", "outcome"),
    [
        pytest.param(TEST_USER_ID, MACHINE_ID, "allow", "owned", id="owner"),
        pytest.param(OTHER_USER_ID, MACHINE_ID, "deny", "machine_not_owned", id="not-owner"),
    ],
)
async def test_the_pass_runs_under_the_authority_scope_user(
    world: PolicyWorld, scope_user_id: str, machine_id: str, decision: str, outcome: str
) -> None:
    outcomes: list[str] = []
    world.handler.before_rule = _machine_rule(machine_id, outcomes)

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "m"},
            authority=_api_key(scope_user_id),
            session_id=world.cli_session,
        ),
    )

    assert reply.get("decision") == decision, reply
    assert outcomes == [outcome]
    assert current_caller() is None


@pytest.mark.parametrize("machine_id", [MACHINE_ID, UNKNOWN_MACHINE_ID])
async def test_an_agent_without_a_scope_user_is_refused_for_every_machine(
    world: PolicyWorld, machine_id: str
) -> None:
    outcomes: list[str] = []
    world.handler.before_rule = _machine_rule(machine_id, outcomes)

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "m"},
            authority=_agent(world, world.cli_session, scope_user_id=None),
            session_id=world.cli_session,
        ),
    )

    assert reply.get("decision") == "deny", reply
    assert outcomes == ["machine_not_owned"]


@pytest.mark.parametrize(
    ("kind", "expected"),
    [
        pytest.param("api_key", TEST_USER_ID, id="api-key"),
        pytest.param("browser", OTHER_USER_ID, id="browser"),
        pytest.param("agent", TEST_USER_ID, id="agent-machine-owner"),
        pytest.param("agent-no-machine-row", None, id="agent-missing-machine-row"),
    ],
)
async def test_the_pass_sees_the_scope_user_gdaemon_resolved(
    world: PolicyWorld, kind: str, expected: str | None
) -> None:
    authorities: dict[str, dict[str, Any]] = {
        "api_key": _api_key(TEST_USER_ID),
        "browser": _browser(OTHER_USER_ID),
        "agent": _agent(world, world.cli_session, scope_user_id=TEST_USER_ID),
        "agent-no-machine-row": _agent(world, world.cli_session, scope_user_id=None),
    }

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES, "note", {"value": "u"}, authority=authorities[kind], session_id=world.cli_session
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert world.handler.scope_bound == [True]
    assert world.handler.scope_users == [expected]


async def test_argument_session_and_project_change_no_scope(world: PolicyWorld) -> None:
    world.handler.before_rule = _set_variable_rule(world)
    arguments = {
        "value": "scoped",
        "session_id": world.other_session,
        "project_id": world.other_project_id,
    }

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            arguments,
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("effective_session_id") == world.cli_session
    assert world.variables(world.cli_session).get(PROBE) == "written"
    assert PROBE not in world.variables(world.other_session)
    assert [event.project_id for event in world.handler.before] == [world.project_id]


# ---------------------------------------------------------------------------
# The dispatch project
# ---------------------------------------------------------------------------


def _dispatch_cases(world: PolicyWorld) -> Iterator[tuple[str, dict[str, Any], str]]:
    yield (
        "session-and-other-project",
        {"session_id": world.cli_session, "project_id": world.other_project_id},
        world.project_id,
    )
    yield (
        "sessionless-explicit",
        {"project_id": world.other_project_id},
        world.other_project_id,
    )
    yield (
        "sessionless-none",
        {},
        caller_project_id(world.service, session_project_id=None, project_id=None, scope=None),
    )


@pytest.mark.parametrize("resolve", [True, False], ids=["resolve", "native"])
async def test_every_allow_carries_the_dispatch_project_python_uses(
    world: PolicyWorld, resolve: bool
) -> None:
    answers: dict[str, object] = {}
    expected: dict[str, str] = {}
    for name, pair, project in _dispatch_cases(world):
        reply = await mcp_policy.run_before(
            world.ctx,
            _before(NOTES, "note", {"value": name}, authority=_api_key(), resolve=resolve, **pair),
        )
        answers[name] = reply.get("dispatch_project_id")
        expected[name] = project

    assert answers == expected


@pytest.mark.parametrize("resolve", [True, False], ids=["resolve", "native"])
async def test_a_rewritten_allow_keeps_the_sessions_dispatch_project(
    world: PolicyWorld, resolve: bool
) -> None:
    world.handler.before_rule = _rewrite(TASKS, "create_task", {"title": "rewritten"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "r"},
            authority=_api_key(),
            resolve=resolve,
            session_id=world.cli_session,
            project_id=world.other_project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("dispatch_project_id") == world.project_id


# ---------------------------------------------------------------------------
# Post-pass target resolution and tickets
# ---------------------------------------------------------------------------


async def test_a_rewrite_to_an_internal_only_alias_is_unresolved(
    world: PolicyWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    aliases = {**world.service._SERVER_SUGGESTIONS, ALIAS: NOTES}
    monkeypatch.setattr(world.service, "_SERVER_SUGGESTIONS", aliases)
    world.handler.before_rule = _rewrite(ALIAS, "note", {"value": "alias"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(NOTES, "note", {"value": "a"}, authority=_api_key(), session_id=world.cli_session),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("ticket") is None
    assert reply.get("unresolved") == _unknown_server_result(
        world.service, ALIAS, "note", project_id=world.project_id
    )
    assert compat._POLICY_TICKETS == {}


async def test_a_rewrite_to_an_external_alias_answers_its_canonical_name(
    world: PolicyWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    config = _add_external(world, EXTERNAL, "https://policy-op-alias.example.test")
    aliases = {**world.service._SERVER_SUGGESTIONS, EXTERNAL_ALIAS: EXTERNAL}
    monkeypatch.setattr(world.service, "_SERVER_SUGGESTIONS", aliases)
    world.handler.before_rule = _rewrite(EXTERNAL_ALIAS, "lookup", {"query": "q"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            {"value": "b"},
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("server_name") == config.name
    taken = _redeem(reply)
    assert taken is not None
    assert taken.server_name == config.name
    assert taken.target == compat.ExternalTarget(config.id)


async def test_a_rewrite_to_the_proxy_namespace_is_unresolved(world: PolicyWorld) -> None:
    world.handler.before_rule = _rewrite("gobby", "note", {"value": "ns"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(NOTES, "note", {"value": "g"}, authority=_api_key(), session_id=world.cli_session),
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("ticket") is None
    unresolved = reply.get("unresolved")
    assert isinstance(unresolved, dict)
    assert unresolved.get("error_code") == ToolProxyErrorCode.SERVER_NOT_FOUND.value
    assert compat._POLICY_TICKETS == {}


async def test_an_internal_allow_ticket_redeems_once_for_its_tuple_and_registry(
    world: PolicyWorld,
) -> None:
    arguments = {"value": "ticket"}

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NOTES,
            "note",
            arguments,
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    ticket = reply.get("ticket")
    taken = _redeem(reply)
    assert taken is not None
    assert (taken.server_name, taken.tool_name) == (NOTES, "note")
    assert (taken.session_id, taken.project_id) == (world.cli_session, world.project_id)
    canonical = compat.issue_policy_ticket(
        server_name=NOTES,
        tool_name="note",
        arguments=arguments,
        session_id=world.cli_session,
        project_id=world.project_id,
        target=taken.target,
    )
    reference = compat._take_policy_ticket(canonical)
    assert reference is not None and taken.args_digest == reference.args_digest
    assert isinstance(taken.target, compat.InternalTarget)
    assert taken.target.registry is world.internal.get_registry(NOTES)
    assert isinstance(ticket, str) and compat._take_policy_ticket(ticket) is None


async def test_an_external_allow_ticket_binds_the_resolved_config_id(world: PolicyWorld) -> None:
    config = _add_external(world, EXTERNAL, "https://policy-op-ticket.example.test")

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            EXTERNAL,
            "lookup",
            {"query": "q"},
            authority=_api_key(),
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    taken = _redeem(reply)
    assert taken is not None
    assert (taken.server_name, taken.tool_name) == (config.name, "lookup")
    assert taken.target == compat.ExternalTarget(config.id)


async def test_an_unchanged_native_allow_issues_no_ticket(world: PolicyWorld) -> None:
    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NATIVE,
            "probe",
            {"value": "n"},
            authority=_api_key(),
            resolve=False,
            session_id=world.cli_session,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert (reply.get("server_name"), reply.get("tool_name")) == (NATIVE, "probe")
    assert reply.get("ticket") is None
    assert compat._POLICY_TICKETS == {}


async def test_a_native_rewrite_to_a_python_tool_issues_a_ticket(world: PolicyWorld) -> None:
    world.handler.before_rule = _rewrite(TASKS, "create_task", {"title": "cross"})

    reply = await mcp_policy.run_before(
        world.ctx,
        _before(
            NATIVE,
            "probe",
            {"value": "n"},
            authority=_api_key(),
            resolve=False,
            session_id=world.cli_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    assert (reply.get("server_name"), reply.get("tool_name")) == (TASKS, "create_task")
    assert reply.get("arguments") == {"title": "cross"}
    taken = _redeem(reply)
    assert taken is not None
    assert (taken.server_name, taken.tool_name) == (TASKS, "create_task")
    assert isinstance(taken.target, compat.InternalTarget)
    assert taken.target.registry is world.internal.get_registry(TASKS)
    assert world.probes.create_task == []


# ---------------------------------------------------------------------------
# The registered op under an injected context: phase routing, authority and tickets
# ---------------------------------------------------------------------------


async def test_the_op_routes_a_before_request_to_the_before_pass_only(
    injected: PolicyWorld,
) -> None:
    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES,
            "note",
            {"value": "route-before"},
            authority=_api_key(),
            session_id=injected.cli_session,
            project_id=injected.project_id,
        )
    )

    assert reply.get("decision") == "allow", reply
    assert (reply.get("server_name"), reply.get("tool_name")) == (NOTES, "note")
    assert reply.get("effective_session_id") == injected.cli_session
    assert "after_ran" not in reply
    assert len(injected.handler.before) == 1
    assert injected.handler.after == []


@pytest.mark.parametrize("kind", ["api_key", "session-bound-agent"])
async def test_the_op_routes_an_after_request_to_the_after_pass_and_tracker(
    injected: PolicyWorld, kind: str
) -> None:
    sid = injected.spawned_session
    authority = (
        _api_key() if kind == "api_key" else _agent(injected, sid, agent_run_id=injected.run_id)
    )
    caller = _identity(NOTES, "note", {"value": "route-after"})
    final = _identity(TASKS, "create_task", {"title": "routed"})

    reply = await mcp_policy.mcp_tool_policy(
        _after(
            caller,
            final,
            {"success": False, "error": "synthetic failure"},
            authority=authority,
            session_id=sid,
            project_id=injected.project_id,
        )
    )

    assert reply.get("after_ran") is True, reply
    assert reply.get("tracked") is True
    assert "decision" not in reply
    assert injected.handler.before == []
    assert len(injected.handler.after) == 1
    event = injected.handler.after[0]
    assert event.data["tool_input"]["server_name"] == TASKS
    assert event.metadata.get("_mcp_proxy_completion_input") == caller
    assert injected.handler.scope_users == [TEST_USER_ID]
    assert injected.open_errors(sid) == [f"{TASKS}/create_task"]
    assert current_caller() is None


@pytest.mark.parametrize(
    "authority",
    [
        pytest.param(None, id="absent"),
        pytest.param(
            {"class": "api_key", "scope_user_id": TEST_USER_ID, "token": "x"}, id="unknown-key"
        ),
        pytest.param({"class": "api_key", "scope_user_id": None}, id="api-key-null-scope-user"),
        pytest.param(
            {
                "class": "daemon_owned",
                "pipeline_execution_id": None,
                "launcher_bound": False,
                "launcher_user_id": None,
            },
            id="daemon-owned",
        ),
    ],
)
async def test_the_op_refuses_a_malformed_before_authority_and_writes_nothing(
    injected: PolicyWorld, authority: object
) -> None:
    injected.handler.before_rule = _set_variable_rule(injected)

    reply = await mcp_policy.mcp_tool_policy(
        _before(NOTES, "note", {"value": "m"}, authority=authority, session_id=injected.cli_session)
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == MISSING
    _assert_wrote_nothing(injected, injected.cli_session)


@pytest.mark.parametrize("case", ["foreign-session", "no-decided-session"])
async def test_the_op_refuses_a_conflicting_session_bound_before_authority(
    injected: PolicyWorld, case: str
) -> None:
    injected.handler.before_rule = _set_variable_rule(injected)
    pair: dict[str, Any] = (
        {"session_id": injected.other_session}
        if case == "foreign-session"
        else {"project_id": injected.project_id}
    )

    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES,
            "note",
            {"value": "c"},
            authority=_agent(injected, injected.cli_session, agent_run_id=injected.run_id),
            **pair,
        )
    )

    assert reply.get("decision") == "refused", reply
    assert reply.get("reason") == CONFLICT
    _assert_wrote_nothing(injected, injected.other_session, injected.cli_session)


@pytest.mark.parametrize(
    ("kind", "reason"),
    [
        pytest.param("absent", MISSING, id="absent"),
        pytest.param("daemon-owned", MISSING, id="daemon-owned"),
        pytest.param("foreign-session", CONFLICT, id="foreign-session"),
    ],
)
async def test_the_op_refuses_an_after_authority_keeps_the_result_and_writes_nothing(
    injected: PolicyWorld, kind: str, reason: str
) -> None:
    authorities: dict[str, object] = {
        "absent": None,
        "daemon-owned": {
            "class": "daemon_owned",
            "pipeline_execution_id": None,
            "launcher_bound": False,
            "launcher_user_id": None,
        },
        "foreign-session": _agent(injected, injected.cli_session),
    }
    identity = _identity(NOTES, "note", {"value": "after-refused"})

    reply = await mcp_policy.mcp_tool_policy(
        _after(
            identity,
            identity,
            {"success": False, "error": "x"},
            authority=authorities[kind],
            session_id=injected.spawned_session,
            project_id=injected.project_id,
        )
    )

    assert reply.get("refused") == reason, reply
    assert reply.get("after_ran") is False
    assert reply.get("tracked") is False
    _assert_wrote_nothing(injected, injected.spawned_session, injected.cli_session)


@pytest.mark.parametrize(
    ("kind", "expected"),
    [
        pytest.param("api_key", TEST_USER_ID, id="api-key"),
        pytest.param("browser", OTHER_USER_ID, id="browser"),
        pytest.param("agent-no-machine-row", None, id="agent-missing-machine-row"),
    ],
)
async def test_the_op_runs_the_pass_under_the_authority_scope_user(
    injected: PolicyWorld, kind: str, expected: str | None
) -> None:
    authorities: dict[str, dict[str, Any]] = {
        "api_key": _api_key(TEST_USER_ID),
        "browser": _browser(OTHER_USER_ID),
        "agent-no-machine-row": _agent(injected, injected.cli_session, scope_user_id=None),
    }

    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES,
            "note",
            {"value": "scope"},
            authority=authorities[kind],
            session_id=injected.cli_session,
        )
    )

    assert reply.get("decision") == "allow", reply
    assert injected.handler.scope_bound == [True]
    assert injected.handler.scope_users == [expected]
    assert current_caller() is None


async def test_the_op_answers_the_dispatch_project_for_a_foreign_decided_project(
    injected: PolicyWorld,
) -> None:
    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES,
            "note",
            {"value": "p"},
            authority=_agent(injected, injected.cli_session),
            session_id=injected.cli_session,
            project_id=injected.other_project_id,
        )
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("project_id") == injected.other_project_id
    assert reply.get("dispatch_project_id") == injected.project_id


async def test_the_op_issues_an_internal_ticket_for_its_tuple_pair_and_registry(
    injected: PolicyWorld,
) -> None:
    arguments = {"value": "op-ticket"}

    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES,
            "note",
            arguments,
            authority=_api_key(),
            session_id=injected.cli_session,
            project_id=injected.project_id,
        )
    )

    assert reply.get("decision") == "allow", reply
    ticket = reply.get("ticket")
    taken = _redeem(reply)
    assert taken is not None
    assert (taken.server_name, taken.tool_name) == (NOTES, "note")
    assert (taken.session_id, taken.project_id) == (injected.cli_session, injected.project_id)
    assert isinstance(taken.target, compat.InternalTarget)
    assert taken.target.registry is injected.internal.get_registry(NOTES)
    assert isinstance(ticket, str) and compat._take_policy_ticket(ticket) is None


async def test_the_op_answers_an_external_alias_rewrite_by_its_canonical_config(
    injected: PolicyWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    config = _add_external(injected, EXTERNAL, "https://policy-op-routed.example.test")
    aliases = {**injected.service._SERVER_SUGGESTIONS, EXTERNAL_ALIAS: EXTERNAL}
    monkeypatch.setattr(injected.service, "_SERVER_SUGGESTIONS", aliases)
    injected.handler.before_rule = _rewrite(EXTERNAL_ALIAS, "lookup", {"query": "q"})

    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES,
            "note",
            {"value": "op-alias"},
            authority=_api_key(),
            session_id=injected.cli_session,
            project_id=injected.project_id,
        )
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("server_name") == config.name
    taken = _redeem(reply)
    assert taken is not None
    assert taken.server_name == config.name
    assert taken.target == compat.ExternalTarget(config.id)
    assert injected.probes.external == []


async def test_the_op_answers_a_proxy_namespace_rewrite_as_unresolved_without_a_ticket(
    injected: PolicyWorld,
) -> None:
    injected.handler.before_rule = _rewrite("gobby", "note", {"value": "ns"})

    reply = await mcp_policy.mcp_tool_policy(
        _before(
            NOTES, "note", {"value": "g"}, authority=_api_key(), session_id=injected.cli_session
        )
    )

    assert reply.get("decision") == "allow", reply
    assert reply.get("ticket") is None
    unresolved = reply.get("unresolved")
    assert isinstance(unresolved, dict), reply
    assert unresolved.get("error_code") == ToolProxyErrorCode.SERVER_NOT_FOUND.value
    assert compat._POLICY_TICKETS == {}


def _native_before(world: PolicyWorld) -> dict[str, Any]:
    return _before(
        NATIVE,
        "probe",
        {"value": "n"},
        authority=_api_key(),
        resolve=False,
        session_id=world.cli_session,
        project_id=world.project_id,
    )


async def test_the_op_issues_no_ticket_for_an_unchanged_native_allow(
    injected: PolicyWorld,
) -> None:
    reply = await mcp_policy.mcp_tool_policy(_native_before(injected))

    assert reply.get("decision") == "allow", reply
    assert (reply.get("server_name"), reply.get("tool_name")) == (NATIVE, "probe")
    assert reply.get("ticket") is None
    assert compat._POLICY_TICKETS == {}


async def test_the_op_tickets_a_native_allow_the_pass_rewrites_to_a_python_tool(
    injected: PolicyWorld,
) -> None:
    injected.handler.before_rule = _rewrite(TASKS, "create_task", {"title": "op-cross"})

    reply = await mcp_policy.mcp_tool_policy(_native_before(injected))

    assert reply.get("decision") == "allow", reply
    assert (reply.get("server_name"), reply.get("tool_name")) == (TASKS, "create_task")
    taken = _redeem(reply)
    assert taken is not None
    assert isinstance(taken.target, compat.InternalTarget)
    assert taken.target.registry is injected.internal.get_registry(TASKS)
    assert injected.probes.create_task == []
