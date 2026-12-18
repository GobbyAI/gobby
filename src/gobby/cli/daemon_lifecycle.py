"""
Daemon lifecycle commands and checks.
"""

import asyncio
import logging
import math
import os
import sys
import time
from collections.abc import Callable
from contextlib import nullcontext
from typing import Any, NoReturn
from urllib.parse import urlsplit

import click
import httpx
import psutil

from gobby.cli.daemon_preflight import restart_start_refusal
from gobby.cli.daemon_singleton import (
    format_singleton_status,
    stop_singleton_gate,
)
from gobby.config.logging import (
    resolved_logs_dir,
)
from gobby.runner_pid_file import ProbeState, probe_daemon_lock
from gobby.runtime_grants.signed_request import RESTART_PATH
from gobby.sessions.handoff_shutdown import HandoffShutdownBlocked
from gobby.utils.daemon_url import validate_daemon_url
from gobby.utils.dependency_requirements import (
    unsupported_platform_error,
)
from gobby.utils.env import E2E_ISOLATED_HOME_ENV, is_test_protect_enabled
from gobby.utils.local_token import daemon_auth_headers
from gobby.utils.status import RichStatusProbe, fetch_rich_status, format_status_message

from ._daemon_handoffs import protect_pending_handoffs
from ._daemon_protected_runs import (
    clear_protected_runs,
    fetch_protected_runs,
    fetch_signed_protected_runs,
)
from ._signed_daemon_request import signed_daemon_headers
from .daemon import _services_stop
from .installers.service import (
    get_service_status,
    service_stop,
)
from .ui_mode import resolve_ui_mode
from .utils import (
    _is_process_alive,
    format_uptime,
    get_gobby_home,
    kill_all_gobby_daemons,
    setup_logging,
)
from .utils import (
    stop_daemon as stop_daemon_util,
)
from .utils_process import ProcessConnectionsUnavailable, get_port_listener_pid

logger = logging.getLogger(__name__)

__all__ = ["kill_all_gobby_daemons"]

SERVICE_MANAGED_STOP_TIMEOUT_SECONDS = 75.0

# Startup readiness budget. Serving /api/health is one early step of subsystem
# init, so the health wait reuses this budget: a loaded boot that is still
# initializing must not be reported as a failed start. Subsystem startup is
# fail-soft and progress-terminal, so an unfinished poll means "still
# initializing", never "broken". Sized against measured time-to-ready, which
# reached 168s on a loaded machine.
STARTUP_READINESS_TIMEOUT_SECONDS = 300.0
DAEMON_HEALTH_TIMEOUT_SECONDS = STARTUP_READINESS_TIMEOUT_SECONDS
# Set in ctx.meta before restart or cutover starts the daemon it stopped. Both passed
# the activation guard before stopping; refusing the start now would leave no daemon.
START_AFTER_OWN_STOP = "gobby.start_after_own_stop"
# The restart route's start proof is bounded at 60 s and then answers 409. This post
# waits longer, so a slow proof reaches the caller as its refusal, not as a timeout.
RESTART_REQUEST_TIMEOUT_SECONDS = 75.0


def _step(msg: str, *, error: bool = False, scheduled: bool = False) -> None:
    """Print a startup/shutdown step with consistent formatting."""
    if error:
        click.echo(f"  ! {msg}", err=True)
    elif scheduled:
        click.echo(f"  ~ {msg}")
    else:
        click.echo(f"  + {msg}")


def _wait_for_daemon_health(
    http_port: int,
    *,
    timeout: float = DAEMON_HEALTH_TIMEOUT_SECONDS,
    interval: float = 0.5,
    child_exited: Callable[[], bool] | None = None,
) -> float | None:
    """Wait for the daemon health endpoint to respond successfully.

    Each probe may use the rest of the wait, so a loaded daemon that answers
    slower than a decision probe allows still counts as healthy. A launched
    child that has exited ends the wait at once: it cannot become healthy.
    """
    start = time.monotonic()
    deadline = start + timeout

    while (remaining := deadline - time.monotonic()) > 0:
        if _is_daemon_healthy(http_port, timeout=remaining):
            return time.monotonic() - start
        if child_exited is not None and child_exited():
            return None
        time.sleep(interval)

    return None


