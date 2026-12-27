"""Isolation of the pilot recorder's daemon from the operator's home and environment.

The daemon gets an explicit child map built from an allowlist; the test process's ``os.environ``
is never written. Native members are built from this checkout into a run-owned directory. The
recorder's own launcher starts the daemon with no pipe to either process. Removal is guarded by
the run root, and the managed roles a run issued are dropped by their recorded provenance.

Run layout: the run root is the e2e project directory; it holds the run home
(``.gobby-home``), ``path-bin``, ``native-bin`` and the daemon's write-audit log.
"""

from __future__ import annotations

import json
import logging
import os
import pwd
import re
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Collection, Iterable, Iterator, Mapping, Sequence
from contextlib import ExitStack, contextmanager
from functools import cache
from pathlib import Path
from typing import TYPE_CHECKING, Any

import httpx
from psycopg import sql

from tests.contracts import pilot_teardown
from tests.contracts.pilot_lifeline import daemon_lifeline
from tests.contracts.recorder_v3_support import RecorderError
from tests.fixtures.build_timeout import outside_test_timeout

if TYPE_CHECKING:
    from tests.contracts.catalog.fakes.stubs import StubExecutable
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon
    from tests.contracts.recorder_v3 import RunDatabase
    from tests.contracts.recorder_v3_stores import RunStores
    from tests.e2e import conftest as e2e
    from tests.fixtures import external_write_audit

REPO_ROOT = Path(__file__).resolve().parents[2]
SYSTEM_PATH_DIRS = ("/usr/bin", "/bin", "/usr/sbin", "/sbin")
NATIVE_MEMBERS = ("gdaemon", "gterm", "ghook", "gcode", "gmcp")
NATIVE_PACKAGES = ("gobby-daemon", "gobby-terminal", "gobby-hooks", "gobby-code", "gobby-mcp")
NATIVE_FEATURES = ("gobby-terminal/vt-engine",)
DAEMON_WRITE_LOG_NAME = "daemon-write-audit.log"
HOME_NAME = ".gobby-home"
PATH_BIN_NAME = "path-bin"
NATIVE_BIN_NAME = "native-bin"
PATH_TOOLS = ("git", "printf")
PROVIDER_KEYS = ("ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY")
EDGE_KEYS = ("HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy", "SSL_CERT_FILE")
CARGO_BUILD_TIMEOUT_SECONDS = 3600
ROLE_PATTERN = re.compile(
    r"(gobby_agent_[0-9a-f]{32}|gobby_ix_([0-9a-f]{16}|[A-Za-z0-9]{1,8}_[0-9a-f]{8}_[0-9a-f]{8})"
    r"|gobby_mnt_[0-9a-f]{32})_[1-9][0-9]*"
)
# The operator-handshake class: the role class the recorder's own runtime grant mint issues.
GRANT_MINT_ROLE_CLASS = "gobby_ix_"
GRANT_CREDENTIAL_KINDS = frozenset({"grant", "grant_for"})
# The agent-run handshake class: a grant_for credential mints through its principal's handshake.
AGENT_RUN_HANDSHAKE_ROLE_CLASS = "gobby_agent_"
PRINCIPAL_GRANT_KIND = "grant_for"
PROVENANCE_TABLES = ("principal_bindings", "principal_audit_events", "orphan_revocation_retries")
AUDIT_PATH_MARKER = ": ~/.gobby/"
# The daemon's startup notice outcomes; one of them ends startup. The Python worker logs sent,
# failed, exceeded or skipped (sessions/daemon_notices.py). A Rust-mode gdaemon sends BACK itself
# and logs only refused or reached its deadline (agent_tools/daemon_notices.rs); an empty run
# database has no recipients, so its BACK is refused.
STARTUP_NOTICE_LOGGED = re.compile(
    r"Daemon notice (sent|failed|exceeded|refused|reached its deadline)|Skipping daemon notice"
)
STARTUP_NOTICE_TIMEOUT_SECONDS = 60.0
STARTUP_NOTICE_POLL_SECONDS = 0.1
# The bound on the websocket readiness wait that follows the daemon's HTTP health. The probe
# returns as soon as the socket answers, so a long bound costs nothing when the daemon is ready
# and keeps a heavily loaded host from failing a start whose socket answers late.
WEBSOCKET_READY_TIMEOUT_SECONDS = 60.0
_PATH_END = re.compile(r"[\s:\"',\[\]]")


class RemovalRefusedError(ValueError):
    """A removal target does not lie strictly under the run root."""


class ProviderEdgeMissingError(RuntimeError):
    """A recording or a recorder daemon was asked to start without a provider edge."""


