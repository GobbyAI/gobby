"""Python's caller-class answers for every caller kind, pinned in a shared fixture.

The gateway decides several things from caller data rather than from the caller's class:
whether the policy pass runs, which authority the policy op accepts, whether that
authority is bound to one session, which user scopes the worker's database reads, which
cancel namespace a call uses, and which caller scope daemon-owned work inherits from the
request that launched it. Python decides each of these by reading the request's class.

This test records Python's own answer for each caller kind, through the assembled app and
its real authentication middleware, and asserts that the committed fixture
``tests/fixtures/gw2_caller_equivalence.json`` equals those answers. The gdaemon test
``mcp_caller_equivalence`` reads the same fixture and asserts that each Rust data
predicate gives the same answer, so the expected column comes from Python and never from
a Rust restatement of it. Every user, machine, session and project here is synthetic.
"""

from __future__ import annotations

import asyncio
import json
import os
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import pytest
from fastapi.testclient import TestClient
from starlette.requests import Request
from starlette.responses import JSONResponse

from gobby.hub.caller_scope import current_caller
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.server import GobbyDaemonTools
from gobby.servers.auth_service import AuthService
from gobby.servers.http import HTTPServer
from gobby.servers.routes.mcp.endpoints.execution import _enforce_workflow_for_request
from gobby.servers.routes.mcp.endpoints.request_context import bind_request_principal
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.auth import AuthStore
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.break_glass import BREAK_GLASS_HEADER
from gobby.utils.local_token import (
    AgentApiTokenClaims,
    issue_agent_api_token,
    issue_session_api_token,
)
from gobby.utils.session_context import get_request_principal, reset_request_principal
from tests.fixtures.isolated_checkout import install_isolated_checkout_project
from tests.servers.conftest import TEST_FRONT_DOOR_SECRET

pytestmark = pytest.mark.integration

FIXTURE = Path(__file__).resolve().parents[1] / "fixtures" / "gw2_caller_equivalence.json"

OWNER_USER_ID = "23000000-0000-4000-8000-0000000000a1"
OWNED_MACHINE_ID = "23000000-0000-4000-8000-0000000000b1"
UNKNOWN_MACHINE_ID = "23000000-0000-4000-8000-0000000000b2"
FOREIGN_SESSION_ID = "23000000-0000-4000-8000-0000000000c9"
API_KEY_ID = "equivalence-key"
BREAK_GLASS_SECRET = "equivalence-break-glass"
PROBE_PATH = "/api/mcp/tools"
LOOPBACK = ("127.0.0.1", 50000)
LOOPBACK_ORIGIN = "http://127.0.0.1:60887"


@dataclass(frozen=True)
class Seeded:
    """The synthetic rows every case shares."""

    project_id: str
    session_id: str
    run_id: str


def _ensure_owner(db: HubDatabase) -> None:
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s) "
        "ON CONFLICT (id) DO NOTHING",
        (OWNER_USER_ID, "equivalence-owner@example.test", "Equivalence", "not-a-password"),
    )
    db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s) "
        "ON CONFLICT (id) DO NOTHING",
        (OWNED_MACHINE_ID, "equivalence-host", OWNER_USER_ID),
    )


def _scope() -> dict[str, Any]:
    scope = current_caller()
    return {"bound": scope is not None, "user_id": None if scope is None else scope.user_id}


async def _launched_scope() -> dict[str, Any]:
    """The scope a task created in this context sees, as a launched pipeline does."""

    async def read() -> dict[str, Any]:
        return _scope()

    return await asyncio.create_task(read())


async def _relaunched_scope() -> dict[str, Any]:
    """The scope work launched by already launched work sees."""

    async def launch() -> dict[str, Any]:
        return await _launched_scope()

    return await asyncio.create_task(launch())


