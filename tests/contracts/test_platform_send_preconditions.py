"""The send preconditions the auth cases need: the run password, a declared seed status, a link.

A sign-in case commits ``@test_user_password@`` in place of the run user's password and the send
path resolves it; a lockout case seeds failed sign-ins with http steps that declare the status
they answer; a sign-in exchange case names a link token that a recipe mints at send time, fresh
or already exchanged. A synthetic auth daemon answers on a mock transport, and every other step
is the real send path. Every secret is generated at run time, and each check that touches one is
computed before its assert, so a failure prints no generated value.
"""

from __future__ import annotations

import copy
import json
import secrets
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import (
    http_corpus,
    pilot_policy,
    pilot_replay,
    pilot_writer,
    recorder_v3,
    recorder_v3_case,
    recorder_v3_isolation,
    recorder_v3_seeds,
)
from tests.contracts.platform_secret_fields import platform_response_secret_fields
from tests.contracts.recorder_v3_credentials import (
    CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER,
    SIGN_IN_TOKEN_PLACEHOLDER,
    CredentialError,
)
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import RUN_PASSWORD_PLACEHOLDER, SeededCase, SeedError
from tests.contracts.recorder_v3_support import RecorderError

pytestmark = pytest.mark.unit

FAMILY = "platform_send_probe"
ORIGIN = "http://127.0.0.1:47303"
EMAIL = "corpus-user@corpus.test"
WRONG_PASSWORD = "wrong-password"
COOKIE_NAME = "gobby_session"
MINT = ("POST", "/api/auth/sign-in-link")
EXCHANGE = ("GET", "/api/auth/sign-in")
LOGIN = ("POST", "/api/auth/login")
HEAD = "4" * 40
POLICY = pilot_policy.load_policy()
# No case here seeds or snapshots a table, so nothing connects to this address.
RUN = recorder_v3.RunDatabase(
    name="platform_send_probe",
    url="postgresql://127.0.0.1:1/platform_send_probe",
    base_url="postgresql://127.0.0.1:1/postgres",
)


class _AuthDaemon:
    """Answers the sign-in link, the sign-in exchange and the login as the daemon's routes do.

    An operator bearer mints a link; a link exchanges once for a cookie; a login with the run
    user's password signs in. Every request is logged.
    """

    def __init__(self, operator: str, password: str, *, mint_status: int = 200) -> None:
        self.operator = operator
        self.password = password
        self.mint_status = mint_status
        self.requests: list[httpx.Request] = []
        self.minted: list[str] = []
        self.issued: list[str] = []
        self._links: dict[str, str] = {}

    def _mint(self, request: httpx.Request) -> httpx.Response:
        if self.mint_status != 200:
            return httpx.Response(self.mint_status, json={"error": "Loopback origin required"})
        bearer = request.headers.get("authorization", "").removeprefix("Bearer ")
        if bearer != self.operator:
            return httpx.Response(401, json={"error": "Verified credential required"})
        token = secrets.token_urlsafe(32)
        self.minted.append(token)
        self._links[token] = secrets.token_hex(32)
        url = f"{ORIGIN}/api/auth/sign-in?token={token}"
        return httpx.Response(200, json={"url": url, "expires_in": 120})

    def _exchange(self, request: httpx.Request) -> httpx.Response:
        cookie = self._links.pop(request.url.params.get("token", ""), None)
        if cookie is None:
            return httpx.Response(401, json={"error": "Invalid or expired sign-in link"})
        self.issued.append(cookie)
        set_cookie = f"{COOKIE_NAME}={cookie}; HttpOnly; Max-Age=3600; Path=/; SameSite=strict"
        return httpx.Response(303, headers={"Location": "/", "Set-Cookie": set_cookie})

    def _login(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content or b"{}")
        if body.get("password") != self.password:
            return httpx.Response(401, json={"ok": False, "error": "Invalid email or password"})
        return httpx.Response(200, json={"ok": True})

    def handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        route = (request.method, request.url.path)
        if route == MINT:
            return self._mint(request)
        if route == EXCHANGE:
            return self._exchange(request)
        if route == LOGIN:
            return self._login(request)
        return httpx.Response(404, json={"detail": "Not Found"})

    def sent(self, method: str, path: str) -> list[httpx.Request]:
        return [r for r in self.requests if (r.method, r.url.path) == (method, path)]


