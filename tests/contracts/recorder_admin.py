"""Admin lifecycle credential recipes, recorder fixtures and the shutdown-marker capture (R6).

Every credential here is materialized at send time from the run's own home and database and is
never written into a case: a case names only its recipe. The synthetic seats use definitions
created for the run (``corpus-activation-holder`` holds ``activate_daemon``,
``corpus-plain-seat`` does not); no bundled definition is named.

The recorder's client is loopback, so a remote break-glass cannot be recorded; that case is a
native test.

This module imports nothing from ``recorder_v3``, so the recorder can import it without a cycle.
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import time
import uuid
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import timedelta
from pathlib import Path
from typing import Any

import httpx
import psycopg
from psycopg.types.json import Jsonb

from gobby.runtime_grants.signed_request import (
    SIGNED_MAC_HEADER,
    SIGNED_NONCE_HEADER,
    SIGNED_PAYLOAD_HEADER,
    derive_signed_request_key,
    signed_request_mac,
)
from gobby.storage.api_keys import ApiKeyManager
from gobby.storage.auth import AuthStore
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils.break_glass import BREAK_GLASS_FILENAME, BREAK_GLASS_HEADER
from gobby.utils.local_token import issue_agent_api_token, read_managed_signing_key
from tests.contracts.recorder_v3_isolation import NATIVE_BIN_NAME
from tests.contracts.recorder_v3_support import (
    E2E_MACHINE_ID,
    E2E_PROJECT_ID,
    RecorderError,
)
from tests.fixtures.postgres import TEST_USER_ID

ACTIVATE_DAEMON = "activate_daemon"
HOLDER_DEFINITION = "corpus-activation-holder"
PLAIN_DEFINITION = "corpus-plain-seat"
SESSION_COOKIE = "gobby_session"
SIGN_IN_LINK_PATH = "/api/auth/sign-in-link"
NONCE_PATH = "/api/runtime/signed-request/nonce"
PROTECTED_RUNS_PATH = "/api/admin/cron/protected-runs"
SHUTDOWN_PATH = "/api/admin/shutdown"
RESTART_PATH = "/api/admin/restart"
# A well-formed break-glass value that is not the run's: 43 URL-safe characters, as the file holds.
WRONG_BREAK_GLASS = "corpus-wrong-break-glass-value-000000000000"
# The marker Python's route writes with the active one; it is never consumed, so it is still on
# disk however soon the stop that follows the answer runs.
SHUTDOWN_SOURCE_FILE = "shutdown_source.json"
PROTECTED_RUN_WAIT_SECONDS = 60.0
POLL_SECONDS = 0.25
# The admin lifecycle routes prove the start half before they answer, within Python's own 60 s
# bound, so a request needs a client deadline past it.
ADMIN_REQUEST_TIMEOUT_SECONDS = 150.0
# The start proof's escape hatch for a worktree whose bundled content differs from its index.
# It is set only while an admin lifecycle daemon starts, and the README names it.
DIRTY_BUNDLED_CONTENT_ENV = "GOBBY_ALLOW_DIRTY_BUNDLED_CONTENT"
ADMIN_FAMILY = "admin_lifecycle"
HANDOFF_SESSION_ID = "00000000-0000-4000-8000-00000000a0f1"


@dataclass(frozen=True)
class Seat:
    """One synthetic managed seat: its token and the identity headers its caller sends."""

    token: str
    session_id: str
    agent_run_id: str

    def headers(self) -> dict[str, str]:
        return {
            "Authorization": f"Bearer {self.token}",
            "X-Gobby-Session-Id": self.session_id,
            "X-Gobby-Project-Id": E2E_PROJECT_ID,
            "X-Gobby-Caller-Project-Id": E2E_PROJECT_ID,
            "X-Gobby-Agent-Run-Id": self.agent_run_id,
        }


@dataclass
class PrimingMarker:
    """The marker a seed's own restart owes: the digest before it, and its own once it is seen."""

    before: str | None
    digest: str | None = None