def require_provider_edge[Edge](edge: Edge | None, what: str) -> Edge:
    """Refuse ``what`` when it was given no provider edge; no default edge is made up.

    A daemon without an edge would send its outbound HTTPS to the public internet. The given
    edge is returned, so a caller holds it as present from here on.
    """
    if edge is None:
        raise ProviderEdgeMissingError(f"{what} needs a provider edge and none was given")
    return edge


def issued_vector_urls(stores: Iterable[RunStores], loopback_urls: Iterable[str]) -> frozenset[str]:
    """The vector store URLs a run issued: each store's Qdrant URL when the store has one, and
    the run's loopback fakes and disposable Qdrant proxy by their exact base URLs."""
    return frozenset((*(store.qdrant_url for store in stores if store.has_qdrant), *loopback_urls))


def stores_issued_since(
    before: Sequence[RunStores], after: Sequence[RunStores]
) -> tuple[RunStores, ...]:
    """The stores issued between two reads of the process's issue log: one run's own.

    The log only grows, so ``before`` must be its prefix. Daemons start one at a time in a
    recording process; a concurrent start would add its stores to this run's tail.
    """
    if tuple(after[: len(before)]) != tuple(before):
        raise RecorderError("the process's store issue log changed other than by appending")
    return tuple(after[len(before) :])


def refuse_unissued_vector_url(url: object, issued: Collection[str]) -> str:
    """Return ``url`` when it is exactly one the run issued; refuse anything else.

    An unset URL is refused too: the daemon would then reach whatever Qdrant its defaults find.
    """
    if not isinstance(url, str) or url not in issued:
        raise RecorderError(
            f"the daemon's vector store {url!r} is not one the run issued: {sorted(issued)}"
        )
    return url


class RoleProvenanceError(RuntimeError):
    """The run database names a role that the schema's own role builders could not produce."""

    def __init__(self, names: tuple[str, ...]) -> None:
        super().__init__(f"{len(names)} recorded role name(s) match no managed role class")
        self.names = names


class NativeBuildError(RuntimeError):
    """The checkout's native members could not be built."""


class PathBinReusedError(RuntimeError):
    """The run's PATH directory already holds an entry this run did not link there."""


def real_home() -> Path:
    """The account's home directory, read from the password database, never from ``HOME``."""
    return Path(pwd.getpwuid(os.getuid()).pw_dir)


def daemon_write_log(run_root: Path) -> Path:
    """Where the daemon's write audit records its lines for this run."""
    return run_root / DAEMON_WRITE_LOG_NAME


def launcher_backend_command(config_path: Path) -> list[str]:
    """The Python backend command the launcher hands to the native front door."""
    from tests.e2e.readiness_bootstrap import OBSERVE_SESSION_EXPIRY

    bootstrap = REPO_ROOT / "tests" / "e2e" / "readiness_bootstrap.py"
    return [
        sys.executable,
        str(bootstrap),
        OBSERVE_SESSION_EXPIRY,
        "gobby.runner",
        "--config",
        str(config_path),
    ]


def _path_bin(run_root: Path, own_entries: Sequence[str] = ()) -> Path:
    """The run's own PATH directory: links to git, printf and this interpreter as python3.

    An existing directory may also hold regular files declared by this start. Any other entry
    is refused rather than silently shared, and declared files cannot shadow the tool links.
    """
    directory = run_root / PATH_BIN_NAME
    directory.mkdir(parents=True, exist_ok=True)
    targets = {
        name: shutil.which(name, path=os.pathsep.join(SYSTEM_PATH_DIRS)) for name in PATH_TOOLS
    }
    targets["python3"] = sys.executable
    foreign = sorted(
        entry.name
        for entry in directory.iterdir()
        if not (
            (
                targets.get(entry.name)
                and entry.is_symlink()
                and os.readlink(entry) == targets[entry.name]
            )
            or (
                entry.name in own_entries
                and entry.name not in targets
                and not entry.is_symlink()
                and entry.is_file()
            )
        )
    )
    if foreign:
        raise PathBinReusedError(f"{directory} already holds {', '.join(foreign)}")
    for name, target in targets.items():
        link = directory / name
        if target and not link.is_symlink():
            link.symlink_to(target)
    return directory


def stub_call_log(run_root: Path) -> Path:
    """Where the run's stub executables log the calls they receive."""
    from tests.contracts.catalog.fakes.stubs import STUB_LOG_NAME

    return run_root / STUB_LOG_NAME


def install_stub_executables(run_root: Path, stubs: Sequence[StubExecutable]) -> tuple[Path, ...]:
    """Write ``stubs`` into the run's own PATH directory, beside its linked tools.

    A stub may not take the name of a linked tool (``PATH_TOOLS`` or ``python3``) or of a binary
    in the system PATH directories. The daemon's PATH is unchanged: the stubs are found in the
    run's ``path-bin``, which already leads it.
    """
    from tests.contracts.catalog.fakes.stubs import write_stubs

    return write_stubs(
        run_root / PATH_BIN_NAME,
        stubs,
        log=stub_call_log(run_root),
        reserved=(*PATH_TOOLS, "python3"),
    )