@dataclass
class _FakeDaemon:
    """A run daemon stand-in: its address, its home and the run user's password."""

    home: Path
    test_user_password: str
    http_url: str = ORIGIN
    pid: int = 4244

    def operator_headers(self) -> dict[str, str]:
        return {}


@dataclass(frozen=True)
class _Run:
    """One test's run: the synthetic daemon, its client, the daemon stand-in and the operator."""

    auth: _AuthDaemon
    client: httpx.Client
    daemon: _FakeDaemon
    operator: dict[str, str]


def _run(tmp_path: Path, *, mint_status: int = 200) -> _Run:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    password = secrets.token_urlsafe(24)
    auth = _AuthDaemon(operator, password, mint_status=mint_status)
    client = httpx.Client(base_url=ORIGIN, transport=httpx.MockTransport(auth.handle))
    daemon = _FakeDaemon(home=home, test_user_password=password)
    return _Run(auth, client, daemon, {"Authorization": f"Bearer {operator}"})


def _login_case(name: str = f"{FAMILY}_login", credential: str = "none") -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "credential": credential,
        "platform_http": True,
        "request": {
            "method": "POST",
            "path": "/api/auth/login",
            "query": {},
            "headers": {},
            "body": {"email": EMAIL, "password": RUN_PASSWORD_PLACEHOLDER},
        },
        "mask": [],
    }


def _sign_in_case(token: str) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": f"{FAMILY}_sign_in",
        "kind": "http",
        "family": FAMILY,
        "credential": "none",
        "platform_http": True,
        "request": {
            "method": "GET",
            "path": "/api/auth/sign-in",
            "query": {"token": token},
            "headers": {},
            "body": None,
        },
        "mask": [],
    }


def _deliver(run: _Run, case: Mapping[str, Any], tmp_path: Path) -> tuple[Any, SecretRegistry]:
    """Prepare and send one case as a recording run does; its raw answer and the registry."""
    registry = SecretRegistry()
    prepared = recorder_v3_case.prepare_case(
        RUN, run.daemon, case, client=run.client, registry=registry, operator=run.operator
    )
    answer = recorder_v3._send(
        "http",
        prepared.sent,
        run.client,
        run.daemon,
        operator=run.operator,
        scratch=tmp_path / "scratch",
        context=prepared.context,
    )
    return answer, registry


def _sent_password(run: _Run) -> str | None:
    logins = run.auth.sent(*LOGIN)
    if len(logins) != 1:
        return None
    value = json.loads(logins[0].content).get("password")
    return value if isinstance(value, str) else None


def test_a_run_password_placeholder_sends_the_run_users_password(tmp_path: Path) -> None:
    run = _run(tmp_path)
    case = _login_case()
    template = copy.deepcopy(case)
    answer, registry = _deliver(run, case, tmp_path)
    sent_run_password = _sent_password(run) == run.daemon.test_user_password
    assert sent_run_password, "the login did not send the run user's password"
    assert answer["status"] == 200, f"the login answered {answer['status']}"
    registered = "test_user_password" in registry.remaining_hits(run.daemon.test_user_password)
    assert registered, "the run password is not in the run registry"
    assert case == template, "preparing the case changed its template"


def test_a_prepared_case_sends_the_run_password_beside_its_recipe(tmp_path: Path) -> None:
    run = _run(tmp_path)
    _deliver(run, _login_case(credential="invalid:bearer_garbage"), tmp_path)
    logins = run.auth.sent(*LOGIN)
    bearer = len(logins) == 1 and logins[0].headers.get("authorization", "").startswith("Bearer ")
    sent_run_password = _sent_password(run) == run.daemon.test_user_password
    assert bearer, "the prepared case did not send its recipe's bearer"
    assert sent_run_password, "the prepared case did not send the run user's password"


