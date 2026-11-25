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

from gobby.terminals.host_protocol import read_pidfile, write_pidfile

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


def stop_run_hosts(
    socket_dir: Path, run_root: Path, *, timeout: float = DEFAULT_TIMEOUT_SECONDS
) -> None:
    """Stop every gterm host serving ``socket_dir`` for the stopped daemon run in ``run_root``.

    ``run_root`` is the working directory the daemon was started in, which its runner and
    every process the runner forks inherit. A host can only be started by such a process, so
    the stop drains each host serving the directory and returns as soon as no host serves it
    and no process has its working directory under the run root, instead of waiting out a
    fixed settle. A host that survives its drain raises, and so does a host still serving the
    directory, or a process of the run still alive, after ``timeout``.
    """
    from tests.e2e import conftest as e2e

    served = socket_dir.resolve()
    root = run_root.resolve()
    deadline = time.monotonic() + timeout
    while True:
        hosts = e2e._hosts_serving(served)
        if hosts:
            # A process of the run that keeps starting hosts must not hold the stop past its one
            # deadline; the check comes before the drain, so a last drain that empties the
            # directory still returns.
            if time.monotonic() >= deadline:
                raise RuntimeError(
                    f"gterm hosts {sorted(hosts)} still serve {served} after {timeout:.1f} s; a "
                    "process of the run keeps starting them"
                )
            # The spawner can die between starting the host and recording its pid.
            if read_pidfile(served) not in hosts:
                write_pidfile(served, hosts[0])
            e2e._drain_terminal_host(served)
            if survivors := set(e2e._hosts_serving(served)) & set(hosts):
                raise RuntimeError(f"gterm host {sorted(survivors)} survived drain of {served}")
            continue
        living = _run_processes(root)
        if not living:
            return
        if time.monotonic() >= deadline:
            raise RuntimeError(
                f"processes {living} still run in {root} after {timeout:.1f} s and could start "
                f"a host for {served}"
            )
        time.sleep(POLL_SECONDS)


def _run_processes(root: Path) -> list[int]:
    """Pids of the live processes whose working directory is ``root`` or below it.

    A process whose working directory cannot be read (another user's, or one that exited or
    turned zombie during the scan) cannot start a host for this run, so it is not counted.
    """
    own = os.getpid()
    living: list[int] = []
    for process in psutil.process_iter(["cwd"]):
        cwd = process.info.get("cwd")
        if not cwd or process.pid == own:
            continue
        if Path(cwd).resolve().is_relative_to(root):
            living.append(process.pid)
    return living
