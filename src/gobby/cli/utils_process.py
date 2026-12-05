"""Process, logging, and port helpers for CLI utilities."""

from __future__ import annotations

import ipaddress
import logging
import os
import signal
import socket
import time
from pathlib import Path
from typing import Any, NamedTuple

import click
import psutil

from gobby.cli.utils_runtime import facade
from gobby.config.bootstrap import BootstrapConfigError, load_bootstrap
from gobby.utils.env import is_test_protect_enabled
from gobby.utils.logging import silence_http_client_loggers


class ProcessConnectionsUnavailable(Exception):
    """The OS refused to list a process's sockets."""


def process_connections(proc: psutil.Process, **kwargs: Any) -> list[Any]:
    """Return ``proc.net_connections(**kwargs)``, or raise ProcessConnectionsUnavailable.

    On macOS a sandbox that denies socket inspection surfaces as a RuntimeError
    from proc_pidinfo, not as AccessDenied, so every caller that lists sockets
    goes through this guard (#23650).
    """
    try:
        connections: list[Any] = proc.net_connections(**kwargs)
    except RuntimeError as exc:
        raise ProcessConnectionsUnavailable(str(exc)) from exc
    return connections


def setup_logging(verbose: bool = False) -> None:
    """Configure logging for CLI."""
    log_level = logging.DEBUG if verbose else logging.INFO
    logging.basicConfig(
        level=log_level,
        format="%(asctime)s - %(name)s - %(levelname)s - %(message)s",
        datefmt="%Y-%m-%d %H:%M:%S",
    )

    silence_http_client_loggers()