def _is_daemon_healthy(http_port: int, *, timeout: float = 1.0) -> bool:
    """Check whether the daemon health endpoint is currently healthy."""
    try:
        response = httpx.get(f"http://localhost:{http_port}/api/health", timeout=timeout)
        return response.status_code == 200
    except httpx.TimeoutException:
        return False
    except httpx.RequestError:
        return False


def _wait_for_daemon_unhealthy(
    http_port: int,
    *,
    timeout: float = 30.0,
    interval: float = 0.25,
) -> float | None:
    """Wait for the daemon health endpoint to stop responding successfully."""
    start = time.monotonic()
    deadline = start + timeout

    while time.monotonic() < deadline:
        if not _is_daemon_healthy(http_port):
            return time.monotonic() - start
        time.sleep(interval)

    return None


def _read_pid_file() -> int | None:
    """Read the daemon PID file if present and parseable."""
    pid_file = get_gobby_home() / "gobby.pid"
    if not pid_file.exists():
        return None

    try:
        with open(pid_file) as f:
            return int(f.read().strip())
    except (ValueError, OSError, psutil.Error) as exc:
        logger.debug("Ignoring unreadable daemon PID file %s: %s", pid_file, exc)
        return None


def _is_child_of(pid: int, parent_pid: int) -> bool:
    """Whether `pid` is a child of `parent_pid`, as the runner's gdaemon front door is."""
    try:
        actual_parent: int = psutil.Process(pid).ppid()
    except psutil.Error:
        return False
    return actual_parent == parent_pid


def _get_running_daemon_pid(service_status: dict[str, Any] | None = None) -> int | None:
    """Resolve the current daemon PID from service state or the pid file."""
    status = service_status or get_service_status()

    service_pid = status.get("pid")
    if isinstance(service_pid, int) and service_pid > 0:
        return service_pid

    pid = _read_pid_file()
    if pid is not None and _is_process_alive(pid):
        return pid

    return None


def _wait_for_service_stop(
    previous_pid: int | None,
    *,
    http_port: int,
    timeout: float = SERVICE_MANAGED_STOP_TIMEOUT_SECONDS,
    interval: float = 0.25,
) -> float | None:
    """Wait for a service-managed daemon stop to complete."""
    start = time.monotonic()
    deadline = start + timeout

    while time.monotonic() < deadline:
        previous_pid_exited = previous_pid is None or not _is_process_alive(previous_pid)
        service_stopped = not get_service_status().get("running")
        daemon_unhealthy = not _is_daemon_healthy(http_port)
        if previous_pid_exited and service_stopped and daemon_unhealthy:
            return time.monotonic() - start
        time.sleep(interval)

    return None


def _unload_service_job(
    svc: dict[str, Any],
    shutdown_intent: str,
    shutdown_source: str,
    drain_terminals: bool,
) -> bool:
    """Unload a service job with no running daemon so its manager cannot revive one."""
    click.echo(f"Unloading the {svc.get('platform', 'OS')} service so it cannot relaunch...")
    result = service_stop(
        shutdown_intent=shutdown_intent,
        shutdown_source=shutdown_source,
        drain_terminals=drain_terminals,
    )
    if result.get("success"):
        return True
    _step(f"Service unload failed: {result.get('error')}", error=True)
    return False


