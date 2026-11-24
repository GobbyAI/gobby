"""Stop a harness daemon's process tree, front door first.

The native front door signals its backend group itself and keeps the backend runner unreaped
through its grace, so the stop signals the root only, waits for the runner to exit (gone or a
zombie), and then hard-kills the root and any recorded descendant still alive. A process that
the caller cannot enumerate (macOS sandboxing) is signalled, waited for, and its process group
killed, since harness daemons start in their own session.
"""

from __future__ import annotations

import os
import signal
import time
from pathlib import Path

import psutil

DEFAULT_TIMEOUT_SECONDS = 20.0
POLL_SECONDS = 0.05
REAP_SECONDS = 1.0


def stop_daemon_tree(pid: int, *, timeout: float = DEFAULT_TIMEOUT_SECONDS) -> None:
    """Stop the process tree rooted at ``pid`` within about ``timeout`` seconds."""
    try:
        root = psutil.Process(pid)
    except psutil.NoSuchProcess:
        return
    try:
        descendants = root.children(recursive=True)
        runners = root.children(recursive=False)
    except (psutil.AccessDenied, PermissionError):
        _stop_group(root, timeout=timeout)
        return
    except psutil.NoSuchProcess:
        return
    try:
        root.send_signal(signal.SIGTERM)
    except psutil.NoSuchProcess:
        pass
    except (psutil.AccessDenied, PermissionError):
        _stop_group(root, timeout=timeout)
        return
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if _exited(root) or (runners and all(_exited(runner) for runner in runners)):
            break
        time.sleep(POLL_SECONDS)
    stragglers = [process for process in (root, *descendants) if not _gone(process)]
    for process in stragglers:
        try:
            process.kill()
        except (psutil.NoSuchProcess, psutil.AccessDenied, PermissionError):
            pass
    psutil.wait_procs(stragglers, timeout=REAP_SECONDS)


def _gone(process: psutil.Process) -> bool:
    try:
        return not process.is_running()
    except psutil.NoSuchProcess:
        return True


def _exited(process: psutil.Process) -> bool:
    """Whether ``process`` has exited: gone, or a zombie its parent has not reaped."""
    try:
        status: str = process.status()
    except psutil.NoSuchProcess:
        return True
    return status == str(psutil.STATUS_ZOMBIE)


def _stop_group(root: psutil.Process, *, timeout: float) -> None:
    """Signal the root, wait for it up to ``timeout``, then kill what is left of its group.

    A denied signal skips the wait: the group kill still runs.
    """
    try:
        root.send_signal(signal.SIGTERM)
        root.wait(timeout=timeout)
    except (psutil.NoSuchProcess, psutil.TimeoutExpired, psutil.AccessDenied, PermissionError):
        pass
    try:
        os.killpg(root.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    try:
        root.wait(timeout=REAP_SECONDS)
    except (psutil.NoSuchProcess, psutil.TimeoutExpired):
        pass


def stop_run_hosts(socket_dir: Path, run_root: Path) -> None:
    """Stop every gterm host serving ``socket_dir`` for the stopped daemon run in ``run_root``.

    ``run_root`` is the working directory the daemon was started in, which its runner and
    every process the runner forks inherit.
    """
    from tests.e2e import conftest as e2e

    e2e.stop_terminal_host(socket_dir)