def format_uptime(seconds: float) -> str:
    """Format uptime in human-readable format."""
    hours = int(seconds // 3600)
    minutes = int((seconds % 3600) // 60)
    secs = int(seconds % 60)

    parts = []
    if hours > 0:
        parts.append(f"{hours}h")
    if minutes > 0:
        parts.append(f"{minutes}m")
    if secs > 0 or not parts:
        parts.append(f"{secs}s")

    return " ".join(parts)


def is_port_available(port: int, host: str = "localhost") -> bool:
    """Check if a port is available for binding."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)

    try:
        sock.bind((host, port))
        sock.close()
        return True
    except OSError:
        sock.close()
        return False


def get_port_listener_pid(port: int) -> int | None:
    """Return the PID owning a TCP listener on ``port``, if observable.

    Scans every process before giving up. Raises ProcessConnectionsUnavailable
    only when no listener is found and the OS refused a socket listing, since
    the refused process may be the listener (#23650).
    """
    refusal: ProcessConnectionsUnavailable | None = None
    try:
        for proc in psutil.process_iter(["pid"]):
            try:
                if proc.status() in (psutil.STATUS_DEAD, psutil.STATUS_ZOMBIE):
                    continue
                for conn in process_connections(proc, kind="tcp"):
                    if (
                        conn.status == psutil.CONN_LISTEN
                        and getattr(conn.laddr, "port", None) == port
                    ):
                        return int(proc.pid)
            except (psutil.AccessDenied, psutil.NoSuchProcess, psutil.ZombieProcess):
                continue
            except ProcessConnectionsUnavailable as exc:
                refusal = exc
    except (OSError, psutil.Error):
        return None
    if refusal is not None:
        raise refusal
    return None


def wait_for_port_available(port: int, host: str = "localhost", timeout: float = 5.0) -> bool:
    """Wait for a port to become available."""
    deps = facade()
    start_time = time.time()

    while (time.time() - start_time) < timeout:
        if bool(deps.is_port_available(port, host)):
            return True
        time.sleep(0.1)

    return False


# A process is checked against its ancestors only this far up, so a cycle cannot loop.
_HOME_ANCESTOR_LIMIT = 8


def _absolute(value: str) -> Path | None:
    path = Path(value)
    return path if path.is_absolute() else None


def _process_home(proc: psutil.Process) -> Path | None:
    """The Gobby home a process runs under, or ``None`` when it cannot be proven.

    Only the ``GOBBY_HOME`` and ``HOME`` values are read, raw, as the process reads them. A
    value that depends on the process's working directory, including a present but empty
    ``HOME``, proves nothing. A process with neither, such as a worker's node child, takes its
    nearest ancestor's home.
    """
    current: psutil.Process | None = proc
    for _ in range(_HOME_ANCESTOR_LIMIT):
        if current is None:
            return None
        try:
            environ = current.environ()
        except (psutil.Error, OSError):
            return None
        gobby_home = environ.get("GOBBY_HOME", "")
        user_home = environ.get("HOME")
        if gobby_home.strip():
            if gobby_home == "~" or gobby_home.startswith("~/"):
                if user_home is None or _absolute(user_home) is None:
                    return None
                gobby_home = user_home + gobby_home[1:]
            return _absolute(gobby_home)
        if user_home is not None:
            home = _absolute(user_home)
            return None if home is None else home / ".gobby"
        try:
            current = current.parent()
        except (psutil.Error, OSError):
            return None
    return None


def _ip(value: str) -> ipaddress.IPv4Address | ipaddress.IPv6Address | None:
    try:
        return ipaddress.ip_address(value)
    except ValueError:
        return None


class _ListenEndpoint(NamedTuple):
    ip: ipaddress.IPv4Address | ipaddress.IPv6Address
    ports: tuple[int, int]


def _listen_endpoint() -> _ListenEndpoint | None:
    """This home's daemon listen address and ports, or ``None`` when they cannot be proven.

    A bootstrap that fails to read proves nothing. The bind host resolves as the daemon binds
    it (``crates/gdaemon/src/serve.rs`` ``bind_addr``): a host containing ``:`` takes its first
    IPv6 address, any other host its first IPv4 address.
    """
    try:
        config = load_bootstrap(resolve_database_url=False)
        ports = (int(config.daemon_port), int(config.websocket_port))
        host = config.bind_host
        resolved = socket.getaddrinfo(host, None, type=socket.SOCK_STREAM)
    except (BootstrapConfigError, AttributeError, OSError, TypeError, UnicodeError, ValueError):
        return None
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    for addr_family, _, _, _, sockaddr in resolved:
        if addr_family == family:
            ip = _ip(str(sockaddr[0]))
            return None if ip is None else _ListenEndpoint(ip, ports)
    return None


def kill_all_gobby_daemons() -> int:
    """Find and kill the daemon processes of the Gobby home being stopped.

    A matched process is stopped when it listens on this home's daemon endpoint or runs under
    this home. Any other matched process whose home cannot be proven is left running and named
    by PID.
    """
    deps = facade()

    if is_test_protect_enabled():
        deps.logger.warning("kill_all_gobby_daemons called during test - skipping")
        return 0

    endpoint = _listen_endpoint()

    killed_count = 0
    current_pid = os.getpid()
    parent_pid = os.getppid()
    pid_file_pid: int | None = None
    try:
        pid_file_text = (deps.get_gobby_home() / "gobby.pid").read_text().strip()
        pid_file_pid = int(pid_file_text) if pid_file_text else None
    except (OSError, TypeError, ValueError):
        pid_file_pid = None

    parent_pids = {current_pid, parent_pid}
    try:
        parent_proc = psutil.Process(parent_pid)
        while parent_proc.parent() is not None:
            parent_proc = parent_proc.parent()
            parent_pids.add(parent_proc.pid)
    except (psutil.NoSuchProcess, psutil.AccessDenied):
        pass

    for proc in psutil.process_iter(["pid", "name", "cmdline"]):
        try:
            if proc.pid in parent_pids:
                continue

            cmdline = proc.cmdline()
            cmdline_str = " ".join(cmdline)
            cmdline_lower = cmdline_str.lower()
            process_name = str(proc.info.get("name") or "").lower()
            has_gobby_daemon_marker = (
                "gobby.runner" in cmdline_str
                or "gobby_client.runner" in cmdline_str
                or ("gobby" in process_name and "daemon" in cmdline_lower)
            )
            # Only a listener on this home's proven endpoint proves ownership. Sockets the OS
            # will not list are no evidence either way, so the home proof decides.
            owns_daemon_port = False
            if endpoint is not None:
                try:
                    connections = process_connections(proc, kind="tcp")
                except (psutil.AccessDenied, psutil.NoSuchProcess, ProcessConnectionsUnavailable):
                    connections = []
                owns_daemon_port = any(
                    conn.status == psutil.CONN_LISTEN
                    and getattr(conn, "laddr", None)
                    and conn.laddr.port in endpoint.ports
                    and _ip(str(conn.laddr.ip)) == endpoint.ip
                    for conn in connections
                )

            has_pid_file_identity = pid_file_pid == proc.pid and owns_daemon_port

            is_gobby_daemon = (
                (has_gobby_daemon_marker or has_pid_file_identity)
                and "gobby.cli" not in cmdline_str
                and "gobby_client.cli" not in cmdline_str
            )

            if not is_gobby_daemon:
                is_gobby_daemon = owns_daemon_port and has_gobby_daemon_marker

            if is_gobby_daemon and not owns_daemon_port:
                # Another home's daemon or test worker is not ours to stop.
                proc_home = _process_home(proc)
                if proc_home is None:
                    click.echo(f"Not stopping gobby process {proc.pid}: its home cannot be read")
                    continue
                if os.path.realpath(proc_home) != os.path.realpath(deps.get_gobby_home()):
                    continue

            if is_gobby_daemon:
                click.echo(f"Found gobby daemon (PID {proc.pid})")

                from gobby.runner_maintenance import write_shutdown_source
                from gobby.shutdown_intent import ShutdownIntent

                try:
                    write_shutdown_source("cli_kill_all", intent=ShutdownIntent.STOP)
                    proc.send_signal(signal.SIGTERM)
                    proc.wait(timeout=5)
                    click.echo(f"Gracefully stopped PID {proc.pid}")
                    killed_count += 1
                except psutil.TimeoutExpired:
                    click.echo(f"Process {proc.pid} didn't stop gracefully, force killing...")
                    try:
                        proc.kill()
                        proc.wait(timeout=2)
                        click.echo(f"Force killed PID {proc.pid}")
                    except psutil.TimeoutExpired:
                        click.echo(
                            f"Warning: PID {proc.pid} did not exit after SIGKILL",
                            err=True,
                        )
                    except (psutil.NoSuchProcess, psutil.AccessDenied):
                        pass
                    killed_count += 1

        except (psutil.NoSuchProcess, psutil.AccessDenied, psutil.ZombieProcess):
            pass
        except OSError as exc:
            click.echo(f"Warning: Error checking process {proc.pid}: {exc}", err=True)

    return killed_count


def _is_process_alive(pid: int) -> bool:
    """Check if a process is truly alive (not zombie, not dead)."""
    try:
        proc = psutil.Process(pid)
        return bool(proc.status() != psutil.STATUS_ZOMBIE)
    except (psutil.NoSuchProcess, psutil.AccessDenied):
        return False


def _kill_port_holder(port: int) -> None:
    """Kill any process listening on the given port."""
    deps = facade()

    if is_test_protect_enabled():
        deps.logger.warning("_kill_port_holder called during test - skipping")
        return

    for proc in psutil.process_iter(["pid", "name", "cmdline"]):
        try:
            cmdline = proc.cmdline()
            cmdline_str = " ".join(cmdline)
            cmdline_lower = cmdline_str.lower()
            process_name = str(proc.info.get("name") or "").lower()
            has_gobby_daemon_marker = (
                "gobby.runner" in cmdline_str
                or "gobby_client.runner" in cmdline_str
                or ("gobby" in process_name and "daemon" in cmdline_lower)
            )
            if not has_gobby_daemon_marker:
                continue

            try:
                connections = process_connections(proc)
            except ProcessConnectionsUnavailable:
                continue
            for conn in connections:
                if (
                    hasattr(conn, "laddr")
                    and conn.laddr
                    and conn.laddr.port == port
                    and conn.status == psutil.CONN_LISTEN
                ):
                    deps.logger.info(
                        "Killing orphan process on port %s: PID %s (%s)",
                        port,
                        proc.pid,
                        proc.name(),
                    )
                    parent = psutil.Process(proc.pid)
                    children = parent.children(recursive=True)
                    for child in children:
                        child.terminate()
                    parent.terminate()
                    _, alive = psutil.wait_procs([parent] + children, timeout=3)
                    for process in alive:
                        process.kill()
                    return
        except (psutil.NoSuchProcess, psutil.AccessDenied, psutil.ZombieProcess):
            continue
