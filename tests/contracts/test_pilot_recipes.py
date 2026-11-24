"""The browser credential recipes: the ordinary cookie, the revoked cookie and the confined cookie.

A synthetic sign-in daemon stands in for the run's daemon: it answers the sign-in link, the
sign-in exchange and the logout the way the product's routes do, and logs what it was sent. The
operator key and the run home are generated per test. Every comparison that touches a
run-generated value is computed before its assert, so a failure prints no secret.
"""

from __future__ import annotations

import json
import secrets
import uuid
from pathlib import Path
from typing import Any
from urllib.parse import quote

import httpx
import pytest

from tests.contracts import pilot_policy, recorder_v3_credentials
from tests.contracts.pilot_policy import SendRefusedError
from tests.contracts.recorder_v3_credentials import RecipeContext
from tests.contracts.recorder_v3_redact import MIN_SECRET_CHARS, SecretRegistry
from tests.contracts.recorder_v3_seeds import Principal

pytestmark = pytest.mark.unit

ORIGIN = "http://127.0.0.1:47302"
ALLOWED_ORIGIN = "http://localhost:5173"
FOREIGN_ORIGIN = "http://foreign.corpus.test"
AGENT_PREFIX = "gobby-agent-v1."
COOKIE_NAME = "gobby_session"
MINT = ("POST", "/api/auth/sign-in-link")
EXCHANGE = ("GET", "/api/auth/sign-in")
LOGOUT = ("POST", "/api/auth/logout")


class _SignInDaemon:
    """Answers the sign-in routes as the daemon does and logs every request it receives.

    An operator bearer mints an ordinary session cookie; a session-bound agent bearer mints a
    confined browser cookie; anything else is refused. A supplied Origin other than the
    daemon's own refuses the mint, as the loopback origin check does.
    """

    def __init__(self, operator: str) -> None:
        self.operator = operator
        self.calls: list[tuple[str, str]] = []
        self.mints: list[httpx.Request] = []
        self.issued: list[str] = []
        self.revoked: list[str] = []
        self._links: dict[str, str] = {}

    def _mint(self, request: httpx.Request) -> httpx.Response:
        self.mints.append(request)
        supplied = request.headers.get("origin")
        if supplied is not None and supplied != ORIGIN:
            return httpx.Response(403, json={"error": "Loopback origin required"})
        bearer = request.headers.get("authorization", "").removeprefix("Bearer ")
        if bearer == self.operator:
            cookie = secrets.token_hex(32)
        elif bearer.startswith(AGENT_PREFIX) and request.headers.get("x-gobby-session-id"):
            body, signature = secrets.token_urlsafe(48), secrets.token_hex(32)
            cookie = f"{pilot_policy.BROWSER_PREFIX}{body}.{signature}"
        else:
            return httpx.Response(401, json={"error": "Verified credential required"})
        token = secrets.token_urlsafe(32)
        self._links[token] = cookie
        url = f"{ORIGIN}/api/auth/sign-in?token={token}"
        return httpx.Response(200, json={"url": url, "expires_in": 120})

    def _exchange(self, request: httpx.Request) -> httpx.Response:
        cookie = self._links.pop(request.url.params.get("token", ""), None)
        if cookie is None:
            return httpx.Response(401, json={"error": "Invalid or expired sign-in link"})
        self.issued.append(cookie)
        set_cookie = f"{COOKIE_NAME}={cookie}; HttpOnly; Max-Age=3600; Path=/; SameSite=strict"
        return httpx.Response(303, headers={"Location": "/", "Set-Cookie": set_cookie})

    def _logout(self, request: httpx.Request) -> httpx.Response:
        jar = request.headers.get("cookie", "")
        marker = f"{COOKIE_NAME}="
        value = jar.split(marker, 1)[1].split(";", 1)[0] if marker in jar else ""
        self.revoked.append(value)
        cleared = f'{COOKIE_NAME}=""; Max-Age=0; Path=/'
        return httpx.Response(200, json={"ok": True}, headers={"Set-Cookie": cleared})

    def handle(self, request: httpx.Request) -> httpx.Response:
        route = (request.method, request.url.path)
        self.calls.append(route)
        if route == MINT:
            return self._mint(request)
        if route == EXCHANGE:
            return self._exchange(request)
        if route == LOGOUT:
            return self._logout(request)
        return httpx.Response(404, json={"detail": "Not Found"})


def _run_home(tmp_path: Path) -> tuple[Path, str]:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return home, operator


def _daemon_context(
    tmp_path: Path, **principals: Principal
) -> tuple[_SignInDaemon, RecipeContext, str]:
    """A recipe context whose client reaches a synthetic sign-in daemon."""
    home, operator = _run_home(tmp_path)
    daemon = _SignInDaemon(operator)
    client = httpx.Client(base_url=ORIGIN, transport=httpx.MockTransport(daemon.handle))
    context = RecipeContext(
        run_home=home,
        client=client,
        operator=operator,
        registry=SecretRegistry(),
        principals=principals,
        project_id=str(uuid.uuid4()),
    )
    return daemon, context, operator