@pytest.mark.parametrize("password", [None, ""])
def test_resolving_the_run_password_without_one_is_refused(password: str | None) -> None:
    body = {"email": EMAIL, "password": RUN_PASSWORD_PLACEHOLDER}
    try:
        recorder_v3_seeds.resolve_placeholders(
            body, seeded=SeededCase(), case_name=f"{FAMILY}_login", password=password
        )
        refusal = None
    except SeedError as error:
        refusal = str(error)
    assert refusal is not None, "a run password placeholder resolved with no run password"
    assert "password" in refusal, f"the refusal does not name the password: {refusal}"


def _fake_record_path(monkeypatch: pytest.MonkeyPatch, run: _Run) -> list[Mapping[str, Any]]:
    """Fake the run database, the group daemon and the audits; the wire is the auth daemon."""
    sent: list[Mapping[str, Any]] = []

    @contextmanager
    def fake_daemon(
        owner: object, *, run_root: Path, startup: object = None, edge: object
    ) -> Iterator[Any]:
        yield run.daemon

    @contextmanager
    def fake_database() -> Iterator[recorder_v3.RunDatabase]:
        yield RUN

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    @contextmanager
    def no_roles(owner: object, case_name: str, issuers: object, *, case: object) -> Iterator[None]:
        yield None

    def no_seed(registry: object, daemon: object, owner: object) -> None:
        return None

    def wire(kind: str, case: Mapping[str, Any], client: object, daemon: object, **_: Any) -> Any:
        sent.append(copy.deepcopy(dict(case)))
        request = case["request"]
        response = run.client.request(
            request["method"], request["path"], params=request["query"], json=request["body"]
        )
        return http_corpus.normalize_response({**case, "mask": []}, response)

    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", fake_daemon)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "open_run_database", fake_database)
    monkeypatch.setattr(recorder_v3, "role_issuers_checked", no_roles)
    monkeypatch.setattr(recorder_v3, "_send", wire)
    monkeypatch.setattr(pilot_replay, "_seed_registry", no_seed)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: HEAD)
    return sent


