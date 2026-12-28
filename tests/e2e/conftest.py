"""
E2E test configuration and fixtures for Gobby daemon.

Provides fixtures for:
- Spawning isolated daemon processes
- Waiting for daemon readiness
- Capturing daemon logs
- Cleaning up orphan processes
- CLI event simulation
- MCP client connections
"""

import asyncio
import functools
import json
import math
import os
import secrets
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import time
from collections.abc import AsyncGenerator, Callable, Generator, Mapping
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NoReturn, cast

import httpx
import psutil
import pytest
import pytest_asyncio
import yaml
from websockets.exceptions import WebSocketException
from websockets.sync.client import connect as connect_websocket

from gobby.agents.constants import ALL_TERMINAL_ENV_VARS
from gobby.agents.srt_runtime import SrtRuntimeError, verify_srt_installation
from gobby.config.terminal_host import TerminalHostConfig
from gobby.config.terminals import TerminalConfig
from gobby.guard_set_g import socket_dir_from_cmdline
from gobby.terminals.host_manager import TerminalHostManager
from gobby.terminals.host_protocol import read_pidfile, write_pidfile
from gobby.utils.dependency_requirements import SRT_RELEASE
from gobby.utils.local_token import (
    issue_agent_api_token,
    issue_session_api_token,
    read_managed_signing_key,
)
from gobby.utils.session_context import AGENT_RUN_ID_HEADER
from tests.contracts.pilot_teardown import is_resource_tracker
from tests.native_binary_selection import (
    NativeBinarySelectionError,
    select_native_binaries,
)

# Mark all tests in this directory as e2e tests
pytestmark = pytest.mark.e2e

_TERMINAL_E2E_BINARIES = {
    "test_codex_reply_wait_e2e.py": ("gterm",),
    "test_terminal_client_stack.py": ("gterm", "gclient"),
}

# Startup phases can each take up to 65s before reporting their own timeout. The
# stall window is measured from the last startup progress record, not from launch.
ISOLATED_DAEMON_HEALTH_TIMEOUT_SECONDS = 75.0
ISOLATED_DAEMON_HEALTH_CEILING_SECONDS = 300.0
DAEMON_HEALTH_PROBE_TIMEOUT_SECONDS = 0.5
DAEMON_HEALTH_POLL_INTERVAL_SECONDS = 0.25
# Preserve multiple observations even when a caller supplies a deliberately tiny deadline.
DAEMON_HEALTH_MIN_PROBE_ATTEMPTS = 10
DAEMON_HEALTH_LOG_TAIL_CHARS = 4000


class DaemonHealthTimeoutError(AssertionError):
    """An isolated daemon did not become healthy within the startup budget."""

    def __init__(
        self,
        *,
        port: int,
        elapsed_seconds: float,
        reason: str,
        attempts: int,
        connect_refused: int,
        timed_out: int,
        transport_errors: int,
        last_status_code: int | None,
        process_status: str,
        log_tail: str,
        error_log_tail: str,
        mcp_log_tail: str,
        backend_state: str | None,
        thread_stack_tail: str,
        task_stack_tail: str,
        startup_timing_tail: str,
    ) -> None:
        self.port = port
        self.elapsed_seconds = elapsed_seconds
        self.reason = reason
        self.attempts = attempts
        self.connect_refused = connect_refused
        self.timed_out = timed_out
        self.transport_errors = transport_errors
        self.last_status_code = last_status_code
        self.process_status = process_status
        self.log_tail = log_tail
        self.error_log_tail = error_log_tail
        self.mcp_log_tail = mcp_log_tail
        self.backend_state = backend_state
        self.thread_stack_tail = thread_stack_tail
        self.task_stack_tail = task_stack_tail
        self.startup_timing_tail = startup_timing_tail
        super().__init__(
            f"Isolated daemon on port {port} did not serve /api/auth/status after "
            f"{elapsed_seconds:.3f}s ({reason}): attempts={attempts}, connect_refused={connect_refused}, "
            f"timed_out={timed_out}, transport_errors={transport_errors}, "
            f"last_status_code={last_status_code}, process={process_status}\n"
            f"--- daemon log tail ---\n{log_tail}\n"
            f"--- daemon error log tail ---\n{error_log_tail}\n"
            f"--- mcp log tail ---\n{mcp_log_tail}\n"
            f"--- sanitized backend state ---\n{backend_state}\n"
            f"--- failed-process thread stacks ---\n{thread_stack_tail}\n"
            f"--- failed-process task stacks ---\n{task_stack_tail}\n"
            f"--- startup stage timings ---\n{startup_timing_tail}"
        )


def terminal_native_binary_headers(requested_paths: tuple[str, ...]) -> list[str]:
    """Return provenance headers for terminal e2e files in this run."""
    requested: set[str] = set()
    for raw_path in requested_paths:
        path = Path(raw_path.split("::", maxsplit=1)[0]).resolve()
        for filename, binaries in _TERMINAL_E2E_BINARIES.items():
            target = Path(__file__).with_name(filename).resolve()
            if path == target or (path.is_dir() and target.is_relative_to(path)):
                requested.update(binaries)
    ordered = tuple(name for name in ("gterm", "gclient") if name in requested)
    return [binary.header() for binary in select_native_binaries(ordered, required=True)]


def pytest_report_header(config: pytest.Config) -> list[str]:
    """Expose terminal e2e binary identity before qualifying tests run."""
    try:
        return terminal_native_binary_headers(tuple(config.args))
    except NativeBinarySelectionError as exc:
        raise pytest.UsageError(f"terminal e2e binary selection failed: {exc}") from exc


@functools.cache
def build_tree_gclient() -> Path | str:
    """Build ``gclient`` from this tree once: its binary, or the failure report.

    Every failure to build or locate the binary returns a report, so the collection hook
    never aborts the session.
    """
    repo = Path(__file__).resolve().parents[2]
    try:
        build = subprocess.run(
            ["cargo", "build", "-p", "gobby-client", "--bin", "gclient"],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
            timeout=2400.0,
        )
    except subprocess.TimeoutExpired as exc:
        return f"building gclient from the tree timed out after {exc.timeout}s"
    except OSError as exc:
        return f"building gclient from the tree could not run cargo: {exc}"
    if build.returncode != 0:
        return f"building gclient from the tree failed:\n{build.stdout}\n{build.stderr}"
    try:
        metadata = subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps"],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
            timeout=600.0,
        )
    except subprocess.TimeoutExpired as exc:
        return f"cargo metadata timed out after {exc.timeout}s"
    except OSError as exc:
        return f"cargo metadata could not run: {exc}"
    if metadata.returncode != 0:
        return f"cargo metadata failed:\n{metadata.stderr}"
    try:
        target_directory = json.loads(metadata.stdout)["target_directory"]
    except (ValueError, KeyError, TypeError) as exc:
        return f"cargo metadata output is unusable: {exc!r}"
    binary = Path(str(target_directory)) / "debug" / "gclient"
    if not binary.is_file():
        return f"cargo build left no gclient at {binary}"
    return binary


def pytest_collection_finish(session: pytest.Session) -> None:
    """Build the tree's gclient before any test starts, outside each test's timeout.

    A cold build inside the first test's setup can outlast the per-test timeout and kill the
    run. The result is cached here; the fixture reports a failed build on the tests needing it.
    """
    if any("tree_gclient" in getattr(item, "fixturenames", ()) for item in session.items):
        build_tree_gclient()


@pytest.fixture(scope="session")
def tree_gclient() -> Path:
    """Build ``gclient`` from this tree; the installed one may predate the change."""
    built = build_tree_gclient()
    if isinstance(built, str):
        pytest.fail(built)
    return built


@dataclass
class DaemonInstance:
    """An isolated gdaemon supervisor and its contained Python backend."""

    process: subprocess.Popen[bytes]
    pid: int
    http_port: int
    ws_port: int
    project_dir: Path
    gobby_dir: Path
    log_file: Path
    error_log_file: Path
    db_path: Path
    config_path: Path
    command: list[str]
    env: dict[str, str]
    # The front door's self-signed certificate when the fixture serves TLS.
    cert_path: Path | None = None

    @property
    def http_url(self) -> str:
        """HTTP base URL (`https` when the front door serves TLS)."""
        scheme = "https" if self.cert_path else "http"
        return f"{scheme}://localhost:{self.http_port}"

    @property
    def ws_url(self) -> str:
        """WebSocket URL (`wss` when the front door serves TLS)."""
        scheme = "wss" if self.cert_path else "ws"
        return f"{scheme}://localhost:{self.ws_port}"

    @property
    def gobby_home(self) -> Path:
        """Isolated daemon home containing bootstrap state and credentials."""
        return self.config_path.parent

    def is_alive(self) -> bool:
        """Check if daemon process is still running."""
        return self.process.poll() is None

    def read_logs(self) -> str:
        """Read stdout logs."""
        if self.log_file.exists():
            return self.log_file.read_text()
        return ""

    def read_error_logs(self) -> str:
        """Read stderr logs."""
        if self.error_log_file.exists():
            return self.error_log_file.read_text()
        return ""

    def stop(self) -> None:
        """Send SIGTERM to gdaemon, which drains the backend and releases ownership."""
        if self.is_alive():
            self.process.terminate()
            try:
                self.process.wait(timeout=30.0)
            except subprocess.TimeoutExpired:
                terminate_process_tree(self.pid)

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if daemon_health_unavailable(self.http_port):
                return
            time.sleep(0.05)
        pytest.fail(f"Daemon health endpoint on port {self.http_port} remained available")

    def restart(self) -> None:
        """Restart the original gdaemon command with isolated state and ports."""
        if self.is_alive():
            raise RuntimeError("Cannot restart a running daemon")

        with self.log_file.open("ab") as log_f, self.error_log_file.open("ab") as err_f:
            process = subprocess.Popen(
                self.command,
                stdout=log_f,
                stderr=err_f,
                stdin=subprocess.DEVNULL,
                cwd=str(self.project_dir),
                env=self.env,
                start_new_session=True,
            )

        self.process = process
        self.pid = process.pid

        time.sleep(0.5)
        if process.poll() is not None:
            pytest.fail(
                f"Daemon subprocess died immediately with exit code {process.poll()}.\n"
                f"Logs:\n{self.read_logs()}\nError output:\n{self.read_error_logs()}"
            )
        try:
            wait_for_daemon_health(self.http_port, log_file=self.log_file, process=process)
        except DaemonHealthTimeoutError:
            terminate_process_tree(process.pid)
            raise
        if not wait_for_daemon_websocket(self.ws_port, self.gobby_home, timeout=30.0):
            terminate_process_tree(process.pid)
            pytest.fail(
                f"Daemon WebSocket port {self.ws_port} did not become ready within timeout.\n"
                f"Logs:\n{self.read_logs()}\nError logs:\n{self.read_error_logs()}"
            )