@dataclass
class AdminContext:
    """One case's recipe and fixture state over its run: home, database and client.

    A recipe that two requests of one case share (the replayed signed restart) is built once and
    kept here for the case.
    """

    client: httpx.Client
    operator: Mapping[str, str]
    home: Path
    database_url: str
    request: Mapping[str, Any] = field(default_factory=dict)
    cached: dict[str, dict[str, str]] = field(default_factory=dict)
    seats: dict[str, Seat] = field(default_factory=dict)
    priming: PrimingMarker | None = None

    def headers_for(self, credential: str) -> dict[str, str]:
        """The headers one recipe sends for this case's request."""
        if credential in self.cached:
            return dict(self.cached[credential])
        recipe = RECIPES.get(credential)
        if recipe is None:
            raise RecorderError(f"the recorder has no recipe {credential!r}")
        return recipe(self)

    def seat(self, definition: str) -> Seat:
        """The case's seat for one synthetic definition, created on first use."""
        if definition not in self.seats:
            self.seats[definition] = _create_seat(self, definition)
        return self.seats[definition]

    def database(self) -> PostgresHubDatabase:
        return PostgresHubDatabase(self.database_url)


def _api_key(context: AdminContext) -> dict[str, str]:
    database = context.database()
    try:
        plaintext, _key = ApiKeyManager(database).mint(
            TEST_USER_ID, E2E_MACHINE_ID, "corpus-recipe"
        )
    finally:
        database.close()
    return {"Authorization": f"Bearer {plaintext}"}


def _break_glass(context: AdminContext) -> dict[str, str]:
    path = context.home / BREAK_GLASS_FILENAME
    try:
        value = path.read_text(encoding="ascii").strip()
    except OSError as error:
        raise RecorderError(f"the run home holds no break-glass credential: {error}") from error
    return {BREAK_GLASS_HEADER: value}


def _break_glass_wrong(_context: AdminContext) -> dict[str, str]:
    return {BREAK_GLASS_HEADER: WRONG_BREAK_GLASS}


def _cookie(context: AdminContext, duration: timedelta) -> dict[str, str]:
    database = context.database()
    try:
        token, _expires = AuthStore(database).create_session(TEST_USER_ID, duration=duration)
    finally:
        database.close()
    return {"Cookie": f"{SESSION_COOKIE}={token}"}


def _cookie_live(context: AdminContext) -> dict[str, str]:
    return _cookie(context, timedelta(hours=1))


def _cookie_expired(context: AdminContext) -> dict[str, str]:
    return _cookie(context, timedelta(hours=-1))


def _browser_cookie_live(context: AdminContext) -> dict[str, str]:
    """A browser sign-in cookie minted by a live seat through Python's own sign-in link."""
    origin = str(context.client.base_url).rstrip("/")
    seat = context.seat(PLAIN_DEFINITION)
    minted = context.client.post(SIGN_IN_LINK_PATH, headers={**seat.headers(), "Origin": origin})
    if minted.status_code != 200:
        raise RecorderError(f"the sign-in link answered {minted.status_code}: {minted.text}")
    link = httpx.URL(str(minted.json()["url"]))
    consumed = context.client.get(
        link.path, params=dict(link.params), headers={"Origin": origin}, follow_redirects=False
    )
    cookie = consumed.cookies.get(SESSION_COOKIE)
    if consumed.status_code != 303 or not cookie:
        raise RecorderError(f"the sign-in link was not consumed: {consumed.status_code}")
    context.client.cookies.clear()
    return {"Cookie": f"{SESSION_COOKIE}={cookie}"}


def _agent_bearer(context: AdminContext) -> dict[str, str]:
    return context.seat(PLAIN_DEFINITION).headers()


def _holder_bearer(context: AdminContext) -> dict[str, str]:
    return context.seat(HOLDER_DEFINITION).headers()


