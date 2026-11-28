"""The backend's hook authentication never reads the hook replay marker.

Each credential case is POSTed through the real ``AuthMiddleware`` and ``AuthService``
with and without ``X-Gobby-Hook-Replay: 1``; status and code must not change.
"""

from __future__ import annotations

import uuid
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, ParamSpec, TypeVar, cast
from unittest.mock import patch

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from gobby.servers.auth_service import AuthService
from gobby.servers.middleware.auth import AuthMiddleware
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.auth import AuthStore
from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.break_glass import BREAK_GLASS_HEADER
from gobby.utils.local_token import (
    AgentApiTokenClaims,
    classify_agent_api_token,
    issue_agent_api_token,
)
from tests.fixtures.postgres import TEST_USER_ID

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer
    from gobby.storage.sessions import SessionManager

pytestmark = pytest.mark.unit

_P = ParamSpec("_P")
_T = TypeVar("_T")

LOCAL_MACHINE_ID = "21000000-0000-4000-8000-000000000001"
HOOK_PATH = "/api/hooks/execute"
MARKER = {"X-Gobby-Hook-Replay": "1"}
FRONT_DOOR_SECRET = "synthetic-front-door-secret"
BREAK_GLASS_SECRET = "synthetic-break-glass-credential-0123456789"
SESSION_ID = "synthetic-session"
PROJECT_ID = "synthetic-project"


async def _run_db(func: Callable[_P, _T], *args: _P.args, **kwargs: _P.kwargs) -> _T:
    return func(*args, **kwargs)


@pytest.fixture(autouse=True)
def _local_machine_identity() -> Iterator[None]:
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        yield


@pytest.fixture
def live_run(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
) -> AgentRun:
    session = session_manager.register(
        external_id="hook-auth-replay-marker",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=sample_project["id"],
    )
    return LocalAgentRunManager(temp_db).create(
        parent_session_id=session.id,
        provider="claude",
        prompt="synthetic hook auth",
    )


@dataclass(frozen=True)
class Harness:
    client: TestClient
    service: AuthService
    signing_key: bytes
    run_id: str
    session_cookie: str

    def bearer(self, run_id: str | None = None) -> str:
        return issue_agent_api_token(
            self.signing_key,
            agent_run_id=run_id or self.run_id,
            session_id=SESSION_ID,
            project_id=PROJECT_ID,
            machine_id=LOCAL_MACHINE_ID,
        )

    def agent_headers(self, *, run_id: str | None = None) -> dict[str, str]:
        owner = run_id or self.run_id
        return {
            "Authorization": f"Bearer {self.bearer(owner)}",
            "X-Gobby-Caller-Project-Id": PROJECT_ID,
            "X-Gobby-Session-Id": SESSION_ID,
            "X-Gobby-Agent-Run-Id": owner,
        }

    def browser_cookie(self) -> str:
        claims = classify_agent_api_token(self.bearer(), self.signing_key)
        assert isinstance(claims, AgentApiTokenClaims)
        return self.service.browser_sessions.create(TEST_USER_ID, claims)


@pytest.fixture
def harness(temp_db: HubDatabase, tmp_path: Path, live_run: AgentRun) -> Iterator[Harness]:
    bootstrap = tmp_path / "bootstrap.yaml"
    bootstrap.write_text("api_key: synthetic-machine-key\n")
    break_glass = tmp_path / "break_glass"
    break_glass.write_text(BREAK_GLASS_SECRET)
    break_glass.chmod(0o600)
    service = AuthService(
        lambda: temp_db,
        bootstrap_file=bootstrap,
        break_glass_file=break_glass,
        local_machine_id=LOCAL_MACHINE_ID,
    )
    service.bind_runtime(
        grant_service=None,
        local_machine_id=LOCAL_MACHINE_ID,
        clock=None,
        front_door_secret=FRONT_DOOR_SECRET,
    )
    signing_key = service.managed_signing_key()
    assert signing_key is not None
    app = FastAPI()
    server = SimpleNamespace(
        auth_service=service,
        run_db=_run_db,
        services=SimpleNamespace(http_admission_closed=False, database=temp_db),
    )
    app.add_middleware(AuthMiddleware, server=cast("HTTPServer", server))

    @app.post("/{path:path}")
    async def reached(path: str) -> dict[str, str]:
        return {"reached": path}

    session_cookie, _ = AuthStore(temp_db).create_session(TEST_USER_ID)
    with TestClient(app, client=("127.0.0.1", 50000)) as client:
        yield Harness(client, service, signing_key, live_run.id, session_cookie)