def _isolated_native_bin_dir(
    checkout_gdaemon: Path | None, pinned_bin_dir: Path, home_dir: str | Path | None
) -> Path:
    """Copy the native set so test provisioning and locks cannot mutate its source.

    gterm refuses a symlinked executable. Copies also isolate in-place writes,
    unlike hard links. A checkout gdaemon stays a symlink to follow rebuilds, and
    the set is stamped with that gdaemon's identity, as an install of it stamps it,
    so restart preflight checks the other members against the gdaemon that runs.
    """
    from gobby.storage.schema_identity_pin import probe_identity, stamp_bytes
    from gobby.utils.native_bin import IDENTITY_STAMP_NAME, native_bin_name

    composite = Path(tempfile.mkdtemp(prefix="native-bin-", dir=home_dir))
    skipped = {native_bin_name("gdaemon"), IDENTITY_STAMP_NAME} if checkout_gdaemon else set()
    for entry in pinned_bin_dir.iterdir():
        if entry.is_file() and entry.name not in skipped:
            shutil.copy2(entry, composite / entry.name)
    if checkout_gdaemon is not None:
        (composite / checkout_gdaemon.name).symlink_to(checkout_gdaemon.resolve())
        (composite / IDENTITY_STAMP_NAME).write_bytes(stamp_bytes(probe_identity(checkout_gdaemon)))
    return composite


def prepare_daemon_env(
    base_env: dict[str, str] | None = None,
    *,
    home_dir: str | Path | None = None,
) -> dict[str, str]:
    """Prepare environment variables for spawning a daemon subprocess.

    This handles the critical setup that's easy to miss when manually spawning daemons:
    1. Sets PYTHONPATH to include the src directory
    2. Removes parent database overrides so the daemon uses its isolated bootstrap
    3. Clears LLM API keys to avoid external calls
    4. Overrides HOME to isolate the daemon from the real ~/.gobby/

    Args:
        base_env: Base environment dict to modify. If None, copies os.environ.
        home_dir: Override HOME to this directory. When set, all paths using
            ``~/.gobby`` (database, logs, qdrant, session summaries, MCP config)
            resolve inside the test temp dir instead of the real home.

    Returns:
        Environment dict ready for subprocess.Popen
    """
    env = dict(base_env) if base_env is not None else os.environ.copy()

    # Preserve the owning pytest process identity even if the runner is reparented.
    import psutil

    owner = psutil.Process(os.getpid())
    env["GOBBY_E2E_OWNER_PID"] = str(owner.pid)
    env["GOBBY_E2E_OWNER_CREATE_TIME"] = str(owner.create_time())
    from tests.fixtures.e2e_run_cleanup import RUN_ID_ENV

    if run_id := os.environ.get(RUN_ID_ENV):
        env[RUN_ID_ENV] = run_id
    else:
        env.pop(RUN_ID_ENV, None)

    from tests.fixtures.external_write_audit import LOG_ENV, ROOT_ENV

    for name in (ROOT_ENV, LOG_ENV):
        if value := os.environ.get(name):
            env[name] = value
        else:
            env.pop(name, None)

    # Set PYTHONPATH so the daemon can import gobby modules
    root_dir = Path(__file__).parent.parent.parent
    src_dir = root_dir / "src"
    current_pythonpath = env.get("PYTHONPATH", "")
    env["PYTHONPATH"] = f"{src_dir}:{current_pythonpath}" if current_pythonpath else str(src_dir)

    # Remove test-process-specific path overrides so the daemon uses its own
    # isolated config/DB. GOBBY_TEST_PROTECT is forced here: it is the safety
    # guard that prevents stop_daemon / kill_all_gobby_daemons / get_daemon_pid
    # in the spawned daemon (and any subprocesses it forks: agents, hooks, helper
    # CLIs) from reaching the user's real daemon via system-wide psutil discovery.
    env["GOBBY_TEST_PROTECT"] = "1"
    env.pop("GOBBY_DATABASE_PATH", None)
    env.pop("GOBBY_CONFIG_FILE", None)
    # A supervised seat inherits the gdaemon liveness fd; a spawned daemon must not watch it.
    env.pop("GOBBY_SUPERVISOR_FD", None)
    for name in (
        *ALL_TERMINAL_ENV_VARS,
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
        "GOBBY_MACHINE_ID",
        "GOBBY_DAEMON_PORT",
    ):
        env.pop(name, None)

    # Disable any LLM providers to avoid external calls. The memory-helper
    # live smoke is explicitly opt-in and needs the real provider credentials.
    if env.get("GOBBY_LIVE_MEMORY_HELPER_E2E") != "1":
        env["ANTHROPIC_API_KEY"] = ""
        env["OPENAI_API_KEY"] = ""
        env["GEMINI_API_KEY"] = ""

    # Pin native binaries before HOME moves, or ~/.gobby/bin would resolve inside
    # the temp home and the runner could not find the gdaemon front door it
    # spawns. The spawned gdaemon is always this checkout's own build; a
    # GOBBY_NATIVE_BIN_DIR the test already set supplies every other binary.
    from gobby.utils.native_bin import NATIVE_BIN_DIR_ENV, native_bin_dir, native_bin_name
    from tests.fixtures.gdaemon_binary import build_checkout_gdaemon

    # Cargo's target belongs to the invoking checkout, before child identity/cache
    # cleanup removes it. The spawned daemon still receives the cleaned environment.
    checkout_gdaemon = build_checkout_gdaemon(
        root_dir, base_env if base_env is not None else os.environ, native_bin_name("gdaemon")
    )
    pinned_bin_dir = Path(env.get(NATIVE_BIN_DIR_ENV) or native_bin_dir())
    if home_dir is not None or pinned_bin_dir.resolve() != checkout_gdaemon.parent.resolve():
        env[NATIVE_BIN_DIR_ENV] = str(
            _isolated_native_bin_dir(checkout_gdaemon, pinned_bin_dir, home_dir)
        )
    env.setdefault(NATIVE_BIN_DIR_ENV, str(checkout_gdaemon.parent))

    # Override HOME so that ~/.gobby resolves to <temp>/.gobby instead of
    # the user's real home directory. This is the single most effective
    # isolation measure: it catches every expanduser() call in the daemon.
    if home_dir is not None:
        home_path = Path(home_dir)
        env["HOME"] = str(home_path)

    return env


def skip_unless_seat(reason: str) -> NoReturn:
    """Skip a missing operator prerequisite, but fail inside a seat sandbox.

    A seat close gate credits skips as clean, so a seat must see the gap.
    """
    if os.environ.get("SANDBOX_RUNTIME") == "1":
        pytest.fail(f"{reason} (seat sandbox)")
    pytest.skip(reason)


def link_operator_srt(home: Path) -> None:
    """Link the operator's managed SRT into an isolated home, or skip (fail in a seat).

    Spawns fail closed without managed SRT. The isolated home borrows the
    operator install through a symlink and never installs, downloads, or
    writes under ~/.gobby; the install lock lands beside the link.
    """
    operator = Path.home() / ".gobby" / "tools" / "srt" / SRT_RELEASE.version
    if not operator.is_dir():
        skip_unless_seat(f"managed SRT {SRT_RELEASE.version} is not installed at {operator}")
    link = home / "tools" / "srt" / SRT_RELEASE.version
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(operator, target_is_directory=True)
    with pytest.MonkeyPatch.context() as patch:
        patch.setenv("GOBBY_HOME", str(home))
        try:
            verify_srt_installation()
        except (OSError, SrtRuntimeError) as exc:
            skip_unless_seat(
                f"managed SRT {SRT_RELEASE.version} failed verification: {exc}; "
                f"cause: {exc.__cause__}"
            )


def link_spawning_operator_srt(home: Path) -> None:
    """Link the operator SRT for a test that launches agents under it.

    macOS refuses a nested Seatbelt profile (sandbox_apply EPERM), so a seat
    sandbox can never run these spawns; fail there instead of skipping.
    """
    if os.environ.get("SANDBOX_RUNTIME") == "1":
        pytest.fail("SRT agent spawns cannot run inside a seat sandbox: nested sandbox refused")
    link_operator_srt(home)


def name_project_for_seat_spawns(postgres_db: Any) -> None:
    """Rename the seeded project for a test that spawns seats, before its daemon starts.

    Agent workspaces refuse a name with spaces, so a seat of the shared
    "E2E Test Project" fails at sandbox startup. Recorded contracts pin that name.
    """
    postgres_db.execute(
        "UPDATE projects SET name = %s WHERE id = %s",
        ("e2e-seat-project", "00000000-0000-0000-0000-000000000e2e"),
    )


def find_free_port(max_retries: int = 20) -> int:
    """Find an available port that won't collide with any running daemon.

    Binds to 0.0.0.0 so the OS detects conflicts with a production daemon
    also bound to 0.0.0.0. Restricts to port range 30000-40000, well away
    from production's 60887-60889. Also excludes known gobby ports as
    defense-in-depth.
    """
    EXCLUDED_PORTS = {60887, 60888, 60889}
    PORT_MIN, PORT_MAX = 30000, 40000
    for _attempt in range(max_retries):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.bind(("0.0.0.0", 0))
            port = int(s.getsockname()[1])

        if port in EXCLUDED_PORTS or not (PORT_MIN <= port <= PORT_MAX):
            continue

        # Verify port is actually available
        time.sleep(0.05)
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as v:
                v.bind(("0.0.0.0", port))
            return port
        except OSError:
            continue

    # Fallback: explicitly pick from range
    import random

    for _ in range(max_retries):
        port = random.randint(PORT_MIN, PORT_MAX)
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as v:
                v.bind(("0.0.0.0", port))
            return port
        except OSError:
            continue
    raise RuntimeError("Could not find free port for e2e test")


def _postgres_url_for_schema(database_url: str, schema: str) -> str:
    separator = "&" if "?" in database_url else "?"
    return f"{database_url}{separator}options=-csearch_path%3D{schema}"