def _signed_restart(context: AdminContext) -> dict[str, str]:
    """A signed restart from the holder seat: a fresh nonce and Python's own MAC helper.

    The MAC covers the case request's method, path, query and body, so the headers belong to
    that request only. They are kept for the case, so a replay sends the same nonce.
    """
    seat = context.seat(HOLDER_DEFINITION)
    _version, payload, signature_text = seat.token.split(".")
    signature = base64.urlsafe_b64decode(signature_text + "=" * (-len(signature_text) % 4))
    nonce_answer = context.client.post(NONCE_PATH, json={"payload": payload})
    if nonce_answer.status_code != 200:
        raise RecorderError(f"the nonce route answered {nonce_answer.status_code}")
    nonce = str(nonce_answer.json()["nonce"])
    request = context.request
    body = request.get("body")
    body_bytes = b"" if body is None else json.dumps(body).encode()
    query = tuple((str(key), str(value)) for key, value in dict(request.get("query", {})).items())
    mac = signed_request_mac(
        derive_signed_request_key(signature),
        operation="restart",
        method=str(request["method"]),
        path=str(request["path"]),
        query=query,
        body=body_bytes,
        nonce=nonce,
        encoded_payload=payload,
    )
    headers = {SIGNED_PAYLOAD_HEADER: payload, SIGNED_NONCE_HEADER: nonce, SIGNED_MAC_HEADER: mac}
    context.cached["signed_restart"] = headers
    return dict(headers)


def _signed_restart_bad_mac(context: AdminContext) -> dict[str, str]:
    """A signed restart whose payload and nonce are genuine and whose MAC is all zeros.

    The recipe supplies the MAC so no case commits a signed header.
    """
    headers = _signed_restart(context)
    headers[SIGNED_MAC_HEADER] = "0" * 64
    return headers


RECIPES: dict[str, Callable[[AdminContext], dict[str, str]]] = {
    "api_key": _api_key,
    "break_glass": _break_glass,
    "break_glass_wrong": _break_glass_wrong,
    "cookie_live": _cookie_live,
    "cookie_expired": _cookie_expired,
    "browser_cookie_live": _browser_cookie_live,
    "agent_bearer": _agent_bearer,
    "signed_restart": _signed_restart,
    "signed_restart_bad_mac": _signed_restart_bad_mac,
    "holder_bearer": _holder_bearer,
}


def _connect(context: AdminContext) -> psycopg.Connection[Any]:
    return psycopg.connect(context.database_url, autocommit=True)


def _insert_session(
    connection: psycopg.Connection[Any],
    *,
    variables: Mapping[str, Any],
    session_id: str | None = None,
) -> str:
    session_id = session_id or str(uuid.uuid4())
    connection.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) "
        "VALUES (%s, %s, %s, %s, %s, 'active')",
        (session_id, f"corpus-{session_id}", E2E_MACHINE_ID, "claude", E2E_PROJECT_ID),
    )
    connection.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES (%s, %s)",
        (session_id, Jsonb(dict(variables))),
    )
    return session_id


def _insert_agent_run(connection: psycopg.Connection[Any], session_id: str, status: str) -> str:
    run_id = str(uuid.uuid4())
    connection.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, "
        "provider, prompt, status) VALUES (%s, %s, %s, %s, 'claude', 'corpus', %s)",
        (run_id, E2E_MACHINE_ID, session_id, session_id, status),
    )
    return run_id


def _ensure_definition(context: AdminContext, name: str) -> None:
    """Install one synthetic definition for the run's project, once."""
    from gobby.storage.definitions.agents import AgentDefinitionManager

    capabilities = [ACTIVATE_DAEMON] if name == HOLDER_DEFINITION else []
    database = context.database()
    try:
        manager = AgentDefinitionManager(database)
        if manager.get_by_name(name, E2E_PROJECT_ID) is None:
            manager.create(
                name,
                {
                    "name": name,
                    "capabilities": capabilities,
                    "workflows": {"rule_selectors": {}},
                    "prompts": {"agent": "Synthetic corpus seat."},
                },
                project_id=E2E_PROJECT_ID,
                description="synthetic corpus seat",
            )
    finally:
        database.close()


def _create_seat(context: AdminContext, definition: str) -> Seat:
    """A live seat of one synthetic definition: session, its agent type, a running run, a token."""
    _ensure_definition(context, definition)
    with _connect(context) as connection:
        session_id = _insert_session(connection, variables={"_agent_type": definition})
        run_id = _insert_agent_run(connection, session_id, "running")
    signing_key = read_managed_signing_key(context.home / "bootstrap.yaml")
    if signing_key is None:
        raise RecorderError("the run home's bootstrap holds no managed signing key")
    token = issue_agent_api_token(
        signing_key,
        agent_run_id=run_id,
        session_id=session_id,
        project_id=E2E_PROJECT_ID,
        machine_id=E2E_MACHINE_ID,
    )
    return Seat(token=token, session_id=session_id, agent_run_id=run_id)