def _write_corpus(root: Path, template: Mapping[str, Any]) -> Path:
    (root / "templates").mkdir(parents=True)
    (root / "templates" / f"{template['name']}.json").write_text(json.dumps(template))
    manifest = {
        "schema_version": 3,
        "cases": [f"{template['name']}.json"],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    return root


def test_a_recorded_case_keeps_the_run_password_placeholder(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run = _run(tmp_path)
    sent = _fake_record_path(monkeypatch, run)
    template = _login_case()
    out = tmp_path / "out"
    try:
        pilot_replay.record_family_to(
            FAMILY,
            out=out,
            corpus_dir=_write_corpus(tmp_path / "corpus", template),
            scratch=tmp_path / "scratch",
            response_secret_fields=platform_response_secret_fields(POLICY),
            edge=pilot_replay.FakeEdge(tmp_path / "edge"),
        )
        refusal = None
    except (RecorderError, pilot_writer.WriteRefusedError) as error:
        refusal = f"{type(error).__name__}: {error}"
    assert refusal is None, f"the family recording refused: {refusal}"
    password = run.daemon.test_user_password
    sent_run_password = [case["request"]["body"].get("password") == password for case in sent]
    assert sent_run_password == [True], "the recording did not send the run user's password"
    written = json.loads((out / f"{template['name']}.json").read_text())
    kept = written["request"]["body"].get("password") == RUN_PASSWORD_PLACEHOLDER
    leaked = password in json.dumps(written)
    assert kept, "the written case does not keep the run password placeholder"
    assert not leaked, "the written case holds the run user's password"


def _seed_login(status: int | object) -> dict[str, Any]:
    return {
        "method": "POST",
        "path": "/api/auth/login",
        "credential": "none",
        "body": {"email": EMAIL, "password": WRONG_PASSWORD},
        "expected_status": status,
    }


def _seed_refusal(run: _Run, steps: list[dict[str, Any]]) -> str | None:
    def send_http(step: Mapping[str, Any]) -> None:
        recorder_v3.send_seed_http(run.client, step, operator={})

    try:
        recorder_v3.apply_seed(RUN, [{"http": step} for step in steps], send_http=send_http)
    except RecorderError as error:
        return str(error)
    return None


def test_declared_failed_sign_ins_seed_a_lockout(tmp_path: Path) -> None:
    run = _run(tmp_path)
    refusal = _seed_refusal(run, [_seed_login(401) for _ in range(5)])
    assert refusal is None, f"a seed step that declares 401 was refused: {refusal}"
    answered = [request.url.path for request in run.auth.sent(*LOGIN)]
    assert answered == ["/api/auth/login"] * 5, f"the seed sent {len(answered)} sign-ins"


def test_a_seed_step_refuses_a_status_other_than_it_declares(tmp_path: Path) -> None:
    run = _run(tmp_path)
    step = _seed_login(401)
    step["body"] = {"email": EMAIL, "password": run.daemon.test_user_password}
    refusal = _seed_refusal(run, [step])
    assert refusal is not None, "a seed step that declares 401 accepted a 200"
    assert "200" in refusal, f"the refusal does not name the answered status: {refusal}"


@pytest.mark.parametrize("status", ["401", True, 99, 600])
def test_a_seed_step_refuses_a_malformed_declared_status(
    tmp_path: Path, status: int | object
) -> None:
    run = _run(tmp_path)
    step = _seed_login(status)
    step["body"] = {"email": EMAIL, "password": run.daemon.test_user_password}
    refusal = _seed_refusal(run, [step])
    sent = len(run.auth.sent(*LOGIN))
    assert refusal is not None, f"a seed step declaring {status!r} was accepted"
    assert sent == 0, f"a seed step declaring {status!r} was sent"


def test_a_sign_in_token_placeholder_sends_a_freshly_minted_link_token(tmp_path: Path) -> None:
    run = _run(tmp_path)
    case = _sign_in_case(SIGN_IN_TOKEN_PLACEHOLDER)
    template = copy.deepcopy(case)
    answer, registry = _deliver(run, case, tmp_path)
    minted = list(run.auth.minted)
    exchanges = [request.url.params.get("token") for request in run.auth.sent(*EXCHANGE)]
    assert len(minted) == 1, f"the recipe minted {len(minted)} links"
    sends_minted = exchanges == minted
    assert sends_minted, "the case did not send the one token its recipe minted"
    assert answer["status"] == 303, f"the exchange answered {answer['status']}"
    registered = "sign_in_token" in registry.remaining_hits(minted[0])
    assert registered, "the minted token is not in the run registry"
    assert case == template, "preparing the case changed its template"


def test_a_consumed_sign_in_token_placeholder_sends_a_token_already_exchanged(
    tmp_path: Path,
) -> None:
    run = _run(tmp_path)
    answer, registry = _deliver(run, _sign_in_case(CONSUMED_SIGN_IN_TOKEN_PLACEHOLDER), tmp_path)
    minted = list(run.auth.minted)
    exchanges = [request.url.params.get("token") for request in run.auth.sent(*EXCHANGE)]
    assert len(minted) == 1, f"the recipe minted {len(minted)} links"
    sends_consumed = exchanges == [minted[0], minted[0]]
    assert sends_consumed, "the case did not resend the token its recipe exchanged"
    assert answer["status"] == 401, f"the second exchange answered {answer['status']}"
    issued = list(run.auth.issued)
    registered = len(issued) == 1 and "session_cookie" in registry.remaining_hits(issued[0])
    assert registered, "the recipe's exchange cookie is not in the run registry"


def test_a_refused_sign_in_link_mint_fails_the_case(tmp_path: Path) -> None:
    run = _run(tmp_path, mint_status=403)
    try:
        _deliver(run, _sign_in_case(SIGN_IN_TOKEN_PLACEHOLDER), tmp_path)
        refusal = None
    except CredentialError as error:
        refusal = str(error)
    exchanges = len(run.auth.sent(*EXCHANGE))
    assert refusal is not None, "a refused sign-in link mint did not fail the case"
    assert exchanges == 0, "the case was sent after its sign-in link mint was refused"
