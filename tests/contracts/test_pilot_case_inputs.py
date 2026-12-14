"""Harness contracts for what a recorded case sends and what the recorder captures around it.

A send-time secret value replaces its template placeholder and is registered before the request
leaves. The signed credential asks the run's own daemon for a nonce and signs with the run's
temporary key; its invalid forms sign as the case's one seeded agent-run principal, so a reused
nonce is one the daemon issued and spent, and a bad MAC rides a live payload and a real nonce.
A malformed run token or nonce answer is a credential error, and a signature segment with a
character outside the URL-safe alphabet is malformed. A grant_for credential presents a grant
its principal's own handshake issued. After an activation-route case the recorder and the
replay check that the daemon is the same live process and answers its auth status. A grant
file the daemon writes
during a case has its declared secret leaves registered before the answer is written or
compared, and a case that captures the run home's runtime directory records that file as its
path and presence only. A family recording and a family replay pass one provider edge to every
group daemon and every case, and every recorder entry point that starts a daemon refuses a
missing edge before it opens a run database or prepares a daemon. The configuration the
isolated daemon resolves from its seeded run database spaces its session expiry passes and its
terminal host health pings beyond any run, so no pass idles or expires a seeded session and no
host reconcile orphans a seeded terminal between its seed and its request, without moving the
configuration revision a recorded case reads. Its schema step runs the stable copy of this
checkout's gdaemon, which no other process's cargo run removes. The isolated daemon's start
waits for its websocket under one named bound of at least a minute, so host load does not fail
a start whose socket answers late. A start whose daemon exits before health on an address-in-use
bind starts again from the top, in a fresh run database and run root on freshly picked ports, at
most three starts in all, and any other early exit fails the start with its own error.

No daemon starts here: a scripted transport stands in for the run's daemon, a sleeping process
stands in for the isolated daemon whose start waits are faked, the family
driver runs on fakes that keep what they were given, and the resolved-configuration checks
seed a test hub schema and resolve it as the runner does. Every comparison that touches a
run-generated value is computed before its assert, so a failure prints labels and no value.
"""

from __future__ import annotations

import copy
import hmac
import inspect
import json
import os
import secrets
import subprocess
import sys
import tempfile
import uuid
from collections.abc import Callable, Iterator, Mapping
from contextlib import AbstractContextManager, contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest

from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BACKEND_PORT_OFFSET, load_bootstrap
from gobby.runner_init.storage import bootstrap_overlaid_config
from gobby.runtime_grants.signed_request import (
    SIGNED_MAC_HEADER,
    SIGNED_NONCE_HEADER,
    SIGNED_PAYLOAD_HEADER,
    derive_signed_request_key,
    signed_request_mac,
    signed_route_operation,
)
from gobby.storage.config_repository import ConfigRepository
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils import local_token
from tests.contracts import (
    corpus_v3,
    pilot_policy,
    pilot_replay,
    pilot_send,
    pilot_writer,
    recorder_admin,
    recorder_daemon_v3,
    recorder_v3,
    recorder_v3_captures,
    recorder_v3_credentials,
    recorder_v3_isolation,
    recorder_v3_seeds,
    recorder_v3_support,
)
from tests.contracts.recorder_v3_credentials import CredentialError, RecipeContext
from tests.contracts.recorder_v3_redact import (
    MIN_SECRET_CHARS,
    SecretRegistry,
    capture_grant_file,
    grant_leaf_kind,
    placeholder,
)
from tests.contracts.recorder_v3_seeds import Principal, SeededCase
from tests.contracts.recorder_v3_support import RecorderError
from tests.e2e import conftest as e2e
from tests.fixtures import gdaemon_binary

pytestmark = pytest.mark.unit

ORIGIN = "http://127.0.0.1:47331"
FAMILY = "pilot_input_probe"
SECRET_PLACEHOLDER = "@secret_value@"
SECRET_KIND = "secret_value"
NONCE_ROUTE = ("POST", "/api/runtime/signed-request/nonce")
SIGNED_ROUTE = ("GET", "/api/admin/cron/protected-runs")
GRANT_ROUTE = ("POST", "/api/runtime/probe-issue")
EXECUTION_ID = "6f0c2a8e-1d4b-4c7a-9e35-0b8d2f6a1c49"
GRANT_FILE = Path("runtime") / "managed-executions" / EXECUTION_ID / "grant.json"
HEAD = "1" * 40
# A case with no seed and no db_delta reads no run database.
NO_RUN_DATABASE: Any = None
# Longer than any recording or replay on one daemon: a session expiry interval at least this
# long runs no pass after the start's own.
QUIET_RUN_BOUND_MINUTES = 24 * 60
# The same bound in seconds: a terminal host health interval at least this long runs no health
# ping, and so no host reconcile, during a recording or replay.
QUIET_RUN_BOUND_SECONDS = QUIET_RUN_BOUND_MINUTES * 60
UNUSED_DATABASE_URL = "postgresql://unused.invalid/none"


def _run_home(tmp_path: Path) -> tuple[Path, str]:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    return home, operator


@dataclass
class _RunDaemon:
    """The part of a recorder daemon the case sequence reads: its address, home and operator."""

    home: Path
    operator: str
    http_url: str = ORIGIN
    ws_port: int = 0
    pid: int = 4343

    def operator_headers(self) -> dict[str, str]:
        return {"Authorization": f"Bearer {self.operator}"}


def _scripted_pool(
    monkeypatch: pytest.MonkeyPatch, handler: Callable[[httpx.Request], httpx.Response]
) -> None:
    """Make the recorder's client pool reach ``handler`` instead of a listening daemon."""

    class _Pool:
        def __init__(self, origin: str, **_: Any) -> None:
            transport = httpx.MockTransport(handler)
            self._client = httpx.Client(base_url=origin, transport=transport, trust_env=False)

        def client(self, case: Mapping[str, Any]) -> httpx.Client:
            return self._client

        def close(self) -> None:
            self._client.close()

    monkeypatch.setattr(pilot_send, "ClientPool", _Pool)


def _template(name: str, method: str, path: str, body: Any = None) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "credential": "operator",
        "request": {"method": method, "path": path, "query": {}, "headers": {}, "body": body},
    }


def _observe(
    daemon: _RunDaemon, template: Mapping[str, Any], registry: SecretRegistry, scratch: Path
) -> dict[str, Any]:
    case, _tags = recorder_v3.observe_template(
        NO_RUN_DATABASE,
        daemon,
        template,
        operator=daemon.operator_headers(),
        scratch=scratch,
        registry=registry,
    )
    return case


def _written(case: Mapping[str, Any], registry: SecretRegistry, out: Path) -> str:
    target = out / f"{case['name']}.json"
    pilot_writer.write_committed(target, case, registry=registry, scratch_root=out)
    return target.read_text()


# The send-time secret value.


