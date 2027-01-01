"""The runtime family's activation evidence on an isolated daemon (plan 6.3).

The isolated home's `bootstrap.yaml` can select Proxy, Compare or Native with the same
gdaemon binary. With no override, the runtime family uses its compiled Native default.

The tests assert only what holds at this commit. `UNMET_ASSERTIONS` names each 6.3.1 and 6.3.2
assertion that waits on unlanded work, with its owner; `docs/port/record.md` mirrors it.
"""

import base64
import contextlib
import dataclasses
import functools
import hmac
import json
import os
import subprocess
import sys
import uuid
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import httpx
import psutil
import psycopg
import pytest
from psycopg import sql

from gobby.config.bootstrap_io import update_bootstrap_yaml
from gobby.runtime_grants.handshake import challenge_proof, encode_grant_header
from gobby.runtime_grants.launch import materialize_managed_launch
from gobby.runtime_grants.schema import GrantBundle
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.managed_credential_types import resolve_auth_schema
from gobby.storage.sessions import SessionManager
from gobby.sync_registry import sync_bundled_content_to_db
from gobby.utils.local_token import (
    AgentApiTokenClaims,
    issue_agent_api_token,
    read_managed_signing_key,
    verify_agent_api_token,
)
from tests._timing import wait_for_condition
from tests.e2e.conftest import CLIEventSimulator, DaemonInstance, daemon_auth_headers

pytestmark = pytest.mark.e2e

PROJECT_ID = "00000000-0000-0000-0000-000000000e2e"
# The identity e2e_config seeds into the isolated home.
MACHINE_ID = "21000000-0000-4000-8000-000000000002"
HANDSHAKE = "/api/runtime/handshake"
CHALLENGE = "/api/runtime/handshake/challenge"
BACKEND_DOWN_CASE = (
    Path(__file__).resolve().parents[1] / "contracts" / "http" / "front_door_backend_down.json"
)
# Every 6.3.1 and 6.3.2 assertion this module does not make yet, and the leaf that owes it.
UNMET_ASSERTIONS: dict[str, str] = {}
TEMPLATE = "/api/config/template"
PREVIEW = "/api/config/validation-detection/preview"
FIXTURES = Path(__file__).resolve().parents[2] / "crates" / "gruntime" / "tests" / "fixtures"
PROBE_FAKES = FIXTURES / "probe_fakes.py"
ACTIVATION_CORPUS = FIXTURES / "endpoint_activation_corpus.json"
# A recorded success: the fake answers the text, JSON and image probes Python sends.
ACTIVATION_CASE = "tool_chat_false"
ENDPOINT = "e2e"
ACTIVATE = f"/api/config/generation-endpoints/{ENDPOINT}/activate"
SECRET = "e2e_runtime_family"
# A public key that every config accepts; the value differs from its default.
PATCHED = {"logging.backup_count": 6}


@pytest.fixture(autouse=True)
def _local_machine_identity(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """Register test-process sessions under the daemon's machine, not the host's."""
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE_ID)
    yield