def _owner_pair() -> tuple[str, str]:
    import psutil

    owner = psutil.Process(os.getpid())
    return str(owner.pid), str(owner.create_time())


def _tmpdir() -> str:
    gobby = real_home() / ".gobby"
    value = os.environ.get("TMPDIR") or tempfile.gettempdir()
    return tempfile.gettempdir() if Path(value).resolve().is_relative_to(gobby) else value


def isolated_daemon_env(
    run_home: Path,
    *,
    base_url: str | None = None,
    edge_variables: Mapping[str, str] | None = None,
    audit_root: Path | None = None,
    path_bin_entries: Sequence[str] = (),
) -> dict[str, str]:
    """The daemon's whole child environment for the run whose home is ``run_home``."""
    from tests.fixtures.e2e_run_cleanup import RUN_ID_ENV
    from tests.fixtures.external_write_audit import LOG_ENV, ROOT_ENV
    from tests.fixtures.hub_guard import guard_worktree_override

    run_root = run_home.parent
    owner_pid, owner_created = _owner_pair()
    env = {
        "PATH": os.pathsep.join([str(_path_bin(run_root, path_bin_entries)), *SYSTEM_PATH_DIRS]),
        "LANG": os.environ.get("LANG") or "en_US.UTF-8",
        "TMPDIR": _tmpdir(),
        "GOBBY_TEST_PROTECT": "1",
        "GOBBY_NATIVE_BIN_DIR": str(run_root / NATIVE_BIN_NAME),
        "HOME": str(run_home),
        "GOBBY_HOME": str(run_home),
        "GOBBY_CONFIG": str(run_home / "config.yaml"),
        "PYTHONPATH": str(REPO_ROOT / "src"),
        "GOBBY_BACKEND_COMMAND": json.dumps(launcher_backend_command(run_home / "config.yaml")),
        "GOBBY_E2E_OWNER_PID": owner_pid,
        "GOBBY_E2E_OWNER_CREATE_TIME": owner_created,
        ROOT_ENV: str(audit_root if audit_root is not None else real_home() / ".gobby"),
        LOG_ENV: str(daemon_write_log(run_root)),
        **dict.fromkeys(PROVIDER_KEYS, ""),
    }
    if run_id := os.environ.get(RUN_ID_ENV):
        env[RUN_ID_ENV] = run_id
    # The bundled-content escape is set only while an admin lifecycle daemon starts
    # (recorder_admin.admin_daemon_environment), so its restart start proof skips the check.
    from gobby.sync.integrity import DIRTY_BUNDLED_CONTENT_OVERRIDE_ENV as DIRTY_ESCAPE

    if os.environ.get(DIRTY_ESCAPE) == "1":
        env[DIRTY_ESCAPE] = "1"
    if base_url is not None:
        probe = dict(os.environ)
        if guard_worktree_override(probe, base_url, None):
            from gobby.utils.dev import WORKTREE_DAEMON_OVERRIDE_ENV

            env[WORKTREE_DAEMON_OVERRIDE_ENV] = probe[WORKTREE_DAEMON_OVERRIDE_ENV]
    for key in EDGE_KEYS:
        if edge_variables is not None and key in edge_variables:
            env[key] = edge_variables[key]
    return env


def _debug_dir() -> Path:
    from tests.fixtures.gdaemon_binary import checkout_debug_dir

    return checkout_debug_dir(REPO_ROOT, os.environ)


@cache
def _build_native_members() -> tuple[Path, ...]:
    """Build every member from this checkout once per process, in this process's environment.

    gterm needs the ``vt-engine`` feature. Its Zig build resolves packages from Zig's global
    package cache when one exists, so the build does not fetch over the network.
    """
    command = ["cargo", "build", "--locked"]
    for package in NATIVE_PACKAGES:
        command += ["-p", package]
    for feature in NATIVE_FEATURES:
        command += ["--features", feature]
    env = dict(os.environ)
    zig_packages = real_home() / ".cache" / "zig" / "p"
    if "LIBGHOSTTY_VT_ZIG_SYSTEM_DIR" not in env and zig_packages.is_dir():
        env["LIBGHOSTTY_VT_ZIG_SYSTEM_DIR"] = str(zig_packages)
    with outside_test_timeout():
        result = subprocess.run(
            command,
            cwd=REPO_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=CARGO_BUILD_TIMEOUT_SECONDS,
        )
    if result.returncode != 0:
        raise NativeBuildError(f"the native build failed: {result.stderr.strip()[-2000:]}")
    artifacts = tuple(_debug_dir() / member for member in NATIVE_MEMBERS)
    missing = [path.name for path in artifacts if not path.is_file()]
    if missing:
        raise NativeBuildError(f"the native build produced no {', '.join(missing)}")
    return artifacts