def _seed_e2e_runtime_state(
    postgres_db: Any,
    project_dir: Path,
    *,
    terminal_host_socket_dir: Path | None = None,
    extra_values: Mapping[str, object] | None = None,
) -> None:
    """Seed installed detection manifests, runtime config and the synthetic E2E project.

    ``extra_values`` are further config rows written in the same patch, so the configuration
    revision the daemon starts at does not change.
    """
    from gobby.agents.detection.registry import sync_bundled_detection_manifests
    from gobby.storage.config_mutations import ConfigMutations, ConfigPatch

    # The temporary project is not a dev checkout, so runner startup does not
    # publish bundled manifests. Model the installed rows required by live probes.
    detection_sync = sync_bundled_detection_manifests(postgres_db)
    assert detection_sync["errors"] == [], detection_sync

    mutations = ConfigMutations(postgres_db)
    values: dict[str, object] = {
        "test_mode": True,
        "memory.dream.enabled": False,
        "gobby-tasks.expansion.enabled": False,
        "gobby-tasks.validation.enabled": False,
        "code_index.enabled": False,
        # The updater downloads absent managed binaries from GitHub into the
        # isolated bin dir, which would break the stamped set `gobby restart` proves.
        "bin_freshness.enabled": False,
        # The refresh launches the user's real provider CLIs from the e2e daemon.
        "provider_capabilities.refresh_enabled": False,
    }
    if terminal_host_socket_dir is not None:
        values["terminal_host.socket_dir"] = str(terminal_host_socket_dir)
    values.update(extra_values or {})
    mutations.patch_internal(
        expected_revision=mutations.repository.current_revision(),
        patch=ConfigPatch(values=values),
        source="e2e-fixture",
    )
    project_id = "00000000-0000-0000-0000-000000000e2e"
    machine_id = "21000000-0000-4000-8000-000000000002"
    postgres_db.execute(
        """
        INSERT INTO projects (id, name, created_at, updated_at)
        VALUES (%s, %s, NOW(), NOW())
        ON CONFLICT (id) DO UPDATE
        SET name = EXCLUDED.name,
            updated_at = EXCLUDED.updated_at
        """,
        (project_id, "E2E Test Project"),
    )
    from gobby.storage.project_checkouts import LocalProjectCheckoutManager
    from gobby.utils.checkout_root import validate_checkout_root
    from tests.fixtures.isolated_checkout import insert_isolated_machine, write_project_marker

    # validate_checkout_root proves the root by its marker, so a bare temp dir
    # (the runtime-contract and single-daemon callers) needs one; the
    # e2e_project_dir fixture already wrote the same marker, and rewriting it
    # is a no-op there (#21671).
    if not (project_dir / ".gobby" / "project.json").exists():
        write_project_marker(project_dir, project_id=project_id, name="E2E Test Project")
    insert_isolated_machine(postgres_db, machine_id)
    root = validate_checkout_root(
        postgres_db,
        project_id=project_id,
        machine_id=machine_id,
        candidate_path=str(project_dir),
        expected_marker_id=project_id,
    )
    LocalProjectCheckoutManager(postgres_db).register(machine_id, project_id, root)


def wait_for_port(port: int, timeout: float = 10.0) -> bool:
    """Wait for a port to become available for connection."""
    start = time.time()
    while time.time() - start < timeout:
        try:
            with socket.create_connection(("localhost", port), timeout=0.5):
                return True
        except (ConnectionRefusedError, OSError, TimeoutError):
            time.sleep(0.1)
    return False


def _startup_progress_count(timings: Path | None) -> int:
    """Count startup progress records: completed stages and import-growth heartbeats."""
    if timings is None:
        return 0
    try:
        lines = timings.read_text(errors="replace").splitlines()
    except OSError:
        return 0
    progress = 0
    for line in lines:
        try:
            record = json.loads(line)
        except ValueError:
            continue  # A record the daemon is still writing.
        if isinstance(record, dict) and record.get("state") in ("completed", "progress"):
            progress += 1
    return progress


def wait_for_daemon_health(
    port: int,
    *,
    log_file: Path | None = None,
    process: subprocess.Popen[bytes] | None = None,
    timeout: float = ISOLATED_DAEMON_HEALTH_TIMEOUT_SECONDS,
    ceiling: float = ISOLATED_DAEMON_HEALTH_CEILING_SECONDS,
    min_attempts: int = DAEMON_HEALTH_MIN_PROBE_ATTEMPTS,
) -> None:
    """Wait for isolated daemon health or raise with bounded startup diagnostics.

    Fails when the process exits, when `timeout` passes without startup progress (a
    newly completed stage or import growth in the stage-timing records), or when
    `ceiling` passes overall.
    """
    from tests.e2e.readiness_capture import capture_readiness_timeout, safe_backend_state

    start = time.monotonic()
    ceiling_at = start + ceiling
    timings = log_file.with_name("startup-timings.jsonl") if log_file is not None else None
    stages_seen = _startup_progress_count(timings)
    last_progress = start
    reason = ""
    attempts = 0
    connect_refused = 0
    timed_out = 0
    transport_errors = 0
    last_status_code: int | None = None
    backend_state: str | None = None

    # This is a plaintext loopback probe, including for TLS front doors. Reuse
    # the client so retries don't reload CA roots and compete with startup.
    with httpx.Client(verify=False, trust_env=False) as client:
        while True:
            remaining = max(ceiling_at - time.monotonic(), 0.0)
            probe_timeout = max(0.001, min(DAEMON_HEALTH_PROBE_TIMEOUT_SECONDS, remaining))
            attempts += 1
            try:
                response = client.get(
                    f"http://127.0.0.1:{port}/api/auth/status",
                    timeout=probe_timeout,
                )
                last_status_code = response.status_code
                backend_state = safe_backend_state(response)
                if response.status_code == 200:
                    return
            except httpx.ConnectError:
                connect_refused += 1
            except httpx.TimeoutException:
                timed_out += 1
            except httpx.TransportError:
                transport_errors += 1

            now = time.monotonic()
            progress = _startup_progress_count(timings)
            if progress > stages_seen:
                stages_seen = progress
                last_progress = now
            if attempts >= min_attempts:
                if process is not None and process.poll() is not None:
                    reason = "daemon process exited"
                elif now >= ceiling_at:
                    reason = f"startup exceeded the {ceiling:g}s ceiling"
                elif now - last_progress >= timeout:
                    reason = f"no startup progress in {timeout:g}s"
                if reason:
                    break
            until_check = min(last_progress + timeout, ceiling_at) - now
            if until_check > 0:
                time.sleep(min(DAEMON_HEALTH_POLL_INTERVAL_SECONDS, until_check))

    elapsed_seconds = time.monotonic() - start
    capture = capture_readiness_timeout(log_file.parent if log_file is not None else None, process)

    def read_tail(path: Path | None, label: str) -> str:
        if path is None:
            return f"<{label} path not provided>"
        try:
            tail = path.read_text(errors="replace")[-DAEMON_HEALTH_LOG_TAIL_CHARS:]
        except OSError as exc:
            return f"<unable to read {path}: {exc}>"
        return tail or f"<{label} is empty: {path}>"

    log_tail = read_tail(log_file, "daemon log")
    error_log_tail = read_tail(
        log_file.with_name("daemon_error.log") if log_file is not None else None,
        "daemon error log",
    )
    mcp_log_tail = read_tail(
        log_file.with_name("mcp.log") if log_file is not None else None,
        "mcp log",
    )
    exit_code = process.poll() if process is not None else None
    process_status = (
        "unavailable"
        if process is None
        else "running"
        if exit_code is None
        else f"exited({exit_code})"
    )
    raise DaemonHealthTimeoutError(
        port=port,
        elapsed_seconds=elapsed_seconds,
        reason=reason,
        attempts=attempts,
        connect_refused=connect_refused,
        timed_out=timed_out,
        transport_errors=transport_errors,
        last_status_code=last_status_code,
        process_status=process_status,
        log_tail=log_tail,
        error_log_tail=error_log_tail,
        mcp_log_tail=mcp_log_tail,
        backend_state=backend_state,
        thread_stack_tail=capture.thread_stack_tail,
        task_stack_tail=capture.task_stack_tail,
        startup_timing_tail=capture.startup_timing_tail,
    )


def probe_daemon_websocket(port: int, home: Path, timeout: float = 10.0) -> str | None:
    """Probe readiness with a complete authenticated handshake and clean close.

    Returns None once ready. Otherwise returns the last failure, so a timeout names
    what refused the handshake (for example an HTTP 503) instead of a bare False.
    """
    deadline = time.monotonic() + timeout
    last_failure = "no handshake attempt completed before the deadline"
    while time.monotonic() < deadline:
        try:
            token = daemon_token(home)
            with connect_websocket(
                f"ws://localhost:{port}",
                additional_headers={"Authorization": f"Bearer {token}"},
                open_timeout=1.0,
                close_timeout=1.0,
                proxy=None,
            ):
                return None
        except (OSError, RuntimeError, TimeoutError, WebSocketException) as error:
            last_failure = f"{type(error).__name__}: {error}"
            time.sleep(0.1)
    return last_failure


def wait_for_daemon_websocket(port: int, home: Path, timeout: float = 10.0) -> bool:
    """Probe readiness with a complete authenticated handshake and clean close."""
    return probe_daemon_websocket(port, home, timeout=timeout) is None


_READINESS_TAIL_LINES = 200


def _bounded_tail(path: Path) -> str:
    """Last lines of a diagnostic file, or a marker when the file is absent."""
    if not path.exists():
        return f"<absent: {path}>"
    lines = path.read_text(errors="replace").splitlines()
    return "\n".join(lines[-_READINESS_TAIL_LINES:])


def daemon_websocket_failure_report(
    port: int, failure: str, home: Path, log_file: Path, error_log_file: Path
) -> str:
    """Failure message for a daemon whose WebSocket never became ready.

    Names the last handshake failure and attaches the startup timings and bounded
    tails of the daemon logs, so the evidence survives fixture teardown.
    """
    timings = _bounded_tail(home / "logs" / "startup-timings.jsonl")
    logs = _bounded_tail(log_file)
    error_logs = _bounded_tail(error_log_file)
    return (
        f"Daemon WebSocket port {port} did not become ready within timeout: {failure}.\n"
        f"Startup timings:\n{timings}\n"
        f"Logs:\n{logs}\nError logs:\n{error_logs}"
    )


def daemon_health_unavailable(port: int) -> bool:
    """Return true when the daemon health endpoint is no longer reachable."""
    try:
        response = httpx.get(
            f"http://localhost:{port}/api/admin/startup-progress",
            timeout=0.2,
        )
        return response.status_code != 200
    except (httpx.ConnectError, httpx.TimeoutException, httpx.ReadTimeout, httpx.ReadError):
        return True


