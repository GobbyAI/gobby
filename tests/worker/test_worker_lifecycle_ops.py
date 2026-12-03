"""Tests for the worker's lifecycle ops: DAEMON BACK, the start proof and managed activation.

``restart_notice`` sends BACK only, through Python's own ``send_daemon_notice``, within the
caller's budget capped at 4.5 s. ``restart_start_proof`` begins Python's restart start proof as a
worker-owned task and polls it, each call returning at once. ``admit_managed_activation`` runs
Python's own verifier (signed headers or an agent bearer) and ``claims_may_activate`` for one
restart-intent request, within its budget. Every op gives way to the worker's shutdown request:
once SIGTERM sets that request, the op answers ``{"aborted": True}`` at once, so the frame is free
and Python's shutdown sequence keeps its whole budget. In-process tests run the ops under a
synthetic owner; the marked-worker test starts a child worker through the ``spawn_child``
fixture.
"""

from __future__ import annotations

import asyncio
import base64
import json
import logging
import select
import sys
import threading
import time
from collections.abc import Callable, Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock

import pytest
from starlette.requests import Request

from gobby.releases import activation
from gobby.runtime_grants.signed_request import (
    SIGNED_MAC_HEADER,
    SIGNED_NONCE_HEADER,
    SIGNED_PAYLOAD_HEADER,
    derive_signed_request_key,
    signed_request_mac,
    signed_request_nonces,
)
from gobby.servers.auth_service import AuthService
from gobby.servers.middleware import auth as middleware_auth
from gobby.servers.routes.admin import _lifecycle
from gobby.sessions import daemon_notices
from gobby.sessions.daemon_notices import BACK_NOTICE
from gobby.utils import local_token
from gobby.utils.break_glass import (
    BREAK_GLASS_HEADER,
    break_glass_path,
    ensure_break_glass_credential,
)
from gobby.utils.local_token import derive_managed_signing_key, issue_agent_api_token
from gobby.worker import lifecycle_ops, ops, stop
from gobby.worker.decode import DecodeError
from gobby.worker.gate import owner_scope
from tests.worker import worker_child
from tests.worker.worker_child import (
    CHILD_REPLY_SECONDS,
    GENERATION,
    SERVING_MODE,
    _Child,
    _invoke,
)

pytestmark = [pytest.mark.unit]

OP = "restart_notice"
NOTICE_CAP_SECONDS = 4.5
# Python's shutdown sequence has 27 s from SIGTERM in the marked worker.
WORKER_STOP_SECONDS = 27.0
ABORT_BOUND_SECONDS = 0.1
HTTP_SERVE_OP = "services.start.http_serve"
BLOCKED_MARKER = "notice-blocked"
RELEASED_MARKER = "notice-released"

# The child runs the shared marked-worker child with its BACK notice blocked until cancelled,
# marking both moments in its home. The serving mode installs its own notice recorder, so the
# block wraps that recorder once it is installed; other notices are recorded as before.
_BLOCKED_NOTICE_SCRIPT = f"""
import asyncio
import os
import sys
from pathlib import Path

from gobby.sessions import daemon_notices
from tests.worker import worker_child

home = Path(os.environ["GOBBY_HOME"])
install_recorders = worker_child._install_sequence_recorders


def install_with_blocked_back(record):
    install_recorders(record)
    recorded = daemon_notices.send_daemon_notice

    async def blocked(runner, content, **kwargs):
        if content != daemon_notices.BACK_NOTICE:
            return await recorded(runner, content, **kwargs)
        (home / {BLOCKED_MARKER!r}).write_text(str(kwargs.get("timeout_seconds")), encoding="utf-8")
        try:
            await asyncio.Event().wait()
        finally:
            (home / {RELEASED_MARKER!r}).touch()

    vars(daemon_notices)["send_daemon_notice"] = blocked


vars(worker_child)["_install_sequence_recorders"] = install_with_blocked_back
worker_child.child_main(sys.argv[1:])
"""