_IDENTITY_STAMPS: dict[tuple[str, int, int], bytes] = {}


def _identity_stamp(artifact: Path, copy: Path) -> bytes:
    """The identity stamp of ``copy``, a byte-identical copy of the cargo ``artifact``.

    The probe runs once per process for each build of the artifact: a copy carries the
    artifact's size and modification time, so a rebuilt artifact is probed again. A failed
    probe raises and is never remembered.
    """
    from gobby.storage.schema_identity_pin import probe_identity, stamp_bytes

    stat = copy.stat()
    key = (str(artifact), stat.st_size, stat.st_mtime_ns)
    if key not in _IDENTITY_STAMPS:
        _IDENTITY_STAMPS[key] = stamp_bytes(probe_identity(copy))
    return _IDENTITY_STAMPS[key]


def prebuild_native_bin(run_root: Path) -> Path:
    """Build the native members from this checkout and copy them under ``run_root``.

    Every run gets its own copies and stamp; the build and the identity probe run once per
    process (see ``_build_native_members`` and ``_identity_stamp``).
    """
    from gobby.utils.native_bin import IDENTITY_STAMP_NAME

    bin_dir = run_root / NATIVE_BIN_NAME
    bin_dir.mkdir(parents=True, exist_ok=True)
    artifacts = {artifact.name: artifact for artifact in _build_native_members()}
    for name, artifact in artifacts.items():
        shutil.copy2(artifact, bin_dir / name)
    stamp = _identity_stamp(artifacts["gdaemon"], bin_dir / "gdaemon")
    (bin_dir / IDENTITY_STAMP_NAME).write_bytes(stamp)
    return bin_dir


def native_bin_sources(bin_dir: Path) -> dict[str, Path]:
    """The cargo artifact each member of ``bin_dir`` was copied from."""
    debug = _debug_dir()
    return {member: debug / member for member in NATIVE_MEMBERS if (bin_dir / member).is_file()}


def popen_options() -> dict[str, Any]:
    """The keyword arguments the launcher passes to ``subprocess.Popen`` besides the command."""
    return {
        "stdin": subprocess.DEVNULL,
        "pass_fds": (),
        "close_fds": True,
        "start_new_session": True,
    }


def launcher_capture_files(run_root: Path) -> tuple[Path, ...]:
    """The only files the launcher owns: the daemon's stdout and stderr logs."""
    logs = run_root / HOME_NAME / "logs"
    return (logs / "daemon.log", logs / "daemon_error.log")


def await_startup_notice(
    log_file: Path,
    *,
    process: subprocess.Popen[bytes] | None = None,
    timeout: float = STARTUP_NOTICE_TIMEOUT_SECONDS,
) -> None:
    """Wait until the daemon has settled its startup notice to every live session.

    The daemon announces its start once its subsystems are up, which lands after health. A
    case seat seeded before then would receive that notice in its first hook answer, so no
    case runs until the daemon logs the notice as sent, skipped or failed.
    """
    deadline = time.monotonic() + timeout
    while True:
        text = log_file.read_text(errors="replace") if log_file.exists() else ""
        if STARTUP_NOTICE_LOGGED.search(text):
            return
        if process is not None and process.poll() is not None:
            raise RuntimeError(
                f"the daemon exited before it sent its startup notice; see {log_file}"
            )
        if time.monotonic() >= deadline:
            raise RuntimeError(
                f"the daemon logged no startup notice within {timeout:.0f}s; see {log_file}"
            )
        time.sleep(STARTUP_NOTICE_POLL_SECONDS)


class SessionExpiryReadinessError(RuntimeError):
    """The first startup expiry pass did not end before the recorder could seed."""


def await_first_session_expiry(
    timings: Path,
    offset: int,
    *,
    process: subprocess.Popen[bytes],
    timeout: float = 60.0,
) -> None:
    """Wait for this launch's expiry pass to finish, even when it reports an error."""
    from tests.e2e.readiness_bootstrap import SESSION_EXPIRY_STAGE

    deadline = time.monotonic() + timeout
    while True:
        with timings.open("rb") as stream:
            stream.seek(offset)
            for line in stream:
                try:
                    event = json.loads(line)
                except (UnicodeDecodeError, json.JSONDecodeError):
                    continue
                if not isinstance(event, dict) or event.get("stage") != SESSION_EXPIRY_STAGE:
                    continue
                if event.get("state") == "failed":
                    logging.getLogger(__name__).warning(
                        "The first session-expire pass ended with an error"
                    )
                    return
                if event.get("state") == "completed":
                    return
        if process.poll() is not None:
            raise SessionExpiryReadinessError(
                f"the daemon exited before {SESSION_EXPIRY_STAGE} ended; see {timings}"
            )
        if time.monotonic() >= deadline:
            raise SessionExpiryReadinessError(
                f"missing completion record for {SESSION_EXPIRY_STAGE} after {timeout:.0f}s; see {timings}"
            )
        time.sleep(STARTUP_NOTICE_POLL_SECONDS)