def terminate_process_tree(pid: int, timeout: float = 5.0) -> None:
    """Terminate a process and all its children."""
    try:
        parent = psutil.Process(pid)
        try:
            children = parent.children(recursive=True)
        except (psutil.AccessDenied, PermissionError):
            # macOS sandboxing can block full process enumeration. E2E daemons
            # start in their own session, so the process group is a safe fallback.
            try:
                os.killpg(pid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                pass
            try:
                parent.wait(timeout=timeout / 2)
            except psutil.TimeoutExpired:
                try:
                    os.killpg(pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                try:
                    parent.wait(timeout=1.0)
                except psutil.NoSuchProcess:
                    pass
            except psutil.NoSuchProcess:
                pass
            return

        # A resource tracker ignores SIGTERM and unlinks only at EOF, after the rest of the
        # tree is gone, so it is held out of both waves and killed only if it outlives them.
        trackers = [child for child in children if is_resource_tracker(child)]
        children = [child for child in children if child not in trackers]

        # Terminate children first
        for child in children:
            try:
                child.terminate()
            except psutil.NoSuchProcess:
                pass

        # Wait for children
        gone, alive = psutil.wait_procs(children, timeout=timeout / 2)

        # Force kill remaining children
        killed = alive
        for p in killed:
            try:
                p.kill()
            except psutil.NoSuchProcess:
                pass

        # Terminate parent; its trackers exit once it is gone
        try:
            parent.terminate()
        except psutil.NoSuchProcess:
            pass
        _gone, alive = psutil.wait_procs([parent, *trackers], timeout=timeout / 2)
        if parent in alive:
            try:
                parent.kill()
            except psutil.NoSuchProcess:
                pass
        # One 1.0 s window ends every kill. A tracker gets its first half to exit after the
        # parent, and everything killed must be gone by its end.
        _gone, alive = psutil.wait_procs(alive, timeout=0.5)
        for p in alive:
            try:
                p.kill()
            except psutil.NoSuchProcess:
                pass
        _gone, survivors = psutil.wait_procs([*killed, *alive], timeout=0.5)
        if survivors:
            raise RuntimeError(f"processes outlived SIGKILL: {[p.pid for p in survivors]}")

    except psutil.NoSuchProcess:
        pass


# Records the pytest process that created a host socket directory, so a later
# session can stop hosts orphaned when that process died before teardown.
E2E_HOST_OWNER_FILE = "e2e-owner.pid"
E2E_HOST_SETTLE_SECONDS = 1.0


def keep_e2e_artifacts() -> bool:
    """Test-only: ``GOBBY_E2E_KEEP_ARTIFACTS=1`` keeps the project and socket dirs for diagnosis."""
    return os.environ.get("GOBBY_E2E_KEEP_ARTIFACTS") == "1"


def create_short_dir(root: Path | None = None, prefix: str = "g") -> Path:
    """Create a fresh directory named ``prefix`` plus three hex digits.

    An AF_UNIX path must fit ``sun_path`` (104 bytes on macOS), and sandbox temp
    bases leave little room, so e2e socket directories keep their names short.
    """
    base = root if root is not None else Path(tempfile.gettempdir())
    while True:
        path = base / f"{prefix}{secrets.randbelow(0x1000):03x}"
        try:
            path.mkdir(mode=0o700)
        except FileExistsError:
            continue
        return path.resolve()


def create_host_socket_dir(root: Path | None = None, prefix: str = "g") -> Path:
    """Create a gterm host socket directory owned by this pytest process."""
    socket_dir = create_short_dir(root, prefix)
    (socket_dir / E2E_HOST_OWNER_FILE).write_text(str(os.getpid()))
    return socket_dir


def _hosts_serving(socket_dir: Path) -> list[int]:
    return [
        process.pid
        for process in psutil.process_iter(["cmdline"])
        if socket_dir_from_cmdline(process.info["cmdline"]) == socket_dir
    ]


def _drain_terminal_host(socket_dir: Path) -> None:
    """Drain through the host's own control socket, escalating to TERM and KILL."""
    manager = TerminalHostManager(
        config=TerminalHostConfig(socket_dir=str(socket_dir)),
        terminal_config=TerminalConfig(),
    )
    # Fixture teardown can run inside a test's event loop; drain on a fresh one.
    with ThreadPoolExecutor(max_workers=1) as pool:
        pool.submit(asyncio.run, manager.stop(drain_host=True)).result()


def stop_terminal_host(socket_dir: Path) -> None:
    """Stop every detached gterm host serving ``socket_dir``.

    The host outlives its daemon by design, so stopping the daemon leaves it
    running. Only a process whose command line is ``gterm host`` with this
    exact ``--socket-dir`` is stopped. A daemon torn down mid-spawn can exec
    its host after the first look, so the directory must stay quiet for
    ``E2E_HOST_SETTLE_SECONDS`` before teardown may delete it: deleting it
    under a live host drops the owner marker and no later reap finds the host.
    """
    resolved = socket_dir.resolve()
    quiet_until = time.monotonic() + E2E_HOST_SETTLE_SECONDS
    while True:
        hosts = _hosts_serving(resolved)
        if hosts:
            # The spawner can die between starting the host and recording its pid.
            if read_pidfile(resolved) not in hosts:
                write_pidfile(resolved, hosts[0])
            _drain_terminal_host(resolved)
            if survivors := set(_hosts_serving(resolved)) & set(hosts):
                raise RuntimeError(f"gterm host {sorted(survivors)} survived drain of {resolved}")
            quiet_until = time.monotonic() + E2E_HOST_SETTLE_SECONDS
        elif time.monotonic() >= quiet_until:
            return
        time.sleep(0.05)


def reap_orphaned_terminal_hosts(root: Path) -> None:
    """Stop hosts in ``root`` whose owning pytest process is gone, then drop their dirs."""
    for marker in root.glob(f"*/{E2E_HOST_OWNER_FILE}"):
        try:
            owner_pid = int(marker.read_text().strip())
        except (OSError, ValueError):
            continue
        if psutil.pid_exists(owner_pid):
            continue
        stop_terminal_host(marker.parent)
        shutil.rmtree(marker.parent, ignore_errors=True)


@pytest.fixture(scope="session", autouse=True)
def _reap_orphaned_terminal_hosts() -> None:
    roots = {Path(tempfile.gettempdir()).resolve()}
    if override := os.environ.get("CLAUDE_CODE_TMPDIR"):
        roots.add(Path(override).resolve())
    for root in roots:
        reap_orphaned_terminal_hosts(root)


@pytest.fixture(scope="function")
def e2e_project_dir() -> Generator[Path]:
    """Create an isolated project directory for E2E tests.

    The cleanup's ``ignore_errors=True`` protects against ENOTEMPTY on macOS when a
    daemon subprocess (or one of its helpers — gcode, CLI tools, etc.) still
    holds file descriptors inside the tree at teardown. terminate_process_tree
    gives children a few seconds to exit, but the kernel may still report a
    directory as non-empty briefly after. Without this flag, the whole test
    errors at teardown even though the assertions already passed.
    """
    tmpdir = tempfile.mkdtemp(prefix="gobby_e2e_")
    try:
        project_dir = Path(tmpdir).resolve()
        build_e2e_project(project_dir)
        yield project_dir
    finally:
        if not keep_e2e_artifacts():
            shutil.rmtree(tmpdir, ignore_errors=True)


# The identity and clock of the E2E project's initial commit, so its SHA never varies.
E2E_INITIAL_COMMIT_ENV = {
    "GIT_AUTHOR_NAME": "Test User",
    "GIT_AUTHOR_EMAIL": "test@example.com",
    "GIT_AUTHOR_DATE": "1700000000 +0000",
    "GIT_COMMITTER_NAME": "Test User",
    "GIT_COMMITTER_EMAIL": "test@example.com",
    "GIT_COMMITTER_DATE": "1700000000 +0000",
}


def build_e2e_project(
    project_dir: Path, *, git: bool = True, initial_branch: str | None = None
) -> None:
    """Populate an empty directory as the E2E project: marker, pipelines and (by default) git.

    ``git=False`` builds a plain directory for proofs that never touch clones or worktrees.
    ``initial_branch`` names the first branch; without it git follows the host default.
    """
    gobby_dir = project_dir / ".gobby"
    gobby_dir.mkdir(parents=True, exist_ok=True)
    (project_dir / "README.md").write_text("# E2E Test Project\n")

    if git:
        # Initialize git repository for clone/worktree tests
        init = ["git", "init"]
        if initial_branch is not None:
            init += ["--initial-branch", initial_branch]
        subprocess.run(init, cwd=project_dir, capture_output=True, check=True)
        subprocess.run(
            ["git", "config", "user.email", "test@example.com"],
            cwd=project_dir,
            capture_output=True,
            check=True,
        )
        subprocess.run(
            ["git", "config", "user.name", "Test User"],
            cwd=project_dir,
            capture_output=True,
            check=True,
        )
        # Create initial commit (needed for worktree/clone operations). Its identity and dates
        # are pinned over any ambient GIT_* variables, and no signing or hook can add to it, so
        # its SHA is the same on every run.
        subprocess.run(["git", "add", "."], cwd=project_dir, capture_output=True, check=True)
        subprocess.run(
            [
                "git",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-m",
                "Initial commit",
            ],
            cwd=project_dir,
            capture_output=True,
            check=True,
            env={**os.environ, **E2E_INITIAL_COMMIT_ENV},
        )

    (gobby_dir / "project.json").write_text(
        json.dumps({"id": "00000000-0000-0000-0000-000000000e2e", "name": "E2E Test Project"})
    )

    # Copy shared pipelines for spawn_agent tests
    from gobby.workflows.sync_pipelines import get_bundled_pipelines_path

    shared_pipelines = get_bundled_pipelines_path()
    if shared_pipelines.exists():
        target_workflows = gobby_dir / "workflows"
        target_workflows.mkdir(parents=True, exist_ok=True)
        for wf_file in shared_pipelines.glob("*.yaml"):
            shutil.copy2(wf_file, target_workflows / wf_file.name)


@pytest.fixture(scope="function")
def e2e_home_dir(e2e_project_dir: Path) -> Path:
    """Isolated daemon home, nested in the project by default.

    A module that spawns agents under managed SRT overrides this with
    ``e2e_srt_spawn_home``: a home inside the agent workspace is refused.
    """
    return e2e_project_dir / ".gobby-home"


@pytest.fixture(scope="function")
def e2e_srt_spawn_home() -> Generator[Path]:
    """Private daemon home outside the agent workspace, for managed SRT spawns.

    The sensitive-path contract (``assert_sensitive_path_contract``) refuses a
    sandbox allow path containing ``GOBBY_HOME`` credentials such as
    ``bootstrap.yaml`` or ``.secret_kek``. A spawn whose workspace is the
    project directory must therefore run against a home outside that directory.
    """
    home = Path(tempfile.mkdtemp(prefix="gobby_e2e_home_")).resolve()
    try:
        yield home
    finally:
        shutil.rmtree(home, ignore_errors=True)


@pytest.fixture(scope="function")
def e2e_config(
    e2e_project_dir: Path,
    e2e_home_dir: Path,
    postgres_database_url: str,
    postgres_schema: str,
    postgres_db: Any,
) -> Generator[tuple[Path, int, int]]:
    """Create an isolated config file with unique ports."""
    _ = postgres_db  # Fixture side effect: migrated and reset isolated Postgres schema.

    # The gdaemon front door takes the public pair and proxies to the runner's
    # backend pair (public + 100), so all four ports must be free and distinct.
    ports: list[int] = []
    while len(ports) < 2:
        port = find_free_port()
        if {port, port + 100} & {*ports, *(taken + 100 for taken in ports)}:
            continue
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
                probe.bind(("0.0.0.0", port + 100))
        except OSError:
            continue
        ports.append(port)
    http_port, ws_port = ports

    gobby_home = e2e_home_dir
    gobby_home.mkdir(parents=True, exist_ok=True)

    # Pin the daemon's machine identity to the synthetic id the e2e suite
    # registers sessions with. Machine-ownership enforcement (c55fccf31)
    # rejects explicit foreign machine ids at registration, and the daemon
    # subprocess resolves identity from this home — test-side patches can't
    # reach it.
    (gobby_home / "machine_id").write_text("21000000-0000-4000-8000-000000000002")

    config_path = gobby_home / "config.yaml"
    db_path = gobby_home / "hub-postgres.db"
    log_dir = gobby_home / "logs"
    log_dir.mkdir(parents=True, exist_ok=True)

    postgres_url = _postgres_url_for_schema(postgres_database_url, postgres_schema)

    # Runtime configuration is PostgreSQL-owned. The legacy config.yaml below
    # remains input coverage for bootstrap-path resolution only.
    terminal_host_socket_dir = create_host_socket_dir()
    _seed_e2e_runtime_state(
        postgres_db,
        e2e_project_dir,
        terminal_host_socket_dir=terminal_host_socket_dir,
    )

    config_content = f"""
daemon_port: {http_port}
test_mode: true
database_url: "{db_path}"

websocket:
  enabled: true
  port: {ws_port}
  ping_interval: 30
  ping_timeout: 10

logging:
  client: "{log_dir}/client.log"
  client_error: "{log_dir}/client_error.log"

session_lifecycle:
  idle_timeout_minutes: 60
  max_sessions_per_machine: 10
  cleanup_interval_minutes: 5

gobby-tasks:
  expansion:
    enabled: false
  validation:
    enabled: false

code_index:
  enabled: false

embeddings:
  api_base: "http://127.0.0.1:11434/v1"

memory:
  dream:
    enabled: false

session_summary:
  summary_file_path: "{gobby_home}/session_summaries"
"""

    config_path.write_text(config_content)

    # Write bootstrap.yaml so the runner picks up ports and db_path
    # (load_config Phase 1 reads bootstrap.yaml, not config.yaml)
    bootstrap_path = gobby_home / "bootstrap.yaml"
    files_home = gobby_home / "files"
    files_home.mkdir(exist_ok=True)
    bootstrap_content = f"""
hub_backend: postgres
database_url: {postgres_url}
daemon_port: {http_port}
bind_host: localhost
websocket_port: {ws_port}
files_home: {files_home}
front_door:
  enabled: true
"""
    bootstrap_path.write_text(bootstrap_content)
    bootstrap_path.chmod(0o600)
    from gobby.storage.api_keys import ensure_local_api_key

    ensure_local_api_key(postgres_db, "21000000-0000-4000-8000-000000000002", bootstrap_path)

    yield config_path, http_port, ws_port

    stop_terminal_host(terminal_host_socket_dir)
    if not keep_e2e_artifacts():
        shutil.rmtree(terminal_host_socket_dir, ignore_errors=True)


@pytest.fixture(scope="function")
def e2e_pre_daemon_setup() -> None:
    """Optional per-test setup that must run after DB reset and before daemon start."""


@pytest.fixture(scope="function")
def daemon_instance(
    request: pytest.FixtureRequest,
    e2e_project_dir: Path,
    e2e_config: tuple[Path, int, int],
    e2e_pre_daemon_setup: None,
) -> Generator[DaemonInstance]:
    """
    Spawn an isolated daemon instance for E2E testing.

    An indirect parameter of `"self-signed"` serves the public ports over TLS;
    the default (or `None`) keeps plaintext. Yields a DaemonInstance with running
    daemon, then cleans up on teardown.
    """
    _ = e2e_pre_daemon_setup
    yield from spawn_daemon_instance(
        e2e_project_dir, e2e_config, tls=getattr(request, "param", None)
    )


def native_daemon_command(env: dict[str, str], backend_command: list[str]) -> list[str]:
    """Launch this checkout's supervisor with an isolated Python backend."""
    from gobby.utils.native_bin import NATIVE_BIN_DIR_ENV, native_bin_name

    binary = Path(env[NATIVE_BIN_DIR_ENV]) / native_bin_name("gdaemon")
    if not binary.is_file():
        raise FileNotFoundError(f"isolated native daemon is missing: {binary}")
    env["GOBBY_BACKEND_COMMAND"] = json.dumps(backend_command)
    return [str(binary), "serve"]


def spawn_daemon_instance(
    e2e_project_dir: Path,
    e2e_config: tuple[Path, int, int],
    *,
    tls: str | None = None,
    runner_module: str = "gobby.runner",
) -> Generator[DaemonInstance]:
    """Spawn the isolated daemon."""
    yield from _start_daemon_instance(
        e2e_project_dir, e2e_config, tls=tls, runner_module=runner_module
    )


def _start_daemon_instance(
    e2e_project_dir: Path,
    e2e_config: tuple[Path, int, int],
    *,
    tls: str | None = None,
    runner_module: str = "gobby.runner",
) -> Generator[DaemonInstance]:
    """Spawn the isolated daemon; `tls="self-signed"` puts the front door on TLS.

    The certificate pair lives under the fixture's isolated home, and readiness
    probes stay plaintext: the front door serves loopback plaintext on its TLS port.
    `runner_module` lets a test bootstrap wrap the genuine runner; restart reuses it.
    """
    config_path, http_port, ws_port = e2e_config
    gobby_home = config_path.parent
    log_dir = gobby_home / "logs"

    cert_path: Path | None = None
    if tls is not None:
        cert_path = gobby_home / "tls" / "front_door.crt"
        bootstrap_path = gobby_home / "bootstrap.yaml"
        bootstrap = yaml.safe_load(bootstrap_path.read_text())
        bootstrap["front_door"]["tls"] = {
            "mode": tls,
            "cert": str(cert_path),
            "key": str(gobby_home / "tls" / "front_door.key"),
        }
        bootstrap_path.write_text(yaml.safe_dump(bootstrap))

    log_file = log_dir / "daemon.log"
    error_log_file = log_dir / "daemon_error.log"
    # Pre-create the stage-timing file: the supervisor records waits only when it exists,
    # and a lease-lock wait can block before the readiness bootstrap creates it.
    (log_dir / "startup-timings.jsonl").touch()

    # Use prepare_daemon_env for consistent isolation (PYTHONPATH, API keys,
    # env cleanup, and HOME override so ~/.gobby resolves inside the temp dir)
    env = prepare_daemon_env(home_dir=gobby_home)
    env["GOBBY_CONFIG"] = str(config_path)
    env["GOBBY_HOME"] = str(gobby_home)

    backend_command = [
        sys.executable,
        str(Path(__file__).with_name("readiness_bootstrap.py")),
        runner_module,
        "--config",
        str(config_path),
    ]
    command = native_daemon_command(env, backend_command)

    # Start daemon process
    with open(log_file, "w") as log_f, open(error_log_file, "w") as err_f:
        process = subprocess.Popen(
            command,
            stdout=log_f,
            stderr=err_f,
            stdin=subprocess.DEVNULL,
            cwd=str(e2e_project_dir),
            env=env,
            start_new_session=True,
        )

    # Brief delay to catch immediate failures
    time.sleep(0.5)
    if process.poll() is not None:
        error_logs = error_log_file.read_text() if error_log_file.exists() else ""
        logs = log_file.read_text() if log_file.exists() else ""
        pytest.fail(
            f"Daemon subprocess died immediately with exit code {process.poll()}.\n"
            f"Logs:\n{logs}\nError output:\n{error_logs}"
        )

    instance = DaemonInstance(
        process=process,
        pid=process.pid,
        http_port=http_port,
        ws_port=ws_port,
        project_dir=e2e_project_dir,
        gobby_dir=e2e_project_dir / ".gobby",
        log_file=log_file,
        error_log_file=error_log_file,
        db_path=gobby_home / "hub-postgres.db",
        config_path=config_path,
        command=command,
        env=env,
        cert_path=cert_path,
    )

    try:
        wait_for_daemon_health(http_port, log_file=log_file, process=process)
    except DaemonHealthTimeoutError:
        terminate_process_tree(process.pid)
        raise

    # HTTP health check passes as soon as /api/auth/status responds, but the
    # WebSocket server comes up on a separate port and can lag by a few hundred
    # ms. Tests like test_daemon_listens_on_configured_ports race against that
    # gap — probe the WS port explicitly so it's listening before yield.
    failure = probe_daemon_websocket(ws_port, gobby_home, timeout=10.0)
    if failure is not None:
        report = daemon_websocket_failure_report(
            ws_port, failure, gobby_home, instance.log_file, instance.error_log_file
        )
        terminate_process_tree(process.pid)
        pytest.fail(report)

    yield instance

    # Cleanup
    if instance.is_alive():
        terminate_process_tree(instance.pid)


@pytest_asyncio.fixture
async def async_daemon_instance(
    daemon_instance: DaemonInstance,
) -> AsyncGenerator[DaemonInstance]:
    """Async-compatible daemon instance fixture."""
    yield daemon_instance


@pytest.fixture(scope="function")
def daemon_client(daemon_instance: DaemonInstance) -> Generator[httpx.Client]:
    """HTTP client configured for daemon instance."""
    with authenticated_daemon_client(daemon_instance) as client:
        yield client


@pytest_asyncio.fixture
async def async_daemon_client(
    daemon_instance: DaemonInstance,
) -> AsyncGenerator[httpx.AsyncClient]:
    """Async HTTP client configured for daemon instance."""
    async with authenticated_async_daemon_client(daemon_instance) as client:
        yield client


def daemon_token(gobby_home: Path) -> str:
    """Read the isolated daemon's current bootstrap API key."""
    from gobby.utils.local_token import read_local_api_token

    token = read_local_api_token(gobby_home / "bootstrap.yaml")
    if not token:
        raise RuntimeError(f"Daemon API key is missing: {gobby_home / 'bootstrap.yaml'}")
    return token


def copy_daemon_api_key(source_home: Path, target_home: Path) -> None:
    """Share an isolated fixture key while preserving the target's bootstrap fields."""
    from gobby.config.bootstrap_io import read_bootstrap_yaml, update_bootstrap_yaml

    source = read_bootstrap_yaml(source_home / "bootstrap.yaml")
    key = daemon_token(source_home)
    target_home.mkdir(exist_ok=True)

    def copy_key(data: dict[str, Any]) -> None:
        for field in ("datastore_mode", "files_home", "hub_daemon_url"):
            if field in source:
                data.setdefault(field, source[field])
        data.update(api_key=key, api_key_id=source.get("api_key_id"))

    update_bootstrap_yaml(
        target_home / "bootstrap.yaml",
        copy_key,
    )


def daemon_auth_headers(gobby_home: Path) -> dict[str, str]:
    """Build bearer headers for an isolated daemon home."""
    return {"Authorization": f"Bearer {daemon_token(gobby_home)}"}


def authenticated_daemon_client(
    daemon_instance: DaemonInstance,
    *,
    timeout: float = 10.0,
) -> httpx.Client:
    """Create a bearer-authenticated sync client for an isolated daemon."""
    return httpx.Client(
        base_url=daemon_instance.http_url,
        headers=daemon_auth_headers(daemon_instance.gobby_home),
        timeout=timeout,
        verify=daemon_verify(daemon_instance),
    )


def daemon_verify(daemon_instance: DaemonInstance) -> ssl.SSLContext | bool:
    """Trust only the instance's own certificate when it serves TLS; else httpx's default."""
    if daemon_instance.cert_path is None:
        return True
    return ssl.create_default_context(cafile=str(daemon_instance.cert_path))


def authenticated_daemon_client_for_home(
    base_url: str,
    gobby_home: Path,
    *,
    timeout: float = 10.0,
) -> httpx.Client:
    """Create a bearer-authenticated client for a manually spawned daemon."""
    return httpx.Client(
        base_url=base_url,
        headers=daemon_auth_headers(gobby_home),
        timeout=timeout,
    )


def authenticated_daemon_request(
    method: str,
    url: str,
    gobby_home: Path,
    **kwargs: Any,
) -> httpx.Response:
    """Send one bearer-authenticated request to a manually spawned daemon."""
    headers = dict(kwargs.pop("headers", {}))
    headers.update(daemon_auth_headers(gobby_home))
    return httpx.request(method, url, headers=headers, **kwargs)


def authenticated_async_daemon_client(
    daemon_instance: DaemonInstance,
    *,
    timeout: float = 10.0,
) -> httpx.AsyncClient:
    """Create a bearer-authenticated async client for an isolated daemon."""
    return httpx.AsyncClient(
        base_url=daemon_instance.http_url,
        headers=daemon_auth_headers(daemon_instance.gobby_home),
        timeout=timeout,
        verify=daemon_verify(daemon_instance),
    )


# --- CLI Event Helpers ---


def _raise_with_body(response: httpx.Response) -> None:
    """Fail an error response with its body, which carries the daemon's refusal code."""
    if response.is_error:
        response.read()
        raise httpx.HTTPStatusError(
            f"{response.status_code} for {response.request.url}: {response.text}",
            request=response.request,
            response=response,
        )


class CLIEventSimulator:
    """Helper for simulating CLI hook events and session registration."""

    def __init__(self, daemon_url: str, token: str):
        self.daemon_url = daemon_url
        self.client = httpx.Client(
            base_url=daemon_url,
            headers={"Authorization": f"Bearer {token}"},
            timeout=10.0,
            event_hooks={"response": [_raise_with_body]},
        )

    def close(self) -> None:
        """Close the HTTP client."""
        self.client.close()

    def _hook_envelope(self, **payload: Any) -> dict[str, Any]:
        from gobby.hooks.runtime_compat import SUPPORTED_HOOK_RESPONSE_CAPABILITY

        envelope = {
            "schema_version": 1,
            "enqueued_at": "2026-04-16T12:00:00Z",
            "critical": False,
            "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
            "input_data": {},
        }
        envelope.update(payload)
        return envelope

    def register_session(
        self,
        external_id: str,
        machine_id: str = "21000000-0000-4000-8000-000000000002",
        source: str = "claude",
        project_id: str | None = None,
        parent_session_id: str | None = None,
        cwd: str | None = None,
    ) -> dict[str, Any]:
        """Register a new session via /sessions/register endpoint.

        The default source is the one this simulator's hooks send, so the hook claim
        finds the registered row as its own live session (#25905).
        Returns response with 'id' (internal session ID), 'external_id', 'machine_id'.
        """
        payload: dict[str, Any] = {
            "external_id": external_id,
            "machine_id": machine_id,
            "source": source,
        }
        if project_id:
            payload["project_id"] = project_id
        if parent_session_id:
            payload["parent_session_id"] = parent_session_id
        if cwd:
            payload["cwd"] = cwd

        response = self.client.post("/api/sessions/register", json=payload)
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def session_start(
        self,
        session_id: str,
        machine_id: str = "21000000-0000-4000-8000-000000000002",
        cli_source: str = "claude",
        session_start_source: str = "startup",
        project_id: str | None = None,
        cwd: str | None = None,
        terminal_context: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Simulate session start hook event via /hooks/execute endpoint."""
        input_data: dict[str, Any] = {
            "session_id": session_id,
            "machine_id": machine_id,
            "source": session_start_source,
        }
        if project_id:
            input_data["project_id"] = project_id
        if cwd:
            input_data["cwd"] = cwd
        if terminal_context:
            input_data["terminal_context"] = terminal_context

        hook_type = {
            "claude": "session-start",
            "grok": "session_start",
        }.get(cli_source, "SessionStart")
        payload = {
            "critical": True,
            "hook_type": hook_type,
            "source": cli_source,
            "input_data": input_data,
        }

        headers = {"X-Gobby-Project-Id": project_id} if project_id else None
        response = self.client.post(
            "/api/hooks/execute",
            json=self._hook_envelope(**payload),
            headers=headers,
        )
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def session_end(
        self,
        session_id: str,
        machine_id: str = "21000000-0000-4000-8000-000000000002",
        source: str = "claude",
    ) -> dict[str, Any]:
        """Simulate session end hook event via /hooks/execute endpoint."""
        payload = {
            "hook_type": "session-end",
            "source": source,
            "input_data": {
                "session_id": session_id,
                "machine_id": machine_id,
            },
        }

        response = self.client.post("/api/hooks/execute", json=self._hook_envelope(**payload))
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def tool_use(
        self,
        session_id: str,
        tool_name: str,
        tool_input: dict[str, Any] | None = None,
        source: str = "claude",
        machine_id: str = "21000000-0000-4000-8000-000000000002",
    ) -> dict[str, Any]:
        """Simulate tool use hook event via /hooks/execute endpoint."""
        payload = {
            "hook_type": "tool-use",
            "source": source,
            "input_data": {
                "session_id": session_id,
                "machine_id": machine_id,
                "tool_name": tool_name,
                "tool_input": tool_input or {},
            },
        }

        response = self.client.post("/api/hooks/execute", json=self._hook_envelope(**payload))
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def post_tool_use(
        self,
        session_id: str,
        *,
        cli_source: str,
        input_data: dict[str, Any],
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Simulate a provider-native post-tool hook via /hooks/execute."""
        event_data = {
            **input_data,
            "session_id": session_id,
            "machine_id": "21000000-0000-4000-8000-000000000002",
        }
        if project_id:
            event_data["project_id"] = project_id

        hook_type = {
            "claude": "post-tool-use",
            "grok": "post_tool_use",
        }.get(cli_source, "PostToolUse")
        payload = {
            "hook_type": hook_type,
            "source": cli_source,
            "input_data": event_data,
        }
        headers = {"X-Gobby-Project-Id": project_id} if project_id else None
        response = self.client.post(
            "/api/hooks/execute",
            json=self._hook_envelope(**payload),
            headers=headers,
        )
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def user_prompt_submit(
        self,
        session_id: str,
        prompt: str,
        source: str = "claude",
        machine_id: str = "21000000-0000-4000-8000-000000000002",
        cwd: str | None = None,
        project_id: str | None = None,
        terminal_context: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Simulate a provider-specific turn-start/user-prompt hook."""
        hook_type_by_source = {
            "claude": "user-prompt-submit",
            "codex": "UserPromptSubmit",
            "droid": "UserPromptSubmit",
            "grok": "user_prompt_submit",
        }
        hook_type = hook_type_by_source[source]
        input_data: dict[str, Any] = {
            "session_id": session_id,
            "machine_id": machine_id,
        }
        if cwd:
            input_data["cwd"] = cwd
        if project_id:
            input_data["project_id"] = project_id
        if terminal_context:
            input_data["terminal_context"] = terminal_context

        if source in {"claude", "droid"}:
            input_data["user_prompt"] = prompt
        else:
            input_data["prompt"] = prompt
        payload = {
            "hook_type": hook_type,
            "source": source,
            "input_data": input_data,
        }

        response = self.client.post("/api/hooks/execute", json=self._hook_envelope(**payload))
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def _grok_active_hook(
        self,
        hook_type: str,
        session_id: str,
        envelope_id: str,
        *,
        project_id: str | None = None,
        cwd: str | None = None,
        machine_id: str = "21000000-0000-4000-8000-000000000002",
        **input_fields: Any,
    ) -> dict[str, Any]:
        """Send an envelope-backed Grok hook through the isolated daemon."""
        input_data: dict[str, Any] = {
            "session_id": session_id,
            "machine_id": machine_id,
            **input_fields,
        }
        if cwd:
            input_data["cwd"] = cwd
        if project_id:
            input_data["project_id"] = project_id

        headers = {"X-Gobby-Envelope-Id": envelope_id}
        if project_id:
            headers["X-Gobby-Project-Id"] = project_id
        payload = {
            "hook_type": hook_type,
            "source": "grok",
            "input_data": input_data,
        }
        response = self.client.post(
            "/api/hooks/execute",
            json=self._hook_envelope(**payload),
            headers=headers,
        )
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def grok_pre_tool_use(
        self,
        session_id: str,
        tool_name: str,
        envelope_id: str,
        tool_input: dict[str, Any] | None = None,
        *,
        project_id: str | None = None,
        cwd: str | None = None,
    ) -> dict[str, Any]:
        """Simulate Grok's active PreToolUse delivery channel."""
        return self._grok_active_hook(
            "pre_tool_use",
            session_id,
            envelope_id,
            project_id=project_id,
            cwd=cwd,
            tool_name=tool_name,
            tool_input=tool_input or {},
        )

    def grok_stop(
        self,
        session_id: str,
        envelope_id: str,
        *,
        project_id: str | None = None,
        cwd: str | None = None,
        last_assistant_message: str = "",
    ) -> dict[str, Any]:
        """Simulate Grok's active Stop delivery channel."""
        return self._grok_active_hook(
            "stop",
            session_id,
            envelope_id,
            project_id=project_id,
            cwd=cwd,
            last_assistant_message=last_assistant_message,
            stop_hook_active=True,
        )

    def register_test_agent(
        self,
        run_id: str,
        session_id: str,
        parent_session_id: str,
        mode: str = "interactive",
        agent_name: str | None = None,
        status: str = "running",
    ) -> dict[str, Any]:
        """Register a test agent in the running agent registry.

        This is used for E2E testing of inter-agent messaging without
        actually spawning agent processes.
        """
        payload = {
            "run_id": run_id,
            "session_id": session_id,
            "parent_session_id": parent_session_id,
            "mode": mode,
            "status": status,
        }
        if agent_name is not None:
            payload["agent_name"] = agent_name

        response = self.client.post("/api/admin/test/register-agent", json=payload)
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def unregister_test_agent(self, run_id: str) -> dict[str, Any]:
        """Unregister a test agent from the running agent registry."""
        response = self.client.delete(f"/api/admin/test/unregister-agent/{run_id}")
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def register_test_project(
        self,
        project_id: str,
        name: str,
        repo_path: str | None = None,
    ) -> dict[str, Any]:
        """Register a test project in the database.

        This ensures the project exists in the projects table so sessions
        can be created with valid project_ids.
        """
        payload = {
            "project_id": project_id,
            "name": name,
        }
        if repo_path:
            payload["repo_path"] = repo_path

        response = self.client.post("/api/admin/test/register-project", json=payload)
        assert response.is_success, response.text
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def set_session_usage(
        self,
        session_id: str,
        input_tokens: int = 0,
        output_tokens: int = 0,
        cache_creation_tokens: int = 0,
        cache_read_tokens: int = 0,
    ) -> dict[str, Any]:
        """Set usage statistics for a test session.

        This is for E2E testing of usage reporting and related metrics surfaces.
        """
        payload = {
            "session_id": session_id,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_creation_tokens": cache_creation_tokens,
            "cache_read_tokens": cache_read_tokens,
        }

        response = self.client.post("/api/admin/test/set-session-usage", json=payload)
        response.raise_for_status()
        return cast(dict[str, Any], response.json())


@pytest.fixture(scope="function")
def cli_events(daemon_instance: DaemonInstance) -> Generator[CLIEventSimulator]:
    """CLI event simulator for daemon instance."""
    simulator = CLIEventSimulator(
        daemon_instance.http_url,
        daemon_token(daemon_instance.gobby_home),
    )
    yield simulator
    simulator.close()


# --- MCP Client Helpers ---


def session_bound_headers(
    gobby_home: Path, session: Mapping[str, Any], agent_run_id: str | None = None
) -> dict[str, str]:
    """Headers a session's own caller sends: its bound bearer and selectors.

    The machine bearer may not select a session (#25855). A SessionStart hands its
    caller a token bound to that one session, and a spawned run gets one bound to its
    run; this mints the same token with the isolated daemon's signing key so a test
    acts as the session, or the run, it names.
    """
    signing_key = read_managed_signing_key(gobby_home / "bootstrap.yaml")
    if signing_key is None:
        raise RuntimeError(f"Daemon signing key is missing beside {gobby_home / 'bootstrap.yaml'}")
    session_id = str(session["id"])
    project_id = str(session["project_id"])
    machine_id = session.get("machine_id")
    machine = str(machine_id) if machine_id else None
    if agent_run_id:
        token = issue_agent_api_token(
            signing_key,
            agent_run_id=agent_run_id,
            session_id=session_id,
            project_id=project_id,
            machine_id=machine,
        )
    else:
        token = issue_session_api_token(
            signing_key, session_id=session_id, project_id=project_id, machine_id=machine
        )
    return {
        "Authorization": f"Bearer {token}",
        "X-Gobby-Session-Id": session_id,
        "X-Gobby-Project-Id": project_id,
        "X-Gobby-Caller-Project-Id": project_id,
    }


class MCPTestClient:
    """Helper for testing MCP proxy functionality.

    Set ``session_id`` to have the client act as that session on tool calls. The
    daemon's MCP execution endpoint populates the SessionContext ContextVar from
    the session selector, which tools like ``gobby-tasks.create_task`` require.
    With ``gobby_home`` the client presents a credential bound to the session, as
    the session's own caller does; the machine bearer alone may not select one.
    Set ``agent_run_id`` when the session belongs to an active agent run; the bound
    credential is then the run's own.
    """

    def __init__(self, daemon_url: str, token: str, gobby_home: Path | None = None):
        self.daemon_url = daemon_url
        self.gobby_home = gobby_home
        self.client = httpx.Client(
            base_url=daemon_url,
            headers={"Authorization": f"Bearer {token}"},
            timeout=30.0,
        )
        self.session_id: str | None = None
        self.agent_run_id: str | None = None
        self._bound: tuple[tuple[str, str | None], dict[str, str]] | None = None

    def close(self) -> None:
        """Close the HTTP client."""
        self.client.close()

    def _bound_headers(self, session_id: str, agent_run_id: str | None) -> dict[str, str]:
        key = (session_id, agent_run_id)
        if self._bound is None or self._bound[0] != key:
            assert self.gobby_home is not None
            response = self.client.get(f"/api/sessions/{session_id}")
            response.raise_for_status()
            session = cast(dict[str, Any], response.json()["session"])
            headers = session_bound_headers(self.gobby_home, session, agent_run_id)
            self._bound = (key, headers)
        return dict(self._bound[1])

    def _session_headers(self) -> dict[str, str]:
        headers: dict[str, str] = {}
        if self.session_id and self.gobby_home is not None:
            headers.update(self._bound_headers(self.session_id, self.agent_run_id))
        elif self.session_id:
            headers["X-Gobby-Session-Id"] = self.session_id
        if self.agent_run_id:
            headers[AGENT_RUN_ID_HEADER] = self.agent_run_id
        return headers

    def list_servers(self) -> list[dict[str, Any]]:
        """List available MCP servers."""
        response = self.client.get("/api/mcp/servers")
        response.raise_for_status()
        payload = cast(dict[str, Any], response.json())
        return cast(list[dict[str, Any]], payload.get("servers", []))

    def list_tools(self, server_name: str | None = None) -> list[dict[str, Any]]:
        """List tools, optionally filtered by server.

        Returns a flat list of tools, each with 'server' key added.
        """
        params = {}
        if server_name:
            # API uses server_filter parameter
            params["server_filter"] = server_name

        response = self.client.get("/api/mcp/tools", params=params)
        response.raise_for_status()
        data = response.json()

        # Handle both dict (by server) and list (flat) formats
        tools_data = data.get("tools", data)

        if isinstance(tools_data, dict):
            # Convert dict format to flat list
            flat_tools = []
            for srv_name, srv_tools in tools_data.items():
                for tool in srv_tools:
                    tool_copy = dict(tool)
                    tool_copy["server"] = srv_name
                    flat_tools.append(tool_copy)
            return flat_tools
        elif isinstance(tools_data, list):
            return tools_data
        else:
            return []

    def call_tool(
        self,
        server_name: str,
        tool_name: str,
        arguments: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Call an MCP tool."""
        payload = {
            "server_name": server_name,
            "tool_name": tool_name,
            "arguments": arguments or {},
        }

        # Endpoint is /mcp/tools/call
        response = self.client.post(
            "/api/mcp/tools/call", json=payload, headers=self._session_headers()
        )
        response.raise_for_status()
        return cast(dict[str, Any], response.json())

    def get_tool_schema(self, server_name: str, tool_name: str) -> dict[str, Any]:
        """Get full schema for a tool."""
        # Endpoint is POST /mcp/tools/schema with JSON body
        response = self.client.post(
            "/api/mcp/tools/schema",
            json={"server_name": server_name, "tool_name": tool_name},
            headers=self._session_headers(),
        )
        response.raise_for_status()
        return cast(dict[str, Any], response.json())


@pytest.fixture(scope="function")
def mcp_client(daemon_instance: DaemonInstance) -> Generator[MCPTestClient]:
    """MCP test client for daemon instance."""
    client = MCPTestClient(
        daemon_instance.http_url,
        daemon_token(daemon_instance.gobby_home),
        gobby_home=daemon_instance.gobby_home,
    )
    yield client
    client.close()


# --- Async MCP Client ---


class AsyncMCPTestClient:
    """Async helper for testing MCP proxy functionality.

    See ``MCPTestClient`` for the session-context rationale.
    """

    def __init__(self, daemon_url: str, token: str, gobby_home: Path | None = None):
        self.daemon_url = daemon_url
        self.gobby_home = gobby_home
        self.client = httpx.AsyncClient(
            base_url=daemon_url,
            headers={"Authorization": f"Bearer {token}"},
            timeout=30.0,
        )
        self.session_id: str | None = None

    async def close(self) -> None:
        """Close the HTTP client."""
        await self.client.aclose()

    async def _session_headers(self) -> dict[str, str]:
        if not self.session_id:
            return {}
        if self.gobby_home is None:
            return {"X-Gobby-Session-Id": self.session_id}
        response = await self.client.get(f"/api/sessions/{self.session_id}")
        response.raise_for_status()
        session = cast(dict[str, Any], response.json()["session"])
        return session_bound_headers(self.gobby_home, session)

    async def list_servers(self) -> list[dict[str, Any]]:
        """List available MCP servers."""
        response = await self.client.get("/api/mcp/servers")
        response.raise_for_status()
        payload = cast(dict[str, Any], response.json())
        return cast(list[dict[str, Any]], payload.get("servers", []))

    async def list_tools(self, server_name: str | None = None) -> list[dict[str, Any]]:
        """List tools, optionally filtered by server.

        Returns a flat list of tools, each with 'server' key added.
        """
        params = {}
        if server_name:
            # API uses server_filter parameter
            params["server_filter"] = server_name

        response = await self.client.get("/api/mcp/tools", params=params)
        response.raise_for_status()
        data = response.json()

        # Handle both dict (by server) and list (flat) formats
        tools_data = data.get("tools", data)

        if isinstance(tools_data, dict):
            # Convert dict format to flat list
            flat_tools = []
            for srv_name, srv_tools in tools_data.items():
                for tool in srv_tools:
                    tool_copy = dict(tool)
                    tool_copy["server"] = srv_name
                    flat_tools.append(tool_copy)
            return flat_tools
        elif isinstance(tools_data, list):
            return tools_data
        else:
            return []

    async def call_tool(
        self,
        server_name: str,
        tool_name: str,
        arguments: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Call an MCP tool."""
        payload = {
            "server_name": server_name,
            "tool_name": tool_name,
            "arguments": arguments or {},
        }

        # Endpoint is /mcp/tools/call
        response = await self.client.post(
            "/api/mcp/tools/call", json=payload, headers=await self._session_headers()
        )
        response.raise_for_status()
        return cast(dict[str, Any], response.json())


@pytest_asyncio.fixture
async def async_mcp_client(
    daemon_instance: DaemonInstance,
) -> AsyncGenerator[AsyncMCPTestClient]:
    """Async MCP test client for daemon instance."""
    client = AsyncMCPTestClient(
        daemon_instance.http_url,
        daemon_token(daemon_instance.gobby_home),
        gobby_home=daemon_instance.gobby_home,
    )
    yield client
    await client.close()


# --- Production Leak Detection ---


_SNAPSHOT_EXCLUDED_DIRS = {"skill-cache"}

# Directories recorded one level deep and never descended into. Task worktrees
# and managed-run sandboxes contain unbounded agent-owned files unrelated to
# what this guard protects. Recording each top-level entry still catches a test
# creating one while excluding churn inside existing concurrent agent contexts.
_SHALLOW_SNAPSHOT_PREFIXES = ("run/sandbox/", "worktrees/")


def _is_shallow_snapshot_child(rel_dir: str) -> bool:
    """Return true for a directory nested inside a shallow-snapshot root."""
    return any(
        rel_dir.startswith(prefix) and rel_dir != prefix for prefix in _SHALLOW_SNAPSHOT_PREFIXES
    )


def _snapshot_dir(path: Path) -> dict[str, float]:
    """Return {relative_path: mtime} for entries under *path*.

    Uses os.scandir so each entry's stat comes from the directory read itself
    rather than a separate syscall per file. Symlinks are recorded as entries
    rather than followed, so a symlink appearing in ~/.gobby is caught.
    """
    if not path.exists():
        return {}

    snapshot: dict[str, float] = {}
    stack: list[tuple[str, str]] = [(str(path), "")]
    while stack:
        current, rel_root = stack.pop()
        try:
            entries = list(os.scandir(current))
        except OSError:
            continue
        for entry in entries:
            rel_path = f"{rel_root}{entry.name}"
            try:
                if entry.is_dir(follow_symlinks=False):
                    if entry.name in _SNAPSHOT_EXCLUDED_DIRS:
                        continue
                    rel_dir = f"{rel_path}/"
                    if rel_dir.startswith(_ALWAYS_EXEMPT_PREFIXES):
                        continue
                    if _is_shallow_snapshot_child(rel_dir):
                        snapshot[rel_path] = entry.stat(follow_symlinks=False).st_mtime
                        continue
                    stack.append((entry.path, rel_dir))
                    continue
                snapshot[rel_path] = entry.stat(follow_symlinks=False).st_mtime
            except OSError:
                continue
    return snapshot


def _production_daemon_running() -> bool:
    """Check if a production gobby daemon is listening on port 60887.

    Uses retry logic to handle transient unresponsiveness, plus a PID file
    fallback for when the daemon is alive but briefly unresponsive to TCP.
    """
    # Try TCP probe with retries (daemon may be briefly busy)
    for _ in range(3):
        try:
            with socket.create_connection(("localhost", 60887), timeout=0.3):
                return True
        except (ConnectionRefusedError, OSError, TimeoutError):
            time.sleep(0.3)

    # Fallback: check for PID file with live process
    pid_file = Path.home() / ".gobby" / "gobby.pid"
    if pid_file.exists():
        try:
            pid = int(pid_file.read_text().strip())
            os.kill(pid, 0)  # Check if process is alive (signal 0)
            return True
        except (ValueError, OSError, ProcessLookupError):
            pass

    return False


# Known daemon artifacts that the production daemon may create/touch
_DAEMON_ARTIFACTS = {"gobby.pid", "ui.pid", "shutdown_intent_active.json"}
_PRODUCTION_DAEMON_ARTIFACT_PREFIXES = (
    "cache/transcript-indexes/",
    # Inbound chat attachments (communications/attachments.py) resolve under
    # Path.home(), which the test daemon overrides, so only the live daemon
    # writes here.
    "comms_attachments/",
    "gcode-runtime/",
    "grants/",
    # Live provider hooks record transport failures independently of the test daemon.
    "hooks/failures/",
    "logs/",
    "run/sandbox/",
    "runtime/managed-executions/",
    "runtime/srt-sock/",
    "session_summaries/",
    "session_transcripts/",
    "worktrees/",
)

# Transient per-daemon-instance files that we never flag as a leak. The test
# daemon runs with HOME overridden to a tmp dir, so any write to real ~/.gobby/
# for one of these paths is necessarily the production daemon on the dev box
# (or a subsequent one). Their creation is inherently racy against the
# before/after snapshot — if the production daemon writes during the test
# window, the prod-running TCP/PID-file detector may not catch it in time.
# A real sandbox escape would also leak db/config files that aren't listed
# here, so these omissions do not weaken the check.
_ALWAYS_EXEMPT_BASENAMES = {"shutdown_intent_active.json"}
# `cache/` is a build cache, not daemon state: cargo writes there during any
# concurrent `gobby cutover` or plain cargo build on this
# machine. Watching it made an unrelated build fail the test under it with a
# sandbox-escape message naming the test's own code, which is the worst
# property a detector can have -- it sends the reader to debug something that
# is not theirs. A real sandbox escape still leaks db/config paths outside it.
_ALWAYS_EXEMPT_PREFIXES = ("hooks/inbox/", "session_wiki/", "cache/")


def _is_production_daemon_artifact(rel_path: str) -> bool:
    """Return whether a running canonical daemon may create this path."""
    basename = Path(rel_path).name
    return (
        basename in _DAEMON_ARTIFACTS
        or basename.endswith((".pid", "-journal", "-shm", "-wal"))
        or rel_path.startswith(_PRODUCTION_DAEMON_ARTIFACT_PREFIXES)
    )


@pytest.fixture(scope="session", autouse=True)
def external_write_audit_environment(tmp_path_factory: pytest.TempPathFactory) -> Generator[None]:
    """Keep write attribution active through daemon startup and shutdown."""
    from tests.fixtures.external_write_audit import LOG_ENV, ROOT_ENV, daemon_writes, observe_writes

    root = Path.home() / ".gobby"
    log = tmp_path_factory.mktemp("external-write-audit") / "writes.jsonl"
    log.touch()
    with pytest.MonkeyPatch.context() as patch, observe_writes(root, log):
        # Imports from a checkout under ~/.gobby must not write bytecode there.
        patch.setattr(sys, "dont_write_bytecode", True)
        patch.setenv("PYTHONDONTWRITEBYTECODE", "1")
        patch.setenv(ROOT_ENV, str(root))
        patch.setenv(LOG_ENV, str(log))
        yield
        leaked = daemon_writes()
        if leaked:
            pytest.fail("E2E-owned process attempted real-home writes:\n" + "\n".join(leaked))


@pytest.fixture(autouse=True)
def assert_no_external_writes() -> Generator[None]:
    """Fail on writes attributed to pytest or the isolated Python daemon.

    The daemon installs the same audit hook in readiness_bootstrap. Concurrent
    live processes have no observer and cannot produce records in our temp log.
    When no production daemon is present before or after the test, retain the
    snapshot verdict for uninstrumented children and native filesystem writes.
    In live mode these remain outside the Python audit attribution boundary.
    """
    from tests.fixtures.external_write_audit import (
        daemon_writes,
        is_e2e_owned,
        observe_writes,
        write_log_offset,
    )

    root = Path.home() / ".gobby"
    prod_before = _production_daemon_running()
    before = _snapshot_dir(root) if not prod_before else {}
    offset = write_log_offset()
    with observe_writes(root) as observer:
        yield
    leaked = list(dict.fromkeys(observer.writes + daemon_writes(offset)))
    prod_after = _production_daemon_running()
    if not prod_before and not prod_after:
        for rel_path, mtime in _snapshot_dir(root).items():
            basename = Path(rel_path).name
            if is_e2e_owned(rel_path):
                continue
            if rel_path not in before:
                if rel_path.startswith(_ALWAYS_EXEMPT_PREFIXES):
                    continue
                if basename not in _ALWAYS_EXEMPT_BASENAMES:
                    leaked.append(f"CREATED: ~/.gobby/{rel_path}")
            elif mtime != before[rel_path] and not rel_path.startswith("logs/"):
                if _is_shallow_snapshot_child(f"{rel_path}/"):
                    continue
                if not basename.endswith(("-shm", "-wal", "-journal")):
                    leaked.append(f"MODIFIED: ~/.gobby/{rel_path}")
    if leaked:
        pytest.fail("E2E-owned process attempted real-home writes:\n" + "\n".join(leaked))


# --- Process Cleanup ---


def _cleanup_orphan_gobby_processes() -> None:
    """Reap marked e2e runners only when their recorded test owner has exited."""
    import psutil

    current_pid = os.getpid()
    for proc in psutil.process_iter(["pid", "cmdline"]):
        try:
            if proc.pid == current_pid:
                continue

            cmdline = " ".join(proc.cmdline())
            if "gobby.runner" in cmdline and "gobby_e2e_" in cmdline:
                # A marker alone says nothing about whether another lane still owns it.
                # Missing, malformed or inaccessible ownership is never permission to kill.
                owner_env = proc.environ()
                try:
                    owner_pid = int(owner_env["GOBBY_E2E_OWNER_PID"])
                    owner_created = float(owner_env["GOBBY_E2E_OWNER_CREATE_TIME"])
                except (KeyError, ValueError):
                    continue
                if owner_pid <= 0 or owner_created <= 0 or not math.isfinite(owner_created):
                    continue
                try:
                    owner = psutil.Process(owner_pid)
                    if (
                        # Linux psutil caches /proc/stat btime per process; clock
                        # adjustments can shift the recomputed start stamp by seconds.
                        math.isclose(owner.create_time(), owner_created, rel_tol=0.0, abs_tol=2.0)
                        and owner.is_running()
                        and owner.status() not in (psutil.STATUS_ZOMBIE, psutil.STATUS_DEAD)
                    ):
                        continue
                except psutil.NoSuchProcess:
                    pass

                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except psutil.TimeoutExpired:
                    proc.kill()
        except (psutil.NoSuchProcess, psutil.AccessDenied):
            pass


@pytest.fixture(scope="session", autouse=True)
def cleanup_orphan_processes() -> Generator[None]:
    """Clean up any orphan gobby e2e test processes after test session."""
    yield

    # Post-session cleanup only (don't kill user's daemon on startup)
    _cleanup_orphan_gobby_processes()


# --- Utility Fixtures ---


@pytest.fixture
def wait_for_condition() -> Callable[[Callable[[], bool], float, float, str], bool]:
    """Fixture providing a polling utility for async conditions."""

    def _wait(
        condition_fn: Callable[[], bool],
        timeout: float = 5.0,
        poll_interval: float = 0.1,
        description: str = "condition",
    ) -> bool:
        """Wait for a condition function to return True."""
        start = time.time()
        while time.time() - start < timeout:
            try:
                if condition_fn():
                    return True
            except Exception:
                pass
            time.sleep(poll_interval)
        return False

    return _wait