# Fixtures: named seed steps the recorder applies before the before-snapshot.


def _handoff_pending(context: AdminContext) -> None:
    """A live, unconsumed set_handoff marker on a session of this machine."""
    marker = {
        "attempt_id": "corpus-attempt",
        "clear_session": False,
        "created_at": time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime()),
    }
    with _connect(context) as connection:
        # Python's refusal names the session, so its id is fixed for the case to replay.
        _insert_session(
            connection,
            variables={"set_handoff_pending": marker},
            session_id=HANDOFF_SESSION_ID,
        )


def _agent_blocker(context: AdminContext) -> None:
    """Two running agent runs on this machine, which block a cooperative handoff."""
    with _connect(context) as connection:
        for _ in range(2):
            session_id = _insert_session(connection, variables={})
            _insert_agent_run(connection, session_id, "running")


def _cron_blocker(context: AdminContext) -> None:
    """One running cron run on this machine, which blocks a cooperative handoff."""
    with _connect(context) as connection:
        job_id = str(uuid.uuid4())
        connection.execute(
            "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds, "
            "action_type, action_config, enabled) "
            "VALUES (%s, %s, 'corpus-blocker', 'interval', 86400, 'shell', %s, false)",
            (job_id, E2E_PROJECT_ID, Jsonb({"command": "/usr/bin/true"})),
        )
        connection.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, triggered_at, "
            "started_at) VALUES (%s, %s, %s, 'running', now(), now())",
            (str(uuid.uuid4()), job_id, E2E_MACHINE_ID),
        )


def _both_blockers(context: AdminContext) -> None:
    _agent_blocker(context)
    _cron_blocker(context)


def _protected_run(context: AdminContext) -> None:
    """A live restart-protected cron run held by the recording daemon's own scheduler.

    A synthetic shell job sleeps well past the case, and the fixture returns once its run shows
    in the protected-runs route the restart and shutdown routes read.
    """
    created = context.client.post(
        "/api/cron/jobs",
        headers=dict(context.operator),
        json={
            "name": "corpus-protected",
            "schedule_type": "interval",
            "interval_seconds": 86400,
            "action_type": "shell",
            "action_config": {
                "command": "/bin/sleep",
                "args": ["600"],
                "timeout_seconds": 600,
                "restart_protected": True,
            },
        },
    )
    if created.status_code != 200:
        raise RecorderError(f"the protected job was not created: {created.text}")
    job_id = created.json()["job"]["id"]
    started = context.client.post(f"/api/cron/jobs/{job_id}/run", headers=dict(context.operator))
    if started.status_code != 200:
        raise RecorderError(f"the protected job did not start: {started.text}")
    deadline = time.monotonic() + PROTECTED_RUN_WAIT_SECONDS
    while time.monotonic() < deadline:
        runs = context.client.get(PROTECTED_RUNS_PATH, headers=dict(context.operator))
        if runs.status_code == 200 and runs.json().get("runs"):
            return
        time.sleep(POLL_SECONDS)
    raise RecorderError("the protected cron run never showed in the protected-runs route")


def _stub_schema_plan_refusal(context: AdminContext) -> None:
    """Make the run's installed gdaemon refuse ``schema plan`` while every other command runs.

    The run's native bin sits beside its home (``isolated_daemon_env``) and holds a copy of the
    checkout gdaemon. A hard link keeps that copy under a second name for the stub to run, and
    the stub replaces the entry by a new inode, so the running front door keeps its own binary,
    and the start proof reaches the plan step and is refused there.
    """
    entry = context.home.parent / NATIVE_BIN_NAME / "gdaemon"
    if not entry.is_file() or entry.is_symlink():
        raise RecorderError(f"the run has no copied native-bin gdaemon at {entry}")
    real = entry.with_name(".gdaemon-corpus-real")
    os.link(entry, real)
    script = (
        "#!/bin/sh\n"
        'if [ "$1" = "schema" ] && [ "$2" = "plan" ]; then\n'
        '  echo "corpus stub: schema plan refused" >&2\n'
        "  exit 1\n"
        "fi\n"
        f'exec "{real}" "$@"\n'
    )
    staged = entry.with_name(".gdaemon-corpus-stub")
    staged.write_text(script)
    staged.chmod(0o755)
    os.replace(staged, entry)