def _do_stop(
    ctx: click.Context,
    docker_flag: bool,
    shutdown_intent: str = "stop",
    *,
    force: bool = False,
    wait: bool = False,
    drain_terminals: bool = False,
    logged_stale_markers: set[tuple[str, str | None, str]] | None = None,
) -> bool:
    """Stop the daemon and return whether shutdown succeeded.

    ``drain_terminals`` is the only path that takes the gterm host (and its
    native terminals) down with the daemon; by default the host survives.
    """
    from gobby.cli.runtime import get_cli_runtime
    from gobby.releases.activation import agent_activation_refusal

    if force and wait:
        raise click.UsageError("--force and --wait are mutually exclusive")
    if refusal := agent_activation_refusal(shutdown_intent):
        _step(f"Refusing to stop: {refusal}", error=True)
        return False

    shutdown_source = "cli_restart" if shutdown_intent == "restart" else "cli_stop"
    pid_file = get_gobby_home() / "gobby.pid"
    gate, gate_error = stop_singleton_gate(pid_file)
    if gate == "refuse":
        click.echo(gate_error or "Refusing to stop a non-daemon singleton holder", err=True)
        return False
    if gate == "cancelled":
        # The cancelled start's job stays loaded and would relaunch the runner.
        svc = {} if is_test_protect_enabled() else get_service_status()
        if svc.get("installed") and svc.get("enabled"):
            return _unload_service_job(svc, shutdown_intent, shutdown_source, drain_terminals)
        return True

    config = get_cli_runtime(ctx).read_only_operational_config()
    # A restart-protected cron run (nightly memory dream) holds a lease the
    # daemon reports; honor it before either stop path can kill the run.
    if not clear_protected_runs(
        config.daemon_port,
        force=force,
        wait=wait,
        step=_step,
        fetch=fetch_protected_runs,
    ):
        return False
    try:
        with protect_pending_handoffs(
            get_cli_runtime(ctx),
            force=force,
            wait=wait,
            report=_step,
            logged_stale_markers=logged_stale_markers,
        ):
            previous_pid = _read_pid_file()
            # The CLI already checked protected runs and holds the handoff guard
            # through exit; the route must not try to acquire that same lock.
            admin_stop = _request_admin_stop(
                config.daemon_port,
                force=True,
                drain_terminals=drain_terminals,
                restart_supervisor=shutdown_intent == "restart",
            )
            if admin_stop is False:
                return False
            # If OS service is installed and running, delegate to it. The service
            # manager is user-global, so test protection never drives it.
            docker_stopped = False
            docker_stop_succeeded = True
            unloaded = True
            svc = {} if is_test_protect_enabled() else get_service_status()
            if svc.get("installed") and svc.get("enabled") and not svc.get("running"):
                # A crash-looping job reports loaded but not running between
                # relaunches; unload it, then stop any direct-started daemon below.
                unloaded = _unload_service_job(
                    svc, shutdown_intent, shutdown_source, drain_terminals
                )
            elif svc.get("installed") and svc.get("running"):
                previous_pid = _get_running_daemon_pid(svc)
                click.echo("Stopping via OS service manager...")
                result = service_stop(
                    shutdown_intent=shutdown_intent,
                    shutdown_source=shutdown_source,
                    drain_terminals=drain_terminals,
                )
                if result.get("success"):
                    if previous_pid is not None:
                        _step(
                            f"Waiting for service-managed daemon (PID: {previous_pid}) to exit..."
                        )
                    else:
                        _step("Waiting for service-managed daemon to stop...")
                    elapsed = _wait_for_service_stop(
                        previous_pid,
                        http_port=config.daemon_port,
                        timeout=SERVICE_MANAGED_STOP_TIMEOUT_SECONDS,
                    )
                    if elapsed is None:
                        _step(
                            "Service stop returned, but daemon is still running "
                            f"after {SERVICE_MANAGED_STOP_TIMEOUT_SECONDS:.0f}s",
                            error=True,
                        )
                        return False
                    _step(
                        f"Daemon stopped via {svc.get('platform', 'OS')} service ({elapsed:.1f}s)"
                    )
                else:
                    click.echo(f"Service stop failed: {result.get('error')}", err=True)
                    click.echo("Falling back to direct stop...")

                # Stop Docker containers if requested
                if docker_flag and config.datastore_mode != "remote":
                    click.echo("Stopping Docker containers...")
                    docker_stop_succeeded = _services_stop(get_gobby_home())
                    docker_stopped = True

                if result.get("success"):
                    return docker_stop_succeeded

            success = False
            if admin_stop and previous_pid is not None:
                deadline = time.monotonic() + 30.0
                while _is_process_alive(previous_pid) and time.monotonic() < deadline:
                    time.sleep(0.1)
                success = not _is_process_alive(previous_pid)
            if not success:
                success = stop_daemon_util(
                    quiet=False,
                    shutdown_intent=shutdown_intent,
                    shutdown_source=shutdown_source,
                    drain_terminals=drain_terminals,
                )

            # Stop Docker containers if requested (only if not already stopped above)
            if docker_flag and not docker_stopped and config.datastore_mode != "remote":
                click.echo("Stopping Docker containers...")
                docker_stop_succeeded = _services_stop(get_gobby_home())

            return bool(success and docker_stop_succeeded and unloaded)
    except HandoffShutdownBlocked as exc:
        _step(f"Refusing to stop: {exc}", error=True)
        return False


