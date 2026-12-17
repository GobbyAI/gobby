"""Exercise the registered policy operation with a scoped worker owner."""

from __future__ import annotations

import asyncio
import json
import time
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest
from fastapi import FastAPI

from gobby import runner_backend
from gobby.hooks.events import HookEvent, HookResponse
from gobby.hub.caller_scope import current_caller
from gobby.servers.auth_service import AuthService
from gobby.servers.http import HTTPServer
from gobby.servers.routes.mcp.endpoints.compat import COMPAT_POLICY_PATH
from gobby.storage.sessions import SessionManager
from gobby.utils.local_token import (
    AgentApiTokenClaims,
    issue_agent_api_token,
    verify_agent_api_token,
)
from gobby.utils.project_context import reset_project_context, set_project_context
from gobby.utils.session_context import get_request_principal
from gobby.worker import mcp_policy
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import owner_scope, phase_scope
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from tests.fixtures.postgres import TEST_USER_ID
from tests.servers.conftest import create_http_server
from tests.worker import test_mcp_policy as policy_fixtures
from tests.worker.test_mcp_policy import (
    MACHINE_ID,
    NOTES,
    PROBE,
    PolicyWorld,
    _after,
    _assert_wrote_nothing,
    _before,
    _redeem,
    _set_variable_rule,
)
from tests.worker.test_mcp_policy import _empty_ticket_store as _empty_ticket_store
from tests.worker.test_worker_facade import (
    CREDENTIAL,
    GENERATION,
    bind,
    initialize_through,
    invoke_bytes,
    send,
)

world = policy_fixtures.world
pytestmark = pytest.mark.integration

SECRET = "synthetic-owner-front-door-proof"
PROBE_PATH = "/api/comms/channels"


@dataclass(frozen=True)
class Owner:
    http_server: HTTPServer


@dataclass(frozen=True)
class ManagedCaller:
    token: str
    claims: AgentApiTokenClaims

    def authority(self) -> dict[str, object]:
        return {
            "class": "agent",
            "scope_user_id": TEST_USER_ID,
            "session_id": self.claims.session_id,
            "project_id": self.claims.project_id,
            "agent_run_id": self.claims.agent_run_id,
            "machine_id": self.claims.machine_id,
        }


@pytest.fixture
def owner(world: PolicyWorld, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Owner:
    server = create_http_server(
        database=world.db,
        session_manager=SessionManager(world.db),
        project_id=world.project_id,
        authenticated_requests=False,
    )
    server.app.state.server = server
    server.app.state.hook_manager = world.hook_manager
    monkeypatch.setattr(server, "_tools_handler", SimpleNamespace(tool_proxy=world.service))
    bootstrap = tmp_path / "bootstrap.yaml"
    bootstrap.write_text(json.dumps({"api_key": "synthetic-policy-owner-key"}), encoding="utf-8")
    server.auth_service = AuthService(
        lambda: world.db,
        bootstrap_file=bootstrap,
        break_glass_file=tmp_path / "absent-break-glass",
    )
    server.auth_service.bind_runtime(
        grant_service=None, local_machine_id=MACHINE_ID, clock=None, front_door_secret=SECRET
    )

    async def http_caller() -> dict[str, str | None]:
        scope = current_caller()
        assert scope is not None
        return {"user_id": scope.user_id}

    # Replace the response on an agent-allowed path, retaining the assembled middleware.
    app: FastAPI = server.app
    app.add_api_route(PROBE_PATH, http_caller, methods=["GET"])
    routes = app.router.routes
    routes.insert(0, routes.pop())
    return Owner(server)


@pytest.fixture
def caller(owner: Owner, world: PolicyWorld) -> ManagedCaller:
    auth = owner.http_server.auth_service
    key = auth.managed_signing_key()
    assert key is not None
    token = issue_agent_api_token(
        key,
        agent_run_id=world.run_id,
        session_id=world.spawned_session,
        project_id=world.project_id,
        machine_id=MACHINE_ID,
    )
    claims = verify_agent_api_token(token, key)
    assert claims is not None
    return ManagedCaller(token, claims)


@pytest.fixture
def foreign_session(world: PolicyWorld) -> str:
    return (
        SessionManager(world.db)
        .register(
            external_id="policy-owner-foreign",
            machine_id=MACHINE_ID,
            source="codex",
            project_id=world.other_project_id,
        )
        .id
    )


def _context_or_none() -> mcp_policy.PolicyContext | None:
    try:
        return mcp_policy._context()
    except RuntimeError:
        return None


async def _ready_facade(owner: Owner) -> WorkerFacade:
    async def create() -> Owner:
        for phase in InitPhase:
            async with phase_scope(phase, owner):
                pass
        return owner

    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=create)
    await bind(facade)
    await initialize_through(facade, tuple(phase.value for phase in InitPhase))
    return facade


