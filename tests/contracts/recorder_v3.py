"""Recorder and replay driver for the schema 3 corpus over an isolated Python daemon.

Guard first: ``open_run_database`` refuses any URL that fails the hub guard, creates a
``gobby_harness_<pid>_<hex>`` database on the test hub, sweeps dead-pid runs, and drops the
database at teardown. ``recorder_daemon_v3`` starts the daemon on that database.

Per case, in order: seeds run (not asserted), the before-snapshot of every db_delta table is
taken, capture listeners open, the request is sent, captures drain, the after-snapshot is taken.
Every observed value is normalized by normalizers_v3 before it is compared or recorded.

Run as a module to record: ``uv run --no-sync python -m tests.contracts.recorder_v3``. It reads
the unrecorded templates in ``tests/contracts/v3/templates`` raw and writes the recorded cases to
``tests/contracts/v3``.
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import queue
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import ExitStack, closing, contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import httpx
import psycopg
from psycopg import sql
from websockets.sync.client import connect

from scripts.parity_waivers import Waiver
from tests.contracts import (
    b64json_placeholder,
    corpus_v3,
    http_corpus,
    pilot_large_body,
    pilot_replay,
    pilot_send,
    pilot_writer,
    platform_http,
    recorder_v3_pins,
    recorder_v3_seeds,
)
from tests.contracts.catalog import daemon_cases, post_answer_wait
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider
from tests.contracts.catalog.fakes.qdrant import HoldableProxy
from tests.contracts.cli_send_policy import check_cli_send
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.http_corpus import CorpusError
from tests.contracts.normalizers_v3 import (
    Window,
    json_form,
    normalize_captures,
    normalize_document,
    unordered_key,
)
from tests.contracts.recorder_admin import (
    ADMIN_FAMILY,
    ADMIN_REQUEST_TIMEOUT_SECONDS,
    FIXTURES,
    AdminContext,
    activation_probe_wait,
    admin_daemon_environment,
    assert_sandbox_flags_off,
    case_marker_captures,
    final_marker_reads,
    marker_digest,
)
from tests.contracts.recorder_daemon_v3 import own_run_daemon
from tests.contracts.recorder_v3_captures import PgNotifyCapture as PgNotifyCapture
from tests.contracts.recorder_v3_captures import WsPublishCapture as WsPublishCapture
from tests.contracts.recorder_v3_captures import (
    check_home_captures,
    home_captures,
    home_files_root,
)
from tests.contracts.recorder_v3_captures import pg_notify_capture as pg_notify_capture
from tests.contracts.recorder_v3_captures import ws_publish_capture as ws_publish_capture
from tests.contracts.recorder_v3_delta import files_captures as files_captures
from tests.contracts.recorder_v3_delta import files_delta as files_delta
from tests.contracts.recorder_v3_delta import snapshot_files as snapshot_files
from tests.contracts.recorder_v3_delta import snapshot_table as snapshot_table
from tests.contracts.recorder_v3_delta import table_delta as table_delta
from tests.contracts.recorder_v3_isolation import (
    require_provider_edge,
    role_issuer_block,
    role_issuers_checked,
)
from tests.contracts.recorder_v3_llm import LLM_EDGE_CHANNEL, LlmEdgeCapture, prime_llm_edge, settle
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_support import (
    CAPTURE_CAP_SECONDS,
    CAPTURE_QUIET_SECONDS,
    ProviderEdgeCapture,
    ProviderEdgeLog,
    check_after_activation,
    fill_captured,
    recorded_db_delta,
    recorder_credential_headers,
    refuse_pending_captures,
    seed_sql_path,
    send_mcp_rest,
    with_captured_values,
)
from tests.contracts.recorder_v3_support import RecorderError as RecorderError
from tests.contracts.recorder_v3_support import send_seed_http as send_seed_http
from tests.e2e import conftest as e2e
from tests.fixtures.hub_guard import (
    HARNESS_DATABASE_PATTERN,
    GuardMode,
    HubGuard,
    check_derived_url,
    check_test_hub,
    derive_run_url,
    harness_database_name,
    maintenance_url,
    sweep_dead_pid,
)

V3_DIR = corpus_v3.V3_DIR
TEMPLATE_DIR = V3_DIR / "templates"
SEED_DIR = V3_DIR / "seeds"
REPO_ROOT = Path(__file__).resolve().parents[2]
GLOB_ALL = "*"
# The front door proxies to its backend runner at its own port plus this offset.
BACKEND_PORT_OFFSET = 100


@dataclass(frozen=True)
class RunDatabase:
    """One per-run database: its name, its derived URL, and the guarded base it derives from."""

    name: str
    url: str
    base_url: str

    @contextmanager
    def connect(self) -> Iterator[psycopg.Connection[Any]]:
        with psycopg.connect(self.url, autocommit=True) as connection:
            yield connection


def sweep_dead_runs(admin_base_url: str) -> list[str]:
    """Drop every harness database whose pid is dead; keep the live ones and other names."""
    return sweep_dead_pid(maintenance_url(admin_base_url), pattern=HARNESS_DATABASE_PATTERN)


@contextmanager
def open_run_database(
    *, base_url: str | None = None, env: Mapping[str, str] | None = None
) -> Iterator[RunDatabase]:
    """Create this run's database after the guard accepts the base URL; drop it on exit.

    On exit, success or failure, the managed roles the run database records are dropped first.
    """
    from tests.contracts.recorder_v3_isolation import cleanup_recorded_roles

    source: Mapping[str, str] = os.environ if env is None else env
    url = base_url if base_url is not None else source.get("DATABASE_URL")
    guard: HubGuard = check_test_hub(url, source)
    assert url is not None
    if guard.mode is GuardMode.REHEARSAL:
        # A rehearsal run creates and drops nothing and sweeps nothing. The Python recorder
        # has no rehearsal path, so it refuses before the sweep and before any connection.
        raise RecorderError("rehearsal profiles are not built on the Python recorder (H6)")
    sweep_dead_runs(url)
    token = secrets.token_hex(6)
    name = harness_database_name(os.getpid(), token)
    derived = derive_run_url(guard, name)
    check_derived_url(derived, name)
    admin = maintenance_url(url)
    with psycopg.connect(admin, autocommit=True) as connection:
        connection.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(name)))
    run = RunDatabase(name=name, url=derived, base_url=url)
    try:
        with psycopg.connect(derived, autocommit=True) as connection:
            connection.execute("CREATE EXTENSION IF NOT EXISTS pg_search")
        yield run
    finally:
        try:
            cleanup_recorded_roles(run, run_token=token)
        finally:
            with psycopg.connect(admin, autocommit=True) as connection:
                drop = sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)")
                connection.execute(drop.format(sql.Identifier(name)))


# Seeds: ordered, applied before the before-snapshot, results not asserted.
# The seed kinds a case's preparation applies, besides git, which these steps pass over.
PER_CASE_SEED_KINDS = ("project", "principal", "file", "symlink", "files")


def apply_seed(
    run: RunDatabase,
    steps: Sequence[Mapping[str, Any]],
    *,
    seed_dir: Path = SEED_DIR,
    send_http: Callable[[Mapping[str, Any]], None] | None = None,
    loopback_fakes: Mapping[str, LoopbackProvider] | None = None,
    qdrant_proxy: HoldableProxy | None = None,
    dispatch_step: Callable[[Mapping[str, Any]], bool] | None = None,
    context: AdminContext | None = None,
) -> None:
    """Apply one case's seed steps in order; a failing step fails the run.

    A fixture step names a recorder fixture (``recorder_admin.FIXTURES``), which runs against the
    case's context: an unknown name is refused before anything runs.
    """
    for index, step in enumerate(steps):
        if dispatch_step is not None and dispatch_step(step):
            continue
        if "fixture" in step:
            name = step["fixture"]
            fixture = FIXTURES.get(name)
            if fixture is None:
                raise RecorderError(f"seed step {index}: unknown recorder fixture {name!r}")
            if context is None:
                raise RecorderError(f"seed step {index}: fixture {name!r} needs the case context")
            fixture(context)
        elif "sql" in step:
            text = seed_sql_path(step["sql"], seed_dir=seed_dir).read_text()
            try:
                with psycopg.connect(run.url) as connection:
                    connection.execute(text)
                    connection.commit()
            except psycopg.Error as error:
                raise RecorderError(f"seed step {index} ({step['sql']}) failed: {error}") from error
        elif "http" in step:
            if send_http is None:
                raise RecorderError(f"seed step {index} is an http step with no sender")
            send_http(step["http"])
            if "settle" in step["http"]:
                settle(run.url, step["http"]["settle"], seed_dir=seed_dir)
        elif recorder_v3_seeds.WAIT_HELD_SEED in step:
            recorder_v3_seeds.wait_held(
                step[recorder_v3_seeds.WAIT_HELD_SEED], loopback_fakes or {}
            )
        elif recorder_v3_seeds.HOLD_QDRANT_SEED in step:
            daemon_cases.arm_qdrant_hold(step[recorder_v3_seeds.HOLD_QDRANT_SEED], qdrant_proxy)
        elif "git" in step or next(iter(step), "") in PER_CASE_SEED_KINDS:
            # Per-case seeds: applied before these steps, when the case is prepared.
            continue
        else:
            raise RecorderError(f"seed step {index} is neither sql nor http")


# Senders: one per kind. Each returns the raw answer for normalization.


MCP_PROTOCOL_VERSION = "2025-06-18"
MCP_SESSION_HEADER = "mcp-session-id"
MCP_PROTOCOL_HEADER = "mcp-protocol-version"
MCP_REPLY_TIMEOUT_SECONDS = 60.0
MCP_INITIALIZE_ID = 1
MCP_CALL_ID = 2
# How long a WS case with an ``until`` invocation waits for its awaited reply frame.
WS_UNTIL_CAP_SECONDS = 60.0


def _initialize_message() -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": MCP_INITIALIZE_ID,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "gobby-contract-recorder", "version": "1"},
        },
    }


def _initialized_message() -> dict[str, Any]:
    return {"jsonrpc": "2.0", "method": "notifications/initialized"}


def _call_message(invocation: Mapping[str, Any]) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": MCP_CALL_ID,
        "method": "tools/call",
        "params": {"name": invocation["tool"], "arguments": invocation["arguments"]},
    }


def send_mcp_http(
    client: httpx.Client, invocation: Mapping[str, Any], *, operator: Mapping[str, str]
) -> dict[str, Any]:
    """Run one JSON-RPC tools/call over the streamable HTTP endpoint at /mcp.

    The session is initialized first, then the call is sent with the session and protocol
    headers; the reply is the JSON-RPC message for the call, whatever its result or error.
    """
    headers = {**operator, "Accept": "application/json, text/event-stream"}
    initialized = client.post("/mcp", headers=headers, json=_initialize_message())
    if initialized.status_code != 200:
        raise RecorderError(f"MCP initialize returned {initialized.status_code}")
    session = initialized.headers.get(MCP_SESSION_HEADER)
    if session is None:
        raise RecorderError("MCP initialize returned no session id")
    protocol = _rpc_message(initialized, MCP_INITIALIZE_ID)["result"]["protocolVersion"]
    session_headers = {**headers, MCP_SESSION_HEADER: session, MCP_PROTOCOL_HEADER: protocol}
    notified = client.post("/mcp", headers=session_headers, json=_initialized_message())
    if notified.status_code not in (200, 202):
        raise RecorderError(f"MCP initialized notification returned {notified.status_code}")
    call = client.post("/mcp", headers=session_headers, json=_call_message(invocation))
    return _rpc_message(call, MCP_CALL_ID)


def _rpc_message(response: httpx.Response, rpc_id: int) -> dict[str, Any]:
    """The JSON-RPC message with ``rpc_id`` from a JSON or server-sent-events reply."""
    if "text/event-stream" in response.headers.get("content-type", ""):
        messages = [
            json.loads(line[len("data:") :].strip())
            for line in response.text.splitlines()
            if line.startswith("data:") and line[len("data:") :].strip()
        ]
    else:
        messages = [response.json()]
    for message in messages:
        if message.get("id") == rpc_id:
            return dict(message)
    raise RecorderError(f"no MCP reply with id {rpc_id} in a {response.status_code} response")


def _seal_home(home: Path) -> None:
    """Write the home's bootstrap.yaml at mode 0600 when the home has none.

    The file names two loopback ports that were free when it was written and lie outside the
    operator's range, a files home under the home and no database URL, so a bootstrap reader
    that ignores GOBBY_DAEMON_URL does not dial the operator's default port. A home that already
    has a bootstrap.yaml keeps it: the per-run daemon's home holds that daemon's own file.
    """
    path = home / "bootstrap.yaml"
    if path.exists():
        return
    files_home = home / "files"
    files_home.mkdir(parents=True, exist_ok=True)
    text = (
        "datastore_mode: local\n"
        "bind_host: 127.0.0.1\n"
        f"daemon_port: {e2e.find_free_port()}\n"
        f"websocket_port: {e2e.find_free_port()}\n"
        f"files_home: {files_home}\n"
    )
    try:
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except FileExistsError:
        return
    with os.fdopen(descriptor, "w") as handle:
        handle.write(text)
    path.chmod(0o600)


def _stdio_env(home: Path, daemon_url: str) -> dict[str, str]:
    """The stdio wrapper's environment: its isolated home, the test fence and the per-run daemon.

    The home is sealed first (see _seal_home). GOBBY_DAEMON_URL points the wrapper at the per-run
    daemon. Without it the wrapper's dial comes from the home's bootstrap.yaml, which names
    ports outside the operator's range. GOBBY_TEST_PROTECT with GOBBY_HOME limits its
    daemon scan to the processes whose command line names this home, so no other daemon is found
    or started.
    """
    _seal_home(home)
    return {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(home),
        "GOBBY_HOME": str(home),
        "GOBBY_TEST_PROTECT": "1",
        "GOBBY_DAEMON_URL": daemon_url,
        "PYTHONUNBUFFERED": "1",
    }


def send_mcp_stdio(
    invocation: Mapping[str, Any],
    *,
    home: Path,
    cwd: Path,
    scratch: Path,
    daemon_url: str,
    project_id: str | None = None,
) -> dict[str, Any]:
    """Run one JSON-RPC tools/call through the stdio MCP wrapper, as its clients spawn it.

    The wrapper's environment comes from ``_stdio_env``: the per-run home and the per-run daemon
    URL only, plus ``GOBBY_PROJECT_ID`` when a bound session's project is given, so the wrapper
    names that project as a CLI inside its checkout does. Its stderr goes to a scratch file.
    """
    env = _stdio_env(home, daemon_url)
    if project_id:
        env["GOBBY_PROJECT_ID"] = project_id
    with (scratch / "mcp-stdio-stderr.log").open("w") as stderr:
        process = subprocess.Popen(
            [sys.executable, "-m", "gobby.mcp_proxy.stdio"],
            cwd=cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
            text=True,
        )
        lines: queue.Queue[str | None] = queue.Queue()
        threading.Thread(target=_pump_lines, args=(process.stdout, lines), daemon=True).start()
        try:
            for message in (
                _initialize_message(),
                _initialized_message(),
                _call_message(invocation),
            ):
                assert process.stdin is not None
                process.stdin.write(json.dumps(message) + "\n")
                process.stdin.flush()
            replies: dict[int, dict[str, Any]] = {}
            while MCP_CALL_ID not in replies:
                replies.update(_stdio_reply(lines))
            return dict(replies[MCP_CALL_ID])
        finally:
            process.kill()
            process.wait()


def _pump_lines(stream: Any, lines: queue.Queue[str | None]) -> None:
    for line in stream:
        lines.put(line)
    lines.put(None)


def _stdio_reply(lines: queue.Queue[str | None]) -> dict[int, dict[str, Any]]:
    """The next JSON reply line from the wrapper, keyed by its id; logs on stdout are skipped."""
    while True:
        try:
            line = lines.get(timeout=MCP_REPLY_TIMEOUT_SECONDS)
        except queue.Empty as error:
            raise RecorderError("the stdio MCP wrapper did not reply in time") from error
        if line is None:
            raise RecorderError("the stdio MCP wrapper closed its stdout before replying")
        if line.lstrip().startswith("{"):
            message = json.loads(line)
            if "id" in message:
                return {int(message["id"]): message}


def _await_ws_frame(socket_: Any, until: Any, replies: list[str]) -> None:
    """Collect replies until one holds every field value of ``until``, within the until cap."""
    if not isinstance(until, Mapping) or not until:
        raise RecorderError("invocation.until must be a non-empty object of frame field values")
    deadline = time.monotonic() + WS_UNTIL_CAP_SECONDS
    while (left := deadline - time.monotonic()) > 0:
        try:
            text = str(socket_.recv(timeout=left))
        except TimeoutError:
            break
        replies.append(text)
        frame = _parse_frame(text)
        if isinstance(frame, dict) and all(frame.get(key) == value for key, value in until.items()):
            return
    raise RecorderError(f"no WS reply matched {dict(until)} within {WS_UNTIL_CAP_SECONDS}s")


def send_ws(
    ws_url: str, frames: Sequence[str], *, operator: Mapping[str, str], until: Any = None
) -> list[str]:
    """Send the frames on one connection and collect the text replies until the stream is quiet.

    With ``until`` (an invocation's object of frame field values) the quiet period starts only
    after a reply holding all of them, so a reply that comes after a slow start is collected.
    """
    replies: list[str] = []
    port = int(ws_url.rsplit(":", 1)[1].strip("/"))
    uri, options = pilot_send.ws_connect_arguments(port)
    with connect(uri, additional_headers=dict(operator), **options) as socket_:
        for frame in frames:
            socket_.send(frame)
        if until is not None:
            _await_ws_frame(socket_, until, replies)
        started = time.monotonic()
        while time.monotonic() - started < CAPTURE_CAP_SECONDS:
            try:
                replies.append(str(socket_.recv(timeout=CAPTURE_QUIET_SECONDS)))
            except TimeoutError:
                break
    return replies


def _cli_env(home: Path, daemon_url: str) -> dict[str, str]:
    """The CLI's sealed environment: a temporary home, the test fence and the per-run daemon URL.

    The home is sealed first (see _seal_home). GOBBY_DAEMON_URL sends resolver-based daemon
    calls to the per-run daemon. A caller that reads its port from bootstrap.yaml directly
    gets a port outside the operator's range, never the default port.
    """
    _seal_home(home)
    return {
        "PATH": f"{REPO_ROOT / '.venv' / 'bin'}:/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": str(home),
        "GOBBY_HOME": str(home),
        "GOBBY_TEST_PROTECT": "1",
        "GOBBY_DAEMON_URL": daemon_url,
        "LANG": "C.UTF-8",
        "COLUMNS": "80",
    }


def send_cli(
    argv: Sequence[str], *, stdin: str | None, scratch: Path, daemon_url: str
) -> dict[str, Any]:
    """Run the checkout's gobby entry point in a sealed environment with a temporary home.

    The CLI send policy checks ``argv`` first, with ``scratch`` as the cwd and no run database,
    so a refused argv runs nothing.
    """
    home = scratch / "home"
    home.mkdir(parents=True, exist_ok=True)
    sent = check_cli_send(
        {"name": "send_cli", "invocation": {"argv": list(argv)}},
        home=home,
        cwd=scratch,
        database_url="",
    )
    env = _cli_env(home, daemon_url)
    result = subprocess.run(
        [str(REPO_ROOT / ".venv" / "bin" / "gobby"), *sent.argv],
        input=stdin,
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
        cwd=str(scratch),
    )
    return {"exit": result.returncode, "stdout": result.stdout, "stderr": result.stderr}


# Observation: one case's normalized response and observed values, in declaration order.


@dataclass
class Observation:
    response: Any
    db_delta: list[Any] = field(default_factory=list)
    side_effects: list[Any] = field(default_factory=list)
    tags: tuple[str, ...] = ()


def _normalize_response(
    case: Mapping[str, Any], raw: Any, window: Window, keep: frozenset[str] = frozenset()
) -> Any:
    """Redact the whole response, apply the case's pointer normalizers, then its masks.

    Name redaction leaves each ``keep`` pointer, a place the secret registry already wrote.
    Redaction covers every kind: an HTTP body, a WS frame list and a CLI object alike. A WS
    frame is text, so its JSON is parsed, normalized and masked as a document and re-encoded
    canonically (sorted keys, compact separators); pointers inside a frame therefore address its
    fields. Masks are read under /response, as the comparison reads them. An HTTP answer is
    masked once its unordered collections are sorted and before its field rules run, so a
    positional mask addresses the sorted list.
    """
    rules = case.get("normalizers", {})
    mask = case.get("mask", [])
    if corpus_v3.case_kind(case) == "ws":
        # Parsed in canonical key order, as the Rust replay reads a frame, so two ordinal rules
        # on one frame number its fields in the same order on both sides.
        frames = [json.loads(_canonical_frame(_parse_frame(frame))) for frame in raw]
        response: Any = http_corpus.redact_secrets(frames)
        if rules:
            response = normalize_document({"response": response}, rules, window=window)["response"]
        masked = http_corpus.apply_masks({"response": response}, mask)["response"]
        return [_canonical_frame(frame) for frame in masked]
    response = http_corpus.redact_secrets(json_form(raw), keep)
    expected = case.get("response")
    if (
        corpus_v3.case_kind(case) == "mcp"
        and isinstance(expected, Mapping)
        and expected.get("success") is True
        and isinstance(response, Mapping)
        and response.get("success") is False
    ):
        # Compare the failed envelope before applying rules for a successful result.
        rules = {
            pointer: spec
            for pointer, spec in rules.items()
            if pointer != "/response/result" and not pointer.startswith("/response/result/")
        }
    if corpus_v3.case_kind(case) == "http" and platform_http.unredacted_session_cookie(response):
        raise RecorderError(
            f"{case.get('name')}: the session cookie value is not redacted; its route needs "
            "a /session_cookie/value response secret field"
        )
    if corpus_v3.case_kind(case) == "http":
        # As the Rust comparison does: unordered collections sort first, the masks then apply to
        # the sorted answer, and the field rules observe the masked answer.
        collections = {
            pointer: spec for pointer, spec in rules.items() if unordered_key(spec) is not None
        }
        if collections:
            response = normalize_document({"response": response}, collections, window=window)[
                "response"
            ]
        response = http_corpus.apply_masks({"response": response}, mask)["response"]
        rules = {pointer: spec for pointer, spec in rules.items() if pointer not in collections}
    if rules:
        response = normalize_document({"response": response}, rules, window=window)["response"]
    return http_corpus.apply_masks({"response": response}, mask)["response"]


def _parse_frame(frame: Any) -> Any:
    try:
        return json.loads(frame)
    except (TypeError, ValueError) as error:
        raise RecorderError(f"a WS reply is not JSON: {frame!r}") from error


def _canonical_frame(frame: Any) -> str:
    return json.dumps(frame, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def _run_case(
    run: RunDatabase,
    daemon: Any,
    case: Mapping[str, Any],
    *,
    operator: Mapping[str, str],
    scratch: Path,
    edge: ProviderEdgeLog | None = None,
    registry: SecretRegistry | None = None,
    after_pass_observation: Mapping[str, Any] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    transport: httpx.BaseTransport | None = None,
    on_principals: Callable[[Mapping[str, recorder_v3_seeds.Principal]], None] | None = None,
) -> tuple[Observation, Window]:
    """Run one case end to end and return its raw-but-normalized observation and its window.

    A pilot case's per-case seeds run first, inside the window, so the rows they write carry
    timestamps the window ranks; its request then resolves against what they produced.
    """
    from tests.contracts.catalog.daemon_restart import CaseBinding, case_seed_step
    from tests.contracts.recorder_daemon_v3 import default_vectors_as_token
    from tests.contracts.recorder_v3_case import Prepared, prepare_case, resolve_step
    from tests.contracts.recorder_v3_minted import attachment_ids_as_placeholders as minted_as
    from tests.contracts.recorder_v3_minted import minted_attachment_ids
    from tests.contracts.recorder_v3_seeds import response_paths_as_placeholders

    kind = corpus_v3.case_kind(case)
    seed = case.get("seed", [])
    run_registry = registry if registry is not None else SecretRegistry()
    window_start = datetime.now(UTC)
    # The attachment ids an upload minted, which its answer and its captures write as placeholders.
    minted: list[str] = []
    # An admin lifecycle case keeps its own client, recipes and fixtures (recorder_admin): it is
    # neither a pilot case nor sent through the send policy, and its stop or restart outlasts the
    # usual request timeout.
    admin = case.get("family") == ADMIN_FAMILY
    with ExitStack() as clients, daemon_cases.case_scope(daemon) as cleanup:

        def open_pool(current: Any) -> pilot_send.ClientPool:
            # The send policy pins the numeric loopback origin, so the daemon's port is addressed
            # there. A backend case skips the front door and goes to the backend listener, 100
            # ports above it. The pool signs with the current daemon's run keys.
            port = int(httpx.URL(current.http_url).port or 0)
            if case.get("target") == "backend":
                port += BACKEND_PORT_OFFSET
            origin = f"http://127.0.0.1:{port}"
            return clients.enter_context(
                closing(pilot_send.run_pool(current, origin, run_registry, transport=transport))
            )

        pool = open_pool(daemon)

        def client_for(current: Any) -> httpx.Client:
            nonlocal pool
            pool = open_pool(current)
            return pool.client(case)

        admin_context: AdminContext | None = None
        if admin:
            admin_client = clients.enter_context(
                httpx.Client(base_url=daemon.http_url, timeout=ADMIN_REQUEST_TIMEOUT_SECONDS)
            )
            admin_context = AdminContext(
                client=admin_client,
                operator=operator,
                home=daemon.home,
                database_url=run.url,
                request=case.get("request", {}),
            )
            assert_sandbox_flags_off(run.url)
            binding = CaseBinding(daemon, admin_client, case)
            prepared = Prepared(sent=dict(case))
        else:
            binding = CaseBinding(daemon, pool.client(case), case)
            prepared = prepare_case(
                run, daemon, case, client=binding.client, registry=run_registry, operator=operator
            )
        if on_principals is not None:
            on_principals(prepared.seeded.principals)
        context = prepared.context
        captured: dict[str, str] = {}

        def seed_http(step: Mapping[str, Any]) -> None:
            step, target = fill_captured(step, captured), binding.client
            if context is not None:
                step = resolve_step(step, prepared, str(case.get("name")))
                target = pool.client({**case, "credential": step["credential"]})
            captured.update(
                send_seed_http(
                    target,
                    step,
                    operator=operator,
                    context=context,
                    registry=run_registry,
                    edge=edge,
                )
            )

        llm_edge = prime_llm_edge(case.get("side_effects", []))
        apply_seed(
            run,
            seed,
            send_http=seed_http,
            loopback_fakes=daemon_cases._fakes_of(daemon),
            qdrant_proxy=daemon_cases.qdrant_proxy_of(daemon),
            dispatch_step=lambda step: case_seed_step(step, binding, cleanup, client_for),
            context=admin_context,
        )
        daemon, client = binding.daemon, binding.client
        entries = list(case.get("db_delta", []))
        effects = list(case.get("side_effects", []))
        before = [snapshot_table(run, entry) for entry in entries]
        files_before = {
            index: snapshot_files(
                home_files_root(daemon.home, effect["match"]), effect["match"]["glob"]
            )
            for index, effect in enumerate(effects)
            if effect["channel"] == "files_home_write"
        }
        markers_before = {
            index: marker_digest(daemon.home)
            for index, effect in enumerate(effects)
            if effect["channel"] == "shutdown_marker"
        }
        checkout = prepared.seeded.checkout
        git_before = daemon_cases.case_boundary(daemon, effects, checkout)
        if any(effect["channel"] == "provider_edge" for effect in effects):
            if edge is None:
                raise RecorderError("a provider_edge side effect needs an edge")
            # The case boundary: the edge's generation opens once per case, before any capture
            # view of it exists and before the case's request is sent, and every view shares it.
            edge.clear()
        with ExitStack() as stack:
            captures: dict[int, Any] = {}
            for index, effect in enumerate(effects):
                channel = effect["channel"]
                if channel == "pg_notify":
                    captures[index] = stack.enter_context(
                        pg_notify_capture(run, effect["match"]["channels"])
                    )
                elif channel == "ws_publish":
                    captures[index] = stack.enter_context(
                        ws_publish_capture(
                            f"ws://127.0.0.1:{daemon.ws_port}/",
                            effect["match"]["types"],
                            headers=operator,
                        )
                    )
                elif channel == "provider_edge":
                    assert edge is not None, "the case boundary above requires the edge"
                    captures[index] = stack.enter_context(
                        ProviderEdgeCapture(edge, effect["match"]["hosts"])
                    )
                elif channel == "provider_loopback":
                    captures[index] = stack.enter_context(
                        daemon_cases.loopback_capture(daemon, effect)
                    )
                elif channel == "qdrant_state":
                    captures[index] = daemon_cases.qdrant_state_capture(
                        daemon, effect["match"], case_name=str(case["name"]), run_url=run.url
                    )
                elif channel == "stub_calls":
                    captures[index] = daemon_cases.stub_calls_capture(
                        daemon, effect["match"], seeded=prepared.seeded
                    )
                elif channel == LLM_EDGE_CHANNEL and llm_edge is not None:
                    captures[index] = stack.enter_context(
                        LlmEdgeCapture(
                            llm_edge, effect["match"], run_url=run.url, seed_dir=SEED_DIR
                        )
                    )
                elif channel == "external_argv":
                    from tests.contracts import recorder_v3_cli

                    root = recorder_v3_cli.cli_sandbox_root(scratch, str(case["family"]))
                    captures[index] = stack.enter_context(
                        recorder_v3_cli.external_argv_capture(root, effect["match"]["tools"])
                    )
                elif channel == "cli_files_write":
                    from tests.contracts.recorder_v3_cli_fixtures import cli_files_capture

                    captures[index] = cli_files_capture(effect["match"])
            # A cli run arms these once its sandbox and cwd fixture are open.
            cli_files = [
                captures[i] for i, e in enumerate(effects) if e["channel"] == "cli_files_write"
            ]

            def deliver(sent: Mapping[str, Any]) -> Any:
                # With a recipe context the prepared send goes out; without one, ``context`` is
                # _send's own default. Either way the seed-captured values are filled in.
                answer = _send(
                    kind,
                    with_captured_values(sent if context is None else prepared.sent, captured),
                    client,
                    daemon,
                    operator=operator,
                    scratch=scratch,
                    context=context,
                    admin=admin_context,
                    run=run,
                    cli_files=cli_files,
                    edge=edge,
                    seeded_checkout=checkout,
                )
                # Only a recipe send mints ids and writes the run's paths as placeholders.
                if context is None:
                    return answer
                minted.extend(minted_attachment_ids(case, answer))
                answer = minted_as(answer, minted=minted)
                # Only a case with a seeded checkout writes the run's own paths as placeholders.
                if prepared.seeded.checkout is None:
                    return answer
                return response_paths_as_placeholders(
                    answer, seeded=prepared.seeded, run_root=daemon.home.parent
                )

            def deliver_masked(sent: Mapping[str, Any]) -> Any:
                # The default vectors fake's port differs per run, so record and replay alike
                # read its base URL as one token.
                url = getattr(daemon, "default_vectors_url", "")
                return default_vectors_as_token(deliver(sent), url)

            sender = _CaseSender(
                run_home=daemon.home, registry=run_registry, deliver=deliver_masked
            )
            collected = pilot_replay.collect_redact_normalize(
                case,
                daemon=sender,
                after_pass_observation=after_pass_observation,
                response_secret_fields=response_secret_fields,
                window_start=window_start if context is not None else None,
            )
            # A declared wait polls its condition after the answer, before captures drain.
            if post_answer_wait.WAIT_KEY in case:
                post_answer_wait.settle_case(
                    case, run_url=run.url, run_root=daemon.home.parent, seeded=prepared.seeded
                )
            drained = {index: capture.drain() for index, capture in captures.items()}
            # Python writes the marker before the route answers; it is read at once, before the
            # stop that follows the answer can run far.
            for index, digest in markers_before.items():
                drained[index] = case_marker_captures(admin_context, daemon.home, digest)
        finished = datetime.now(UTC)
        assert collected.window is not None
        window = Window(start=collected.window.start, end=finished)
        after = [snapshot_table(run, entry) for entry in entries]
        # Outside the case's window and snapshots, so the probe is never part of its answer.
        if kind == "http":
            request = case["request"]
            wait = activation_probe_wait(case, response=collected.response)
            if wait is not None:
                check_after_activation(request["method"], request["path"], client, daemon, wait)
        # The wait is last: a plain shutdown's probe must not be delayed past the worker's grace.
        final_marker_reads(
            admin_context,
            daemon.home,
            effects,
            markers_before,
            drained,
            response=collected.response,
        )
    observed_db = [
        table_delta(b, a, e, window=window) for b, a, e in zip(before, after, entries, strict=True)
    ]
    observed_effects: list[Any] = []
    for index, effect in enumerate(effects):
        if effect["channel"] == "files_home_write":
            root = home_files_root(daemon.home, effect["match"])
            delta = files_delta(files_before[index], snapshot_files(root, effect["match"]["glob"]))
            items: list[Any] = minted_as(home_captures(delta, effect["match"]), minted=minted)
            check_home_captures(items, effect["match"], project_id=prepared.seeded.project_id)
        elif effect["channel"] == "git_delta":
            items = daemon_cases.git_delta_items(
                daemon, effect, git_before[index], checkout, response=collected.response
            )
        else:
            items = drained[index]
        observed_effects.append(
            normalize_captures(items, effect.get("normalizers", {}), window=window)
        )
    lengths = pilot_large_body.sizes(case)
    return Observation(
        response=collected.response,
        db_delta=pilot_large_body.contract(observed_db, lengths),
        side_effects=pilot_large_body.contract(observed_effects, lengths),
        tags=collected.tags,
    ), window


@dataclass
class _CaseSender:
    """The pipeline's view of a recorder daemon: its home, the run registry and one send."""

    run_home: Path
    registry: SecretRegistry
    deliver: Callable[[Mapping[str, Any]], Any]

    def send(self, case: Mapping[str, Any]) -> Any:
        return self.deliver(case)


def _send(
    kind: str,
    case: Mapping[str, Any],
    client: httpx.Client,
    daemon: Any,
    *,
    operator: Mapping[str, str],
    scratch: Path,
    context: Any = None,
    admin: AdminContext | None = None,
    run: RunDatabase | None = None,
    cli_files: Sequence[Any] = (),
    edge: ProviderEdgeLog | None = None,
    seeded_checkout: Path | None = None,
) -> Any:
    """Send one case of the given kind and return its raw response, redacted by kind.

    With a recipe ``context`` the case's declared credential sends its recipe's headers; an admin
    lifecycle case's ``admin`` context builds its recorder-only recipes instead. A cli
    case runs in its family's sealed CLI home, bound to ``daemon`` and the run database ``run``,
    and arms its ``cli_files`` captures just before its child starts. A cli case's child goes
    through ``edge``, the run's provider edge, as the run's daemon does. Each loopback fake URL,
    base64url-JSON and large-body placeholder and fixture URL token is expanded
    here, just before the request leaves.
    """
    from tests.contracts.recorder_v3_case import LANDED_CREDENTIALS as LANDED
    from tests.contracts.recorder_v3_case import case_headers
    from tests.contracts.recorder_v3_mcp_fixtures import bound_cli_session, caller_project, expand

    case = daemon_cases.expand_request_loopbacks(case, daemon)
    case = expand(pilot_large_body.expand(b64json_placeholder.expand(case)), daemon=daemon)

    def credential() -> dict[str, str]:
        return case_headers(
            str(case.get("credential", "none")),
            context=context,
            landed=lambda: recorder_credential_headers(client, case["credential"], operator, admin),
            request=case.get("request"),
        )

    if kind == "http":
        headers = credential()
        request = case["request"]
        headers.update(request["headers"])
        response = client.request(
            request["method"],
            request["path"],
            params=request["query"],
            **platform_http.body_arguments(request, headers),
        )
        # Raw, with allowlisted headers: the pipeline captures declared secrets first, and
        # _normalize_response then redacts by name and masks after sorting unordered collections.
        return http_corpus.collected_response(case, response)
    if kind == "mcp":
        invocation = case["invocation"]
        if invocation["transport"] == "rest":
            rest = operator if context is None else credential()
            return send_mcp_rest(client, invocation, operator=rest)
        if invocation["transport"] == "stdio":
            # A session recipe is bound to the wrapper, as its CLI's SessionStart binds it.
            caller = None if context is None or case["credential"] in LANDED else credential()
            with bound_cli_session(daemon.home, caller) as bound_project:
                return send_mcp_stdio(
                    invocation,
                    home=daemon.home,
                    cwd=daemon.project_dir,
                    scratch=scratch,
                    daemon_url=daemon.http_url,
                    project_id=bound_project,
                )
        # /mcp admits the operator only; a case that seeds a project names it as the caller's.
        project = {} if context is None or not context.project_id else caller_project(context)
        return send_mcp_http(client, invocation, operator={**operator, **project})
    invocation = case["invocation"]
    if kind == "ws":
        return send_ws(
            f"ws://127.0.0.1:{daemon.ws_port}/",
            invocation["frames"],
            operator=operator,
            until=invocation.get("until"),
        )
    if kind == "cli":
        from tests.contracts.recorder_v3_cli import CliProviderEdge, send_cli_case

        if run is None:
            raise RecorderError("a cli case needs its run database")
        if edge is not None and not isinstance(edge, CliProviderEdge):
            raise RecorderError("a cli case's provider edge names no proxy or test authority")
        return send_cli_case(
            case,
            run=run,
            daemon=daemon,
            scratch=scratch,
            cli_files=cli_files,
            edge=edge,
            seeded_checkout=seeded_checkout,
        )
    raise RecorderError(f"unknown kind {kind!r}")


# Replay and recording entries.


def _classify_inputs(observation: Observation) -> tuple[Any, dict[str, Any]]:
    observed = {"db_delta": observation.db_delta, "side_effects": observation.side_effects}
    return observation.response, observed


def replay_case(
    run: RunDatabase,
    daemon: Any,
    case: Mapping[str, Any],
    waivers: Mapping[str, Waiver],
    *,
    operator: Mapping[str, str],
    scratch: Path,
    edge: ProviderEdgeLog | None = None,
) -> http_corpus.ReplayResult:
    """Replay one stored schema 3 case and classify it against its recording or native answer."""
    observation, _window = _run_case(
        run, daemon, case, operator=operator, scratch=scratch, edge=edge
    )
    actual, observed = _classify_inputs(observation)
    return http_corpus.classify_replay(case, actual, waivers, observed=observed)


def _recorded_entries(case: dict[str, Any], observation: Observation) -> None:
    """Attach redacted, masked recorded values to the case's db_delta and side_effects, in place.

    Redaction runs after normalization, as the comparison does, and captures are redacted in full
    (every body and capture). The case's masks then apply at the pointers the comparison uses,
    which address each value under ``recorded``.
    """
    case_name = str(case.get("name", ""))
    recorded: dict[str, Any] = {
        "db_delta": [{"recorded": recorded_db_delta(v, case_name)} for v in observation.db_delta],
        "side_effects": [
            {"recorded": http_corpus.redact_secrets(v)} for v in observation.side_effects
        ],
    }
    masked = http_corpus.apply_masks(recorded, case.get("mask", []))
    for name in ("db_delta", "side_effects"):
        for entry, value in zip(case.get(name, []), masked[name], strict=True):
            entry["recorded"] = value["recorded"]


def record_template(
    run: RunDatabase,
    daemon: Any,
    template: Mapping[str, Any],
    *,
    operator: Mapping[str, str],
    scratch: Path,
    edge: ProviderEdgeLog | None = None,
    registry: SecretRegistry | None = None,
    seed_registry: bool = False,
    role_issuers: Mapping[str, Sequence[str]] | None = None,
    after_pass_observation: Mapping[str, Any] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
) -> dict[str, Any]:
    """Run one raw template and return the recorded case, keys in the frozen order.

    A capture that holds a provider request still in flight is refused, never recorded. With
    ``seed_registry`` the registry first takes the run's secrets. With ``role_issuers`` the
    roles the case newly records in the run database must match that block. The after-pass
    block and the response secret fields go to the observation; the tags it derives follow the
    template's own tags, and a case the after-pass block names is refused unless the marker it
    derived is the block's exception class. ``response_secret_fields`` names the answer's
    secret fields beyond the pilot's.
    """
    if seed_registry and registry is not None:
        pilot_replay._seed_registry(registry, daemon, run)
    case, tags = observe_template(
        run,
        daemon,
        template,
        operator=operator,
        scratch=scratch,
        edge=edge,
        registry=registry,
        role_issuers=role_issuers,
        after_pass_observation=after_pass_observation,
        response_secret_fields=response_secret_fields,
    )
    _refuse_missing_marker(str(case.get("name")), tags, after_pass_observation)
    if not tags:
        return case
    own = list(case.get("tags", []))
    merged = {**case, "tags": [*own, *(tag for tag in tags if tag not in own)]}
    return {key: merged[key] for key in corpus_v3.V3_KEY_ORDER if key in merged}


def _refuse_missing_marker(
    name: str, tags: Sequence[str], after_pass_observation: Mapping[str, Any] | None
) -> None:
    """Refuse an after-pass case whose derived marker is absent or names another class."""
    if after_pass_observation is None or name not in after_pass_observation.get("cases", []):
        return
    expected = f"{pilot_replay.OBSERVED_TAG_PREFIX}{after_pass_observation['exception_class']}"
    if list(tags) != [expected]:
        raise RecorderError(
            f"{name}: the after pass marker is {list(tags)}, not [{expected!r}]; not written"
        )


def observe_template(
    run: RunDatabase,
    daemon: Any,
    template: Mapping[str, Any],
    *,
    operator: Mapping[str, str],
    scratch: Path,
    edge: ProviderEdgeLog | None = None,
    registry: SecretRegistry | None = None,
    role_issuers: Mapping[str, Sequence[str]] | None = None,
    after_pass_observation: Mapping[str, Any] | None = None,
    response_secret_fields: Sequence[Mapping[str, Any]] | None = None,
    transport: httpx.BaseTransport | None = None,
    on_principals: Callable[[Mapping[str, recorder_v3_seeds.Principal]], None] | None = None,
) -> tuple[dict[str, Any], tuple[str, ...]]:
    """Return the recorded case and tags, with any custom transport beneath send policy."""
    case = copy.deepcopy(dict(template))
    with ExitStack() as roles:
        if role_issuers is not None:
            roles.enter_context(
                role_issuers_checked(run, str(case.get("name")), role_issuers, case=case)
            )
        observation, _window = _run_case(
            run,
            daemon,
            case,
            operator=operator,
            scratch=scratch,
            edge=edge,
            registry=registry,
            after_pass_observation=after_pass_observation,
            response_secret_fields=response_secret_fields,
            transport=transport,
            on_principals=on_principals,
        )
    refuse_pending_captures(str(case.get("name", "")), observation.side_effects)
    if "waiver" in case and str(case["waiver"]).endswith(".native-extension"):
        case.pop("response", None)
    else:
        case["response"] = observation.response
    _recorded_entries(case, observation)
    return {key: case[key] for key in corpus_v3.V3_KEY_ORDER if key in case}, observation.tags


def case_bytes(case: Mapping[str, Any]) -> bytes:
    return (json.dumps(case, indent=2, ensure_ascii=False) + "\n").encode()


def read_template(path: Path) -> dict[str, Any]:
    """Read one unrecorded template raw: the loader rejects it, so no validation runs here."""
    document = json.loads(path.read_text())
    if not isinstance(document, dict):
        raise CorpusError(f"{path.name} must be a JSON object")
    return document


def startup_for(family: str, manifest: Mapping[str, Any]) -> Mapping[str, Any] | None:
    """The manifest's startup block for one family, or None when the family has none."""
    startup: Mapping[str, Any] = manifest.get("startup", {})
    entry: Mapping[str, Any] | None = startup.get(family)
    return entry


def record_in_own_run(
    template: Mapping[str, Any],
    *,
    scratch: Path,
    startup: Mapping[str, Any] | None = None,
    edge: FakeEdge | None,
    registry: SecretRegistry | None = None,
) -> dict[str, Any]:
    """Record one template in a run database and a daemon of its own.

    No case reads another case's writes, so every case starts from an empty run. The daemon
    starts from the case family's startup block, if it has one, and routes through the edge,
    which the caller always names: a missing edge is refused before the run database opens.
    A passed registry is seeded with the run's secrets before the case runs. The roles the case
    newly records in the run database must match the role issuer block.
    """
    require_provider_edge(edge, "a recording in its own run")
    with (
        admin_daemon_environment(str(template.get("family", ""))),
        own_run_daemon(startup=startup, edge=edge) as (run, daemon),
    ):
        return record_template(
            run,
            daemon,
            template,
            operator=daemon.operator_headers(),
            scratch=scratch,
            edge=edge,
            registry=registry,
            seed_registry=registry is not None,
            role_issuers=role_issuer_block(),
        )


def main(argv: Sequence[str] | None = None) -> int:
    """Record every template in the templates directory into the corpus directory.

    One provider edge serves the whole run, built before the first daemon and stopped after the
    last. Its test authority lives in the run's scratch directory. With ``--family`` the shared
    family driver records that family's manifest cases group by group instead, in reverse
    manifest order with ``--reverse``, and only the comma-separated names of ``--cases``.
    ``--pins`` with ``--family`` writes the family's pin module and starts no daemon. A run
    without ``--family`` skips every template of a shared family, which its family run records.
    The run's ``recorder-v3-*`` scratch directory is removed when the run ends, however it ends;
    ``--keep-scratch`` keeps it and names it on stderr.
    """
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--templates", type=Path, default=TEMPLATE_DIR)
    parser.add_argument("--out", type=Path, default=V3_DIR)
    parser.add_argument("--family")
    parser.add_argument("--reverse", action="store_true")
    parser.add_argument("--cases")
    parser.add_argument("--pins", action="store_true")
    parser.add_argument("--keep-scratch", action="store_true")
    args = parser.parse_args(argv)
    given = {"--reverse": args.reverse, "--cases": args.cases is not None, "--pins": args.pins}
    for flag in (flag for flag, used in given.items() if used and args.family is None):
        parser.error(f"{flag} needs --family")
    names = None if args.cases is None else [name for name in args.cases.split(",") if name]
    if names == []:
        parser.error("--cases names no case")
    if args.pins:
        recorder_v3_pins.write_pins(args.family)
        return 0
    scratch = Path(tempfile.mkdtemp(prefix="recorder-v3-"))
    edge = FakeEdge(scratch / "edge")
    try:
        (scratch / "edge").mkdir(parents=True, exist_ok=True)
        edge.start()
        if args.family is not None:
            from tests.contracts import pilot_policy
            from tests.contracts.platform_secret_fields import platform_response_secret_fields

            # The replay path's fields: a platform family's minted key or cookie is redacted,
            # and the extra routes match no pilot family's case.
            fields = platform_response_secret_fields(pilot_policy.load_policy())
            pilot_replay.record_family_to(
                args.family,
                out=args.out,
                corpus_dir=V3_DIR,
                scratch=scratch,
                reverse=args.reverse,
                cases=names,
                response_secret_fields=fields,
                edge=edge,
            )
            return 0
        manifest = corpus_v3.load_manifest(V3_DIR)
        shared = set(manifest.get("shared_families", []))
        documents = [read_template(path) for path in sorted(args.templates.glob("*.json"))]
        for document in (doc for doc in documents if doc.get("family") not in shared):
            group = f"{pilot_replay.OWN_PREFIX}{document.get('name', '')}"
            startup = pilot_replay.group_startup(group, str(document.get("family", "")), manifest)
            registry = SecretRegistry()
            case = record_in_own_run(
                document, scratch=scratch, startup=startup, edge=edge, registry=registry
            )
            target = args.out / f"{case['name']}.json"
            pilot_writer.write_committed(target, case, registry=registry, scratch_root=args.out)
            print(f"recorded {case['name']}", file=sys.stderr)
    finally:
        try:
            edge.stop()
        finally:
            if args.keep_scratch:
                print(f"kept scratch {scratch}", file=sys.stderr)
            else:
                shutil.rmtree(scratch)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