# Restart recovery runs as a background task the startup notice does not wait for
# (runner_lifecycle_subsystems.py init_subsystems); its cron scheduler start closes every
# pending and running cron_runs row of this machine as interrupted. GET /api/health, the
# public liveness route (servers/routes/admin/_health.py, router prefix /api), sets
# restart_recovery_pending in every Python build, and the native front door passes that
# body through. GET /api/admin/startup-progress is not used: gdaemon answers it natively.
RESTART_RECOVERY_ROUTE = "/api/health"
RESTART_RECOVERY_KEY = "restart_recovery_pending"
RESTART_RECOVERY_TIMEOUT_SECONDS = 120.0
RESTART_RECOVERY_POLL_SECONDS = 0.1


class RestartRecoveryPendingError(RuntimeError):
    """The daemon still reported restart recovery pending when the readiness deadline passed."""


# The gterm host's health snapshot rides the same body (_health.py _gterm_host_status). The
# daemon awaits the host's start inside subsystem init, before its startup notice, so the probe
# that reads restart recovery finished also reads a decided host start. A start that missed the
# host's ready deadline is retried only on terminal_host.health_interval_seconds, which a
# recording daemon sets to a day, so its host stays down for the whole run and every terminal
# case would answer host_unavailable.
GTERM_HOST_KEY = "gterm_host"


class GtermHostNotReadyError(RuntimeError):
    """The run's gterm host is enabled and was not running once the daemon's start settled."""


def await_restart_recovery(
    http_port: int,
    *,
    process: subprocess.Popen[bytes] | None = None,
    timeout: float = RESTART_RECOVERY_TIMEOUT_SECONDS,
) -> None:
    """Wait until the daemon's health route reports restart recovery finished.

    Only ``restart_recovery_pending: false`` in a 200 answer counts as finished; an absent key,
    a non-200 answer or an unreachable daemon keeps the wait going until ``timeout``, which
    raises ``RestartRecoveryPendingError`` naming the last pending state observed. The finished
    answer's gterm host must be running, disabled or unreported; an enabled host that is not
    running raises ``GtermHostNotReadyError``.
    """
    url = f"http://127.0.0.1:{http_port}{RESTART_RECOVERY_ROUTE}"
    deadline = time.monotonic() + timeout
    state = "unreachable"
    with httpx.Client(verify=False, trust_env=False) as client:
        while True:
            state, body = _restart_recovery_state(client, url, deadline)
            if state == "false":
                refusal = gterm_host_refusal(body)
                if refusal is not None:
                    raise GtermHostNotReadyError(f"{refusal} on {url}")
                return
            if process is not None and process.poll() is not None:
                raise RuntimeError(
                    f"the daemon exited while {RESTART_RECOVERY_KEY} was {state} on {url}"
                )
            if time.monotonic() >= deadline:
                raise RestartRecoveryPendingError(
                    f"{RESTART_RECOVERY_KEY} was still {state} on {url} after {timeout:.0f}s"
                )
            time.sleep(RESTART_RECOVERY_POLL_SECONDS)


def gterm_host_refusal(body: Mapping[str, Any]) -> str | None:
    """Why a health body's gterm host is not ready, or None when it is running or not enabled.

    A body that reports no host, or a host the run disabled, passes: no retry of the start can
    bring up a host the daemon does not run.
    """
    host = body.get(GTERM_HOST_KEY)
    if not isinstance(host, Mapping) or host.get("enabled") is False or host.get("running") is True:
        return None
    return (
        f"{GTERM_HOST_KEY} not running: failure_reason {host.get('failure_reason')!r}, "
        f"last_error {host.get('last_error')!r}"
    )


def _restart_recovery_state(
    client: httpx.Client, url: str, deadline: float
) -> tuple[str, Mapping[str, Any]]:
    """One health probe's recovery state (``false``, ``true``, ``absent`` or why it had none)
    and its JSON object body, empty when it had none."""
    probe_timeout = max(0.05, min(5.0, deadline - time.monotonic()))
    try:
        response = client.get(url, timeout=probe_timeout)
    except httpx.HTTPError as error:
        return f"unreachable ({type(error).__name__})", {}
    if response.status_code != 200:
        return f"unknown (HTTP {response.status_code})", {}
    try:
        body = response.json()
    except ValueError:
        return "unknown (a non-JSON answer)", {}
    if not isinstance(body, dict) or RESTART_RECOVERY_KEY not in body:
        return "absent", {}
    value = body[RESTART_RECOVERY_KEY]
    if value is False:
        return "false", body
    if value is True:
        return "true", body
    return f"unknown ({value!r})", body