def _cookie(value: str) -> dict[str, str]:
    return {"Cookie": f"gobby_session={value}"}


_OPERATOR_IDENTITY = {
    "X-Gobby-Front-Door": FRONT_DOOR_SECRET,
    "X-Gobby-User-Id": TEST_USER_ID,
    "X-Gobby-Machine-Id": "synthetic-machine",
    "X-Gobby-Key-Id": "synthetic-key",
}

# name -> (path, headers built from the harness, expected status, expected code)
_Case = tuple[str, Callable[[Harness], dict[str, str]], int, str | None]
CASES: dict[str, _Case] = {
    "break-glass": (HOOK_PATH, lambda h: {BREAK_GLASS_HEADER: BREAK_GLASS_SECRET}, 200, None),
    "front-door identity": (HOOK_PATH, lambda h: dict(_OPERATOR_IDENTITY), 200, None),
    "agent bearer": (HOOK_PATH, lambda h: h.agent_headers(), 200, None),
    "session cookie": (HOOK_PATH, lambda h: _cookie(h.session_cookie), 200, None),
    "no credential": (HOOK_PATH, lambda h: {}, 401, "missing_auth"),
    "bare bearer": (HOOK_PATH, lambda h: {"Authorization": "Bearer"}, 401, "missing_auth"),
    "non-capability bearer": (
        HOOK_PATH,
        lambda h: {"Authorization": "Bearer synthetic-not-a-capability"},
        401,
        "invalid_token",
    ),
    "forged capability": (
        HOOK_PATH,
        lambda h: {"Authorization": "Bearer gobby-agent-v1.e30.c3ludGhldGlj"},
        401,
        "capability_invalid",
    ),
    "bad cookie": (HOOK_PATH, lambda h: _cookie("synthetic-wrong-token"), 401, "session_invalid"),
    "route not permitted": (
        "/api/tasks/synthetic-task/claim",
        lambda h: h.agent_headers(),
        401,
        "route_not_permitted",
    ),
    "identity mismatch": (
        HOOK_PATH,
        lambda h: h.agent_headers() | {"X-Gobby-Session-Id": "synthetic-other-session"},
        401,
        "identity_mismatch",
    ),
    "run inactive": (
        HOOK_PATH,
        lambda h: h.agent_headers(run_id=str(uuid.uuid4())),
        401,
        "run_inactive",
    ),
    "browser cookie": (
        HOOK_PATH,
        lambda h: _cookie(h.browser_cookie()),
        403,
        "browser_authority_refused",
    ),
    "break-glass with a session selector": (
        HOOK_PATH,
        lambda h: {BREAK_GLASS_HEADER: BREAK_GLASS_SECRET, "X-Gobby-Session-Id": SESSION_ID},
        403,
        "session_requires_bound_credential",
    ),
}


@pytest.mark.parametrize("case", list(CASES))
def test_hook_auth_answer_is_identical_with_and_without_the_replay_marker(
    harness: Harness, case: str
) -> None:
    path, build, status, code = CASES[case]
    headers = build(harness)
    unmarked = harness.client.post(path, headers=headers)
    marked = harness.client.post(path, headers=headers | MARKER)

    for response in (unmarked, marked):
        assert response.status_code == status
        body = response.json()
        if status == 200:
            assert body == {"reached": path.lstrip("/")}
        else:
            assert body["code"] == code
    assert (marked.status_code, marked.json().get("code")) == (
        unmarked.status_code,
        unmarked.json().get("code"),
    )