class _Notices:
    """A stand-in for ``send_daemon_notice`` that records each call."""

    def __init__(self, error: Exception | None = None) -> None:
        self.calls: list[tuple[object, str, float]] = []
        self._error = error

    async def __call__(self, runner: object, content: str, *, timeout_seconds: float) -> None:
        self.calls.append((runner, content, timeout_seconds))
        if self._error is not None:
            raise self._error


class _ShutdownRequest:
    """The shutdown request the op races against, and the owners it was asked for."""

    def __init__(self) -> None:
        self.event = asyncio.Event()
        self.owners: list[object] = []

    def __call__(self, runner: object) -> asyncio.Event:
        self.owners.append(runner)
        return self.event


@pytest.fixture
def owner() -> SimpleNamespace:
    return SimpleNamespace(name="synthetic-owner")


@pytest.fixture
def shutdown_request(monkeypatch: pytest.MonkeyPatch) -> _ShutdownRequest:
    request = _ShutdownRequest()
    monkeypatch.setattr(stop, "shutdown_requested_event", request)
    return request


async def _restart_notice(owner: object, notice: str, timeout_seconds: str) -> object:
    with owner_scope(owner):
        return await lifecycle_ops.restart_notice(notice, timeout_seconds)


@pytest.mark.parametrize(("given", "sent"), [("3.0", 3.0), ("9", NOTICE_CAP_SECONDS)])
async def test_restart_notice_sends_back_with_the_caller_timeout(
    monkeypatch: pytest.MonkeyPatch,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    given: str,
    sent: float,
) -> None:
    notices = _Notices()
    monkeypatch.setattr(daemon_notices, "send_daemon_notice", notices)

    result = await _restart_notice(owner, "back", given)

    assert notices.calls == [(owner, BACK_NOTICE, sent)]
    assert result is None
    assert shutdown_request.owners == [owner]


def test_restart_notice_refuses_hold() -> None:
    op = ops.OPS.get(OP)
    assert op is not None, f"{OP} is not registered"
    notice = op.params["notice"]

    assert notice.decode("back") == "back"
    with pytest.raises(DecodeError):
        notice.decode("hold")
    # No float decoder exists, so the budget travels as decimal text.
    assert op.params["timeout_seconds"].decode("4.5") == "4.5"


async def test_restart_notice_failure_is_logged_not_raised(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
) -> None:
    notices = _Notices(error=RuntimeError("mailbox unavailable"))
    monkeypatch.setattr(daemon_notices, "send_daemon_notice", notices)
    caplog.set_level(logging.WARNING, logger=lifecycle_ops.__name__)

    result = await _restart_notice(owner, "back", "4.5")

    assert result is None
    assert len(notices.calls) == 1, notices.calls
    warnings = [
        record.getMessage()
        for record in caplog.records
        if record.name == lifecycle_ops.__name__ and record.levelno == logging.WARNING
    ]
    assert len(warnings) == 1, warnings
    assert "restart notice failed" in warnings[0]
    assert "mailbox unavailable" in warnings[0]
    assert shutdown_request.owners == [owner]


async def test_restart_notice_aborts_on_shutdown_request(
    monkeypatch: pytest.MonkeyPatch,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
) -> None:
    entered = asyncio.Event()
    released = asyncio.Event()

    async def blocked(runner: object, content: str, *, timeout_seconds: float) -> None:
        entered.set()
        try:
            await asyncio.Event().wait()
        finally:
            released.set()

    monkeypatch.setattr(daemon_notices, "send_daemon_notice", blocked)
    with owner_scope(owner):
        task = asyncio.create_task(lifecycle_ops.restart_notice("back", "4.5"))
    try:
        await _until(lambda: entered.is_set() or task.done(), 1.0)
        assert entered.is_set(), f"the notice never started; the op returned {_outcome(task)}"

        shutdown_request.event.set()
        done, _ = await asyncio.wait({task}, timeout=ABORT_BOUND_SECONDS)

        assert task in done, f"the op did not return within {ABORT_BOUND_SECONDS} s"
        assert task.result() == {"aborted": True}
        await _until(released.is_set, 1.0)
        assert released.is_set(), "the blocked notice was not cancelled"
        assert shutdown_request.owners == [owner]
    finally:
        task.cancel()