@contextmanager
def start_isolated_daemon(
    project_dir: Path,
    config: tuple[Path, int, int],
    *,
    env: Mapping[str, str],
    host_socket_dir: Path | None = None,
) -> Iterator[e2e.DaemonInstance | None]:
    """Start one daemon with exactly ``env`` and stop its process tree on exit.

    A watchdog holds the daemon from its spawn until the teardown is done, so the daemon, and
    the terminal hosts serving ``host_socket_dir``, stop even when this process is killed. A
    teardown that fails hands the run to the watchdog, whose report goes to the error log.
    """
    from tests.e2e import conftest as e2e

    config_path, http_port, ws_port = config
    home = config_path.parent
    log_file, error_log_file = launcher_capture_files(home.parent)
    log_file.parent.mkdir(parents=True, exist_ok=True)
    timings = log_file.parent / "startup-timings.jsonl"
    timings.touch()
    expiry_offset = timings.stat().st_size
    child = dict(env)
    command = e2e.native_daemon_command(child, launcher_backend_command(config_path))
    # The watchdog appends its report to the error log, so the daemon's stream appends too.
    with log_file.open("w") as log_stream, error_log_file.open("a") as error_stream:
        process = subprocess.Popen(
            command,
            stdout=log_stream,
            stderr=error_stream,
            cwd=str(project_dir),
            env=child,
            **popen_options(),
        )
    lifeline = ExitStack()
    try:
        lifeline.enter_context(
            daemon_lifeline(
                process.pid,
                run_root=project_dir,
                socket_dir=host_socket_dir,
                report=error_log_file,
            )
        )
        instance = e2e.DaemonInstance(
            process=process,
            pid=process.pid,
            http_port=http_port,
            ws_port=ws_port,
            project_dir=project_dir,
            gobby_dir=project_dir / ".gobby",
            log_file=log_file,
            error_log_file=error_log_file,
            db_path=home / "hub-postgres.db",
            config_path=config_path,
            command=command,
            env=child,
        )
        e2e.wait_for_daemon_health(http_port, log_file=log_file, process=process)
        failure = e2e.probe_daemon_websocket(ws_port, home, timeout=WEBSOCKET_READY_TIMEOUT_SECONDS)
        if failure is not None:
            raise RuntimeError(f"the daemon websocket on {ws_port} is not ready: {failure}")
        await_startup_notice(log_file, process=process)
        await_restart_recovery(http_port, process=process)
        await_first_session_expiry(timings, expiry_offset, process=process)
        yield instance
    finally:
        with lifeline:
            if process.poll() is None:
                pilot_teardown.stop_daemon_tree(process.pid)
            if host_socket_dir is not None:
                pilot_teardown.stop_run_hosts(host_socket_dir, project_dir)


@contextmanager
def isolated_recorder_daemon(
    run: RunDatabase,
    *,
    run_root: Path,
    startup: Mapping[str, Any] | None = None,
    audit_root: Path | None = None,
    edge: Any = None,
    hooks: Any = None,
) -> Iterator[RecorderDaemon | None]:
    """A recorder daemon on ``run`` with its home under ``run_root``, started by the launcher.

    ``audit_root`` aims the daemon's write audit; by default it watches the real ``~/.gobby``.
    ``edge`` is the provider edge the daemon's outbound HTTPS goes through; without one the
    daemon is refused before it starts.
    The startup's catalog harness keys (stubs, loopback fakes) are applied here, before the
    start, and the started fakes ride on the yielded daemon.
    """
    from tests.contracts.catalog.daemon_cases import harness_startup, with_fakes
    from tests.contracts.recorder_daemon_v3 import isolated_daemon

    require_provider_edge(edge, "a recorder daemon")
    with (
        harness_startup(startup, run_root.resolve()) as (applied, fakes),
        isolated_daemon(
            run.url,
            run.base_url,
            applied,
            edge,
            run_root=run_root,
            audit_root=audit_root,
            path_bin_entries=fakes.stub_names,
            loopback_urls=fakes.loopback_urls,
        ) as daemon,
    ):
        yield with_fakes(daemon, fakes)


@contextmanager
def observed_writes(real_home: Path, log: Path) -> Iterator[external_write_audit.WriteAudit | None]:
    """Record this interpreter's writes under ``real_home``/.gobby for the scope."""
    from tests.fixtures.external_write_audit import observe_writes

    previous = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        with observe_writes(real_home / ".gobby", log) as audit:
            yield audit
    finally:
        sys.dont_write_bytecode = previous