@pytest.fixture
def e2e_pre_daemon_setup(postgres_db: HubDatabase, postgres_schema: str) -> None:
    """Admit the e2e machine for the operator so the handshake can issue a grant."""
    from tests.fixtures.postgres import (
        TEST_USER_EMAIL,
        TEST_USER_ID,
        TEST_USER_NAME,
        TEST_USER_PASSWORD_HASH,
    )

    if not postgres_schema.replace("_", "").isalnum():
        raise RuntimeError(f"refusing to GRANT on unexpected schema {postgres_schema!r}")
    postgres_db.execute(f"GRANT USAGE ON SCHEMA {postgres_schema} TO gobby_gcode_capability")
    postgres_db.execute(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA "
        f"{postgres_schema} TO gobby_gcode_capability"
    )
    postgres_db.execute(
        """
        INSERT INTO users (id, email, name, password_hash)
        VALUES (%s, %s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    postgres_db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s) ON CONFLICT (id) DO NOTHING",
        (MACHINE_ID, TEST_USER_ID),
    )
    # The prompt list and detail read the registry, which the isolated hub starts empty.
    synced = sync_bundled_content_to_db(postgres_db, only=["prompts"])
    assert synced["errors"] == [], synced["errors"]


@dataclasses.dataclass(frozen=True)
class ManagedRun:
    run_id: str
    session_id: str
    token: str
    signing_key: bytes

    def headers(self) -> dict[str, str]:
        return {
            "Authorization": f"Bearer {self.token}",
            "X-Gobby-Session-Id": self.session_id,
            "X-Gobby-Caller-Project-Id": PROJECT_ID,
            "X-Gobby-Agent-Run-Id": self.run_id,
        }

    def claims(self) -> AgentApiTokenClaims:
        claims = verify_agent_api_token(self.token, self.signing_key)
        assert claims is not None
        return claims


@dataclasses.dataclass
class ManagedFlow:
    """What the managed flow observed with the backend down."""

    challenge: tuple[int, bool]
    first: int
    second: int | None = None
    execution_dir: bool = False
    generations: tuple[int, int, int] | None = None
    capability_valid: bool = False
    presented: int | None = None
    refusal: str | None = None


@pytest.fixture
def managed(
    daemon_instance: DaemonInstance, postgres_db: HubDatabase, cli_events: CLIEventSimulator
) -> ManagedRun:
    """A running agent run and its capability, created while the backend is up."""
    registered = cli_events.register_test_project(
        project_id=PROJECT_ID, name="E2E Test Project", repo_path=str(daemon_instance.project_dir)
    )
    assert registered["status"] in {"success", "already_exists"}
    sessions = SessionManager(postgres_db)
    parent = sessions.register(
        external_id=f"runtime-family-parent-{uuid.uuid4()}",
        machine_id=MACHINE_ID,
        source="codex",
        project_id=PROJECT_ID,
    )
    child = sessions.register(
        external_id=f"runtime-family-child-{uuid.uuid4()}",
        machine_id=MACHINE_ID,
        source="codex",
        project_id=PROJECT_ID,
        parent_session_id=parent.id,
        agent_depth=1,
    )
    runs = LocalAgentRunManager(postgres_db)
    run = runs.create(
        parent_session_id=parent.id,
        child_session_id=child.id,
        claimed_session_id=child.id,
        provider="codex",
        prompt="runtime family e2e",
        run_id=str(uuid.uuid4()),
    )
    runs.start(run.id)
    # Managed issuance admits a session only when its agent_run_id names the claimed run.
    linked = sessions.update_terminal_pickup_metadata(child.id, agent_run_id=run.id)
    assert linked is not None and linked.agent_run_id == run.id
    signing_key = read_managed_signing_key(daemon_instance.gobby_home / "bootstrap.yaml")
    assert signing_key
    token = issue_agent_api_token(
        signing_key,
        agent_run_id=run.id,
        session_id=child.id,
        project_id=PROJECT_ID,
        machine_id=MACHINE_ID,
    )
    return ManagedRun(run.id, child.id, token, signing_key)


def _route_runtime(instance: DaemonInstance, backend: str | None) -> None:
    """Set or clear the runtime entry and restart the same gdaemon command."""

    def edit(data: dict[str, Any]) -> None:
        routes = data.setdefault("front_door", {}).setdefault("routes", {})
        if backend is None:
            routes.pop("runtime", None)
        else:
            routes["runtime"] = backend

    update_bootstrap_yaml(instance.gobby_home / "bootstrap.yaml", edit)
    instance.stop()
    instance.restart()


def _client(instance: DaemonInstance) -> httpx.Client:
    return httpx.Client(base_url=instance.http_url, timeout=30.0)


def _operator_handshake(client: httpx.Client, home: Path) -> httpx.Response:
    return client.post(
        HANDSHAKE,
        json={"machine_id": MACHINE_ID, "project_id": PROJECT_ID},
        headers=daemon_auth_headers(home),
    )


def _grant_headers(grant: GrantBundle, credential: dict[str, str]) -> dict[str, str]:
    return {
        **credential,
        "X-Gobby-Runtime-Grant": encode_grant_header(grant),
        "X-Gobby-Machine-Id": grant.principal.machine_id,
        "X-Gobby-Caller-Project-Id": grant.principal.project_id,
        "X-Gobby-Project-Id": grant.principal.project_id,
    }


def _first_prompt(client: httpx.Client, home: Path) -> str:
    listed = client.get("/api/config/prompts", headers=daemon_auth_headers(home))
    assert listed.status_code == 200, listed.text
    prompts = listed.json()["prompts"]
    assert prompts, "the isolated home lists no prompt to read in detail"
    return str(prompts[0]["path"])


def _native_reads(client: httpx.Client, home: Path, prompt: str) -> dict[str, int]:
    """The runtime family's reads with a native handler at this commit, by status."""
    operator = daemon_auth_headers(home)
    handshake = _operator_handshake(client, home)
    statuses = {f"POST {HANDSHAKE}": handshake.status_code}
    if handshake.status_code == 200:
        grant = GrantBundle.model_validate(handshake.json()["grant"])
        presented = client.get("/api/runtime/config", headers=_grant_headers(grant, operator))
        statuses["GET /api/runtime/config"] = presented.status_code
    for path in _read_paths(prompt):
        statuses[f"GET {path}"] = client.get(path, headers=operator).status_code
    return statuses


def _read_paths(prompt: str) -> tuple[str, ...]:
    return (
        "/api/config/effective",
        "/api/config/prompts",
        f"/api/config/prompts/{prompt}",
        "/api/config/secrets",
        "/api/config/schema",
        "/api/config/values",
        TEMPLATE,
        "/api/config/ui-settings",
        "/api/config/tool-approvals/global",
    )


def _activation_case() -> dict[str, Any]:
    cases = json.loads(ACTIVATION_CORPUS.read_text())["cases"]
    return dict(next(case for case in cases if case["name"] == ACTIVATION_CASE))


@contextlib.contextmanager
def _fake_endpoint(directory: Path) -> Iterator[str]:
    """The recorded activation case's fake chat endpoint, by base URL."""
    directory.mkdir()
    (directory / "scenario.json").write_text(json.dumps(_activation_case()["scenario"]))
    server = subprocess.Popen(
        [sys.executable, "-I", "-S", str(PROBE_FAKES), "serve", str(directory)]
    )
    try:
        port = directory / "port"
        wait_for_condition(port.exists, timeout=30.0, description="the fake endpoint's port")
        yield f"http://127.0.0.1:{port.read_text().strip()}"
    finally:
        server.kill()
        server.wait(timeout=10)


def _writes(client: httpx.Client, home: Path, prompt: str, base: str) -> dict[str, int]:
    """The runtime family's writes with a native verifier at this commit, by status."""
    operator = daemon_auth_headers(home)
    statuses: dict[str, int] = {}

    def revision() -> int:
        values = client.get("/api/config/values", headers=operator)
        assert values.status_code == 200, values.text
        return int(values.json()["revision"])

    def send(method: str, path: str, body: dict[str, Any] | None = None) -> httpx.Response:
        response = client.request(method, path, headers=operator, json=body)
        statuses[f"{method} {path}"] = response.status_code
        return response

    template = client.get(TEMPLATE, headers=operator)
    assert template.status_code == 200, template.text
    content = template.json()["content"]
    send("PUT", TEMPLATE, {"expected_revision": revision(), "content": content})
    exported = send("POST", "/api/config/export").json()["content"]
    send("POST", "/api/config/import", {"expected_revision": revision(), "content": exported})
    send("PATCH", "/api/config/values", {"expected_revision": revision(), "values": PATCHED})
    send("POST", "/api/config/secrets", {"name": SECRET, "value": "e2e-synthetic-value"})
    send("DELETE", f"/api/config/secrets/{SECRET}")
    send("PUT", f"/api/config/prompts/{prompt}", {"content": "An e2e override."})
    send("DELETE", f"/api/config/prompts/{prompt}")
    send("POST", PREVIEW, {"command": "pytest"})
    activation = json.loads(_activation_case()["request"]["text"].replace("{base}", base))
    send("PUT", ACTIVATE, {**activation, "expected_revision": revision()})
    return statuses


def _managed_challenge(client: httpx.Client, run: ManagedRun) -> tuple[int, bool]:
    """Challenge with the run's claims and no Authorization; whether Python's proof came back."""
    nonce = os.urandom(16)
    claims = {k: v for k, v in dataclasses.asdict(run.claims()).items() if v is not None}
    response = client.post(
        CHALLENGE,
        json={
            "nonce": base64.urlsafe_b64encode(nonce).decode().rstrip("="),
            "kind": "managed",
            "claims": claims,
        },
    )
    if response.status_code != 200:
        return response.status_code, False
    expected = challenge_proof(
        nonce, kind="managed", signing_key=run.signing_key, claims=run.claims()
    )
    # compare_digest keeps the key-derived proof out of any failure message.
    return 200, hmac.compare_digest(str(response.json()["proof"]), expected)


def _backend_children(owner_pid: int) -> list[psutil.Process]:
    return [
        child for child in psutil.Process(owner_pid).children() if "gobby.runner" in child.cmdline()
    ]


def _backend_state(instance: DaemonInstance) -> str:
    """`up` when health answers 200, else the typed 503's backend state."""
    try:
        response = httpx.get(f"{instance.http_url}/api/health", timeout=5.0)
    except httpx.TransportError:
        return "unreachable"
    if response.status_code == 200:
        return "up"
    if response.status_code != 503:
        return f"http {response.status_code}"
    return str(response.json().get("backend", {}).get("state"))


def _with_backend_down[T](instance: DaemonInstance, block: Callable[[], T]) -> T:
    """Run `block` inside a window the health check brackets as backend `down`.

    The supervisor respawns a crashed backend after 1, 2, 4, 8, 16 then 30 seconds, so each
    retry kills again and widens the next window. A result counts only when health reports
    `down` both before and after the block, so no backend served anything in between.
    """
    found: list[psutil.Process] = []

    def one_backend() -> bool:
        found[:] = _backend_children(instance.pid)
        return len(found) == 1

    for _attempt in range(8):
        wait_for_condition(one_backend, timeout=60.0, description="one Python backend child")
        found[0].kill()
        wait_for_condition(
            lambda: _backend_state(instance) == "down",
            timeout=10.0,
            description="health reports the killed backend down",
        )
        result = block()
        if _backend_state(instance) == "down":
            return result
    raise AssertionError("no backend-down window held across the block in 8 kills")


def _generation(grant: GrantBundle) -> int:
    generation = getattr(grant.capabilities.postgres, "credential_generation", None)
    assert isinstance(generation, int), "the grant carries no direct PostgreSQL generation"
    return generation


def _typed_backend_down(response: httpx.Response) -> bool:
    """Whether `response` is the 503 that front_door_backend_down.json pins.

    The live front door may add the supervisor's `wait` reason and the worker `admission`
    report to `backend` (front_door/health.rs); the replay pin has neither. Every pinned
    field must match and no other key may appear.
    """
    pinned = json.loads(BACKEND_DOWN_CASE.read_text())["response"]
    if response.status_code != pinned["status"]:
        return False
    if any(response.headers.get(name) != value for name, value in pinned["headers"].items()):
        return False
    body = response.json()
    backend = body.get("backend")
    if not isinstance(backend, dict) or not isinstance(backend.get("target"), str):
        return False
    if not isinstance(backend.pop("wait", ""), str):
        return False
    if not isinstance(backend.pop("admission", {}), dict):
        return False
    backend["target"] = "@mask@"
    return bool(body == pinned["body"])


def test_compare_mode_records_zero_mismatches(
    daemon_instance: DaemonInstance, managed: ManagedRun, tmp_path: Path
) -> None:
    """6.3.1: every read matches; handshake, challenge and every write verify.

    The config schema is waived: some of its keys exist only in the native registry.
    """
    home = daemon_instance.gobby_home
    _route_runtime(daemon_instance, "compare")
    with _client(daemon_instance) as client, _fake_endpoint(tmp_path / "endpoint") as base:
        prompt = _first_prompt(client, home)
        statuses = _native_reads(client, home, prompt)
        challenge = _managed_challenge(client, managed)
        writes = _writes(client, home, prompt, base)
    assert set(statuses.values()) == {200}, statuses
    assert challenge == (200, True)
    assert set(writes.values()) == {200}, writes

    log = home / "logs" / "front-door-compare.jsonl"
    records = [json.loads(line) for line in log.read_text().splitlines() if line.strip()]
    recorded = {(r["family"], r["method"], r["path"], r["outcome"]) for r in records}
    assert recorded == {
        ("runtime", "POST", HANDSHAKE, "verified"),
        ("runtime", "GET", "/api/runtime/config", "match"),
        *(
            ("runtime", "GET", path, "waived" if path == "/api/config/schema" else "match")
            for path in _read_paths(prompt)
        ),
        ("runtime", "POST", CHALLENGE, "verified"),
        *(("runtime", *write.split(" ", 1), "verified") for write in writes),
    }, records
    report = subprocess.run(
        [daemon_instance.command[0], "compare-report"],
        env={**daemon_instance.env, "GOBBY_HOME": str(home)},
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert report.returncode == 0, report.stdout + report.stderr


def test_native_routes_survive_backend_kill(daemon_instance: DaemonInstance) -> None:
    """6.3.2: every native read serves 200 with the backend killed."""
    home = daemon_instance.gobby_home
    _route_runtime(daemon_instance, "native")
    with _client(daemon_instance) as client:
        prompt = _first_prompt(client, home)

        def reads() -> tuple[dict[str, int], httpx.Response]:
            return _native_reads(client, home, prompt), client.get("/api/sessions")

        statuses, sessions = _with_backend_down(daemon_instance, reads)
    assert set(statuses) == {
        f"POST {HANDSHAKE}",
        "GET /api/runtime/config",
        *(f"GET {path}" for path in _read_paths(prompt)),
    }, statuses
    assert set(statuses.values()) == {200}, statuses
    assert _typed_backend_down(sessions), sessions.text


@pytest.mark.timeout(600)
def test_route_flip_and_rollback_need_no_redeploy(daemon_instance: DaemonInstance) -> None:
    """6.3.3: clearing the Proxy override restores Native on the same binary."""
    home = daemon_instance.gobby_home
    command = list(daemon_instance.command)
    outcomes: dict[str, httpx.Response] = {}
    for backend in ("native", "proxy", None):
        _route_runtime(daemon_instance, backend)
        assert daemon_instance.command == command
        with _client(daemon_instance) as client:
            handshake = functools.partial(_operator_handshake, client, home)
            outcomes[str(backend)] = _with_backend_down(daemon_instance, handshake)
    assert outcomes["native"].status_code == 200, outcomes["native"].text
    assert _typed_backend_down(outcomes["proxy"]), outcomes["proxy"].text
    assert outcomes["None"].status_code == 200, outcomes["None"].text


@pytest.mark.timeout(600)
def test_managed_handshake_and_rotation_survive_backend_kill(
    daemon_instance: DaemonInstance, managed: ManagedRun
) -> None:
    """6.3.4: managed challenge, G1 issuance, G2 rotation and presentation with no backend."""
    home = daemon_instance.gobby_home
    execution = home / "runtime" / "managed-executions" / managed.run_id
    body = {"machine_id": MACHINE_ID, "project_id": PROJECT_ID}
    _route_runtime(daemon_instance, "native")

    def flow() -> ManagedFlow:
        with _client(daemon_instance) as client:
            first = client.post(HANDSHAKE, json=body, headers=managed.headers())
            observed = ManagedFlow(_managed_challenge(client, managed), first.status_code)
            if first.status_code != 200:
                observed.refusal = first.text
                return observed
            g1 = GrantBundle.model_validate(first.json()["grant"])
            observed.execution_dir = execution.is_dir()
            materialize_managed_launch(
                g1, dest_dir=execution, signing_key=managed.signing_key, deadline_seconds=3600
            )
            second = client.post(HANDSHAKE, json=body, headers=managed.headers())
            observed.second = second.status_code
            if second.status_code != 200:
                observed.refusal = second.text
                return observed
            g2 = GrantBundle.model_validate(second.json()["grant"])
            rewritten = GrantBundle.model_validate_json((execution / "grant.json").read_bytes())
            observed.generations = (_generation(g1), _generation(g2), _generation(rewritten))
            observed.capability_valid = (
                verify_agent_api_token(str(rewritten.managed_api_token), managed.signing_key)
                is not None
            )
            presented = client.get(
                "/api/runtime/config",
                headers=_grant_headers(g2, managed.headers()),
            )
            observed.presented = presented.status_code
            return observed

    observed = _with_backend_down(daemon_instance, flow)
    assert observed.challenge == (200, True), observed
    assert (observed.first, observed.second) == (200, 200), observed
    assert observed.execution_dir, observed
    assert observed.generations is not None, observed
    g1, g2, rewritten = observed.generations
    assert g2 != g1 and rewritten == g2, observed
    assert observed.capability_valid, observed
    assert observed.presented == 200, observed


@pytest.mark.timeout(600)
@pytest.mark.skipif(os.name == "nt", reason="requires observing a stopped worker process")
def test_periodic_rotation_advances_with_worker_suspended(
    daemon_instance: DaemonInstance, managed: ManagedRun, postgres_db: HubDatabase
) -> None:
    """Rotate a due grant while the admitted Python worker is suspended."""
    with _client(daemon_instance) as client:

        def monitor_admitted() -> bool:
            health = client.get("/api/health", timeout=5.0)
            periodic = health.json().get("gdaemon", {}).get("periodic")
            return (
                health.status_code == 200
                and periodic is not None
                and "agent-monitor" not in periodic["withheld"]
            )

        wait_for_condition(
            monitor_admitted, timeout=30.0, interval=0.2, description="agent monitor admitted"
        )
        first = client.post(
            HANDSHAKE,
            headers=managed.headers(),
            json={"machine_id": MACHINE_ID, "project_id": PROJECT_ID},
        )
        assert first.status_code == 200
        grant = GrantBundle.model_validate(first.json()["grant"])

    generation = _generation(grant)
    execution = daemon_instance.gobby_home / "runtime" / "managed-executions" / managed.run_id
    launch = materialize_managed_launch(
        grant, dest_dir=execution, signing_key=managed.signing_key, deadline_seconds=3600
    )
    python = Path(sys.executable).resolve()
    workers = [
        child
        for child in psutil.Process(daemon_instance.pid).children()
        if Path(child.exe()).resolve() == python
    ]
    assert len(workers) == 1, "expected one fixture Python worker"
    worker = workers[0]
    bindings = sql.Identifier(resolve_auth_schema(postgres_db), "principal_bindings")

    def successor_published() -> bool:
        assert worker.status() == psutil.STATUS_STOPPED
        published = GrantBundle.model_validate_json(launch.grant_path.read_bytes())
        published_generation = _generation(published)
        assert published_generation in (generation, generation + 1)
        return published_generation == generation + 1

    worker.suspend()
    try:
        wait_for_condition(
            lambda: worker.status() == psutil.STATUS_STOPPED,
            timeout=5.0,
            interval=0.05,
            description="fixture Python worker suspended",
        )
        with psycopg.connect(postgres_db.conninfo, autocommit=True) as admin:
            aged = admin.execute(
                sql.SQL(
                    "UPDATE {} SET issued_at = NOW() - INTERVAL '61 minutes' "
                    "WHERE managed_execution_id = %s AND credential_generation = %s "
                    "AND revoked_at IS NULL AND revocation_requested_at IS NULL"
                ).format(bindings),
                (managed.run_id, generation),
            )
            assert aged.rowcount == 1
            wait_for_condition(
                successor_published,
                timeout=45.0,
                interval=0.2,
                description="native scheduler to persist one successor grant",
            )
            generations = admin.execute(
                sql.SQL(
                    "SELECT credential_generation, "
                    "revoked_at IS NULL AND revocation_requested_at IS NULL "
                    "AND predecessor_drain_deadline IS NULL AS current "
                    "FROM {} WHERE managed_execution_id = %s ORDER BY credential_generation"
                ).format(bindings),
                (managed.run_id,),
            ).fetchall()
            assert worker.status() == psutil.STATUS_STOPPED
            assert generations == [(generation, False), (generation + 1, True)]
    finally:
        with contextlib.suppress(psutil.NoSuchProcess):
            worker.resume()
