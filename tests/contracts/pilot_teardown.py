"""Stop a harness daemon's process tree, front door first.

The native front door signals its backend group itself and keeps the backend runner unreaped
through its grace, so the stop signals the root only, waits for the runner to exit (gone or a
zombie), and then hard-kills the root and any recorded descendant still alive. A resource
tracker is held out of that kill until the others are reaped, so it can unlink. A process that
the caller cannot enumerate (macOS sandboxing) is signalled, waited for, and its process group
killed, since harness daemons start in their own session. A process still running after its
kill fails the stop, so no caller mistakes a surviving daemon for a stopped one.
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
# How long a killed process may stay mid-exit before the stop calls it a survivor.
KILL_SETTLE_SECONDS = 10.0


def stop_daemon_tree(pid: int, *, timeout: float = DEFAULT_TIMEOUT_SECONDS) -> None:
    """Stop the process tree rooted at ``pid`` within about ``timeout`` seconds.

    A process of the tree still running after the kill raises, naming it.
    """
    try:
        root = psutil.Process(pid)
    except psutil.NoSuchProcess:
        return
    stop_process_tree(root, timeout=timeout)


def stop_process_tree(root: psutil.Process, *, timeout: float = DEFAULT_TIMEOUT_SECONDS) -> None:
    """Stop the process tree rooted at the identified ``root`` within about ``timeout`` seconds.

    psutil re-checks the identity of ``root`` before each call, so a root whose pid now names
    another process is treated as gone and that process is never signalled. A process of the
    tree still running after the kill raises, naming it.
    """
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
    trackers = [process for process in descendants if is_resource_tracker(process)]
    stragglers = [
        process
        for process in (root, *descendants)
        if process not in trackers and not _gone(process)
    ]
    for process in stragglers:
        try:
            process.kill()
        except (psutil.NoSuchProcess, psutil.AccessDenied, PermissionError):
            pass
    # A tracker sees EOF once the processes above are gone, unlinks and exits; one still
    # running after the reap never will, so it is killed with the survivors.
    _gone_now, alive = psutil.wait_procs([*stragglers, *trackers], timeout=REAP_SECONDS)
    for process in alive:
        if process in trackers:
            try:
                process.kill()
            except (psutil.NoSuchProcess, psutil.AccessDenied, PermissionError):
                pass
    if survivors := _kill_survivors(alive):
        raise RuntimeError(f"processes {survivors} of daemon tree {root.pid} survived the kill")


def is_resource_tracker(process: psutil.Process) -> bool:
    """Whether ``process`` is a multiprocessing resource tracker.

    A tracker ignores SIGTERM and unlinks its owner's named semaphores only at EOF, once every
    holder of its pipe is gone, so a kill before then leaks them until the host table is full.
    """
    try:
        return any("multiprocessing.resource_tracker" in part for part in process.cmdline())
    except (psutil.NoSuchProcess, psutil.AccessDenied, PermissionError):
        return False


def _kill_survivors(processes: list[psutil.Process]) -> list[int]:
    """The pids of the killed ``processes`` still running once ``KILL_SETTLE_SECONDS`` pass.

    A kill is delivered asynchronously, so a loaded host can leave a killed process mid-exit
    past the reap; a zombie has exited and only waits for its parent, so it survived nothing.
    """
    deadline = time.monotonic() + KILL_SETTLE_SECONDS
    while True:
        living = [process for process in processes if not _exited(process)]
        if not living or time.monotonic() >= deadline:
            return sorted(process.pid for process in living)
        time.sleep(POLL_SECONDS)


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
    """Signal the root, wait for it up to ``timeout``, then kill its group while it still runs.

    A denied signal skips the wait: the group kill still runs. A root still running after the
    group kill raises.
    """
    try:
        root.send_signal(signal.SIGTERM)
        root.wait(timeout=timeout)
    except (psutil.NoSuchProcess, psutil.TimeoutExpired, psutil.AccessDenied, PermissionError):
        pass
    # The group id is the root's bare pid, which nothing ties to the checked root, so the group
    # is killed only while ``is_running()`` (a re-check of pid and create time) still finds the
    # root: a pid reused after the root exited never has its group signalled.
    if root.is_running():
        try:
            os.killpg(root.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    try:
        root.wait(timeout=REAP_SECONDS)
    except psutil.NoSuchProcess:
        pass
    except psutil.TimeoutExpired:
        if _kill_survivors([root]):
            raise RuntimeError(
                f"daemon root {root.pid} survived the kill of its process group"
            ) from None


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
    """Pids of the live processes whose working directory is ``root`` or below it."""
    return [process.pid for process in living_run_processes(root)]


def living_run_processes(root: Path) -> list[psutil.Process]:
    """The live processes whose working directory is ``root`` or below it, as checked.

    Each is the object whose working directory was read, so a caller that signals it gets
    psutil's identity check: a pid reused after the scan is never signalled. A process whose
    working directory cannot be read (another user's, or one that exited or turned zombie during
    the scan) cannot start a host for this run, so it is not counted.
    """
    own = os.getpid()
    living: list[psutil.Process] = []
    for process in psutil.process_iter(["cwd"]):
        cwd = process.info.get("cwd")
        if not cwd or process.pid == own:
            continue
        if Path(cwd).resolve().is_relative_to(root):
            living.append(process)
    return living