def _within(path: Path, root: Path) -> bool:
    """Whether ``path`` lies at or under ``root``, compared by path components.

    Both are made absolute with their dot segments resolved and no link followed: a named
    path is judged where it is named (the checkout's ``.venv`` python links outside it).
    """
    named = Path(os.path.normpath(path.absolute()))
    return named.is_relative_to(Path(os.path.normpath(root.absolute())))


def writes_outside_checkout(
    lines: Iterable[str], *, watched: Path, checkout: Path = REPO_ROOT
) -> tuple[str, ...]:
    """The write-audit lines whose path does not lie inside ``checkout``.

    A line names its path, already resolved by the audit, relative to the watched ``.gobby``
    root; the path is rebuilt under the resolved root and compared by components, so a sibling
    whose name only starts with the checkout's name is kept. A line whose path cannot be read
    is kept.
    """
    root, inside = watched.resolve(), checkout.resolve()
    kept: list[str] = []
    for line in lines:
        _head, separator, relative = line.partition(AUDIT_PATH_MARKER)
        if separator and _within(root / relative, inside):
            continue
        kept.append(line)
    return tuple(kept)


def real_home_paths_outside_checkout(
    value: str, *, watched: Path, checkout: Path = REPO_ROOT
) -> list[str]:
    """Each path in ``value`` that starts with the ``watched`` text and lies outside ``checkout``.

    Every occurrence of the watched root's text counts; the path runs to the next separator
    of a PATH list or a JSON list. A path is exempt only when it is named inside the checkout
    by components and also resolves, links followed, either inside the resolved checkout or
    outside the resolved watched root: a checkout link into the watched home is flagged, while
    a checkout link out of it (the ``.venv`` python) is not.
    """
    found: list[str] = []
    text = str(watched)
    root, inside = watched.resolve(), checkout.resolve()
    start = value.find(text)
    while start != -1:
        token = _PATH_END.split(value[start:], maxsplit=1)[0]
        target = Path(token).resolve()
        escapes = target.is_relative_to(root) and not target.is_relative_to(inside)
        if escapes or not _within(Path(token), checkout):
            found.append(token)
        start = value.find(text, start + len(text))
    return found


def subtree_listing(root: Path) -> dict[str, tuple[str, int, int]]:
    """Every entry under ``root`` (no links followed): its type, size and mtime in ns."""
    listing: dict[str, tuple[str, int, int]] = {}
    if not root.is_dir():
        return listing
    for directory, names, files in os.walk(root, followlinks=False):
        for name in [*names, *files]:
            path = Path(directory) / name
            stat = path.lstat()
            kind = "link" if path.is_symlink() else "dir" if path.is_dir() else "file"
            listing[str(path.relative_to(root))] = (kind, stat.st_size, stat.st_mtime_ns)
    return listing


def remove_under(path: Path, run_root: Path) -> None:
    """Remove ``path`` only when it lies strictly under ``run_root``."""
    root = run_root.resolve()
    if path.is_symlink():
        raise RemovalRefusedError(f"{path.name} is a link; a link is never followed for removal")
    target = path.resolve()
    if target == root or not target.is_relative_to(root):
        raise RemovalRefusedError(f"{path.name} does not lie strictly under the run root")
    if target.is_dir():
        shutil.rmtree(target)
    elif target.exists():
        target.unlink()


def role_drop_statements(name: str) -> list[sql.Composed]:
    """The statements that drop one recorded role, each with the name as a quoted identifier."""
    return [
        sql.SQL("DROP OWNED BY {}").format(sql.Identifier(name)),
        sql.SQL("DROP ROLE {}").format(sql.Identifier(name)),
    ]


def _recorded_role_names(connection: Any) -> list[str]:
    names: set[str] = set()
    for table in PROVENANCE_TABLES:
        exists = connection.execute(
            "SELECT 1 FROM information_schema.columns WHERE table_schema = 'gobby_agent_auth' "
            "AND table_name = %s AND column_name = 'role_name'",
            (table,),
        ).fetchone()
        if exists is None:
            continue
        rows = connection.execute(
            sql.SQL("SELECT DISTINCT role_name FROM {} WHERE role_name IS NOT NULL").format(
                sql.Identifier("gobby_agent_auth", table)
            )
        ).fetchall()
        names.update(str(row[0]) for row in rows)
    return sorted(names)


def cleanup_recorded_roles(run: RunDatabase, *, run_token: str) -> list[str]:
    """Drop every role the run database records; return the dropped names.

    Every recorded name is checked against the schema's role pattern first; each matching role
    that exists is dropped, and then any name that matches no managed role class fails the run.
    """
    if run_token not in run.name:
        raise RoleProvenanceError((run.name,))
    dropped: list[str] = []
    with run.connect() as connection:
        names = _recorded_role_names(connection)
        unmatched = tuple(name for name in names if not ROLE_PATTERN.fullmatch(name))
        for name in names:
            if name in unmatched:
                continue
            row = connection.execute(
                "SELECT 1 FROM pg_roles WHERE rolname = %s", (name,)
            ).fetchone()
            if row is None:
                continue
            for statement in role_drop_statements(name):
                connection.execute(statement)
            dropped.append(name)
    if unmatched:
        raise RoleProvenanceError(unmatched)
    return dropped