def test_secret_value_template_round_trip_sends_a_registered_run_value(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    registry = SecretRegistry()
    received: list[str] = []
    registered_at_send: list[bool] = []

    def handler(request: httpx.Request) -> httpx.Response:
        value = str(json.loads(request.content or b"{}").get("value", ""))
        received.append(value)
        registered_at_send.append(
            any(entry.kind == SECRET_KIND and entry.value == value for entry in registry.entries())
        )
        return httpx.Response(201, json={"name": "corpus_probe", "echo": value})

    _scripted_pool(monkeypatch, handler)
    home, operator = _run_home(tmp_path)
    body = {"name": "corpus_probe", "value": SECRET_PLACEHOLDER}
    template = _template("pilot_input_probe_secret", "POST", "/api/config/secrets", body)
    pristine = copy.deepcopy(template)
    case = _observe(_RunDaemon(home, operator), template, registry, tmp_path / "scratch")
    written = _written(case, registry, tmp_path / "out")
    sent = received[0] if len(received) == 1 else SECRET_PLACEHOLDER
    generated = sent != SECRET_PLACEHOLDER and len(sent) >= MIN_SECRET_CHARS
    assert generated, "the placeholder is not sent as a run-generated value of the minimum length"
    registered = registered_at_send == [True]
    assert registered, "the run value is not registered as secret_value before the request leaves"
    leaked = sent in written
    assert not leaked, "the written case holds the run-generated secret value"
    kept = case["request"]["body"]["value"] == SECRET_PLACEHOLDER and template == pristine
    assert kept, "the recorded request or the template no longer holds the placeholder"
    echoed = placeholder(SECRET_KIND) in written
    assert echoed, "the echoed run value is not the secret_value placeholder in the written case"


# The signed credential.


def _verifies(request: httpx.Request, key: bytes, issued: Mapping[str, str], run_id: str) -> bool:
    """Whether the request carries a payload, a daemon-issued nonce and a MAC the daemon accepts."""
    payload = request.headers.get(SIGNED_PAYLOAD_HEADER, "")
    nonce = request.headers.get(SIGNED_NONCE_HEADER, "")
    mac = request.headers.get(SIGNED_MAC_HEADER, "")
    verified = local_token.verify_managed_payload(payload, key) if payload else None
    if verified is None or not nonce or issued.get(nonce) != payload:
        return False
    claims, signature = verified
    expected = signed_request_mac(
        derive_signed_request_key(signature),
        operation=signed_route_operation(request.method, request.url.path) or "",
        method=request.method,
        path=request.url.path,
        query=tuple(request.url.params.multi_items()),
        body=request.content,
        nonce=nonce,
        encoded_payload=payload,
    )
    return hmac.compare_digest(expected, mac) and claims.agent_run_id == run_id


@dataclass
class _SignedDaemon:
    """Issues nonces bound to a payload and verifies signed requests as the daemon does.

    A verified request spends its nonce, so the same nonce sent again is refused.
    """

    key: bytes
    run_id: str
    issued: dict[str, str] = field(default_factory=dict)
    spent: set[str] = field(default_factory=set)
    verdicts: list[bool] = field(default_factory=list)
    macs: list[str] = field(default_factory=list)
    signed: list[httpx.Request] = field(default_factory=list)

    def handle(self, request: httpx.Request) -> httpx.Response:
        route = (request.method, request.url.path)
        if route == NONCE_ROUTE:
            payload = str(json.loads(request.content or b"{}").get("payload", ""))
            nonce = secrets.token_urlsafe(32)
            self.issued[nonce] = payload
            return httpx.Response(200, json={"nonce": nonce})
        if route == SIGNED_ROUTE:
            nonce = request.headers.get(SIGNED_NONCE_HEADER, "")
            verified = _verifies(request, self.key, self.issued, self.run_id)
            verified = verified and nonce not in self.spent
            if verified:
                self.spent.add(nonce)
            self.verdicts.append(verified)
            self.macs.append(request.headers.get(SIGNED_MAC_HEADER, ""))
            self.signed.append(request)
            if not verified:
                return httpx.Response(401, json={"code": "signed_request_rejected"})
            return httpx.Response(200, json={"protected_runs": []})
        return httpx.Response(404, json={"detail": "Not Found"})


def test_signed_credential_is_signed_with_a_daemon_nonce_and_the_run_key(tmp_path: Path) -> None:
    home, operator = _run_home(tmp_path)
    key = local_token.read_managed_signing_key(home / "bootstrap.yaml")
    assert key, "the run home holds no managed signing key"
    run_id, project_id = str(uuid.uuid4()), str(uuid.uuid4())
    seat = Principal("seat", "agent_run", str(uuid.uuid4()), "#1", run_id, project_id)
    daemon = _SignedDaemon(key=key, run_id=run_id)
    registry = SecretRegistry()
    with httpx.Client(
        base_url=ORIGIN, transport=httpx.MockTransport(daemon.handle), trust_env=False
    ) as client:
        context = RecipeContext(
            run_home=home,
            client=client,
            operator=operator,
            registry=registry,
            principals={"seat": seat},
            project_id=project_id,
        )
        method, path = SIGNED_ROUTE
        case = {
            **_template("pilot_input_probe_signed", method, path),
            "credential": "signed:seat",
        }
        refusal: str | None = None
        try:
            recorder_v3._send(
                "http",
                case,
                client,
                SimpleNamespace(home=home),
                operator={"Authorization": f"Bearer {operator}"},
                scratch=tmp_path / "scratch",
                context=context,
            )
        except CredentialError as error:
            refusal = type(error).__name__
    assert refusal is None, f"the signed recipe refuses to build its headers: {refusal}"
    verified = daemon.verdicts == [True]
    assert verified, "the daemon does not accept the signed request the recorder sent"
    values = {entry.value for entry in registry.entries()}
    nonce_registered = bool(daemon.issued) and set(daemon.issued) <= values
    assert nonce_registered, "the daemon-issued nonce is not registered"
    mac_registered = bool(daemon.macs) and set(daemon.macs) <= values
    assert mac_registered, "the MAC the recipe built is not registered"


@dataclass
class _SignedRun:
    """A run home with its signing key and the case's one seeded agent-run principal."""

    home: Path
    operator: str
    key: bytes
    seat: Principal

    def context(self, client: httpx.Client, registry: SecretRegistry) -> RecipeContext:
        return RecipeContext(
            run_home=self.home,
            client=client,
            operator=self.operator,
            registry=registry,
            principals={self.seat.label: self.seat},
            project_id=self.seat.project_id or "",
        )


def _signed_run(tmp_path: Path) -> _SignedRun:
    home, operator = _run_home(tmp_path)
    key = local_token.read_managed_signing_key(home / "bootstrap.yaml")
    assert key, "the run home holds no managed signing key"
    project_id = str(uuid.uuid4())
    seat = Principal("seat", "agent_run", str(uuid.uuid4()), "#1", str(uuid.uuid4()), project_id)
    return _SignedRun(home, operator, key, seat)


def _send_signed_form(
    tmp_path: Path, run: _SignedRun, credential: str
) -> tuple[_SignedDaemon, SecretRegistry, str | None]:
    """Send a signed-route case declaring ``credential``; the daemon, registry and any refusal."""
    daemon = _SignedDaemon(key=run.key, run_id=run.seat.run_id or "")
    registry = SecretRegistry()
    method, path = SIGNED_ROUTE
    case = _template(f"pilot_input_probe_{credential.split(':')[1]}", method, path)
    case["credential"] = credential
    refusal: str | None = None
    with httpx.Client(
        base_url=ORIGIN, transport=httpx.MockTransport(daemon.handle), trust_env=False
    ) as client:
        try:
            recorder_v3._send(
                "http",
                case,
                client,
                SimpleNamespace(home=run.home),
                operator={"Authorization": f"Bearer {run.operator}"},
                scratch=tmp_path / "scratch",
                context=run.context(client, registry),
            )
        except CredentialError as error:
            refusal = str(error)
    return daemon, registry, refusal


def test_reused_nonce_form_sends_one_daemon_nonce_twice(tmp_path: Path) -> None:
    run = _signed_run(tmp_path)
    daemon, registry, refusal = _send_signed_form(tmp_path, run, "invalid:signed_reused_nonce")
    assert refusal is None, f"the reused-nonce form refuses to build: {refusal}"
    nonces = [request.headers.get(SIGNED_NONCE_HEADER, "") for request in daemon.signed]
    reused = len(nonces) == 2 and nonces[0] == nonces[1] and nonces[0] in daemon.issued
    assert reused, f"the form sent {len(nonces)} signed requests, not one daemon nonce twice"
    spent_then_refused = daemon.verdicts == [True, False]
    assert spent_then_refused, f"the daemon's verdicts on the two sends are {daemon.verdicts}"
    values = {entry.value for entry in registry.entries()}
    registered = set(nonces) <= values and set(daemon.macs) <= values
    assert registered, "the reused nonce or its MAC is not registered"


def test_bad_mac_form_signs_a_live_payload_and_daemon_nonce_with_a_wrong_mac(
    tmp_path: Path,
) -> None:
    run = _signed_run(tmp_path)
    daemon, registry, refusal = _send_signed_form(tmp_path, run, "invalid:signed_bad_mac")
    assert refusal is None, f"the bad-MAC form refuses to build: {refusal}"
    sent = daemon.signed[0] if len(daemon.signed) == 1 else None
    payload = sent.headers.get(SIGNED_PAYLOAD_HEADER, "") if sent is not None else ""
    nonce = sent.headers.get(SIGNED_NONCE_HEADER, "") if sent is not None else ""
    verified = local_token.verify_managed_payload(payload, run.key) if payload else None
    live_payload = verified is not None and verified[0].agent_run_id == run.seat.run_id
    assert live_payload, "the bad-MAC form does not carry the seat's run payload"
    issued = bool(nonce) and daemon.issued.get(nonce) == payload
    assert issued, "the bad-MAC form does not carry a nonce the daemon issued for its payload"
    assert daemon.verdicts == [False], "the daemon accepts the bad-MAC form's MAC"
    registered = set(daemon.macs) <= {entry.value for entry in registry.entries()}
    assert registered, "the wrong MAC is not registered"


def _bad_signature_token(*_args: Any, **_kwargs: Any) -> str:
    """A run token whose signature segment is not base64: five characters is one past four."""
    return "gobby-agent-v1.e30.AAAAA"


def _array_nonce(request: httpx.Request) -> httpx.Response:
    return httpx.Response(200, json=[secrets.token_urlsafe(32)])


@pytest.mark.parametrize("broken", ["signature_segment", "nonce_body"])
def test_signed_recipe_reports_a_malformed_input_as_a_credential_error(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, broken: str
) -> None:
    run = _signed_run(tmp_path)
    daemon = _SignedDaemon(key=run.key, run_id=run.seat.run_id or "")
    handler: Callable[[httpx.Request], httpx.Response] = daemon.handle
    if broken == "signature_segment":
        monkeypatch.setattr(local_token, "issue_agent_api_token", _bad_signature_token)
    else:
        handler = _array_nonce
    method, path = SIGNED_ROUTE
    raised: str | None = None
    with httpx.Client(
        base_url=ORIGIN, transport=httpx.MockTransport(handler), trust_env=False
    ) as client:
        context = run.context(client, SecretRegistry())
        try:
            recorder_v3_credentials.signed_headers(
                context, run.seat, {"method": method, "path": path}
            )
        except (ValueError, AttributeError) as error:
            raised = type(error).__name__
    assert raised == CredentialError.__name__, f"a malformed {broken} raises {raised}"


# Characters outside the URL-safe alphabet that a lenient decoder drops or maps silently.
OFF_ALPHABET_SIGNATURES = {"plus": "AAAA+AAA", "dollars": "AAAA$$$$AAAA"}


@pytest.mark.parametrize("segment", list(OFF_ALPHABET_SIGNATURES))
def test_signed_recipe_decodes_the_signature_segment_strictly(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, segment: str
) -> None:
    run = _signed_run(tmp_path)
    daemon = _SignedDaemon(key=run.key, run_id=run.seat.run_id or "")
    token = f"gobby-agent-v1.e30.{OFF_ALPHABET_SIGNATURES[segment]}"
    monkeypatch.setattr(local_token, "issue_agent_api_token", lambda *_a, **_k: token)
    method, path = SIGNED_ROUTE
    raised: str | None = None
    with httpx.Client(
        base_url=ORIGIN, transport=httpx.MockTransport(daemon.handle), trust_env=False
    ) as client:
        context = run.context(client, SecretRegistry())
        try:
            recorder_v3_credentials.signed_headers(
                context, run.seat, {"method": method, "path": path}
            )
        except (ValueError, AttributeError) as error:
            raised = type(error).__name__
    asked = len(daemon.issued)
    assert asked == 0, f"{asked} nonce(s) asked for a signature segment with {segment}"
    assert raised == CredentialError.__name__, f"a signature segment with {segment} raises {raised}"


# The grant a grant_for credential presents.

HANDSHAKE_ROUTE = ("POST", "/api/runtime/handshake")
GRANT_VECTOR = Path(__file__).resolve().parent / "v3" / "grant_encoding.json"


def _agent_run_grant(seat: Principal) -> dict[str, Any]:
    """The synthetic grant vector's body, issued to the seat's own agent run."""
    grant: dict[str, Any] = json.loads(GRANT_VECTOR.read_text())["grant"]
    grant["principal"] = {
        **grant["principal"],
        "kind": "agent_run",
        "execution_id": seat.run_id,
        "session_id": seat.session_id,
        "project_id": seat.project_id,
    }
    return grant


def test_grant_for_presents_a_grant_from_the_principal_s_own_handshake(tmp_path: Path) -> None:
    run = _signed_run(tmp_path)
    grant = _agent_run_grant(run.seat)
    handshakes: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if (request.method, request.url.path) == HANDSHAKE_ROUTE:
            handshakes.append(request)
            return httpx.Response(200, json={"grant": grant})
        return httpx.Response(404, json={"detail": "Not Found"})

    registry = SecretRegistry()
    with httpx.Client(
        base_url=ORIGIN, transport=httpx.MockTransport(handler), trust_env=False
    ) as client:
        headers = recorder_v3_credentials.credential_headers(
            "grant_for:seat", context=run.context(client, registry)
        )
    sent = handshakes[0] if len(handshakes) == 1 else None
    assert sent is not None, f"the recipe sent {len(handshakes)} handshakes, not one"
    bearer = sent.headers.get("authorization", "")
    operator_bearer = bearer == f"Bearer {run.operator}"
    assert not operator_bearer, "the grant_for handshake is authenticated by the operator key"
    run_bearer = bearer.startswith(f"Bearer {pilot_policy.AGENT_PREFIX}")
    named_run = sent.headers.get("x-gobby-agent-run-id") == run.seat.run_id
    assert run_bearer and named_run, "the handshake does not carry the seat's own run token"
    body = json.loads(sent.content or b"{}")
    assert body.get("project_id") == run.seat.project_id, "the handshake names another project"
    presented = headers.get("X-Gobby-Runtime-Grant")
    registered = presented is not None and presented in {e.value for e in registry.entries()}
    assert registered, "the presented grant is not the registered answer of the handshake"


# The liveness check after an activation case.

ACTIVATION_ROUTE = ("POST", "/api/admin/restart")
AUTH_STATUS_ROUTE = ("GET", "/api/auth/status")
# The owner value for a run home whose daemon wrote no pid file.
NO_PID_FILE = -1
# The run database a seeded case names; the seeds are stubbed, so nothing connects to it.
PROBE_RUN: Any = SimpleNamespace(
    name="gobby_harness_1_0123456789ab", url="postgresql://probe@127.0.0.1:1/probe"
)


def _seeded_live_session(monkeypatch: pytest.MonkeyPatch) -> None:
    """Seed the case's one session principal without a run database."""
    project_id = str(uuid.uuid4())
    live = Principal("live", "session", str(uuid.uuid4()), "#1", None, project_id)
    seeded = SeededCase(project_id=project_id, principals={"live": live})
    monkeypatch.setattr(recorder_v3_seeds, "apply_case_seeds", lambda *_a, **_k: seeded)


def _session_case(name: str, method: str, path: str) -> dict[str, Any]:
    return {
        **_template(name, method, path),
        "credential": "session:live",
        "seed": [{"principal": {"kind": "session", "label": "live"}}],
    }


def _activation_daemon(
    seen: list[tuple[str, str]], auth_status: int
) -> Callable[[httpx.Request], httpx.Response]:
    def handler(request: httpx.Request) -> httpx.Response:
        route = (request.method, request.url.path)
        seen.append(route)
        if route == ACTIVATION_ROUTE:
            return httpx.Response(403, json={"code": "managed_activation_refused"})
        if route == AUTH_STATUS_ROUTE:
            return httpx.Response(auth_status, json={"authenticated": False})
        return httpx.Response(200, json={})

    return handler


def _observe_session_case(
    tmp_path: Path, template: Mapping[str, Any], pid: int, owner: int | None = None
) -> tuple[str | None, str | None]:
    """Record ``template`` on a scripted daemon started as ``pid``; its liveness and refusal.

    ``owner`` is the pid the run home's pid file names, as the live daemon writes it: the started
    pid by default, and ``NO_PID_FILE`` writes no pid file.
    """
    home, operator = _run_home(tmp_path)
    named = pid if owner is None else owner
    if named >= 0:
        (home / "gobby.pid").write_text(str(named))
    daemon = _RunDaemon(home, operator, pid=pid)
    try:
        recorder_v3.observe_template(
            PROBE_RUN,
            daemon,
            template,
            operator=daemon.operator_headers(),
            scratch=tmp_path / "scratch",
            registry=SecretRegistry(),
        )
    except pilot_policy.LivenessError as error:
        return str(error), None
    except (RecorderError, CredentialError) as error:
        return None, type(error).__name__
    return None, None


def _ended_pid() -> int:
    """The pid of a process that has exited and been reaped."""
    process = subprocess.Popen([sys.executable, "-c", "pass"])
    process.wait()
    return process.pid


def test_activation_case_probes_the_daemon_after_its_send_on_record_and_replay(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _seeded_live_session(monkeypatch)
    seen: list[tuple[str, str]] = []
    _scripted_pool(monkeypatch, _activation_daemon(seen, 200))
    other = _session_case("pilot_input_probe_status", "POST", "/api/runtime/probe-issue")
    liveness, refusal = _observe_session_case(tmp_path / "other", other, os.getpid())
    assert (liveness, refusal) == (None, None), f"a non-activation case is refused: {refusal}"
    assert AUTH_STATUS_ROUTE not in seen, "a non-activation case probes the daemon's liveness"
    seen.clear()
    method, path = ACTIVATION_ROUTE
    restart = _session_case("pilot_input_probe_restart", method, path)
    liveness, refusal = _observe_session_case(tmp_path / "restart", restart, os.getpid())
    assert (liveness, refusal) == (None, None), f"a live daemon fails its liveness: {refusal}"
    assert seen == [ACTIVATION_ROUTE, AUTH_STATUS_ROUTE], f"the activation case sent {seen}"


@pytest.mark.parametrize(
    ("failure", "reason"),
    [
        ("exited", "not alive"),
        ("unhealthy", "answered 503"),
        ("replaced", "pid changed"),
        ("unnamed", "names no daemon pid"),
    ],
)
def test_activation_case_refuses_a_daemon_that_is_not_the_same_live_process(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, failure: str, reason: str
) -> None:
    _seeded_live_session(monkeypatch)
    seen: list[tuple[str, str]] = []
    status = 503 if failure == "unhealthy" else 200
    _scripted_pool(monkeypatch, _activation_daemon(seen, status))
    started = _ended_pid() if failure == "exited" else os.getpid()
    if failure == "replaced":
        # The started process still runs, but the pid file names another live process.
        started = os.getppid()
    owner = {"replaced": os.getpid(), "unnamed": NO_PID_FILE}.get(failure)
    method, path = ACTIVATION_ROUTE
    restart = _session_case(f"pilot_input_probe_{failure}", method, path)
    liveness, refusal = _observe_session_case(tmp_path, restart, started, owner)
    assert refusal is None, f"the activation case is refused before its liveness: {refusal}"
    assert liveness is not None, f"an {failure} daemon passes the activation liveness check"
    assert reason in liveness, f"an {failure} daemon is refused for another reason: {liveness}"


def test_activation_case_probes_the_daemon_before_it_waits_for_a_recorded_marker(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """gdaemon stops answering soon after it accepts a restart, so a wait must not delay the probe."""
    _seeded_live_session(monkeypatch)
    monkeypatch.setattr(recorder_admin, "PROTECTED_RUN_WAIT_SECONDS", 0.0)
    home, operator = _run_home(tmp_path)
    (home / "gobby.pid").write_text(str(os.getpid()))
    marker = {"source": "http_restart", "intent": "restart", "details": {}}
    answer = _activation_daemon([], 200)

    def marker_lands_after_the_probe(request: httpx.Request) -> httpx.Response:
        if (request.method, request.url.path) == AUTH_STATUS_ROUTE:
            (home / recorder_admin.SHUTDOWN_SOURCE_FILE).write_text(json.dumps(marker))
        return answer(request)

    _scripted_pool(monkeypatch, marker_lands_after_the_probe)
    effect = {
        "channel": "shutdown_marker",
        "match": {"file": recorder_admin.SHUTDOWN_SOURCE_FILE},
        "recorded": [marker],
    }
    case = {**_session_case("pilot_input_late_marker", *ACTIVATION_ROUTE), "side_effects": [effect]}

    observation, _window = recorder_v3._run_case(
        PROBE_RUN,
        _RunDaemon(home, operator, pid=os.getpid()),
        case,
        operator={"Authorization": f"Bearer {operator}"},
        scratch=tmp_path / "scratch",
        registry=SecretRegistry(),
    )

    ((capture,),) = observation.side_effects
    assert capture["source"] == "http_restart"


PRIMED_CASE = "admin_restart_already_restarting"
ACCEPTED_RESTARTS = {
    "admin_admission_api_key_restart",
    "admin_admission_break_glass_restart",
    "admin_admission_cookie_live_restart",
    "admin_restart_handoff_pending_forced",
    "admin_restart_holder_bearer",
    "admin_restart_ok",
    "admin_restart_protected_forced",
    "admin_restart_signed_holder",
    "admin_restart_terminals",
}
SUPERVISOR_SHUTDOWNS = {
    "admin_shutdown_restart_supervisor",
    "admin_shutdown_restart_supervisor_holder_bearer",
}


def _v3_case(name: str) -> dict[str, Any]:
    case: dict[str, Any] = json.loads((corpus_v3.V3_DIR / f"{name}.json").read_text())
    return case


def _run_admin_case(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    case: Mapping[str, Any],
    handler: Callable[[httpx.Request, Path], httpx.Response],
    *,
    pid: int | None = None,
) -> list[Any]:
    """Run an admin lifecycle case on a scripted daemon and return its side effects."""
    home, operator = _run_home(tmp_path)
    started = os.getpid() if pid is None else pid
    (home / "gobby.pid").write_text(str(started))
    transport = httpx.MockTransport(lambda request: handler(request, home))
    _scripted_pool(monkeypatch, lambda request: handler(request, home))
    # The admin client is the recorder's own, so its transport is scripted too.
    monkeypatch.setattr(
        httpx.HTTPTransport,
        "handle_request",
        lambda _self, request: transport.handle_request(request),
    )
    monkeypatch.setattr(recorder_v3, "assert_sandbox_flags_off", lambda _url: None)
    daemon = _RunDaemon(home, operator, pid=started)
    observation, _window = recorder_v3._run_case(
        PROBE_RUN,
        daemon,
        case,
        operator=daemon.operator_headers(),
        scratch=tmp_path / "scratch",
        registry=SecretRegistry(),
    )
    return list(observation.side_effects)


def _write_marker(home: Path, source: str, intent: str) -> None:
    marker = {"source": source, "intent": intent, "details": {}}
    (home / recorder_admin.SHUTDOWN_SOURCE_FILE).write_text(json.dumps(marker))


def test_the_recorded_data_names_the_cases_whose_probe_waits_or_is_exempt() -> None:
    """Every other case keeps the single probe, the plain shutdowns included."""
    waits, exempt = set(), set()
    for path in corpus_v3.V3_DIR.glob("*.json"):
        case = json.loads(path.read_text())
        if not isinstance(case, dict) or case.get("kind") != "http":
            continue
        wait = recorder_admin.activation_probe_wait(case)
        if wait is None:
            exempt.add(case["name"])
        elif wait:
            assert wait == recorder_admin.PROTECTED_RUN_WAIT_SECONDS
            waits.add(case["name"])
    assert waits == ACCEPTED_RESTARTS | {PRIMED_CASE}
    assert exempt == SUPERVISOR_SHUTDOWNS


@pytest.mark.parametrize("returns", [True, False])
def test_an_accepted_restart_is_probed_until_the_daemon_answers_again(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, returns: bool
) -> None:
    """The old worker's listener closes soon after the answer, and its successor's opens later."""
    slept: list[float] = []
    clock = SimpleNamespace(monotonic=lambda: sum(slept), sleep=slept.append)
    monkeypatch.setattr(recorder_v3_support, "time", clock)
    probes: list[str] = []

    def restarting(request: httpx.Request, home: Path) -> httpx.Response:
        if request.url.path != AUTH_STATUS_ROUTE[1]:
            _write_marker(home, "http_restart", "restart")
            return httpx.Response(200, json={"status": "restarting"})
        probes.append(request.url.path)
        if len(probes) == 1:
            raise httpx.ReadError("the old worker closed the connection", request=request)
        return httpx.Response(200 if returns and len(probes) == 3 else 503, json={})

    case = _v3_case("admin_restart_ok")
    if returns:
        ((capture,),) = _run_admin_case(tmp_path, monkeypatch, case, restarting)
        assert capture["intent"] == "restart"
        assert len(probes) == 3
    else:
        with pytest.raises(pilot_policy.LivenessError, match="answered 503"):
            _run_admin_case(tmp_path, monkeypatch, case, restarting)
        assert sum(slept) == recorder_admin.PROTECTED_RUN_WAIT_SECONDS


def test_a_waiting_probe_ends_at_its_deadline_and_refuses_a_late_answer(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The admin client's own request timeout is far longer than the probe may wait."""
    now = [0.0]

    def sleep(seconds: float) -> None:
        now[0] += seconds

    clock = SimpleNamespace(monotonic=lambda: now[0], sleep=sleep)
    monkeypatch.setattr(recorder_v3_support, "time", clock)
    limits: list[float] = []
    answers = iter([(40.0, 503), (30.0, 200)])

    def stalling(request: httpx.Request) -> httpx.Response:
        limits.append(request.extensions["timeout"]["read"])
        took, status = next(answers)
        now[0] += took
        return httpx.Response(status, json={})

    (tmp_path / "gobby.pid").write_text(str(os.getpid()))
    daemon = _RunDaemon(tmp_path, "", pid=os.getpid())
    with httpx.Client(
        base_url=ORIGIN,
        transport=httpx.MockTransport(stalling),
        timeout=recorder_admin.ADMIN_REQUEST_TIMEOUT_SECONDS,
    ) as client:
        with pytest.raises(pilot_policy.LivenessError, match="auth/status"):
            recorder_v3_support.check_after_activation(*ACTIVATION_ROUTE, client, daemon, 60.0)

    assert limits == [60.0, 20.0 - recorder_admin.POLL_SECONDS]


def test_a_supervisor_restart_is_not_probed_because_gdaemon_exits_by_request(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    probes: list[str] = []

    def exiting(request: httpx.Request, home: Path) -> httpx.Response:
        if request.url.path == AUTH_STATUS_ROUTE[1]:
            probes.append(request.url.path)
            raise httpx.ConnectError("gdaemon exited", request=request)
        _write_marker(home, "http_shutdown", "restart")
        return httpx.Response(200, json={"status": "shutting_down"})

    case = _v3_case("admin_shutdown_restart_supervisor")
    effects = _run_admin_case(tmp_path, monkeypatch, case, exiting, pid=_ended_pid())

    ((capture,),) = effects
    assert capture["source"] == "http_shutdown"
    assert probes == []


def test_a_plain_shutdown_is_probed_once_and_refused_when_the_daemon_is_gone(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    probes: list[str] = []

    def stopping(request: httpx.Request, home: Path) -> httpx.Response:
        if request.url.path == AUTH_STATUS_ROUTE[1]:
            probes.append(request.url.path)
            return httpx.Response(503, json={})
        _write_marker(home, "http_shutdown", "stop")
        return httpx.Response(200, json={"status": "shutting_down"})

    with pytest.raises(pilot_policy.LivenessError, match="answered 503"):
        _run_admin_case(tmp_path, monkeypatch, _v3_case("admin_shutdown_ok"), stopping)
    assert len(probes) == 1


def _restart_template() -> dict[str, Any]:
    """``admin_restart_ok`` as the recorder reads it: a template with no recorded marker yet."""
    template: dict[str, Any] = json.loads(
        (recorder_v3.TEMPLATE_DIR / "admin_restart_ok.json").read_text()
    )
    return template


def _restarting_daemon(
    answer: int, probe_statuses: list[int]
) -> tuple[Callable[[httpx.Request, Path], httpx.Response], list[str]]:
    """A daemon answering the restart with ``answer``, then each probe in turn; the last repeats.

    A 2xx answer writes the restart marker before it is sent, as the route does.
    """
    probes: list[str] = []

    def handler(request: httpx.Request, home: Path) -> httpx.Response:
        if request.url.path != AUTH_STATUS_ROUTE[1]:
            if 200 <= answer < 300:
                _write_marker(home, "http_restart", "restart")
            return httpx.Response(answer, json={"status": "restarting"})
        probes.append(request.url.path)
        return httpx.Response(probe_statuses[min(len(probes), len(probe_statuses)) - 1], json={})

    return handler, probes


def _fake_probe_clock(monkeypatch: pytest.MonkeyPatch) -> list[float]:
    slept: list[float] = []
    clock = SimpleNamespace(monotonic=lambda: sum(slept), sleep=slept.append)
    monkeypatch.setattr(recorder_v3_support, "time", clock)
    return slept


@pytest.mark.parametrize("mode", ["record", "replay"])
def test_an_accepted_restart_probe_waits_for_the_next_worker_in_record_and_replay_alike(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mode: str
) -> None:
    """A probe between the two workers answers 503; the wait ends at the first healthy answer.

    The template holds no recorded marker, so record mode decides from the live 2xx answer on
    the restart route. The recorded effects equal those of a daemon that was healthy at once.
    """
    _fake_probe_clock(monkeypatch)
    case = _restart_template() if mode == "record" else _v3_case("admin_restart_ok")
    healed, probes = _restarting_daemon(200, [503, 503, 200])
    effects = _run_admin_case(tmp_path / "healed", monkeypatch, case, healed)
    assert len(probes) == 3, "the probe did not wait for the next worker"
    at_once, _ = _restarting_daemon(200, [200])
    assert effects == _run_admin_case(tmp_path / "at-once", monkeypatch, case, at_once), (
        "the wait changed what the case recorded"
    )


def test_a_recorded_restart_probe_still_fails_at_the_bound_when_no_worker_answers(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    slept = _fake_probe_clock(monkeypatch)
    never, _ = _restarting_daemon(200, [503])
    with pytest.raises(pilot_policy.LivenessError, match="answered 503"):
        _run_admin_case(tmp_path, monkeypatch, _restart_template(), never)
    assert sum(slept) >= recorder_admin.PROTECTED_RUN_WAIT_SECONDS


def test_a_refused_restart_while_recording_keeps_the_single_strict_probe(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _fake_probe_clock(monkeypatch)
    refused, probes = _restarting_daemon(409, [503, 200])
    with pytest.raises(pilot_policy.LivenessError, match="answered 503"):
        _run_admin_case(tmp_path, monkeypatch, _restart_template(), refused)
    assert len(probes) == 1


@pytest.mark.parametrize(
    ("seed_lands_at", "own_lands_at"),
    [
        ("priming", None),
        ("request", None),
        ("probe", None),
        ("priming", "request"),
        ("request", "probe"),
    ],
)
def test_the_first_marker_after_the_priming_restart_belongs_to_the_seed(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    seed_lands_at: str,
    own_lands_at: str | None,
) -> None:
    """gdaemon writes it just after the answer, so it may land at any later step of the case."""
    monkeypatch.setattr(recorder_admin, "PROTECTED_RUN_WAIT_SECONDS", 0.0)
    steps = iter(["priming", "request", "probe"])

    def primed(_request: httpx.Request, home: Path) -> httpx.Response:
        step = next(steps)
        if step == seed_lands_at:
            _write_marker(home, "seed", "restart")
        if step == own_lands_at:
            _write_marker(home, "own", "restart")
        return httpx.Response(200, json={"status": "restarting"})

    (captures,) = _run_admin_case(tmp_path, monkeypatch, _v3_case(PRIMED_CASE), primed)

    assert [capture["source"] for capture in captures] == ([] if own_lands_at is None else ["own"])


def test_a_priming_restart_whose_marker_never_arrives_fails_the_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(recorder_admin, "PROTECTED_RUN_WAIT_SECONDS", 0.0)
    sent: list[str] = []

    def markerless(request: httpx.Request, _home: Path) -> httpx.Response:
        sent.append(request.url.path)
        return httpx.Response(200, json={"status": "restarting"})

    with pytest.raises(RecorderError, match="priming restart wrote no shutdown marker"):
        _run_admin_case(tmp_path, monkeypatch, _v3_case(PRIMED_CASE), markerless)
    assert sent == [ACTIVATION_ROUTE[1], ACTIVATION_ROUTE[1], AUTH_STATUS_ROUTE[1]]


# The grant file a case's daemon writes.


def _leaves() -> list[str]:
    return [str(leaf) for leaf in pilot_policy.load_policy()["GRANT_FILE_SECRET_LEAVES"]]


def _grant_file(execution_id: str = EXECUTION_ID) -> Path:
    return Path("runtime") / "managed-executions" / execution_id / "grant.json"


def _grant_writer(
    home: Path, written: list[dict[str, str]], *, grant_file: Path = GRANT_FILE
) -> Callable[[httpx.Request], httpx.Response]:
    """A daemon that writes a fresh grant file on each request and echoes three of its secrets."""

    def handler(request: httpx.Request) -> httpx.Response:
        values = {
            "managed_api_token": secrets.token_hex(32),
            "signature": secrets.token_hex(32),
            "postgres_password": secrets.token_hex(16),
        }
        grant = {
            "managed_api_token": values["managed_api_token"],
            "signature": values["signature"],
            "payload_checksum": secrets.token_hex(32),
            "capabilities": {
                "postgres": {
                    "dsn": f"postgresql://role_probe:{values['postgres_password']}@127.0.0.1/run",
                    "mode": "rw",
                    "host": "127.0.0.1",
                }
            },
        }
        path = home / grant_file
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(grant))
        written.append(values)
        echoed = {f"echo_{label}": value for label, value in values.items()}
        return httpx.Response(200, json={"issued": True, **echoed})

    return handler


def test_grant_file_leaves_do_not_appear_in_a_written_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home, operator = _run_home(tmp_path)
    written: list[dict[str, str]] = []
    _scripted_pool(monkeypatch, _grant_writer(home, written))
    registry = SecretRegistry()
    method, path = GRANT_ROUTE
    template = _template("pilot_input_probe_grant", method, path, {"probe": True})
    case = _observe(_RunDaemon(home, operator), template, registry, tmp_path / "scratch")
    text = _written(case, registry, tmp_path / "out")
    values = written[0] if len(written) == 1 else {}
    leaked = sorted(label for label, value in values.items() if value in text)
    clean = bool(values) and not leaked
    assert clean, f"grant file leaves appear in the written case: {leaked}"
    token_kind = grant_leaf_kind("managed_api_token")
    placed = placeholder(token_kind) in text
    assert placed, f"the echoed grant token is not the {token_kind} placeholder"


RUNTIME_MATCH: dict[str, Any] = {"root": "runtime", "glob": "**/grant.json"}
RUNTIME_CAPTURE: dict[str, Any] = {"channel": "files_home_write", "match": RUNTIME_MATCH}


CANONICAL_GRANT_PATH = "managed-executions/@uuid:1@/grant.json"


@pytest.mark.parametrize("rotated", [False, True], ids=["issued", "rotated"])
def test_a_grant_file_a_case_writes_is_recorded_as_path_and_presence(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, rotated: bool
) -> None:
    home, operator = _run_home(tmp_path)
    grant_file = _grant_file(str(uuid.uuid4()))
    if rotated:
        (home / grant_file).parent.mkdir(parents=True)
        (home / grant_file).write_text(json.dumps({"signature": secrets.token_hex(32)}))
    written: list[dict[str, str]] = []
    _scripted_pool(monkeypatch, _grant_writer(home, written, grant_file=grant_file))
    registry = SecretRegistry()
    method, path = GRANT_ROUTE
    template = {
        **_template("pilot_input_probe_grant_capture", method, path, {"probe": True}),
        "side_effects": [copy.deepcopy(RUNTIME_CAPTURE)],
    }
    refusal: str | None = None
    case: dict[str, Any] = {}
    try:
        case = _observe(_RunDaemon(home, operator), template, registry, tmp_path / "scratch")
    except RecorderError as error:
        refusal = str(error)
    assert refusal is None, f"the recorder refuses the runtime capture root: {refusal}"
    recorded = case["side_effects"][0]["recorded"]
    expected = [{"path": CANONICAL_GRANT_PATH, "present": True}]
    assert recorded == expected, f"the grant file is recorded as {recorded}"
    text = _written(case, registry, tmp_path / "out")
    values = written[0] if len(written) == 1 else {}
    leaked = sorted(label for label, value in values.items() if value in text)
    clean = bool(values) and not leaked
    assert clean, f"grant file leaves appear in the written case: {leaked}"


def test_runtime_captures_of_two_executions_do_not_depend_on_their_minted_ids() -> None:
    recordings = []
    for _ in range(8):
        kept, gone = (_grant_file(str(uuid.uuid4())).relative_to("runtime") for _ in range(2))
        delta = {"created": [kept.as_posix()], "modified": [], "removed": [gone.as_posix()]}
        recordings.append(recorder_v3_captures.home_captures(delta, RUNTIME_MATCH))
    expected = [
        {"path": CANONICAL_GRANT_PATH, "present": False},
        {"path": "managed-executions/@uuid:2@/grant.json", "present": True},
    ]
    differing = sum(1 for recorded in recordings if recorded != expected)
    assert not differing, f"{differing} of 8 recordings differ from the canonical captures"


def _fake_run(monkeypatch: pytest.MonkeyPatch, daemon: Any, edges: list[Any]) -> None:
    """Replace the run database and the isolated daemon; keep the edge each daemon was given."""

    @contextmanager
    def fake_database() -> Iterator[Any]:
        yield SimpleNamespace(name="gobby_harness_1_0123456789ab", url="", base_url="")

    @contextmanager
    def fake_daemon(run: object, *, run_root: Path, **options: Any) -> Iterator[Any]:
        edges.append(options.get("edge"))
        yield daemon

    monkeypatch.setattr(recorder_v3, "open_run_database", fake_database)
    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", fake_daemon)
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda registry, daemon, run: None)


def test_grant_file_leaves_are_registered_before_a_replay_compares(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home, operator = _run_home(tmp_path)
    written: list[dict[str, str]] = []
    _scripted_pool(monkeypatch, _grant_writer(home, written))
    daemon = _RunDaemon(home, operator)
    method, path = GRANT_ROUTE
    template = _template("pilot_input_probe_grant_replay", method, path, {"probe": True})
    recording = SecretRegistry()
    case = _observe(daemon, template, recording, tmp_path / "scratch")
    capture_grant_file(recording, home / GRANT_FILE, leaves=_leaves())
    committed = {**case, "response": recording.redact(case["response"])}
    _fake_run(monkeypatch, daemon, [])
    group = pilot_replay.GroupDaemon(
        FAMILY, FAMILY, {"startup": {}}, tmp_path / "group", edge=_Edge(tmp_path / "edge")
    )
    refusal: str | None = None
    try:
        pilot_replay.replay_case(committed, daemon=group)
    except pilot_replay.ReplayMismatchError as error:
        refusal = type(error).__name__
    finally:
        group.close()
    fresh = len(written) == 2 and written[0] != written[1]
    assert fresh, "the scripted daemon did not write a fresh grant file for the replay"
    assert refusal is None, f"the replay does not register the fresh grant file leaves: {refusal}"


# The provider edge in family mode.


@dataclass
class _Edge:
    """A provider edge that counts its lifecycle; it serves no host."""

    root: Path
    started: int = 0
    stopped: int = 0

    def start(self) -> None:
        self.started += 1

    def stop(self) -> None:
        self.stopped += 1

    def clear(self) -> None:
        return None

    def hits(self) -> list[dict[str, Any]]:
        return []


def _edge_factory(created: list[_Edge]) -> Callable[[Path], _Edge]:
    def build(root: Path) -> _Edge:
        edge = _Edge(root)
        created.append(edge)
        return edge

    return build


FIRST, SECOND = (f"{FAMILY}_{part}" for part in ("first", "second"))
MANIFEST: dict[str, Any] = {
    "schema_version": 3,
    "cases": [f"{FIRST}.json", f"{SECOND}.json"],
    "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
    "shared_families": [FAMILY],
    "groups": {FAMILY: {"second": {}}},
}


def _probe_templates() -> list[dict[str, Any]]:
    first = _template(FIRST, "GET", "/api/auth/status")
    second = {**_template(SECOND, "GET", "/api/auth/status"), "group": "second"}
    return [first, second]


def _write_corpus(root: Path) -> Path:
    (root / "templates").mkdir(parents=True)
    for template in _probe_templates():
        (root / "templates" / f"{template['name']}.json").write_text(json.dumps(template))
    (root / "manifest.json").write_text(json.dumps(MANIFEST))
    return root


def test_family_recorder_passes_its_edge_to_each_group_daemon_and_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    edge = _Edge(tmp_path / "edge")
    daemons: list[Any] = []
    cases: list[Any] = []
    _fake_run(monkeypatch, _RunDaemon(tmp_path / "home", "unused"), daemons)

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    def fake_record(
        run: object, daemon: object, template: Mapping[str, Any], **options: Any
    ) -> Any:
        cases.append(options.get("edge"))
        return dict(template)

    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "record_template", fake_record)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: HEAD)
    pilot_replay.record_family(
        FAMILY,
        corpus_dir=_write_corpus(tmp_path / "corpus"),
        scratch=tmp_path / "scratch",
        real_home=tmp_path / "home",
        edge=edge,
    )
    to_daemons = daemons == [edge, edge]
    assert to_daemons, "a group daemon of the family recording is started without the edge"
    to_cases = cases == [edge, edge]
    assert to_cases, "a case of the family recording is recorded without the edge"


def test_family_writer_forwards_its_edge_to_the_family_recorder(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    edge = _Edge(tmp_path / "edge")
    given: list[Any] = []

    def fake(family: str, **options: Any) -> pilot_replay.FamilyRecording:
        given.append(options.get("edge"))
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(pilot_replay, "record_family", fake)
    pilot_replay.record_family_to(
        FAMILY,
        out=tmp_path / "out",
        corpus_dir=tmp_path / "corpus",
        scratch=tmp_path / "scratch",
        edge=edge,
    )
    forwarded = given == [edge]
    assert forwarded, "the family writer does not pass its edge to the family recorder"


def test_family_mode_records_through_a_started_edge(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    created: list[_Edge] = []
    live: list[bool] = []

    def fake(family: str, **options: Any) -> pilot_replay.FamilyRecording:
        edge = options.get("edge")
        live.append(isinstance(edge, _Edge) and edge.started == 1 and edge.stopped == 0)
        return pilot_replay.FamilyRecording()

    monkeypatch.setattr(recorder_v3, "FakeEdge", _edge_factory(created))
    monkeypatch.setattr(pilot_replay, "record_family_to", fake)
    monkeypatch.setattr(tempfile, "mkdtemp", lambda **_: str(tmp_path / "scratch"))
    assert recorder_v3.main(["--family", FAMILY, "--out", str(tmp_path / "out")]) == 0
    started = live == [True]
    assert started, "family mode does not record through a started provider edge"
    stopped = len(created) == 1 and created[0].stopped == 1
    assert stopped, "family mode does not stop the provider edge it started"


def test_group_daemon_passes_its_edge_to_the_daemon_and_each_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    edge = _Edge(tmp_path / "edge")
    daemons: list[Any] = []
    cases: list[Any] = []
    _fake_run(monkeypatch, _RunDaemon(tmp_path / "home", "unused"), daemons)

    def fake_observe(
        run: object, daemon: object, case: Mapping[str, Any], **options: Any
    ) -> tuple[dict[str, Any], tuple[str, ...]]:
        cases.append(options.get("edge"))
        return dict(case), ()

    monkeypatch.setattr(recorder_v3, "observe_template", fake_observe)
    group = pilot_replay.GroupDaemon(FAMILY, FAMILY, MANIFEST, tmp_path / "group", edge=edge)
    try:
        group.run_case(_probe_templates()[0])
    finally:
        group.close()
    to_daemon = daemons == [edge]
    assert to_daemon, "the replay group daemon is started without its edge"
    to_case = cases == [edge]
    assert to_case, "a replayed case runs without the group daemon's edge"


def test_replay_groups_start_one_edge_for_every_group_daemon(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    created: list[_Edge] = []
    given: list[Any] = []

    class _Group:
        def __init__(
            self,
            group: str,
            family: str,
            manifest: Mapping[str, Any],
            run_root: Path,
            **options: Any,
        ) -> None:
            given.append(options.get("edge"))

        def close(self) -> None:
            return None

    monkeypatch.setattr(pilot_replay, "FakeEdge", _edge_factory(created))
    monkeypatch.setattr(pilot_replay, "GroupDaemon", _Group)
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda directory: MANIFEST)
    groups = pilot_replay.ReplayGroups((FAMILY,), scratch=tmp_path / "replay")
    for template in _probe_templates():
        groups.daemon_for(template)
    groups.close()
    one_edge = len(created) == 1 and given == [created[0], created[0]]
    assert one_edge, "the replay groups do not give one provider edge to every group daemon"
    lifecycle = created[0].started == 1 and created[0].stopped == 1
    assert lifecycle, "the replay groups do not start the edge once and stop it at close"


class _GroupStartFailed(RuntimeError):
    """The synthetic failure of a group daemon's start."""


def test_a_failed_group_start_leaves_the_next_group_a_fresh_run_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    roots: list[Path] = []
    left_behind: list[list[str]] = []

    class _Group:
        def __init__(
            self,
            group: str,
            family: str,
            manifest: Mapping[str, Any],
            run_root: Path,
            **options: Any,
        ) -> None:
            left_behind.append(sorted(entry.name for entry in run_root.glob("**/*")))
            roots.append(run_root)
            if len(roots) == 1:
                stub = run_root / recorder_v3_isolation.PATH_BIN_NAME / "synthetic-stub"
                stub.parent.mkdir(parents=True)
                stub.write_text("#!/bin/sh\nexit 0\n")
                stub.chmod(0o755)
                raise _GroupStartFailed("the synthetic group start failed")

        def close(self) -> None:
            return None

    monkeypatch.setattr(pilot_replay, "FakeEdge", _edge_factory([]))
    monkeypatch.setattr(pilot_replay, "GroupDaemon", _Group)
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda directory: MANIFEST)
    groups = pilot_replay.ReplayGroups((FAMILY,), scratch=tmp_path / "replay")
    first, second = _probe_templates()
    failed = False
    try:
        groups.daemon_for(first)
    except _GroupStartFailed:
        failed = True
    try:
        groups.daemon_for(second)
    finally:
        groups.close()
    assert failed, "the first group's start did not fail as the fake scripted it"
    started_twice = len(roots) == 2
    assert started_twice, "the second group daemon was not started"
    distinct = roots[0] != roots[1]
    assert distinct, "the next group reuses the run root of the group whose start failed"
    fresh = left_behind[1] == []
    assert fresh, "the next group's run root holds what the failed start left behind"


def test_a_path_bin_holding_a_foreign_entry_is_refused(tmp_path: Path) -> None:
    run_root = tmp_path / "run"
    home = run_root / recorder_v3_isolation.HOME_NAME
    home.mkdir(parents=True)
    recorder_v3_isolation.isolated_daemon_env(home)
    stub = run_root / recorder_v3_isolation.PATH_BIN_NAME / "synthetic-stub"
    stub.write_text("#!/bin/sh\nexit 0\n")
    stub.chmod(0o755)
    refusal: str | None = None
    try:
        recorder_v3_isolation.isolated_daemon_env(home)
    except recorder_v3_isolation.PathBinReusedError as error:
        refusal = str(error)
    refused = refusal is not None
    assert refused, "a path-bin holding an entry the run did not link is accepted"
    named = refusal is not None and "synthetic-stub" in refusal
    assert named, "the path-bin refusal does not name the foreign entry"


def test_a_path_bin_keeps_this_starts_declared_stub(tmp_path: Path) -> None:
    home = tmp_path / recorder_v3_isolation.HOME_NAME
    path_bin = tmp_path / recorder_v3_isolation.PATH_BIN_NAME
    path_bin.mkdir()
    stub = path_bin / "synthetic-stub"
    script = "#!/bin/sh\nexit 0\n"
    stub.write_text(script)
    stub.chmod(0o755)

    env = recorder_v3_isolation.isolated_daemon_env(
        home, path_bin_entries=(stub.name, "not-created")
    )

    assert env["PATH"].split(os.pathsep)[0] == str(path_bin)
    assert stub.read_text() == script
    assert os.access(stub, os.X_OK)


def test_a_declared_path_bin_entry_cannot_shadow_a_linked_tool(tmp_path: Path) -> None:
    path_bin = tmp_path / recorder_v3_isolation.PATH_BIN_NAME
    path_bin.mkdir()
    shadow = path_bin / "python3"
    shadow.write_text("#!/bin/sh\nexit 0\n")
    shadow.chmod(0o755)

    with pytest.raises(recorder_v3_isolation.PathBinReusedError, match="already holds python3"):
        recorder_v3_isolation.isolated_daemon_env(
            tmp_path / recorder_v3_isolation.HOME_NAME, path_bin_entries=(shadow.name,)
        )


# The websocket readiness wait after HTTP health is one named bound that outlasts host load.

MIN_WEBSOCKET_READY_SECONDS = 60.0
WEBSOCKET_BOUND_SENTINEL = 123.0
STAND_IN_COMMAND = [sys.executable, "-c", "import time; time.sleep(60)"]


def _websocket_wait_bounds(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> list[float | None]:
    """Start the isolated daemon on a sleeping stand-in; return each websocket wait's bound."""
    bounds: list[float | None] = []

    def probe(port: int, home: Path, timeout: float | None = None) -> str | None:
        bounds.append(timeout)
        return None

    monkeypatch.setattr(e2e, "native_daemon_command", lambda _env, _backend: STAND_IN_COMMAND)
    monkeypatch.setattr(e2e, "wait_for_daemon_health", lambda *_a, **_k: None)
    monkeypatch.setattr(e2e, "probe_daemon_websocket", probe)
    monkeypatch.setattr(recorder_v3_isolation, "await_startup_notice", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_restart_recovery", lambda *_a, **_k: None)
    project = tmp_path / "project"
    project.mkdir()
    config = tmp_path / recorder_v3_isolation.HOME_NAME / "config.yaml"
    env = {"PATH": os.pathsep.join(recorder_v3_isolation.SYSTEM_PATH_DIRS)}
    with recorder_v3_isolation.start_isolated_daemon(project, (config, 1, 2), env=env):
        pass
    return bounds


def test_the_websocket_readiness_wait_is_bounded_at_least_a_minute(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bounds = _websocket_wait_bounds(tmp_path, monkeypatch)
    long_enough = len(bounds) == 1 and (bounds[0] or 0.0) >= MIN_WEBSOCKET_READY_SECONDS
    assert long_enough, (
        f"the websocket readiness waits were bounded at {bounds} s, not one wait of at least "
        f"{MIN_WEBSOCKET_READY_SECONDS:.0f} s"
    )


def test_the_websocket_readiness_wait_uses_the_named_bound(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(
        recorder_v3_isolation, "WEBSOCKET_READY_TIMEOUT_SECONDS", WEBSOCKET_BOUND_SENTINEL
    )
    bounds = _websocket_wait_bounds(tmp_path, monkeypatch)
    named = bounds == [WEBSOCKET_BOUND_SENTINEL]
    assert named, (
        f"the websocket readiness waits were bounded at {bounds} s, not the named "
        f"WEBSOCKET_READY_TIMEOUT_SECONDS ({WEBSOCKET_BOUND_SENTINEL} s)"
    )


# A daemon whose picked port another process takes before the bind is started again from the
# top, in a fresh run database and run root on freshly picked ports; any other early exit fails
# the start as it is.

ADDRESS_IN_USE_ERROR_LOG = (
    "gdaemon serve: fd soft limit 1048576 -> 1048576\n"
    "Error: failed to bind localhost:32783\n"
    "\n"
    "Caused by:\n"
    "    Address already in use (os error 48)\n"
)
OTHER_EXIT_ERROR_LOG = (
    "gdaemon serve: fd soft limit 1048576 -> 1048576\n"
    "Error: the hub database refused the connection\n"
)
MAX_PORT_BIND_STARTS = 3
SCRIPTED_EXIT_PORT = 32783
FAILED_START_WRITE = "synthetic write of the start that lost its port"


def _early_exit(port: int, error_log: str) -> e2e.DaemonHealthTimeoutError:
    """The health wait's failure for a daemon that exited(1) with ``error_log`` before health."""
    return e2e.DaemonHealthTimeoutError(
        port=port,
        elapsed_seconds=4.0,
        reason="daemon process exited",
        attempts=10,
        connect_refused=10,
        timed_out=0,
        transport_errors=0,
        last_status_code=None,
        process_status="exited(1)",
        log_tail="<daemon log is empty>",
        error_log_tail=error_log,
        mcp_log_tail="<mcp log is empty>",
        backend_state=None,
        thread_stack_tail="<unavailable>",
        task_stack_tail="<unavailable>",
        startup_timing_tail="<empty>",
    )


@dataclass
class _ScriptedStart:
    """A daemon start whose attempts exit with the scripted error logs in turn, then serve."""

    exits: tuple[str, ...]
    attempts: int = 0

    def start(self) -> AbstractContextManager[str]:
        @contextmanager
        def started() -> Iterator[str]:
            index = self.attempts
            self.attempts += 1
            if index < len(self.exits):
                raise _early_exit(SCRIPTED_EXIT_PORT, self.exits[index])
            yield f"served-{index}"

        return started()


def _start_through_the_retry(
    start: _ScriptedStart,
) -> tuple[str | None, e2e.DaemonHealthTimeoutError | None]:
    """Start through the port retry; return what started or what failed."""
    served: str | None = None
    failure: e2e.DaemonHealthTimeoutError | None = None
    try:
        with recorder_daemon_v3.started_on_fresh_ports(start.start) as daemon:
            served = daemon
    except e2e.DaemonHealthTimeoutError as error:
        failure = error
    return served, failure


def test_a_start_that_exits_on_an_address_in_use_bind_is_started_again() -> None:
    start = _ScriptedStart(exits=(ADDRESS_IN_USE_ERROR_LOG,))
    served, failure = _start_through_the_retry(start)
    again = start.attempts == 2
    assert again, f"the start ran {start.attempts} time(s), not once and then once again"
    assert failure is None, "the address-in-use exit failed the start instead of a new start"
    assert served == "served-1", "the retry did not yield the second start's daemon"


def test_a_start_that_exits_with_any_other_error_is_not_started_again() -> None:
    start = _ScriptedStart(exits=(OTHER_EXIT_ERROR_LOG,))
    served, failure = _start_through_the_retry(start)
    once = start.attempts == 1
    assert once, f"the start ran {start.attempts} time(s), not once"
    raised = failure is not None and failure.error_log_tail == OTHER_EXIT_ERROR_LOG
    assert raised, "the other early exit did not fail the start with its own error"
    assert served is None, "a start whose daemon exited yielded a daemon"


def test_a_start_whose_ports_stay_taken_is_started_at_most_three_times() -> None:
    start = _ScriptedStart(exits=(ADDRESS_IN_USE_ERROR_LOG,) * (MAX_PORT_BIND_STARTS + 1))
    served, failure = _start_through_the_retry(start)
    bounded = start.attempts == MAX_PORT_BIND_STARTS
    assert bounded, f"the start ran {start.attempts} times, not {MAX_PORT_BIND_STARTS}"
    raised = failure is not None and failure.error_log_tail == ADDRESS_IN_USE_ERROR_LOG
    assert raised, "the last address-in-use exit did not fail the start"
    assert served is None, "a start whose every attempt exited yielded a daemon"


def test_a_retry_allowed_no_attempt_is_refused_before_any_start() -> None:
    start = _ScriptedStart(exits=())
    refusal: str | None = None
    try:
        with recorder_daemon_v3.started_on_fresh_ports(start.start, attempts=0):
            pass
    except ValueError as error:
        refusal = str(error)
    refused = refusal is not None and "at least one" in refusal
    assert refused, f"a retry allowed no attempt was not refused as needing one: {refusal}"
    assert start.attempts == 0, "a retry allowed no attempt still started the daemon"


def _own_run_start(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, start: _ScriptedStart
) -> tuple[list[str], tuple[str, object] | None, e2e.DaemonHealthTimeoutError | None]:
    """Start an own-run daemon on scripted starts; return the run events and the outcome."""
    events: list[str] = []

    @contextmanager
    def counted_run(**_: Any) -> Iterator[Any]:
        name = f"run-{sum(event.startswith('open') for event in events) + 1}"
        events.append(f"open {name}")
        try:
            yield SimpleNamespace(
                name=name, url=f"postgresql://synthetic/{name}", base_url="postgresql://synthetic"
            )
        finally:
            events.append(f"drop {name}")

    @contextmanager
    def scripted_daemon(*, database_url: str, **_: Any) -> Iterator[str]:
        events.append(f"start on {database_url.rsplit('/', 1)[-1]}")
        with start.start() as daemon:
            yield daemon

    monkeypatch.setattr(recorder_v3, "open_run_database", counted_run)
    monkeypatch.setattr(recorder_daemon_v3, "recorder_daemon", scripted_daemon)
    # The scripted daemon never routes through the edge, so a counting stand-in serves.
    edge: Any = _Edge(tmp_path / "edge")
    started: tuple[str, object] | None = None
    failure: e2e.DaemonHealthTimeoutError | None = None
    try:
        with recorder_daemon_v3.own_run_daemon(edge=edge) as (run, daemon):
            started = (run.name, daemon)
    except e2e.DaemonHealthTimeoutError as error:
        failure = error
    return events, started, failure


def test_an_own_run_start_that_loses_its_port_starts_again_in_a_fresh_run_database(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    start = _ScriptedStart(exits=(ADDRESS_IN_USE_ERROR_LOG,))
    events, started, failure = _own_run_start(tmp_path, monkeypatch, start)
    expected = [
        *("open run-1", "start on run-1", "drop run-1"),
        *("open run-2", "start on run-2", "drop run-2"),
    ]
    assert events == expected, f"the own-run start ran as {events}"
    assert failure is None, "the address-in-use exit failed the own-run start"
    assert started == ("run-2", "served-1"), f"the own-run start yielded {started}"


def test_an_own_run_start_with_another_early_exit_is_not_started_again(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    start = _ScriptedStart(exits=(OTHER_EXIT_ERROR_LOG,))
    events, started, failure = _own_run_start(tmp_path, monkeypatch, start)
    once = events == ["open run-1", "start on run-1", "drop run-1"]
    assert once, f"the own-run start ran as {events}"
    raised = failure is not None and failure.error_log_tail == OTHER_EXIT_ERROR_LOG
    assert raised, "the other early exit did not fail the own-run start with its own error"
    assert started is None, "an own-run start whose daemon exited yielded a daemon"


def test_a_replay_group_start_that_loses_its_port_starts_again_in_its_own_run_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    roots: list[Path] = []
    case_scratches: list[object] = []
    left_behind: list[list[str]] = []
    built: list[object] = []

    class _Group:
        def __init__(
            self,
            group: str,
            family: str,
            manifest: Mapping[str, Any],
            run_root: Path,
            **options: Any,
        ) -> None:
            left_behind.append(sorted(entry.name for entry in run_root.glob("**/*")))
            roots.append(run_root)
            case_scratches.append(options.get("scratch"))
            if len(roots) == 1:
                run_root.mkdir(parents=True)
                (run_root / "synthetic-leftover").write_text("left by the failed start\n")
                raise _early_exit(SCRIPTED_EXIT_PORT, ADDRESS_IN_USE_ERROR_LOG)
            built.append(self)

        def close(self) -> None:
            return None

    monkeypatch.setattr(pilot_replay, "FakeEdge", _edge_factory([]))
    monkeypatch.setattr(pilot_replay, "GroupDaemon", _Group)
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda directory: MANIFEST)
    scratch = tmp_path / "replay"
    groups = pilot_replay.ReplayGroups((FAMILY,), scratch=scratch)
    daemon: object | None = None
    failure: e2e.DaemonHealthTimeoutError | None = None
    try:
        daemon = groups.daemon_for(_probe_templates()[0])
        groups.daemon_for(_probe_templates()[1])
    except e2e.DaemonHealthTimeoutError as error:
        failure = error
    finally:
        groups.close()
    assert failure is None, "the address-in-use exit failed the replay group start"
    # The family project is the run root, and a CLI answer names its directory (a worktree
    # path does), so a start made again keeps the group's name and only its parent is fresh.
    expected = [scratch / "start-0" / "group-0", scratch / "start-1" / "group-0"]
    expected.append(scratch / "start-2" / "group-1")
    assert roots == expected, f"the replay group starts ran in {roots}, not {expected}"
    # Every group's cases share the replay's scratch, as the family recorder gives them one.
    one_scratch = case_scratches == [scratch] * len(expected)
    assert one_scratch, f"the replay group starts gave their cases {case_scratches}"
    assert left_behind[1] == [], "the second start's run root holds the failed start's files"
    assert built and daemon is built[0], "the replay groups did not keep the second start"


def test_a_family_group_start_that_loses_its_port_records_in_a_fresh_run_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    roots: list[Path] = []
    databases: list[str] = []
    recorded: list[str] = []
    daemon = _RunDaemon(tmp_path / "home", "unused")

    @contextmanager
    def counted_database() -> Iterator[Any]:
        databases.append("opened")
        yield SimpleNamespace(name="gobby_harness_1_0123456789ab", url="", base_url="")

    @contextmanager
    def scripted_daemon(run: object, *, run_root: Path, **options: Any) -> Iterator[Any]:
        roots.append(run_root)
        if len(roots) == 1:
            log = recorder_v3_isolation.daemon_write_log(run_root)
            log.parent.mkdir(parents=True, exist_ok=True)
            log.write_text(json.dumps(FAILED_START_WRITE) + "\n")
            raise _early_exit(SCRIPTED_EXIT_PORT, ADDRESS_IN_USE_ERROR_LOG)
        yield daemon

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    def fake_record(
        run: object, daemon: object, template: Mapping[str, Any], **options: Any
    ) -> Any:
        recorded.append(str(template["name"]))
        return dict(template)

    monkeypatch.setattr(recorder_v3, "open_run_database", counted_database)
    monkeypatch.setattr(recorder_v3_isolation, "isolated_recorder_daemon", scripted_daemon)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "record_template", fake_record)
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda registry, daemon, run: None)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: HEAD)
    scratch = tmp_path / "scratch"
    recording = pilot_replay.record_family(
        FAMILY,
        corpus_dir=_write_corpus(tmp_path / "corpus"),
        scratch=scratch,
        real_home=tmp_path / "home",
        edge=_Edge(tmp_path / "edge"),
    )
    # The retried first group keeps its name in a fresh parent, as the replay names it.
    expected = [scratch / "start-0" / "group-0", scratch / "start-1" / "group-0"]
    expected.append(scratch / "start-2" / "group-1")
    assert roots == expected, f"the family recording started its group daemons in {roots}"
    fresh_runs = len(databases) == 3
    assert fresh_runs, f"the family recording opened {len(databases)} run databases, not 3"
    assert recorded == [FIRST, SECOND], f"the family recording recorded {recorded}"
    kept = FAILED_START_WRITE in recording.daemon_writes
    assert kept, "the failed start's daemon writes are missing from the recording's audit"


@dataclass
class _PortLog:
    """The port pairs the picker returned and the pairs each daemon start was given, in order."""

    picks: list[tuple[int, int]] = field(default_factory=list)
    launches: list[tuple[int, int]] = field(default_factory=list)


def _launch_below_the_pick(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> _PortLog:
    """Run the isolated daemon's own start with every step below the port pick replaced.

    The picker in place is wrapped, not replaced, so each pick it makes is recorded. The first
    daemon start exits on an address-in-use bind of the ports it was given; later starts serve.
    """
    log = _PortLog()
    pick = recorder_daemon_v3._free_port_pair

    def recorded_pick() -> tuple[int, int]:
        pair = pick()
        log.picks.append(pair)
        return pair

    @contextmanager
    def scripted_launch(root: Path, ports: tuple[Path, int, int], **options: Any) -> Iterator[Any]:
        _config, http_port, ws_port = ports
        log.launches.append((http_port, ws_port))
        if len(log.launches) == 1:
            raise _early_exit(http_port, ADDRESS_IN_USE_ERROR_LOG)
        yield SimpleNamespace(http_url=f"http://127.0.0.1:{http_port}", ws_port=ws_port, pid=0)

    class _UnusedDatabase:
        def __init__(self, url: str) -> None:
            self.url = url

        def close(self) -> None:
            return None

    def socket_dir() -> Path:
        directory = tmp_path / f"sockets-{len(log.picks)}"
        directory.mkdir(parents=True)
        return directory

    def nothing(*args: Any, **options: Any) -> None:
        return None

    temporary = tmp_path / "temporary"
    temporary.mkdir()
    monkeypatch.setattr(tempfile, "tempdir", str(temporary))
    monkeypatch.setattr(recorder_daemon_v3, "_free_port_pair", recorded_pick)
    monkeypatch.setattr(recorder_daemon_v3, "start_isolated_daemon", scripted_launch)
    monkeypatch.setattr(recorder_daemon_v3, "worktree_override_accepted", lambda base_url: True)
    monkeypatch.setattr(recorder_daemon_v3, "PostgresHubDatabase", _UnusedDatabase)
    monkeypatch.setattr(recorder_daemon_v3, "hash_password", lambda password: "synthetic-hash")
    for step in (
        "prebuild_native_bin",
        "_apply_schema",
        "_seed_rows",
        "ensure_local_api_key",
        "read_managed_signing_key",
    ):
        monkeypatch.setattr(recorder_daemon_v3, step, nothing)
    seeded: dict[str, str | None] = {}

    def seed(_database: Any, _root: Path, _sockets: Path, *, vectors_url: str | None) -> None:
        seeded["vectors_url"] = vectors_url

    # The run database is a stand-in, so the effective vector URL is the one the seed wrote.
    monkeypatch.setattr(recorder_daemon_v3, "seed_runtime_config", seed)
    monkeypatch.setattr(
        recorder_daemon_v3, "effective_vector_url", lambda _db: seeded["vectors_url"]
    )
    monkeypatch.setattr(recorder_daemon_v3, "apply_run_startup", lambda _entry, **_options: ())
    monkeypatch.setattr(recorder_daemon_v3, "provider_edge_variables", lambda edge: {})
    monkeypatch.setattr(recorder_daemon_v3, "isolated_daemon_env", lambda home, **options: {})
    monkeypatch.setattr(recorder_daemon_v3, "daemon_variables", lambda startup: {})
    monkeypatch.setattr("tests.e2e.conftest.create_host_socket_dir", socket_dir)
    monkeypatch.setattr("tests.e2e.conftest.build_e2e_project", nothing)
    monkeypatch.setattr("tests.contracts.pilot_teardown.stop_run_hosts", nothing)
    return log


def _assert_the_second_start_got_a_fresh_pair(log: _PortLog) -> None:
    started_twice = len(log.launches) == 2
    assert started_twice, f"the daemon was started on {log.launches}, not twice"
    picked_again = len(log.picks) == 2
    assert picked_again, f"the picker returned {log.picks} for two starts, not two pairs"
    fresh = log.launches == log.picks and log.picks[1] != log.picks[0]
    assert fresh, (
        f"the retried start was given {log.launches[1]} after the start on "
        f"{log.launches[0]}, not the pair picked after it from {log.picks}"
    )


@contextmanager
def _synthetic_run(**_: Any) -> Iterator[Any]:
    yield SimpleNamespace(
        name="gobby_harness_1_0123456789ab",
        url="postgresql://synthetic/run",
        base_url="postgresql://synthetic",
    )


def test_isolated_daemon_forwards_path_bin_entries(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _launch_below_the_pick(monkeypatch, tmp_path)
    monkeypatch.setattr(recorder_daemon_v3, "_free_port_pair", lambda: (18080, 18081))
    entries = ("synthetic-first", "synthetic-second")
    received: list[object] = []

    def capture_env(home: Path, **options: Any) -> dict[str, str]:
        received.append(options.get("path_bin_entries"))
        raise RuntimeError("synthetic environment probe finished")

    monkeypatch.setattr(recorder_daemon_v3, "isolated_daemon_env", capture_env)
    edge: Any = _Edge(tmp_path / "edge")
    with pytest.raises(RuntimeError, match="synthetic environment probe finished"):
        with recorder_daemon_v3.isolated_daemon(
            "postgresql://synthetic/run",
            "postgresql://synthetic",
            None,
            edge,
            run_root=tmp_path / "run",
            path_bin_entries=entries,
        ):
            pytest.fail("the environment probe should stop before launch")
    assert len(received) == 1
    assert received[0] is entries


def test_isolated_daemon_builds_its_project_on_main(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _launch_below_the_pick(monkeypatch, tmp_path)
    received: list[dict[str, Any]] = []

    def capture_project(project_dir: Path, **options: Any) -> None:
        received.append(options)
        raise RuntimeError("synthetic project probe finished")

    monkeypatch.setattr("tests.e2e.conftest.build_e2e_project", capture_project)
    edge: Any = _Edge(tmp_path / "edge")
    with pytest.raises(RuntimeError, match="synthetic project probe finished"):
        with recorder_daemon_v3.isolated_daemon(
            "postgresql://synthetic/run",
            "postgresql://synthetic",
            None,
            edge,
            run_root=tmp_path / "run",
        ):
            pytest.fail("the project probe should stop before launch")
    assert received == [{"initial_branch": "main"}], (
        f"the isolated daemon project does not pin its initial branch: {received}"
    )


def test_an_own_run_start_that_loses_its_port_starts_again_on_a_freshly_picked_pair(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    log = _launch_below_the_pick(monkeypatch, tmp_path)
    monkeypatch.setattr(recorder_v3, "open_run_database", _synthetic_run)
    # The scripted start never routes through the edge, so a counting stand-in serves.
    edge: Any = _Edge(tmp_path / "edge")
    with recorder_daemon_v3.own_run_daemon(edge=edge) as (_run, daemon):
        served_port = daemon.ws_port
    _assert_the_second_start_got_a_fresh_pair(log)
    assert served_port == log.launches[1][1], "the own-run start did not yield the second start"


def test_a_replay_group_start_that_loses_its_port_starts_again_on_a_freshly_picked_pair(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    log = _launch_below_the_pick(monkeypatch, tmp_path)
    monkeypatch.setattr(recorder_v3, "open_run_database", _synthetic_run)
    monkeypatch.setattr(pilot_replay, "FakeEdge", _edge_factory([]))
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda registry, daemon, run: None)
    monkeypatch.setattr(corpus_v3, "load_manifest", lambda directory: MANIFEST)
    groups = pilot_replay.ReplayGroups((FAMILY,), scratch=tmp_path / "replay")
    try:
        daemon = groups.daemon_for(_probe_templates()[0])
        served_port = daemon.daemon.ws_port if isinstance(daemon, pilot_replay.GroupDaemon) else 0
    finally:
        groups.close()
    _assert_the_second_start_got_a_fresh_pair(log)
    assert served_port == log.launches[1][1], "the replay group did not keep the second start"


# A missing provider edge is refused before anything starts.

EDGE_OMISSIONS = pytest.mark.parametrize(
    "omission", [{}, {"edge": None}], ids=["edge_omitted", "edge_none"]
)


def _edge_refusal(error: BaseException) -> str | None:
    """The refusal text when ``error`` is the missing-edge refusal, else None."""
    if isinstance(error, recorder_v3_isolation.ProviderEdgeMissingError):
        text = str(error)
        return text if "provider edge" in text else None
    return None


@EDGE_OMISSIONS
def test_family_recording_without_a_provider_edge_starts_nothing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, omission: dict[str, Any]
) -> None:
    daemons: list[Any] = []
    databases: list[str] = []
    recorded: list[str] = []
    _fake_run(monkeypatch, _RunDaemon(tmp_path / "home", "unused"), daemons)

    @contextmanager
    def counted_database() -> Iterator[Any]:
        databases.append("opened")
        yield SimpleNamespace(name="gobby_harness_1_0123456789ab", url="", base_url="")

    @contextmanager
    def no_audit(home: Path, log: Path) -> Iterator[None]:
        yield None

    def fake_record(
        run: object, daemon: object, template: Mapping[str, Any], **options: Any
    ) -> Any:
        recorded.append(str(template["name"]))
        return dict(template)

    monkeypatch.setattr(recorder_v3, "open_run_database", counted_database)
    monkeypatch.setattr(recorder_v3_isolation, "observed_writes", no_audit)
    monkeypatch.setattr(recorder_v3, "record_template", fake_record)
    monkeypatch.setattr(pilot_replay, "_recording_head", lambda: HEAD)
    refusal: str | None = None
    try:
        pilot_replay.record_family(
            FAMILY,
            corpus_dir=_write_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            real_home=tmp_path / "home",
            **omission,
        )
    except Exception as error:
        refusal = _edge_refusal(error)
    assert refusal is not None, "a family recording without a provider edge is not refused"
    nothing = daemons == [] and databases == [] and recorded == []
    assert nothing, "a refused family recording started a run database, daemon or case"


@EDGE_OMISSIONS
def test_recorder_daemon_without_a_provider_edge_is_refused(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, omission: dict[str, Any]
) -> None:
    from tests.contracts import recorder_daemon_v3

    started: list[Any] = []
    launched: list[Any] = []

    @contextmanager
    def fake_launch(*args: Any, **options: Any) -> Iterator[Any]:
        started.append(options.get("run_root"))
        yield SimpleNamespace(pid=0)

    class _CountedPopen:
        def __init__(self, *args: Any, **options: Any) -> None:
            launched.append("process")
            raise OSError("no process is started by this test")

    monkeypatch.setattr(recorder_daemon_v3, "isolated_daemon", fake_launch)
    monkeypatch.setattr(subprocess, "Popen", _CountedPopen)
    run = recorder_v3.RunDatabase(name="gobby_harness_1_0123456789ab", url="", base_url="")
    refusal: str | None = None
    try:
        with recorder_v3_isolation.isolated_recorder_daemon(
            run, run_root=tmp_path / "run", **omission
        ):
            pass
    except Exception as error:
        refusal = _edge_refusal(error)
    assert refusal is not None, "a recorder daemon without a provider edge is not refused"
    nothing = started == [] and launched == []
    assert nothing, "a refused recorder daemon reached the launcher or started a process"


def _counted_launcher(monkeypatch: pytest.MonkeyPatch, started: list[str]) -> None:
    """Replace the isolated daemon launcher with one that records each start it is asked for."""
    from tests.contracts import recorder_daemon_v3

    @contextmanager
    def fake_launch(*args: Any, **options: Any) -> Iterator[Any]:
        started.append("daemon")
        yield SimpleNamespace(pid=0, home=Path("unused"), operator_headers=dict)

    monkeypatch.setattr(recorder_daemon_v3, "isolated_daemon", fake_launch)


@EDGE_OMISSIONS
def test_plain_recorder_daemon_without_a_provider_edge_reaches_no_launcher(
    monkeypatch: pytest.MonkeyPatch, omission: dict[str, Any]
) -> None:
    from tests.contracts import recorder_daemon_v3

    started: list[str] = []
    _counted_launcher(monkeypatch, started)
    refusal: str | None = None
    try:
        with recorder_daemon_v3.recorder_daemon(base_url="", database_url="", **omission):
            pass
    except Exception as error:
        refusal = _edge_refusal(error)
    assert refusal is not None, "the plain recorder daemon without a provider edge is not refused"
    assert started == [], "a refused plain recorder daemon reached the launcher"


def test_isolated_daemon_without_a_provider_edge_prepares_nothing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from tests.contracts import recorder_daemon_v3

    prepared: list[str] = []

    def counted(step: str) -> Callable[..., Any]:
        def record(*args: Any, **options: Any) -> Any:
            prepared.append(step)
            raise OSError(f"{step} is not run by this test")

        return record

    monkeypatch.setattr(recorder_daemon_v3, "worktree_override_accepted", lambda base_url: True)
    monkeypatch.setattr("tests.e2e.conftest.create_host_socket_dir", counted("socket dir"))
    monkeypatch.setattr("tests.e2e.conftest.build_e2e_project", counted("project"))
    monkeypatch.setattr(recorder_daemon_v3, "start_isolated_daemon", counted("launch"))
    monkeypatch.setattr("tests.contracts.pilot_teardown.stop_run_hosts", counted("teardown"))
    monkeypatch.setattr(subprocess, "Popen", counted("process"))
    refusal: str | None = None
    try:
        with recorder_daemon_v3.isolated_daemon("", "", None, None, run_root=tmp_path / "run"):
            pass
    except Exception as error:
        refusal = _edge_refusal(error)
    assert refusal is not None, "the isolated daemon without a provider edge is not refused"
    assert prepared == [], f"a refused isolated daemon prepared or started: {prepared}"


@EDGE_OMISSIONS
def test_replay_group_daemon_without_a_provider_edge_opens_no_run_database(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, omission: dict[str, Any]
) -> None:
    databases: list[str] = []
    started: list[str] = []
    _counted_launcher(monkeypatch, started)

    @contextmanager
    def counted_database() -> Iterator[Any]:
        databases.append("opened")
        yield SimpleNamespace(name="gobby_harness_1_0123456789ab", url="", base_url="")

    monkeypatch.setattr(recorder_v3, "open_run_database", counted_database)
    monkeypatch.setattr(pilot_replay, "_seed_registry", lambda registry, daemon, run: None)
    refusal: str | None = None
    try:
        pilot_replay.GroupDaemon(FAMILY, FAMILY, MANIFEST, tmp_path / "group", **omission).close()
    except Exception as error:
        refusal = _edge_refusal(error)
    assert refusal is not None, "a replay group daemon without a provider edge is not refused"
    nothing = databases == [] and started == []
    assert nothing, "a refused replay group daemon opened a run database or started a daemon"


def test_own_run_recording_takes_no_default_provider_edge() -> None:
    parameter = inspect.signature(recorder_v3.record_in_own_run).parameters["edge"]
    required = parameter.default is inspect.Parameter.empty
    assert required, "a recording in its own run still defaults its provider edge"


def test_own_run_recording_without_a_provider_edge_opens_no_run_database(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    databases: list[str] = []
    started: list[str] = []
    recorded: list[str] = []
    _counted_launcher(monkeypatch, started)

    @contextmanager
    def counted_database() -> Iterator[Any]:
        databases.append("opened")
        yield SimpleNamespace(name="gobby_harness_1_0123456789ab", url="", base_url="")

    def fake_record(
        run: object, daemon: object, template: Mapping[str, Any], **options: Any
    ) -> Any:
        recorded.append(str(template["name"]))
        return dict(template)

    monkeypatch.setattr(recorder_v3, "open_run_database", counted_database)
    monkeypatch.setattr(recorder_v3, "record_template", fake_record)
    refusal: str | None = None
    try:
        recorder_v3.record_in_own_run(
            _probe_templates()[0], scratch=tmp_path / "scratch", edge=None
        )
    except Exception as error:
        refusal = _edge_refusal(error)
    assert refusal is not None, "a recording in its own run without a provider edge is not refused"
    nothing = databases == [] and started == [] and recorded == []
    assert nothing, (
        "a refused recording in its own run opened a run database, started a daemon or recorded"
        f" its case: databases={databases} started={started} recorded={recorded}"
    )


def _resolved_isolated_daemon_config(database: PostgresHubDatabase, tmp_path: Path) -> DaemonConfig:
    """The configuration the isolated daemon resolves at start from the run database it seeds.

    The resolution is the runner's: the stored config rows, then the bootstrap overlay from the
    home the harness writes.
    """
    from tests.contracts import recorder_daemon_v3

    project_root = tmp_path / "run"
    project_root.mkdir()
    socket_dir = tmp_path / "sockets"
    socket_dir.mkdir()
    config_path = recorder_daemon_v3._write_home(
        project_root / ".gobby-home",
        database_url=UNUSED_DATABASE_URL,
        http_port=47331,
        ws_port=47431,
    )
    recorder_daemon_v3.seed_runtime_config(database, project_root, socket_dir)
    repository = ConfigRepository(database)
    stored = repository.read()
    return bootstrap_overlaid_config(
        repository.runtime_candidate(dict(stored.overrides), stored.secret_bindings),
        load_bootstrap(str(config_path)),
    )


def test_isolated_daemon_resolved_config_spaces_session_expiry_passes_beyond_a_run(
    postgres_db: PostgresHubDatabase, tmp_path: Path
) -> None:
    config = _resolved_isolated_daemon_config(postgres_db, tmp_path)
    interval = config.session_lifecycle.expire_check_interval_minutes
    assert interval >= QUIET_RUN_BOUND_MINUTES, (
        "the isolated daemon resolves a session expiry interval that runs a pass during a run"
    )


def test_isolated_daemon_resolved_config_spaces_terminal_host_health_pings_beyond_a_run(
    postgres_db: PostgresHubDatabase, tmp_path: Path
) -> None:
    config = _resolved_isolated_daemon_config(postgres_db, tmp_path)
    interval = config.terminal_host.health_interval_seconds
    assert interval >= QUIET_RUN_BOUND_SECONDS, (
        "the isolated daemon resolves a terminal host health interval that pings during a run"
    )


def test_isolated_daemon_quiet_intervals_keep_the_config_revision(
    postgres_db: PostgresHubDatabase, tmp_path: Path
) -> None:
    _resolved_isolated_daemon_config(postgres_db, tmp_path)
    revision = ConfigRepository(postgres_db).current_revision()
    assert revision == 1, "the quiet intervals moved the config revision a recorded case reads"


def test_isolated_daemon_schema_step_runs_the_stable_gdaemon_copy(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from tests.contracts import recorder_daemon_v3

    artifact = tmp_path / "cargo-output" / "gdaemon"
    artifact.parent.mkdir()
    artifact.write_bytes(b"synthetic gdaemon build output")
    target = tmp_path / "target"
    ran: list[list[str]] = []

    def fake_build(repo_root: Path, env: Mapping[str, str], binary_name: str) -> Path:
        return artifact

    def fake_run(command: list[str], **options: Any) -> subprocess.CompletedProcess[str]:
        ran.append([str(part) for part in command])
        return subprocess.CompletedProcess(command, 0, stdout="", stderr="")

    monkeypatch.setenv("CARGO_TARGET_DIR", str(target))
    monkeypatch.setattr(gdaemon_binary, "_BUILT", {})
    monkeypatch.setattr(gdaemon_binary, "_STABLE", {})
    monkeypatch.setattr(gdaemon_binary, "_cargo_build_gdaemon", fake_build)
    monkeypatch.setattr(subprocess, "run", fake_run)
    recorder_daemon_v3._apply_schema(UNUSED_DATABASE_URL, tmp_path / "home")
    stable_dir = target / "debug" / gdaemon_binary.STABLE_COPY_DIR
    programs = [Path(command[0]) for command in ran]
    stable = len(programs) == 1 and programs[0].is_relative_to(stable_dir)
    assert stable, "the schema step did not run the stable gdaemon copy"
    assert ran[0][1:] == ["schema", "apply"], "the schema step did not run schema apply"


def test_replay_groups_close_daemons_concurrently(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from threading import Barrier

    overlap = Barrier(2, timeout=5)
    arrivals: list[int] = []

    def close() -> None:
        arrivals.append(overlap.wait())

    first = SimpleNamespace(close=close)
    second = SimpleNamespace(close=close)
    groups = pilot_replay.ReplayGroups((), scratch=tmp_path)
    monkeypatch.setattr(groups, "_daemons", {"first": first, "second": second})

    groups.close()

    assert sorted(arrivals) == [0, 1]


def test_replay_groups_close_every_daemon_and_reraise_the_first_error(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    closed: list[str] = []
    failure = RuntimeError("synthetic first close failure")

    def close_first() -> None:
        closed.append("first")
        raise failure

    def close_second() -> None:
        closed.append("second")
        raise RuntimeError("synthetic second close failure")

    groups = pilot_replay.ReplayGroups((), scratch=tmp_path)
    monkeypatch.setattr(
        groups,
        "_daemons",
        {
            "first": SimpleNamespace(close=close_first),
            "second": SimpleNamespace(close=close_second),
        },
    )
    monkeypatch.setattr(groups, "_edge", SimpleNamespace(stop=lambda: closed.append("edge")))

    with pytest.raises(RuntimeError) as error:
        groups.close()

    assert error.value is failure
    assert sorted(closed[:-1]) == ["first", "second"]
    assert closed[-1] == "edge"


def test_own_daemon_startup_applies_case_sql_only_to_its_daemon() -> None:
    family_startup = {"sql": ["family.sql"]}
    manifest = {
        "shared_families": [FAMILY],
        "startup": {FAMILY: family_startup},
        "groups": {FAMILY: {"isolated_probe": {"sql": ["case.sql"]}}},
    }
    case = {"family": FAMILY, "name": "isolated_probe", "daemon": "own"}
    group = pilot_replay.group_key(case, manifest)

    assert pilot_replay.group_startup(group, FAMILY, manifest) == {
        "sql": ["family.sql", "case.sql"]
    }
    assert pilot_replay.group_startup("own:other_probe", FAMILY, manifest) == family_startup
    assert pilot_replay.group_startup(FAMILY, FAMILY, manifest) == family_startup


@pytest.mark.parametrize("picks", [(30683, 30783, 31000), (30783, 30683, 31000)])
def test_free_port_pair_never_puts_one_public_port_on_the_others_backend(
    monkeypatch: pytest.MonkeyPatch, picks: tuple[int, int, int]
) -> None:
    """A pick exactly the backend offset from another is refused.

    Behind the front door the worker binds each public port plus the offset, so a websocket
    port at the daemon port plus the offset puts the front door's listener on the worker's HTTP
    port (run 3: daemon 30683, websocket 30783, worker bind Errno 48 on 30783).
    """
    offered = iter(picks)
    monkeypatch.setattr("tests.e2e.conftest.find_free_port", lambda: next(offered))
    monkeypatch.setattr(recorder_daemon_v3, "_backend_port_is_free", lambda port: True)

    first, second = recorder_daemon_v3._free_port_pair()

    assert (first, second) == (picks[0], 31000)
    ports = {first, second, first + BACKEND_PORT_OFFSET, second + BACKEND_PORT_OFFSET}
    assert len(ports) == 4