async def _invoke(owner: Owner, request: dict[str, Any]) -> dict[str, Any]:
    facade = await _ready_facade(owner)
    envelope = await send(facade, invoke_bytes("mcp_tool_policy", {"request": request}))
    result = envelope.get("result")
    return result if isinstance(result, dict) else envelope


@pytest.mark.asyncio
async def test_private_http_policy_checks_proof_generation_and_deadline(
    owner: Owner, world: PolicyWorld, caller: ManagedCaller, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(runner_backend, "_front_door_secret", SECRET)
    facade = await _ready_facade(owner)
    app = owner.http_server.app
    app.state.worker_mcp_policy = facade.mcp_policy
    world.handler.before_rule = _set_variable_rule(world)
    before = _before(
        NOTES,
        "note",
        {"value": "private worker proof"},
        authority=caller.authority(),
        session_id=world.spawned_session,
        project_id=world.project_id,
    )
    for field in ("server_name", "tool_name", "arguments"):
        del before[field]
    envelope = {
        "generation": GENERATION,
        "deadline_ms": time.time_ns() // 1_000_000 + 30_000,
        "request": before,
    }
    headers = {
        "x-gobby-internal-call": SECRET,
        "x-gobby-caller-class": "daemon_owned",
    }
    transport = httpx.ASGITransport(app=app, client=("127.0.0.1", 50000))
    async with httpx.AsyncClient(transport=transport, base_url="http://127.0.0.1") as client:
        no_proof = await client.post(COMPAT_POLICY_PATH, json=envelope)
        stale = await client.post(
            COMPAT_POLICY_PATH, headers=headers, json={**envelope, "generation": GENERATION + 1}
        )
        expired = await client.post(
            COMPAT_POLICY_PATH, headers=headers, json={**envelope, "deadline_ms": 0}
        )
        assert [no_proof.status_code, stale.status_code, expired.status_code] == [404, 503, 503]
        assert world.handler.before == []

        admitted = await client.post(COMPAT_POLICY_PATH, headers=headers, json=envelope)
        assert admitted.status_code == 200, admitted.text
        reply = admitted.json()
        assert reply["decision"] == "allow"
        assert reply["effective_session_id"] == world.spawned_session
        assert reply["project_id"] == world.project_id
        after = _after(
            before["caller"],
            {field: reply[field] for field in ("server_name", "tool_name", "arguments")},
            {"echo": "private worker proof"},
            authority=caller.authority(),
            session_id=world.spawned_session,
            project_id=world.project_id,
        )
        finished = await client.post(
            COMPAT_POLICY_PATH, headers=headers, json={**envelope, "request": after}
        )
    assert finished.status_code == 200, finished.text
    assert finished.json()["after_ran"] is True
    assert len(world.handler.before) == 1
    assert world.variables(world.spawned_session)[PROBE] == "written"


def test_context_resolves_from_owner_app_state(owner: Owner, world: PolicyWorld) -> None:
    service = world.service
    with owner_scope(owner):
        ctx = _context_or_none()
        assert ctx is not None and ctx.service is service
        assert ctx.hook_manager is world.hook_manager
        assert ctx.database is world.db


def test_context_requires_an_owner() -> None:
    with pytest.raises(RuntimeError):
        mcp_policy._context()


@pytest.mark.asyncio
async def test_managed_caller_uses_decided_pair(
    owner: Owner, world: PolicyWorld, caller: ManagedCaller, foreign_session: str
) -> None:
    world.handler.before_rule = _set_variable_rule(world)
    for arguments in (
        {"value": "probe"},
        {"value": "probe", "session_id": foreign_session, "project_id": world.other_project_id},
    ):
        reply = await _invoke(
            owner,
            _before(
                NOTES,
                "note",
                arguments,
                authority=caller.authority(),
                session_id=world.spawned_session,
                project_id=world.project_id,
            ),
        )

        assert reply.get("decision") == "allow", reply
        assert reply["effective_session_id"] == world.spawned_session
        assert reply["project_id"] == world.project_id
        assert _redeem(reply) is not None
        assert _redeem(reply) is None

    assert [(event.session_id, event.project_id) for event in world.handler.before] == [
        (world.spawned_session, world.project_id),
        (world.spawned_session, world.project_id),
    ]
    assert world.variables(world.spawned_session)[PROBE] == "written"
    assert world.variables(foreign_session) == {}
    assert world.probes.notes == []


@pytest.mark.asyncio
@pytest.mark.parametrize("case", ["missing-authority", "missing-session", "foreign-session"])
async def test_refused_scope_has_no_effects(
    owner: Owner, world: PolicyWorld, caller: ManagedCaller, foreign_session: str, case: str
) -> None:
    world.handler.before_rule = _set_variable_rule(world)
    session_id = {
        "missing-authority": world.spawned_session,
        "missing-session": None,
        "foreign-session": foreign_session,
    }[case]
    authority = None if case == "missing-authority" else caller.authority()
    reply = await _invoke(
        owner,
        _before(
            NOTES,
            "note",
            {"value": "probe"},
            authority=authority,
            session_id=session_id,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "refused", reply
    assert reply["reason"] == (
        "caller_authority_missing" if authority is None else "caller_authority_conflict"
    )
    _assert_wrote_nothing(world, world.spawned_session, foreign_session)


@pytest.mark.asyncio
async def test_decided_project_matches_python_policy(
    owner: Owner, world: PolicyWorld, caller: ManagedCaller, foreign_session: str
) -> None:
    def deny_foreign_project(event: HookEvent) -> HookResponse:
        if event.project_id == world.other_project_id:
            return HookResponse(decision="block", reason="project matched")
        return _set_variable_rule(world)(event)

    world.handler.before_rule = deny_foreign_project
    arguments = {"value": "probe"}
    reply = await _invoke(
        owner,
        _before(
            NOTES,
            "note",
            arguments,
            authority=caller.authority(),
            session_id=world.spawned_session,
            project_id=world.other_project_id,
        ),
    )

    assert reply.get("decision") == "deny", reply
    project = set_project_context({"id": world.other_project_id})
    try:
        direct = await world.service.call_tool(
            NOTES,
            "note",
            arguments,
            session_id=world.spawned_session,
            project_id=world.other_project_id,
            enforce_workflow=True,
            offload=False,
        )
    finally:
        reset_project_context(project)

    assert reply["payload"] == direct
    assert [event.project_id for event in world.handler.before] == [
        world.other_project_id,
        world.other_project_id,
    ]
    assert PROBE not in world.variables(world.spawned_session)
    assert world.variables(foreign_session) == {}


@pytest.mark.asyncio
@pytest.mark.parametrize("kind", ["api_key", "browser", "agent"])
async def test_worker_scope_user_matches_http_auth(
    owner: Owner, world: PolicyWorld, caller: ManagedCaller, kind: str
) -> None:
    auth = owner.http_server.auth_service
    headers = {
        "api_key": {
            "X-Gobby-Front-Door": SECRET,
            "X-Gobby-User-Id": TEST_USER_ID,
            "X-Gobby-Machine-Id": MACHINE_ID,
            "X-Gobby-Key-Id": "synthetic-test-key",
        },
        "browser": {
            "Cookie": f"gobby_session={auth.browser_sessions.create(TEST_USER_ID, caller.claims)}"
        },
        "agent": {"Authorization": f"Bearer {caller.token}"},
    }[kind]
    authority = (
        caller.authority() if kind == "agent" else {"class": kind, "scope_user_id": TEST_USER_ID}
    )
    reply = await _invoke(
        owner,
        _before(
            NOTES,
            "note",
            {"value": "probe"},
            authority=authority,
            session_id=world.spawned_session,
            project_id=world.project_id,
        ),
    )

    assert reply.get("decision") == "allow", reply
    transport = httpx.ASGITransport(app=owner.http_server.app, client=("127.0.0.1", 43210))
    async with httpx.AsyncClient(transport=transport, base_url="http://127.0.0.1") as client:
        http_reply = await client.get(PROBE_PATH, headers=headers)
    assert http_reply.status_code == 200, http_reply.text
    assert http_reply.json() == {"user_id": TEST_USER_ID}
    assert world.handler.scope_users == [http_reply.json()["user_id"]]


@pytest.mark.asyncio
async def test_unbound_request_principal_fails_closed(
    owner: Owner,
    world: PolicyWorld,
    caller: ManagedCaller,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def read_principal(_event: HookEvent) -> HookResponse:
        asyncio.run(get_request_principal())
        return HookResponse(decision="allow")

    request = _before(
        NOTES,
        "note",
        {"value": "probe"},
        authority=caller.authority(),
        session_id=world.spawned_session,
        project_id=world.project_id,
    )
    allowed = await _invoke(owner, request)
    assert allowed.get("decision") == "allow", allowed
    assert _redeem(allowed) is not None

    monkeypatch.setattr(world.handler, "evaluate", read_principal)
    denied = await _invoke(owner, request)

    assert denied.get("decision") == "deny", denied
    assert denied["outcome_class"] == "failed_pre_dispatch"
    assert denied["payload"]["error_code"] == "TOOL_BLOCKED"
    assert "ticket" not in denied
    variables = world.variables(world.spawned_session)
    assert set(variables) == {"open_tool_errors"}
    [tracked_error] = variables["open_tool_errors"]
    assert tracked_error["count"] == 1
    assert "request_principal" in tracked_error["error"]