def _caller(project_id: str) -> Principal:
    return Principal(
        label="caller",
        kind="session",
        session_id=str(uuid.uuid4()),
        session_ref="#1",
        project_id=project_id,
    )


def _sends_issued(daemon: _SignInDaemon, headers: dict[str, str]) -> bool:
    """Whether the headers carry the one cookie the synthetic daemon issued."""
    if len(daemon.issued) != 1:
        return False
    return headers.get("Cookie") == f"{COOKIE_NAME}={daemon.issued[0]}"


def test_cookie_recipe_sends_an_operator_minted_cookie_with_the_allowed_origin(
    tmp_path: Path,
) -> None:
    daemon, context, operator = _daemon_context(tmp_path)
    headers = recorder_v3_credentials.credential_headers("cookie:holder", context=context)
    sends_issued = _sends_issued(daemon, headers)
    assert sends_issued, "the cookie recipe does not send the cookie the sign-in issued"
    minted_by_operator = [
        mint.headers.get("authorization") == f"Bearer {operator}" for mint in daemon.mints
    ] == [True]
    assert minted_by_operator, "the cookie was not minted once with the operator key"
    allowed_origin = headers.get("Origin") == ALLOWED_ORIGIN
    assert allowed_origin, "the cookie is not sent with the allowed Origin"
    cookie_and_origin_only = sorted(headers) == ["Cookie", "Origin"]
    assert cookie_and_origin_only, "the cookie recipe sends another header"
    nothing_revoked = daemon.revoked == []
    assert nothing_revoked, "the ordinary cookie recipe revoked its cookie"
    case: dict[str, Any] = {
        "credential": "cookie:holder",
        "request": {"headers": {"Origin": FOREIGN_ORIGIN}},
    }
    sent = recorder_v3_credentials.case_send_headers(case, context=context)
    template_origin = sent.get("Origin") == FOREIGN_ORIGIN
    assert template_origin, "a template Origin does not override the recipe's"
    cookie_kept = "Cookie" in sent
    assert cookie_kept, "a template Origin dropped the recipe's cookie"


def test_cookie_revoked_recipe_sends_the_cookie_its_logout_revoked(tmp_path: Path) -> None:
    daemon, context, _operator = _daemon_context(tmp_path)
    headers = recorder_v3_credentials.credential_headers("cookie_revoked:holder", context=context)
    sends_issued = _sends_issued(daemon, headers)
    assert sends_issued, "the revoked-cookie recipe does not send the cookie the sign-in issued"
    revoked_issued = daemon.revoked == daemon.issued
    assert revoked_issued, "the logout did not revoke the cookie the recipe sends"
    revoked_after = (
        LOGOUT in daemon.calls
        and EXCHANGE in daemon.calls
        and daemon.calls.index(LOGOUT) > daemon.calls.index(EXCHANGE)
    )
    assert revoked_after, "the cookie was not revoked after the sign-in issued it"
    allowed_origin = headers.get("Origin") == ALLOWED_ORIGIN
    assert allowed_origin, "the cookie is not sent with the allowed Origin"
    cookie_and_origin_only = sorted(headers) == ["Cookie", "Origin"]
    assert cookie_and_origin_only, "the revoked-cookie recipe sends another header"


def test_browser_recipe_mints_a_confined_cookie_through_the_principal_session(
    tmp_path: Path,
) -> None:
    project_id = str(uuid.uuid4())
    caller = _caller(project_id)
    daemon, context, operator = _daemon_context(tmp_path, caller=caller)
    headers = recorder_v3_credentials.credential_headers("browser:caller", context=context)
    sends_issued = _sends_issued(daemon, headers)
    assert sends_issued, "the browser recipe does not send the cookie the sign-in issued"
    confined = daemon.issued[0].startswith(pilot_policy.BROWSER_PREFIX)
    assert confined, "the browser recipe sends an ordinary session cookie"
    assert len(daemon.mints) == 1, "the browser cookie was not minted exactly once"
    mint = daemon.mints[0]
    bearer = mint.headers.get("authorization", "").removeprefix("Bearer ")
    session_bound = (
        bearer.startswith(AGENT_PREFIX)
        and operator not in bearer
        and mint.headers.get("x-gobby-session-id") == caller.session_id
        and mint.headers.get("x-gobby-project-id") == project_id
    )
    assert session_bound, "the browser cookie was not minted with the principal's bound session"
    allowed_origin = headers.get("Origin") == ALLOWED_ORIGIN
    assert allowed_origin, "the cookie is not sent with the allowed Origin"
    cookie_and_origin_only = sorted(headers) == ["Cookie", "Origin"]
    assert cookie_and_origin_only, "the browser recipe sends a selector header"


RECIPES = ["cookie:holder", "cookie_revoked:holder", "browser:caller"]


def _built_cookie(
    tmp_path: Path, credential: str
) -> tuple[RecipeContext, dict[str, str], str | None]:
    """Run one recipe; return its context, its headers and the cookie it sends, if it sends one."""
    daemon, context, _operator = _daemon_context(tmp_path)
    context.principals = {"caller": _caller(context.project_id)}
    headers = recorder_v3_credentials.credential_headers(credential, context=context)
    value = daemon.issued[0] if _sends_issued(daemon, headers) else None
    return context, headers, value