@contextmanager
def role_cleanup(run: RunDatabase, *, run_token: str) -> Iterator[None]:
    """Run the recorded-role cleanup when the scope ends, on success and on failure."""
    try:
        yield
    finally:
        cleanup_recorded_roles(run, run_token=run_token)


class RoleIssuerError(RuntimeError):
    """A case's issued roles differ from the role issuer block."""


def role_issuer_block() -> dict[str, list[str]]:
    """The role issuer block: each role class prefix and the cases that issue it, the union of
    the send policy's block and every family policy file's block."""
    from tests.contracts.pilot_policy import load_family_policies, load_policy, role_issuers

    policy = load_policy()
    return role_issuers(policy, load_family_policies(policy=policy))


def check_role_issuers(
    case_name: str,
    issued: Iterable[str],
    issuers: Mapping[str, Sequence[str]] | None = None,
    *,
    case: Mapping[str, Any] | None = None,
) -> tuple[str, ...]:
    """Refuse a case whose newly issued role names differ from the role issuer block.

    ``issuers`` maps a role class prefix to the cases that issue it (the policy's
    ``role_issuers`` block by default). ``case`` is the case as sent: when it or one of its seed
    steps presents a grant credential, the class its grant mint issues is allowed, and for a
    grant_for credential also the class its principal's own handshake issues. A case outside
    the block may issue only allowed classes; a listed case must issue its listed class and
    nothing outside the listed and allowed classes. Returns the classes issued. A refusal names
    the case and the classes, never a role name.
    """
    if issuers is None:
        issuers = role_issuer_block()
    listed = {name: prefix for prefix, names in issuers.items() for name in names}
    prefixes = tuple(
        dict.fromkeys((*issuers, GRANT_MINT_ROLE_CLASS, AGENT_RUN_HANDSHAKE_ROLE_CLASS))
    )
    names = list(issued)
    classes = tuple(
        sorted({next((p for p in prefixes if n.startswith(p)), "unclassified") for n in names})
    )
    kinds = grant_kinds(case) if case is not None else set()
    allowed = {GRANT_MINT_ROLE_CLASS} if kinds else set()
    if PRINCIPAL_GRANT_KIND in kinds:
        allowed.add(AGENT_RUN_HANDSHAKE_ROLE_CLASS)
    expected = listed.get(case_name)
    if expected is None:
        if set(classes) - allowed:
            raise RoleIssuerError(
                f"{case_name} issued roles of {classes} but is not a listed issuer"
            )
        return classes
    if not names:
        raise RoleIssuerError(f"{case_name} is a listed {expected} issuer and issued no role")
    if expected not in classes or set(classes) - allowed - {expected}:
        raise RoleIssuerError(f"{case_name} issued roles of {classes}, the block lists {expected}")
    return classes


def grant_kinds(case: Mapping[str, Any]) -> set[str]:
    """The grant credential kinds ``case`` and its http seed steps send.

    An invalid grant form counts as ``grant``: its recipe first mints the operator's grant.
    """
    from tests.contracts.pilot_policy import INVALID_GRANT_FORMS

    credentials = [case.get("credential")]
    for step in case.get("seed", []) or []:
        http = step.get("http") if isinstance(step, Mapping) else None
        if isinstance(http, Mapping):
            credentials.append(http.get("credential"))
    kinds = {
        "grant" if c in INVALID_GRANT_FORMS else c.partition(":")[0]
        for c in credentials
        if isinstance(c, str)
    }
    return kinds & GRANT_CREDENTIAL_KINDS


def presents_grant(case: Mapping[str, Any]) -> bool:
    """Whether ``case`` or one of its http seed steps sends a grant or grant_for credential."""
    return bool(grant_kinds(case))


@contextmanager
def role_issuers_checked(
    run: RunDatabase,
    case_name: str,
    issuers: Mapping[str, Sequence[str]] | None = None,
    *,
    case: Mapping[str, Any] | None = None,
) -> Iterator[None]:
    """Check the role names the scope newly records in the run database against the block.

    The provenance tables are read before and after the scope; the names present only after
    it are the case's issued roles. Nothing is checked when the scope raises.
    """
    with run.connect() as connection:
        before = set(_recorded_role_names(connection))
    yield
    with run.connect() as connection:
        after = _recorded_role_names(connection)
    check_role_issuers(
        case_name, [name for name in after if name not in before], issuers, case=case
    )