def _request_admin_stop(
    http_port: int, *, force: bool, drain_terminals: bool, restart_supervisor: bool = False
) -> bool | None:
    """Ask a serving backend to drain; None permits native signal fallback.

    Each None names its reason on stderr, except when no daemon holds the lock.
    """
    outcome = _admin_stop_outcome(
        http_port,
        force=force,
        drain_terminals=drain_terminals,
        restart_supervisor=restart_supervisor,
    )
    if isinstance(outcome, str):
        _step(f"Admin shutdown route not taken: {outcome}", error=True)
        return None
    return outcome


def _admin_stop_outcome(
    http_port: int, *, force: bool, drain_terminals: bool, restart_supervisor: bool
) -> bool | str | None:
    """The route's answer, the reason the route was not taken, or None with no daemon."""
    if is_test_protect_enabled():
        marker = os.environ.get(E2E_ISOLATED_HOME_ENV, "")
        if marker != str(get_gobby_home()):
            return f"test home marker {marker!r} is not {get_gobby_home()}"
    owner = probe_daemon_lock(get_gobby_home() / "gobby.pid")
    if owner.state is ProbeState.ABSENT:
        return None
    if owner.state is not ProbeState.DAEMON:
        return f"daemon lock is {owner.state}"
    probed = time.monotonic()
    if not _is_daemon_healthy(http_port):
        return f"health probe failed after {time.monotonic() - probed:.2f}s"
    try:
        response = httpx.post(
            f"http://localhost:{http_port}/api/admin/shutdown",
            params={
                "force": str(force).lower(),
                "terminals": str(drain_terminals).lower(),
                "restart_supervisor": str(restart_supervisor).lower(),
            },
            headers=daemon_auth_headers(),
            timeout=5.0,
        )
    except httpx.HTTPError as exc:
        return f"POST failed: {type(exc).__name__}: {exc}"
    if response.status_code == 503:
        return f"answered 503: {response.text[:200]}"
    if response.status_code != 200:
        _step(f"Shutdown refused: {response.text}", error=True)
        return False
    try:
        payload = response.json()
    except ValueError:
        return f"answered non-JSON: {response.text[:200]}"
    return isinstance(payload, dict) and payload.get("status") == "shutting_down"


@click.command()
@click.option(
    "--docker",
    "docker_flag",
    is_flag=True,
    help="Also stop the managed PostgreSQL, Qdrant, and FalkorDB containers (compose stop; never removes them)",
)
@click.option(
    "--force",
    "force",
    is_flag=True,
    help=(
        "Interrupt an active restart-protected cron run and bypass unresolved session handoffs "
        "(the run resumes after the next start)"
    ),
)
@click.option(
    "--wait",
    "wait",
    is_flag=True,
    help="Wait for protected cron runs and unresolved session handoffs before stopping",
)
@click.option(
    "--terminals",
    "drain_terminals",
    is_flag=True,
    help="Also stop the gterm host and every native terminal it owns (they survive by default)",
)
@click.pass_context
def stop(
    ctx: click.Context,
    docker_flag: bool,
    force: bool,
    wait: bool,
    drain_terminals: bool,
) -> None:
    """Stop the Gobby daemon."""
    stopped = _do_stop(ctx, docker_flag, force=force, wait=wait, drain_terminals=drain_terminals)
    sys.exit(0 if stopped else 1)