async def _until(condition: Callable[[], bool], timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while not condition() and time.monotonic() < deadline:
        await asyncio.sleep(0.01)


def _outcome(task: asyncio.Task[Any]) -> object:
    return task.result() if task.done() else "nothing yet"


def _wait_for_blocked_notice(child: _Child, marker: Path) -> dict[str, Any] | None:
    """Wait until the child's BACK notice blocks; a reply that comes first is returned."""
    deadline = time.monotonic() + CHILD_REPLY_SECONDS
    while time.monotonic() < deadline and not marker.exists():
        readable, _, _ = select.select([child.sock], [], [], 0.05)
        if readable:
            return child.read_reply()
    return None


@pytest.mark.skipif(sys.platform == "win32", reason="the worker channel is unix-only")
def test_initialized_worker_with_blocked_notice_finishes_python_sequence_inside_27_s(
    monkeypatch: pytest.MonkeyPatch,
    spawn_child: Callable[[str], _Child],
    gobby_home: Path,
) -> None:
    monkeypatch.setattr(worker_child, "CHILD_SCRIPT", _BLOCKED_NOTICE_SCRIPT)
    child = spawn_child(SERVING_MODE)
    child.reach_ready()
    bound = child.request(_invoke(HTTP_SERVE_OP, f"{GENERATION}:http", {"lifespan": []}))
    assert bound is not None and bound.get("result", {}).get("ran") is True, bound
    operation_id = f"{GENERATION}:back"
    child.send(_invoke(OP, operation_id, {"notice": "back", "timeout_seconds": "4.5"}))

    early = _wait_for_blocked_notice(child, gobby_home / BLOCKED_MARKER)
    assert early is None, f"the op replied before its notice blocked: {early}"
    assert (gobby_home / BLOCKED_MARKER).exists(), "the BACK notice never started"
    assert (gobby_home / BLOCKED_MARKER).read_text(encoding="utf-8") == str(NOTICE_CAP_SECONDS)

    sent_at = child.sigterm()

    reply = child.read_reply(timeout=WORKER_STOP_SECONDS)
    assert reply is not None, "no reply came for the blocked op"
    assert reply.get("operation_id") == operation_id, reply
    assert reply.get("result") == {"aborted": True}, reply
    remaining = max(0.0, WORKER_STOP_SECONDS - (time.monotonic() - sent_at))
    assert child.wait(timeout=remaining) == 0, f"the worker did not exit 0: {child.stderr()}"
    assert (gobby_home / RELEASED_MARKER).exists(), "the blocked notice was not cancelled"
    assert len(child.records("shutdown_entered")) == 1, child.records("shutdown_entered")
    assert child.records("shutdown_returned"), "Python's shutdown sequence did not finish"


# The restart start proof: begin and poll each return at once; the proof runs as a worker task.

PROOF_OP = "restart_start_proof"
# Begin and each poll run under a 1 s Rust wait; both must return well inside it.
AT_ONCE_SECONDS = 0.1
# A short proof bound for the timeout cases, in place of Python's 60 s.
SHORT_PROOF_TIMEOUT_SECONDS = 0.05
# The longest a test's probe thread may block, so a failing test never strands it.
PROBE_CEILING_SECONDS = 10.0
PROOF_SETTLE_SECONDS = 5.0
# How long a test watches for a second proof that must not start.
OVERLAP_WINDOW_SECONDS = 0.2
TIMEOUT_REFUSAL_PREFIX = "start proof did not finish within"


class _Probe:
    """A stand-in for Python's start proof: it blocks its worker thread until released."""

    def __init__(self) -> None:
        self.started = threading.Event()
        self.release = threading.Event()
        self.refusal: str | None = None
        self.calls = 0
        self._started_at: float | None = None

    def ran_past(self, seconds: float) -> bool:
        """Whether the probe has been running for longer than ``seconds``."""
        started_at = self._started_at
        return started_at is not None and time.monotonic() - started_at > seconds

    def __call__(self) -> str | None:
        self.calls += 1
        self._started_at = time.monotonic()
        self.started.set()
        # A plain wait ignores the probe scope's cancellation, as a stuck proof would.
        self.release.wait(PROBE_CEILING_SECONDS)
        return self.refusal


@pytest.fixture
def probe(monkeypatch: pytest.MonkeyPatch) -> Iterator[_Probe]:
    held = _Probe()
    monkeypatch.setattr(_lifecycle, "_restart_start_refusal", held)
    yield held
    held.release.set()


async def _proof(owner: object, action: str, proof_id: str = "") -> dict[str, object]:
    with owner_scope(owner):
        return await lifecycle_ops.restart_start_proof(action, proof_id)


async def _timed_proof(
    owner: object, action: str, proof_id: str = ""
) -> tuple[dict[str, object], float]:
    started = time.monotonic()
    result = await _proof(owner, action, proof_id)
    return result, time.monotonic() - started


async def _poll_until_settled(owner: object, proof_id: str) -> dict[str, object]:
    """Poll until the proof answers anything but ``{"done": False}``, or the settle bound ends."""
    deadline = time.monotonic() + PROOF_SETTLE_SECONDS
    result = await _proof(owner, "poll", proof_id)
    while result == {"done": False} and time.monotonic() < deadline:
        await asyncio.sleep(0.01)
        result = await _proof(owner, "poll", proof_id)
    return result


async def _begin(owner: object) -> str:
    begun, elapsed = await _timed_proof(owner, "begin")
    proof_id = begun.get("proof_id")
    assert isinstance(proof_id, str) and proof_id, f"begin returned no proof_id: {begun}"
    assert elapsed < AT_ONCE_SECONDS, f"begin took {elapsed:.3f} s"
    return proof_id


@pytest.mark.parametrize("refusal", [None, "synthetic start refusal"])
async def test_start_proof_begin_returns_at_once_and_poll_reports_done(
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    probe: _Probe,
    refusal: str | None,
) -> None:
    probe.refusal = refusal

    proof_id = await _begin(owner)
    await _until(probe.started.is_set, 1.0)
    assert probe.started.is_set(), "the proof never started"
    pending, elapsed = await _timed_proof(owner, "poll", proof_id)
    assert pending == {"done": False}
    assert elapsed < AT_ONCE_SECONDS, f"poll took {elapsed:.3f} s"

    probe.release.set()
    settled = await _poll_until_settled(owner, proof_id)

    assert settled == {"done": True, "refusal": refusal}
    # A settled proof is dropped, so its id is unknown afterwards.
    with pytest.raises(ValueError, match="unknown proof_id"):
        await _proof(owner, "poll", proof_id)


async def test_start_proof_timeout_is_a_refusal_string(
    monkeypatch: pytest.MonkeyPatch,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    probe: _Probe,
) -> None:
    monkeypatch.setattr(
        _lifecycle, "RESTART_START_PROOF_TIMEOUT_SECONDS", SHORT_PROOF_TIMEOUT_SECONDS
    )
    probe.refusal = "the proof's own answer, which comes too late"

    proof_id = await _begin(owner)
    await _until(lambda: probe.ran_past(SHORT_PROOF_TIMEOUT_SECONDS * 4), 1.0)
    assert probe.ran_past(SHORT_PROOF_TIMEOUT_SECONDS * 4), "the proof never outlived its bound"
    probe.release.set()
    settled = await _poll_until_settled(owner, proof_id)

    assert settled.get("done") is True, settled
    refusal = settled.get("refusal")
    assert isinstance(refusal, str) and refusal.startswith(TIMEOUT_REFUSAL_PREFIX), settled


async def test_start_proof_join_never_blocks_a_poll(
    monkeypatch: pytest.MonkeyPatch,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    probe: _Probe,
) -> None:
    monkeypatch.setattr(
        _lifecycle, "RESTART_START_PROOF_TIMEOUT_SECONDS", SHORT_PROOF_TIMEOUT_SECONDS
    )

    proof_id = await _begin(owner)
    # Past the proof's bound the task joins a probe thread that ignores cancellation.
    await _until(lambda: probe.ran_past(SHORT_PROOF_TIMEOUT_SECONDS * 4), 1.0)
    assert probe.ran_past(SHORT_PROOF_TIMEOUT_SECONDS * 4), "the proof never outlived its bound"
    for _ in range(5):
        pending, elapsed = await _timed_proof(owner, "poll", proof_id)
        assert pending == {"done": False}
        assert elapsed < AT_ONCE_SECONDS, f"poll took {elapsed:.3f} s while the proof joined"

    probe.release.set()
    settled = await _poll_until_settled(owner, proof_id)

    assert settled.get("done") is True, settled
    refusal = settled.get("refusal")
    assert isinstance(refusal, str) and refusal.startswith(TIMEOUT_REFUSAL_PREFIX), settled


async def test_start_proof_shutdown_request_aborts_poll_begin_and_the_proof(
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    probe: _Probe,
) -> None:
    proof_id = await _begin(owner)
    await _until(probe.started.is_set, 1.0)

    shutdown_request.event.set()
    aborted, elapsed = await _timed_proof(owner, "poll", proof_id)
    refused, begin_elapsed = await _timed_proof(owner, "begin")

    assert aborted == {"aborted": True}
    assert elapsed < AT_ONCE_SECONDS, f"poll took {elapsed:.3f} s"
    assert owner in shutdown_request.owners
    # Once shutdown is requested no new proof starts.
    assert refused == {"aborted": True}
    assert begin_elapsed < AT_ONCE_SECONDS, f"begin took {begin_elapsed:.3f} s"
    assert probe.calls == 1
    # The shutdown event itself cancelled the running proof, so it settles as aborted even
    # after the event is cleared and the probe thread returns its answer.
    shutdown_request.event.clear()
    probe.release.set()
    assert await _poll_until_settled(owner, proof_id) == {"aborted": True}


async def test_start_proof_second_begin_waits_for_the_older_proof_to_join(
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    probe: _Probe,
) -> None:
    older = await _begin(owner)
    await _until(probe.started.is_set, 1.0)
    assert probe.started.is_set(), "the older proof never started"

    newer = await _begin(owner)
    # The older proof's thread still runs, so at most one proof is live: the newer waits.
    await _until(lambda: probe.calls > 1, OVERLAP_WINDOW_SECONDS)
    assert probe.calls == 1, "the newer proof started while the older one still ran"
    with pytest.raises(ValueError, match="unknown proof_id"):
        await _proof(owner, "poll", older)

    probe.release.set()

    assert await _poll_until_settled(owner, newer) == {"done": True, "refusal": None}
    assert probe.calls == 2


async def test_start_proof_waits_for_a_running_proof_past_a_replacement_cancelled_unstarted(
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    probe: _Probe,
) -> None:
    await _begin(owner)
    await _until(probe.started.is_set, 1.0)
    assert probe.started.is_set(), "the first proof never started"

    # The second begin is replaced before its task takes a step.
    await _begin(owner)
    newest = await _begin(owner)
    await _until(lambda: probe.calls > 1, OVERLAP_WINDOW_SECONDS)
    assert probe.calls == 1, "the newest proof started while the first one still ran"

    probe.release.set()

    assert await _poll_until_settled(owner, newest) == {"done": True, "refusal": None}
    assert probe.calls == 2


# Managed activation admission: Python's own verifier and claims_may_activate, run in the worker.

MACHINE_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
SIGNING_KEY = derive_managed_signing_key("synthetic-operator-token")
TOKEN_ISSUED_AT = time.time()
TOKEN = issue_agent_api_token(
    SIGNING_KEY,
    agent_run_id="synthetic-run",
    session_id="synthetic-session",
    project_id="synthetic-project",
    machine_id=MACHINE_ID,
    timeout_seconds=600,
)
_VERSION, PAYLOAD, SIGNATURE_TEXT = TOKEN.split(".")
DERIVED_KEY = derive_signed_request_key(
    base64.urlsafe_b64decode(SIGNATURE_TEXT + "=" * (-len(SIGNATURE_TEXT) % 4))
)
RESTART = "/api/admin/restart"
SHUTDOWN = "/api/admin/shutdown"
ADMISSION_BUDGET_MS = 4500
SHORT_BUDGET_MS = 200
BUDGET_SLACK_SECONDS = 0.3
REJECTED = "Request rejected"
# The identity headers Rust forwards beside the bearer; they match the token's claims.
IDENTITY_HEADERS = [
    ["X-Gobby-Caller-Project-Id", "synthetic-project"],
    ["X-Gobby-Session-Id", "synthetic-session"],
    ["X-Gobby-Agent-Run-Id", "synthetic-run"],
]
BEARER = ["Authorization", f"Bearer {TOKEN}"]


class _AdmissionServer:
    """The HTTP server surface the op reads from its owner: auth, database calls, services."""

    def __init__(self, auth: AuthService) -> None:
        self.auth_service = auth
        self.services = SimpleNamespace(database=object(), http_admission_closed=False)
        self.blocked = False
        self.entered = asyncio.Event()

    async def run_db(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        self.entered.set()
        if self.blocked:
            await asyncio.Event().wait()
        return func(*args, **kwargs)


@pytest.fixture
def holds(monkeypatch: pytest.MonkeyPatch) -> dict[str, Any]:
    """Whether the installed definition holds activate_daemon, and every session checked."""
    state: dict[str, Any] = {"value": True, "checked": []}

    def session_has_capability(_db: object, session_id: str, _capability: str) -> bool:
        state["checked"].append(session_id)
        return bool(state["value"])

    monkeypatch.setattr(activation, "session_has_capability", session_has_capability)
    return state


@pytest.fixture
def live(monkeypatch: pytest.MonkeyPatch) -> dict[str, bool]:
    """Whether the token's run is live; Python's own verifier reads this."""
    state = {"value": True}
    monkeypatch.setattr(local_token, "time", SimpleNamespace(time=lambda: TOKEN_ISSUED_AT))
    monkeypatch.setattr(AuthService, "managed_signing_key", lambda _self: SIGNING_KEY)
    monkeypatch.setattr(
        AuthService, "_managed_capability_is_live", lambda _self, _claims: state["value"]
    )
    signed_request_nonces.reset()
    return state


@pytest.fixture
def break_glass_file(tmp_path: Path) -> Path:
    ensure_break_glass_credential(tmp_path)
    return break_glass_path(tmp_path)


@pytest.fixture
def server(
    live: dict[str, bool], holds: dict[str, Any], break_glass_file: Path
) -> _AdmissionServer:
    return _AdmissionServer(AuthService(MagicMock(), break_glass_file=break_glass_file))


@pytest.fixture
def admission_owner(server: _AdmissionServer) -> SimpleNamespace:
    return SimpleNamespace(name="synthetic-owner", http_server=server)


def _signed_headers(
    nonce: str,
    *,
    query: tuple[tuple[str, str], ...] = (),
    body: bytes = b"",
) -> list[list[str]]:
    mac = signed_request_mac(
        DERIVED_KEY,
        operation="restart",
        method="POST",
        path=RESTART,
        query=query,
        body=body,
        nonce=nonce,
        encoded_payload=PAYLOAD,
    )
    return [
        [SIGNED_PAYLOAD_HEADER, PAYLOAD],
        [SIGNED_NONCE_HEADER, nonce],
        [SIGNED_MAC_HEADER, mac],
    ]


def _fresh_nonce() -> str:
    nonce = signed_request_nonces.issue(PAYLOAD)
    assert nonce is not None
    return nonce


async def _admit(
    owner: object,
    headers: list[list[str]],
    *,
    raw_path: str = RESTART,
    query_string: str = "",
    body: bytes = b"",
    budget_ms: int = ADMISSION_BUDGET_MS,
) -> dict[str, object]:
    with owner_scope(owner):
        return await lifecycle_ops.admit_managed_activation(
            "POST",
            raw_path,
            query_string,
            base64.b64encode(body).decode("ascii"),
            json.dumps(headers),
            budget_ms,
        )


def _middleware_refusal(code: str, error: str = REJECTED) -> dict[str, object]:
    return {"admitted": False, "status": 401, "body": {"error": error, "code": code}}


async def test_managed_activation_signed_admits_holder(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    holds: dict[str, Any],
) -> None:
    body = b'{"terminals": false}'

    result = await _admit(admission_owner, _signed_headers(_fresh_nonce(), body=body), body=body)

    assert result == {"admitted": True}
    # The capability check reads the session from the verified payload.
    assert holds["checked"] == ["synthetic-session"]


async def test_managed_activation_signed_refuses_bad_mac_and_replay(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
) -> None:
    nonce = _fresh_nonce()
    good = _signed_headers(nonce)
    forged = [*good[:2], [SIGNED_MAC_HEADER, "0" * 64]]

    refused = await _admit(admission_owner, forged)
    admitted = await _admit(admission_owner, good)
    replayed = await _admit(admission_owner, good)

    assert refused == _middleware_refusal("signed_request_rejected")
    # A bad MAC does not spend the nonce, so the genuine request is still admitted once.
    assert admitted == {"admitted": True}
    assert replayed == _middleware_refusal("signed_request_rejected")


async def test_managed_activation_mac_covers_percent_encoded_query(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
) -> None:
    query = (("force", "true"), ("note", "a b&c"))
    raw_query = "force=true&note=a%20b%26c"

    admitted = await _admit(
        admission_owner, _signed_headers(_fresh_nonce(), query=query), query_string=raw_query
    )
    tampered = await _admit(
        admission_owner,
        _signed_headers(_fresh_nonce(), query=query),
        query_string="force=true&note=a%20b",
    )

    assert admitted == {"admitted": True}
    assert tampered == _middleware_refusal("signed_request_rejected")


@pytest.mark.parametrize(
    ("raw_path", "query_string"),
    [(RESTART, ""), (SHUTDOWN, "restart_supervisor=true")],
    ids=["restart", "restart_supervisor_shutdown"],
)
async def test_managed_activation_bearer_admits_holder(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    holds: dict[str, Any],
    raw_path: str,
    query_string: str,
) -> None:
    result = await _admit(
        admission_owner, [BEARER, *IDENTITY_HEADERS], raw_path=raw_path, query_string=query_string
    )

    assert result == {"admitted": True}
    assert holds["checked"] == ["synthetic-session"]


async def test_managed_activation_bearer_refuses_non_holder_with_route_403(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    holds: dict[str, Any],
) -> None:
    holds["value"] = False

    result = await _admit(admission_owner, [BEARER, *IDENTITY_HEADERS])

    assert result.get("admitted") is False, result
    assert result.get("status") == 403, result
    body = result.get("body")
    assert isinstance(body, dict) and set(body) == {"detail"}, result
    assert str(body["detail"]).startswith("managed_activation_refused"), result


async def test_managed_activation_bearer_refuses_dead_token_with_middleware_401(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    live: dict[str, bool],
    holds: dict[str, Any],
) -> None:
    live["value"] = False

    result = await _admit(admission_owner, [BEARER, *IDENTITY_HEADERS])

    assert result == _middleware_refusal("run_inactive")
    assert holds["checked"] == []


async def test_managed_activation_bearer_identity_mismatch_answers_middleware_401(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    holds: dict[str, Any],
) -> None:
    mismatched = [["X-Gobby-Caller-Project-Id", "another-project"], *IDENTITY_HEADERS[1:]]

    result = await _admit(admission_owner, [BEARER, *mismatched])

    assert result == _middleware_refusal("identity_mismatch")
    assert holds["checked"] == []


async def test_managed_activation_bearer_ignores_unforwarded_headers(
    monkeypatch: pytest.MonkeyPatch,
    admission_owner: SimpleNamespace,
    server: _AdmissionServer,
    shutdown_request: _ShutdownRequest,
    break_glass_file: Path,
) -> None:
    credential = break_glass_file.read_text(encoding="utf-8").strip()
    monkeypatch.setattr(AuthService, "validate_session", lambda _self, _token: True)
    # The credential is genuine: Python's verifier admits it from a loopback client.
    direct = Request(
        {
            "type": "http",
            "method": "POST",
            "path": RESTART,
            "raw_path": RESTART.encode(),
            "query_string": b"",
            "headers": [(BREAK_GLASS_HEADER.lower().encode(), credential.encode())],
            "client": ("127.0.0.1", 50000),
            "server": ("127.0.0.1", 60887),
            "scheme": "http",
        }
    )
    assert server.auth_service.break_glass_admits(direct) is True
    unforwarded = [[BREAK_GLASS_HEADER, credential], ["Cookie", "gobby_session=synthetic"]]

    result = await _admit(admission_owner, unforwarded)

    # Only the managed credential is judged, and none was sent.
    assert result == _middleware_refusal("missing_auth", middleware_auth._LOGIN_GUIDANCE)


async def test_managed_activation_signed_headers_off_a_signed_route_take_the_bearer_path(
    admission_owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    holds: dict[str, Any],
) -> None:
    # The shutdown route takes no signed request, so the middleware judges its bearer instead.
    headers = [*_signed_headers(_fresh_nonce()), BEARER, *IDENTITY_HEADERS]

    result = await _admit(
        admission_owner, headers, raw_path=SHUTDOWN, query_string="restart_supervisor=true"
    )

    assert result == {"admitted": True}
    assert holds["checked"] == ["synthetic-session"]


async def test_managed_activation_returns_inside_budget(
    admission_owner: SimpleNamespace,
    server: _AdmissionServer,
    shutdown_request: _ShutdownRequest,
) -> None:
    server.blocked = True
    started = time.monotonic()

    with pytest.raises(TimeoutError):
        await _admit(admission_owner, [BEARER, *IDENTITY_HEADERS], budget_ms=SHORT_BUDGET_MS)

    elapsed = time.monotonic() - started
    assert elapsed < SHORT_BUDGET_MS / 1000 + BUDGET_SLACK_SECONDS, f"took {elapsed:.3f} s"
    assert server.entered.is_set(), "the admission never reached the database call"


async def test_managed_activation_aborts_on_shutdown_request(
    admission_owner: SimpleNamespace,
    server: _AdmissionServer,
    shutdown_request: _ShutdownRequest,
) -> None:
    server.blocked = True
    task = asyncio.create_task(_admit(admission_owner, [BEARER, *IDENTITY_HEADERS]))
    try:
        await _until(lambda: server.entered.is_set() or task.done(), 1.0)
        assert server.entered.is_set(), f"the admission never started; it returned {_outcome(task)}"

        shutdown_request.event.set()
        done, _ = await asyncio.wait({task}, timeout=ABORT_BOUND_SECONDS)

        assert task in done, f"the op did not return within {ABORT_BOUND_SECONDS} s"
        assert task.result() == {"aborted": True}
        assert admission_owner in shutdown_request.owners
    finally:
        task.cancel()


async def test_managed_activation_answers_aborted_when_shutdown_lands_as_it_finishes(
    monkeypatch: pytest.MonkeyPatch,
    admission_owner: SimpleNamespace,
    server: _AdmissionServer,
    shutdown_request: _ShutdownRequest,
) -> None:
    finish = server.run_db

    async def run_db_then_shutdown(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        result = await finish(func, *args, **kwargs)
        shutdown_request.event.set()
        return result

    monkeypatch.setattr(server, "run_db", run_db_then_shutdown)

    result = await _admit(admission_owner, [BEARER, *IDENTITY_HEADERS])

    # A shutdown request set before the op replies wins over the finished admission.
    assert result == {"aborted": True}


def test_proof_and_admission_registrations_decode_their_params() -> None:
    proof = ops.OPS.get(PROOF_OP)
    admission = ops.OPS.get("admit_managed_activation")
    assert proof is not None, f"{PROOF_OP} is not registered"
    assert admission is not None, "admit_managed_activation is not registered"

    assert proof.params["action"].decode("poll") == "poll"
    with pytest.raises(DecodeError):
        proof.params["action"].decode("stop")
    assert proof.params["proof_id"].decode("abc") == "abc"
    assert admission.params["budget_ms"].decode(4500) == 4500
    with pytest.raises(DecodeError):
        admission.params["budget_ms"].decode("4500")
    for name in ("method", "raw_path", "query_string", "body", "headers"):
        assert admission.params[name].decode("text") == "text"