def _mount_probe(server: HTTPServer, tools: GobbyDaemonTools) -> None:
    """A route in front of the probe path that reports Python's answers for its caller."""

    async def probe(request: Request) -> JSONResponse:
        token = bind_request_principal(server, request)
        try:
            principal = await get_request_principal()
            enforced = await _enforce_workflow_for_request(request, server)
            user_id, break_glass = await server.run_db(
                server.auth_service._resolved_caller, request
            )
            speaks = await tools._speaks_for_caller(FOREIGN_SESSION_ID)
            namespace = isinstance(
                principal, AgentApiTokenClaims
            ) and principal.session_id == request.headers.get("x-gobby-session-id")
            answers = {
                "workflow_enforced": enforced,
                "resolved_user_id": user_id,
                "break_glass": break_glass,
                "speaks_for_foreign_session": speaks,
                "cancel_namespace": namespace,
                "scope": _scope(),
                "launched_scope": await _launched_scope(),
                "relaunched_scope": await _relaunched_scope(),
            }
        finally:
            reset_request_principal(token)
        return JSONResponse(answers)

    server.app.add_api_route(PROBE_PATH, probe, methods=["GET"])
    added = server.app.router.routes.pop()
    server.app.router.routes.insert(0, added)


def _seed(db: HubDatabase, sessions: SessionManager, root: Path) -> Seeded:
    _ensure_owner(db)
    project_id = install_isolated_checkout_project(
        db, root, name="equivalence-project", machine_id=OWNED_MACHINE_ID
    ).project.id
    session = sessions.register(
        external_id="equivalence-agent",
        machine_id=OWNED_MACHINE_ID,
        source="codex",
        project_id=project_id,
    )
    run = LocalAgentRunManager(db).create(
        parent_session_id=session.id,
        child_session_id=session.id,
        provider="codex",
        prompt="caller equivalence",
    )
    sessions.update_terminal_pickup_metadata(session.id, agent_run_id=run.id)
    return Seeded(project_id=project_id, session_id=session.id, run_id=run.id)


def _agent_headers(token: str, seeded: Seeded, *, run: bool) -> dict[str, str]:
    headers = {
        "Authorization": f"Bearer {token}",
        "X-Gobby-Session-Id": seeded.session_id,
        "X-Gobby-Project-Id": seeded.project_id,
    }
    if run:
        headers["X-Gobby-Agent-Run-Id"] = seeded.run_id
    return headers


def _bearer_headers(server: HTTPServer, seeded: Seeded, inputs: dict[str, Any]) -> dict[str, str]:
    key = server.auth_service.managed_signing_key()
    assert key is not None
    machine = OWNED_MACHINE_ID if inputs["machine_row"] else UNKNOWN_MACHINE_ID
    if inputs["kind"] == "session":
        token = issue_session_api_token(
            key, session_id=seeded.session_id, project_id=seeded.project_id, machine_id=machine
        )
        return _agent_headers(token, seeded, run=False)
    token = issue_agent_api_token(
        key,
        agent_run_id=seeded.run_id,
        session_id=seeded.session_id,
        project_id=seeded.project_id,
        machine_id=machine,
    )
    return _agent_headers(token, seeded, run=True)


def _confined_cookie(client: TestClient, agent: dict[str, str]) -> str:
    """A browser cookie confined to one project, minted by an agent credential."""
    minted = client.post("/api/auth/sign-in-link", headers=agent)
    assert minted.status_code == 200, minted.text
    link = urlsplit(minted.json()["url"])
    consumed = client.get(f"{link.path}?{link.query}", follow_redirects=False)
    assert consumed.status_code == 303, consumed.text
    cookie = consumed.headers["set-cookie"].split(";", 1)[0]
    assert cookie.startswith("gobby_session=")
    client.cookies.clear()
    return cookie


# The request cases, in the fixture's order. Each names the inputs the gdaemon test builds
# its verified caller from.
REQUEST_CASES: list[tuple[str, dict[str, Any]]] = [
    ("api_key", {"user_id": OWNER_USER_ID, "machine_id": OWNED_MACHINE_ID}),
    ("break_glass", {}),
    ("browser", {"user_id": OWNER_USER_ID}),
    ("browser_confined", {"user_id": OWNER_USER_ID, "bound_session": True}),
    ("agent_token_owned_machine", {"kind": "agent_run", "machine_row": True}),
    ("agent_token_unknown_machine", {"kind": "agent_run", "machine_row": False}),
    ("session_token_owned_machine", {"kind": "session", "machine_row": True}),
    ("session_token_unknown_machine", {"kind": "session", "machine_row": False}),
]