@click.command()
@click.option(
    "--verbose",
    "-v",
    is_flag=True,
    help="Enable verbose debug output",
)
@click.option("--full", is_flag=True, help="Restart the native supervisor and Python backend")
@click.option(
    "--docker",
    "docker_flag",
    is_flag=True,
    help="Also restart the managed PostgreSQL, Qdrant, and FalkorDB containers",
)
@click.option(
    "--force",
    "force",
    is_flag=True,
    help=(
        "Interrupt an active restart-protected cron run and bypass unresolved session handoffs "
        "(the run resumes after the restart)"
    ),
)
@click.option(
    "--wait",
    "wait",
    is_flag=True,
    help="Wait for protected cron runs and unresolved session handoffs before restarting",
)
@click.option(
    "--terminals",
    "drain_terminals",
    is_flag=True,
    help="Also restart the gterm host, ending every native terminal it owns",
)
@click.pass_context
def restart(
    ctx: click.Context,
    verbose: bool,
    docker_flag: bool,
    force: bool,
    wait: bool,
    drain_terminals: bool,
    full: bool = False,
    expected_identity: dict[str, int | str] | None = None,
) -> None:
    """Restart the Python backend, or stop and start the full daemon with --full."""
    if verbose:
        setup_logging(True)

    from gobby.releases.activation import caller_is_spawned, spawned_whole_daemon_refusal

    if caller_is_spawned():
        if full or docker_flag or expected_identity is not None or os.name == "nt":
            _refuse_restart(spawned_whole_daemon_refusal())
        _restart_from_spawned_seat(ctx, force=force, wait=wait, drain_terminals=drain_terminals)
        return

    # Check before stopping: refusing after the stop would leave no daemon.
    from gobby.cli.runtime import get_cli_runtime
    from gobby.releases.activation import agent_activation_refusal

    backend_only = os.name != "nt" and not full and not docker_flag and expected_identity is None
    # A backend-only restart never runs Compose, and --docker restarts the containers itself.
    warns = backend_only or docker_flag
    refusal = agent_activation_refusal("restart") or restart_start_refusal(
        get_cli_runtime(ctx),
        expected_identity=expected_identity,
        warn_unhealthy_services=(lambda text: _step(f"Warning: {text}")) if warns else None,
    )
    if refusal:
        _refuse_restart(refusal)

    if force and wait:
        raise click.UsageError("--force and --wait are mutually exclusive")

    logged_stale_markers: set[tuple[str, str | None, str]] = set()
    if backend_only:
        result = _restart_backend(
            ctx,
            force=force,
            wait=wait,
            drain_terminals=drain_terminals,
            logged_stale_markers=logged_stale_markers,
        )
        if result is not None:
            if not result:
                sys.exit(1)
            return
        # The fallback runs the full start half, Compose included, so prove it strictly.
        if refusal := restart_start_refusal(get_cli_runtime(ctx)):
            _refuse_restart(refusal)

    if not _do_stop(
        ctx,
        docker_flag,
        shutdown_intent="restart",
        force=force,
        wait=wait,
        drain_terminals=drain_terminals,
        logged_stale_markers=logged_stale_markers,
    ):
        sys.exit(1)

    from .daemon_start import start

    ctx.meta[START_AFTER_OWN_STOP] = True
    ctx.invoke(start, verbose=verbose)


class _RestartUnavailable(Exception):
    """A spawned seat's restart that the daemon did not accept, with the reason it can name."""


def _restart_unreachable_reason(port: int) -> str | None:
    """Why this process must not contact the daemon for a restart, or None when it may."""
    if is_test_protect_enabled() and os.environ.get(E2E_ISOLATED_HOME_ENV) != str(get_gobby_home()):
        return (
            "GOBBY_TEST_PROTECT is set without a matching GOBBY_E2E_ISOLATED_HOME, "
            "so this seat sent no restart request"
        )
    if not _is_daemon_healthy(port):
        return (
            f"the daemon health check at localhost:{port} failed, "
            "so this seat sent no restart request"
        )
    return None


def _refuse_restart(reason: str) -> NoReturn:
    _step(f"Refusing to restart: {reason}", error=True)
    _step("The running daemon was left alone.")
    sys.exit(1)


def _restart_from_spawned_seat(
    ctx: click.Context, *, force: bool, wait: bool, drain_terminals: bool
) -> None:
    """Post a spawned seat's restart to the daemon route, which decides and starts the successor.

    The seat runs no local stop or start half and reads no operator bootstrap. The route verifies
    the presented token with the daemon's own key and installed definition, and refuses before
    any stop.
    """
    from gobby.releases.activation import spawned_restart_refusal

    if force and wait:
        raise click.UsageError("--force and --wait are mutually exclusive")
    if refusal := spawned_restart_refusal():
        _refuse_restart(refusal)
    try:
        result = _restart_backend(
            ctx, force=force, wait=wait, drain_terminals=drain_terminals, spawned=True
        )
    except _RestartUnavailable as exc:
        _refuse_restart(str(exc))
    if not result:
        sys.exit(1)