def _prime_restart(context: AdminContext) -> None:
    """A first admitted restart, so the case's request finds the restart already initiated.

    This returns at once, because the case's request must arrive while the restart is in
    progress. gdaemon may write this restart's marker at any later step of the case, so the
    context keeps the digest from before it (``case_marker_captures``).
    """
    context.priming = PrimingMarker(before=marker_digest(context.home))
    answer = context.client.post(
        "/api/admin/restart",
        params={"force": "true"},
        headers=dict(context.operator),
        timeout=ADMIN_REQUEST_TIMEOUT_SECONDS,
    )
    if answer.status_code != 200 or answer.json().get("status") != "restarting":
        raise RecorderError(f"the priming restart was not admitted: {answer.text}")


def _spend_signed_restart(context: AdminContext) -> None:
    """Send the case's signed restart once, so the case's own request replays its nonce.

    The run's proof is stubbed to refuse first, so this request admits the signature, spends the
    nonce and stops nothing.
    """
    headers = context.headers_for("signed_restart")
    request = context.request
    answer = context.client.request(
        str(request["method"]),
        str(request["path"]),
        params=dict(request.get("query", {})),
        headers=headers,
        timeout=ADMIN_REQUEST_TIMEOUT_SECONDS,
    )
    if answer.status_code != 409 or answer.json().get("status") != "start_refused":
        raise RecorderError(f"the spending signed restart was not refused: {answer.text}")


FIXTURES: dict[str, Callable[[AdminContext], None]] = {
    "handoff_pending": _handoff_pending,
    "agent_blocker": _agent_blocker,
    "cron_blocker": _cron_blocker,
    "both_blockers": _both_blockers,
    "protected_run": _protected_run,
    "stub_schema_plan_refusal": _stub_schema_plan_refusal,
    "prime_restart": _prime_restart,
    "spend_signed_restart": _spend_signed_restart,
}


SANDBOX_FLAGS = ("agent_sandbox.enabled", "web_chat_sandbox.enabled")


def assert_sandbox_flags_off(database_url: str) -> None:
    """Refuse an admin lifecycle recording unless both sandbox flags are stored as off.

    The restart route's start proof verifies the managed sandbox when either flag is on, so a
    recording with one on would record a different proof. The manifest's startup block sets both.
    """
    with psycopg.connect(database_url, autocommit=True) as connection:
        rows = connection.execute(
            "SELECT key, value FROM config_store WHERE key = ANY(%s)", (list(SANDBOX_FLAGS),)
        ).fetchall()
    stored = {str(key): json.loads(str(value)) for key, value in rows}
    if any(stored.get(flag) is not False for flag in SANDBOX_FLAGS):
        raise RecorderError(f"both sandbox flags must be off for this recording: {stored}")


@contextmanager
def admin_daemon_environment(family: str) -> Iterator[None]:
    """Allow dirty bundled content for an admin lifecycle daemon's run only, then restore it.

    The daemon copies the environment when it is spawned, so the restart route's start proof in
    that daemon skips the bundled-content check; every other family's daemon starts without it.
    """
    if family != ADMIN_FAMILY:
        yield
        return
    previous = os.environ.get(DIRTY_BUNDLED_CONTENT_ENV)
    os.environ[DIRTY_BUNDLED_CONTENT_ENV] = "1"
    try:
        yield
    finally:
        if previous is None:
            os.environ.pop(DIRTY_BUNDLED_CONTENT_ENV, None)
        else:
            os.environ[DIRTY_BUNDLED_CONTENT_ENV] = previous


def marker_digest(home: Path) -> str | None:
    """The shutdown source marker's content digest, or None when there is no marker."""
    try:
        return hashlib.sha256((home / SHUTDOWN_SOURCE_FILE).read_bytes()).hexdigest()
    except FileNotFoundError:
        return None