def _redacted_capture(context: RecipeContext, headers: dict[str, str], value: str) -> str:
    """A capture echoing ``value`` in a header, a cookie and a body, redacted and serialized."""
    captured = {
        "request": {"headers": headers},
        "response": {"headers": {"set-cookie": f"{COOKIE_NAME}={value}; Path=/"}},
        "body": {"echo": quote(value, safe="")},
    }
    return json.dumps(context.registry.redact(captured))


@pytest.mark.parametrize("credential", RECIPES)
def test_recipe_builds_its_cookie_from_the_sign_in(tmp_path: Path, credential: str) -> None:
    _context, _headers, value = _built_cookie(tmp_path, credential)
    built = value is not None
    assert built, "the recipe built no cookie from the sign-in"


@pytest.mark.parametrize("credential", RECIPES)
def test_recipe_cookie_value_meets_the_secret_minimum(tmp_path: Path, credential: str) -> None:
    _context, _headers, value = _built_cookie(tmp_path, credential)
    long_enough = value is not None and len(value) >= MIN_SECRET_CHARS
    assert long_enough, "the cookie value is absent or shorter than the minimum"


@pytest.mark.parametrize("credential", RECIPES)
def test_recipe_cookie_value_is_registered(tmp_path: Path, credential: str) -> None:
    context, _headers, value = _built_cookie(tmp_path, credential)
    registered = value is not None and value in {e.value for e in context.registry.entries()}
    assert registered, "the cookie value is absent or not registered"


@pytest.mark.parametrize("credential", RECIPES)
def test_recipe_cookie_value_is_redacted_from_a_capture(tmp_path: Path, credential: str) -> None:
    context, headers, value = _built_cookie(tmp_path, credential)
    redacted = _redacted_capture(context, headers, value) if value is not None else None
    removed = (
        value is not None
        and redacted is not None
        and value not in redacted
        and quote(value, safe="") not in redacted
    )
    assert removed, "the cookie value is absent or the redactor left it in a capture"


@pytest.mark.parametrize("credential", RECIPES)
def test_recipe_redaction_leaves_no_registered_value(tmp_path: Path, credential: str) -> None:
    context, headers, value = _built_cookie(tmp_path, credential)
    redacted = _redacted_capture(context, headers, value) if value is not None else None
    clean = redacted is not None and context.registry.remaining_hits(redacted) == []
    assert clean, "the cookie value is absent or a registered value survives redaction"


def _policy_run_root(tmp_path: Path) -> Path:
    home, _operator = _run_home(tmp_path)
    return home.parent


def _refused(request: httpx.Request, declared: str, run_root: Path) -> bool:
    """Whether the send policy refuses ``request`` for a tasks list case declaring ``declared``."""
    case = {
        "name": "tasks_http_synthetic_cookie_probe",
        "kind": "http",
        "credential": declared,
        "request": {"method": "GET", "path": "/api/tasks", "query": {}, "headers": {}},
    }
    try:
        pilot_policy.check_send(request, case=case, run_root=run_root, origin=ORIGIN)
    except SendRefusedError:
        return True
    return False


def _cookie_requests() -> dict[str, httpx.Request]:
    """A tasks list request carrying a confined browser cookie, and one carrying a plain cookie."""
    confined = f"{pilot_policy.BROWSER_PREFIX}{secrets.token_urlsafe(48)}.{secrets.token_hex(32)}"
    cookies = {
        "browser cookie": f"{COOKIE_NAME}={confined}",
        "plain cookie": f"{COOKIE_NAME}={secrets.token_hex(32)}",
    }
    return {
        name: httpx.Request(
            "GET", f"{ORIGIN}/api/tasks", headers={"Cookie": cookie, "Origin": ALLOWED_ORIGIN}
        )
        for name, cookie in cookies.items()
    }


def test_policy_counts_a_browser_testing_cookie_as_the_browser_credential(tmp_path: Path) -> None:
    run_root = _policy_run_root(tmp_path)
    classes = {
        name: pilot_policy.effective_credential(request, run_root=run_root)
        for name, request in _cookie_requests().items()
    }
    assert classes == {"browser cookie": "browser", "plain cookie": "cookie"}, (
        "a cookie is classified by its name alone"
    )


def test_policy_refuses_a_cookie_its_declared_credential_does_not_name(tmp_path: Path) -> None:
    run_root = _policy_run_root(tmp_path)
    requests = _cookie_requests()
    outcomes = {
        (name, declared): _refused(request, declared, run_root)
        for name, request in requests.items()
        for declared in ("browser:caller", "cookie:holder")
    }
    assert outcomes == {
        ("browser cookie", "browser:caller"): False,
        ("browser cookie", "cookie:holder"): True,
        ("plain cookie", "browser:caller"): True,
        ("plain cookie", "cookie:holder"): False,
    }, "the send policy does not tell a confined cookie from an ordinary one"