def _spawned_daemon_port() -> int:
    """The port of the daemon URL a spawned seat was started with, read without the bootstrap.

    The port is only a dial target. A spawned seat sends nothing authenticated to it
    unless ``signed_daemon_headers`` produces a signed request for that port.
    """
    url = validate_daemon_url(os.environ.get("GOBBY_DAEMON_URL", ""), source="GOBBY_DAEMON_URL")
    return urlsplit(url).port or 0


def _restart_backend(
    ctx: click.Context,
    *,
    force: bool,
    wait: bool,
    drain_terminals: bool,
    logged_stale_markers: set[tuple[str, str | None, str]] | None = None,
    spawned: bool = False,
) -> bool | None:
    """Restart a serving backend; None requires a full lifecycle replacement for an operator.

    A spawned seat that cannot restart raises _RestartUnavailable with the reason instead of None.
    A spawned seat has no runtime: it takes the port from the URL it was spawned with, sends only
    signed requests, and never sends its bearer, and it leaves the handoff admission to the daemon
    route that the CLI owns for an operator.
    """
    from gobby.cli.runtime import get_cli_runtime

    from .daemon_start import _poll_startup_progress

    runtime = None if spawned else get_cli_runtime(ctx)
    port = (
        _spawned_daemon_port()
        if runtime is None
        else runtime.read_only_operational_config().daemon_port
    )
    if reason := _restart_unreachable_reason(port):
        if spawned:
            raise _RestartUnavailable(reason)
        return None
    fetch = fetch_signed_protected_runs if spawned else fetch_protected_runs
    if not clear_protected_runs(port, force=force, wait=wait, step=_step, fetch=fetch):
        return False
    try:
        with (
            nullcontext()
            if runtime is None
            else protect_pending_handoffs(
                runtime,
                force=force,
                wait=wait,
                report=_step,
                logged_stale_markers=logged_stale_markers,
            )
        ):
            # The CLI guard above owns admission; a spawned seat's route does. A spawned seat signs
            # this request instead of sending its bearer.
            params = {
                "force": "true" if runtime is not None else str(force).lower(),
                "terminals": str(drain_terminals).lower(),
            }
            headers = (
                signed_daemon_headers(port, method="POST", path=RESTART_PATH, params=params)
                if spawned
                else daemon_auth_headers()
            )
            if headers is None:
                _step("No signed restart request could be made; no bearer was sent", error=True)
                return False
            try:
                response = httpx.post(
                    f"http://localhost:{port}{RESTART_PATH}",
                    params=params,
                    headers=headers,
                    timeout=RESTART_REQUEST_TIMEOUT_SECONDS,
                )
            except httpx.HTTPError as exc:
                _step(f"Backend restart request failed: {exc}", error=True)
                return False
            if response.status_code == 503:
                if spawned:
                    raise _RestartUnavailable(
                        "the daemon answered 503 to the restart request; no restart was accepted"
                    )
                return None
            if response.status_code != 200:
                _step(f"Backend restart refused: {response.text}", error=True)
                return False
            try:
                payload = response.json()
            except ValueError:
                _step("Backend restart returned an invalid response", error=True)
                return False
            if not isinstance(payload, dict) or payload.get("status") != "restarting":
                _step(f"Backend restart refused: {response.text}", error=True)
                return False
            previous_pid = payload.get("backend_pid")
            if not isinstance(previous_pid, int) or previous_pid <= 0:
                _step("Backend restart response did not identify the retiring process", error=True)
                return False
            _step("Backend restart requested; native supervisor retains its listeners and lease")
            # One readiness budget covers the old backend's exit and its
            # replacement's startup; a loaded host can slow either half.
            deadline = time.monotonic() + STARTUP_READINESS_TIMEOUT_SECONDS
            while _is_process_alive(previous_pid):
                if time.monotonic() >= deadline:
                    _step("Previous backend did not exit after restart request", error=True)
                    return False
                time.sleep(0.1)
    except HandoffShutdownBlocked as exc:
        _step(f"Refusing to restart: {exc}", error=True)
        return False
    # The old backend is gone: release shutdown admission before waiting for
    # its replacement. Startup readiness owns the restart outcome from here.
    if not _poll_startup_progress(port, max_wait=deadline - time.monotonic()):
        _step("Backend did not finish startup readiness", error=True)
        return False
    return True