def marker_captures(
    home: Path, before: str | None, *, expected: bool = False
) -> list[dict[str, Any]]:
    """The marker the request wrote, as one capture, or none when the marker is unchanged.

    With ``expected``, the case's recording holds a marker, and this waits for one: Python writes
    it before it answers, and gdaemon's stop driver writes it just after.
    """
    deadline = time.monotonic() + PROTECTED_RUN_WAIT_SECONDS
    while marker_digest(home) == before:
        if not expected or time.monotonic() >= deadline:
            return []
        time.sleep(POLL_SECONDS)
    document = json.loads((home / SHUTDOWN_SOURCE_FILE).read_text())
    if not isinstance(document, dict):
        raise RecorderError("the shutdown marker is not a JSON object")
    return [document]


def case_marker_captures(
    context: AdminContext | None,
    home: Path,
    before: str | None,
    *,
    expected: bool = False,
    final: bool = False,
) -> list[dict[str, Any]]:
    """The marker the case's own request wrote, as ``marker_captures`` reads it.

    After a priming restart the first new marker belongs to that restart, and only a later one
    counts as the case's. The ``final`` read waits for the priming marker, and one that never
    arrives fails the case.
    """
    priming = None if context is None else context.priming
    if priming is not None:
        if priming.digest is None and before != priming.before:
            priming.digest = before
        if priming.digest is None:
            if not marker_captures(home, priming.before, expected=final):
                if final:
                    raise RecorderError("the priming restart wrote no shutdown marker")
                return []
            priming.digest = marker_digest(home)
        before = priming.digest
    return marker_captures(home, before, expected=expected)


def final_marker_reads(
    context: AdminContext | None,
    home: Path,
    effects: Sequence[Mapping[str, Any]],
    markers_before: Mapping[int, str | None],
    drained: dict[int, list[Any]],
    *,
    response: Any,
) -> None:
    """Read each shutdown-marker effect's empty capture again once the case has ended.

    gdaemon writes the marker just after it answers, so a marker can land after the first read
    whether or not the recording holds one. A replayed case waits only when its recording holds
    a marker. A case being recorded (its effect has no ``recorded`` key yet) waits when the live
    ``response`` is a 2xx: every committed marker follows a 2xx answer, and no refusal writes
    one. A primed case also waits for its seed's marker. Any other case reads once without
    waiting. Every wait is bounded by ``PROTECTED_RUN_WAIT_SECONDS``.
    """
    primed = context is not None and context.priming is not None
    status = response.get("status") if isinstance(response, Mapping) else None
    answered_2xx = isinstance(status, int) and 200 <= status < 300
    for index, digest in markers_before.items():
        if drained[index]:
            continue
        effect = effects[index]
        expected = bool(effect["recorded"]) if "recorded" in effect else answered_2xx
        drained[index] = case_marker_captures(
            context, home, digest, expected=expected, final=expected or primed
        )


def activation_probe_wait(case: Mapping[str, Any], *, response: Any = None) -> float | None:
    """How long the liveness probe after ``case`` may wait for the daemon, or None for no probe.

    In replay the case file decides, never the live answer:

    - A recorded restart marker on the shutdown route is a supervisor restart. gdaemon exits by
      request and with no grace, so no probe can be ordered before its exit.
    - Any other recorded restart, or a priming one, replaces the worker in the same gdaemon, so
      the probe waits for an answer.
    - Every other case is probed once. A plain shutdown's worker keeps its listener open for a
      fixed 5 s grace (``runner_lifecycle_shutdown.py``).

    A template being recorded holds no marker yet, so in record mode the live ``response``
    decides: a 2xx answer on the restart route is a restart and its probe waits as in replay.
    The shutdown route and every other answer keep the single probe.
    """
    markers = [e for e in case.get("side_effects", []) if e["channel"] == "shutdown_marker"]
    if any("recorded" not in effect for effect in markers):
        status = response.get("status") if isinstance(response, Mapping) else None
        restarts = (
            isinstance(status, int)
            and 200 <= status < 300
            and case["request"]["path"] == RESTART_PATH
        )
    else:
        restarts = any(
            marker.get("intent") == "restart" for effect in markers for marker in effect["recorded"]
        )
    if restarts and case["request"]["path"] == SHUTDOWN_PATH:
        return None
    primed = any(step.get("fixture") == "prime_restart" for step in case.get("seed") or ())
    return PROTECTED_RUN_WAIT_SECONDS if restarts or primed else 0.0