def _credential(
    case: str,
    inputs: dict[str, Any],
    *,
    server: HTTPServer,
    client: TestClient,
    db: HubDatabase,
    seeded: Seeded,
) -> dict[str, str]:
    if case == "api_key":
        return {
            "X-Gobby-Front-Door": TEST_FRONT_DOOR_SECRET,
            "X-Gobby-User-Id": inputs["user_id"],
            "X-Gobby-Machine-Id": inputs["machine_id"],
            "X-Gobby-Key-Id": API_KEY_ID,
        }
    if case == "break_glass":
        return {BREAK_GLASS_HEADER: BREAK_GLASS_SECRET}
    if case == "browser":
        token, _expires = AuthStore(db).create_session(inputs["user_id"])
        return {"Cookie": f"gobby_session={token}"}
    if case == "browser_confined":
        owned = _bearer_headers(server, seeded, {"kind": "agent_run", "machine_row": True})
        return {"Cookie": _confined_cookie(client, owned)}
    return _bearer_headers(server, seeded, inputs)


@pytest.fixture
def probed(
    http_server: HTTPServer,
    session_storage: SessionManager,
    temp_db: HubDatabase,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> Iterator[tuple[HTTPServer, Seeded]]:
    # This process runs as the owned machine, so its sessions belong to it.
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", OWNED_MACHINE_ID)
    glass = tmp_path / "equivalence-break-glass"
    glass.write_text(f"{BREAK_GLASS_SECRET}\n")
    os.chmod(glass, 0o600)
    bootstrap = tmp_path / "equivalence-bootstrap.yaml"
    bootstrap.write_text(json.dumps({"api_key": "equivalence-api-key"}))
    http_server.auth_service = AuthService(
        lambda: temp_db, bootstrap_file=bootstrap, break_glass_file=glass
    )
    http_server.auth_service.bind_runtime(
        grant_service=None,
        clock=None,
        front_door_secret=TEST_FRONT_DOOR_SECRET,
        local_machine_id=OWNED_MACHINE_ID,
    )
    seeded = _seed(temp_db, session_storage, tmp_path / "checkout")
    tools = GobbyDaemonTools(
        mcp_manager=MCPClientManager(server_configs=[]),
        daemon_port=60887,
        websocket_port=60888,
        start_time=0.0,
        internal_manager=None,
        db=temp_db,
        session_manager=session_storage,
    )
    http_server._tools_handler = tools
    _mount_probe(http_server, tools)
    yield http_server, seeded


def _unlaunched_scope() -> dict[str, Any]:
    """The scope work sees when no request launched it, as daemon-internal work runs."""
    return asyncio.run(_launched_scope())


@pytest.mark.usefixtures("isolated_http_runtime")
def test_the_fixture_equals_pythons_answer_for_every_caller_kind(
    probed: tuple[HTTPServer, Seeded], temp_db: HubDatabase
) -> None:
    server, seeded = probed
    observed: list[dict[str, Any]] = []
    with TestClient(server.app, base_url=LOOPBACK_ORIGIN, client=LOOPBACK) as client:
        for case, inputs in REQUEST_CASES:
            headers = _credential(
                case, inputs, server=server, client=client, db=temp_db, seeded=seeded
            )
            reply = client.get(PROBE_PATH, headers=headers)
            assert reply.status_code == 200, (case, reply.text)
            observed.append({"case": case, "inputs": inputs, "python": reply.json()})
    pinned = json.loads(FIXTURE.read_text(encoding="utf-8"))
    assert pinned == {
        "owner_user_id": OWNER_USER_ID,
        "owned_machine_id": OWNED_MACHINE_ID,
        "unknown_machine_id": UNKNOWN_MACHINE_ID,
        "unlaunched_scope": _unlaunched_scope(),
        "requests": observed,
    }