@click.command()
@click.pass_context
def status(ctx: click.Context) -> None:
    """Show Gobby daemon operational health dashboard."""
    from gobby.cli.daemon_health import fetch_admission_status, report_managed_health
    from gobby.cli.exposure_config import exposure_status_lines
    from gobby.cli.runtime import get_cli_runtime, require_cli_database
    from gobby.storage.hub.managed import managed_grant_path
    from gobby.storage.schema_divergence import collect_installed_binary_set, collect_schema_heads

    if managed_grant_path() is not None:
        report_managed_health(ctx)

    binary_set = collect_installed_binary_set()
    if binary_set.mixed:
        click.echo(binary_set.describe())

    if unsupported_platform_error():
        click.echo(format_status_message(running=False, unsupported_platform=True))
        sys.exit(0)

    gobby_home = get_gobby_home()
    probe = probe_daemon_lock(gobby_home / "gobby.pid")
    if probe.state is not ProbeState.DAEMON:
        if probe.state is ProbeState.ABSENT:
            click.echo(format_status_message(running=False))
        else:
            click.echo(format_singleton_status(probe))
        sys.exit(0)

    config = get_cli_runtime(ctx).read_only_operational_config()
    log_dir = resolved_logs_dir(config.logging)

    reported_pid = _read_pid_file()
    pid_source = "PID file"
    if reported_pid is None:
        svc = get_service_status()
        if svc.get("running") and svc.get("pid"):
            reported_pid = svc["pid"]
            pid_source = "Service manager"
        else:
            click.echo(format_status_message(running=False))
            sys.exit(0)

    http_port = config.daemon_port
    reported_is_live = _is_process_alive(reported_pid)
    listener_unavailable: str | None = None
    try:
        listener_pid = get_port_listener_pid(http_port)
    except (OSError, psutil.Error) as exc:
        logger.debug("Failed to inspect HTTP port %s ownership: %s", http_port, exc)
        listener_pid = None
    except ProcessConnectionsUnavailable as exc:
        listener_pid = None
        listener_unavailable = str(exc)
    listener_is_live = (
        listener_pid is not None
        and listener_pid != reported_pid
        and _is_process_alive(listener_pid)
        and not (reported_is_live and _is_child_of(listener_pid, reported_pid))
    )
    pid = listener_pid if listener_is_live else reported_pid if reported_is_live else None

    notes: list[str] = []
    if pid_source == "PID file" and not reported_is_live:
        notes.append(f"Note: Stale PID file found (PID {reported_pid})")
    if listener_is_live:
        notes.append(
            f"Note: PID mismatch: {pid_source} reports {reported_pid}; "
            f"HTTP port {http_port} is owned by PID {listener_pid}"
        )
    if listener_unavailable is not None:
        notes.append(
            f"Note: cannot inspect HTTP port {http_port} listener ownership: {listener_unavailable}"
        )

    if pid is None:
        click.echo(format_status_message(running=False))
        for note in notes:
            click.echo(note)
        sys.exit(0)

    # Get process info for uptime
    uptime_seconds: float | None = None
    try:
        process = psutil.Process(pid)
        observed_uptime = time.time() - process.create_time()
        if observed_uptime >= 0 and math.isfinite(observed_uptime):
            uptime_seconds = observed_uptime
            uptime_str = format_uptime(observed_uptime)
        else:
            uptime_str = None
    except Exception:
        uptime_str = None

    websocket_port = config.websocket.port

    # Check UI server status
    ui_enabled = config.ui.enabled
    ui_mode = None
    ui_url = None
    ui_pid = None

    if ui_enabled:
        ui_resolution = resolve_ui_mode(config)
        ui_mode = ui_resolution.display
        ui_url = f"http://localhost:{http_port}/"
        if ui_resolution.effective == "dev":
            ui_pid_file = gobby_home / "ui.pid"
            if ui_pid_file.exists():
                try:
                    with open(ui_pid_file) as f:
                        _ui_pid = int(f.read().strip())
                    os.kill(_ui_pid, 0)
                    ui_pid = _ui_pid
                except (ProcessLookupError, ValueError, OSError):
                    pass

    # Fetch API status data
    async def fetch_status_and_admission() -> RichStatusProbe:
        rich, admission = await asyncio.gather(
            fetch_rich_status(http_port, timeout=3.0), fetch_admission_status(http_port)
        )
        if admission is not None:
            click.echo(admission)
        return rich

    status_probe = asyncio.run(fetch_status_and_admission())
    api_data = status_probe.api_data
    control_plane_error = None
    status_details_error = None
    if status_probe.status_failure:
        status_failure = status_probe.status_failure.describe()
        if status_probe.health_confirmed:
            status_details_error = (
                f"temporarily unavailable; {status_failure}; "
                f"fallback /api/health is healthy; PID {pid}"
            )
        else:
            health_failure = (
                status_probe.health_failure.describe()
                if status_probe.health_failure
                else "endpoint /api/health did not confirm daemon health"
            )
            control_plane_error = f"{status_failure}; {health_failure}; PID {pid}"

    # Collect dependency/CLI version info
    from gobby.utils.deps import check_config_mismatches, collect_all_deps

    try:
        managed_services = (gobby_home / "services" / "docker-compose.yml").is_file()
        deps_info = collect_all_deps(
            require_cli_database(ctx, apply_migrations=False),
            managed_services=managed_services,
        )
    except Exception as exc:
        logger.warning("Failed to collect CLI dependency status", exc_info=True)
        exception_message = " ".join(str(exc).split())[:160]
        detail = (
            f"{type(exc).__name__}: {exception_message}"
            if exception_message
            else type(exc).__name__
        )
        deps_info = {
            "dependencies": {
                "required": {
                    "status": {
                        "state": "invalid",
                        "installed_version": None,
                        "minimum_version": None,
                        "expected_version": None,
                        "path": None,
                        "error": f"Dependency status collection failed: {detail}",
                    }
                },
                "optional": {},
            },
            "integrations": {
                "embeddings_provider": {
                    "status": "degraded",
                    "error": detail,
                }
            },
        }
    config_issues = check_config_mismatches(config)

    try:
        schema_heads = collect_schema_heads(require_cli_database(ctx, apply_migrations=False))
    except Exception:
        logger.debug("Failed to collect schema heads", exc_info=True)
        schema_heads = collect_schema_heads(None)

    # Build service info
    service_info: str | None = None
    svc = get_service_status()
    if svc.get("installed"):
        parts = []
        if svc.get("running"):
            parts.append("running")
        elif svc.get("enabled"):
            parts.append("enabled")
        else:
            parts.append("disabled")
        parts.append(svc.get("platform", "unknown"))
        if svc.get("mode"):
            parts.append(f"{svc['mode']} mode")
        service_info = f"installed ({', '.join(parts)})"

    message = format_status_message(
        running=True,
        pid=pid,
        uptime=uptime_str,
        http_port=http_port,
        websocket_port=websocket_port,
        service_info=service_info,
        api_data=api_data,
        ui_enabled=ui_enabled,
        ui_mode=ui_mode,
        ui_url=ui_url,
        ui_pid=ui_pid,
        log_files=str(log_dir),
        deps_info=deps_info,
        config_issues=config_issues,
        schema_heads=schema_heads,
        control_plane_error=control_plane_error,
        status_details_error=status_details_error,
        process_uptime_seconds=uptime_seconds,
    )
    click.echo(message)
    try:
        exposure_lines = exposure_status_lines(http_port)
    except Exception as exc:
        logger.warning("Failed to read Tailscale exposure intent", exc_info=True)
        exposure_lines = [f"Exposure: unavailable ({type(exc).__name__})"]
    for line in exposure_lines:
        click.echo(line)
    for note in notes:
        click.echo(note)
    sys.exit(0)
