"""A watchdog that stops an isolated daemon's run when the process that started it dies.

The starter spawns the watchdog right after it spawns the daemon. The watchdog runs in its own
session with its working directory outside the run root, ignores the usual stop signals, and
blocks on its stdin, a pipe whose only write end the starter holds. A clean teardown writes
``stop`` once the starter has stopped the daemon itself, and the watchdog exits without acting.
End of input means the starter died without its teardown (killed, crashed, or cut off by a
test timeout): the kernel closes the write end, and the watchdog runs the same teardown the
starter would have run, stopping the daemon's process tree and then every terminal host the
run started, and kills any process of the run still alive after that. A starter whose own
teardown fails closes the pipe without ``stop`` and waits for the watchdog's teardown, so the
run keeps its backstop even if the starter is killed during or after that wait. The watchdog
appends what its teardown could not stop to the report file the starter names, which every
writer opens for append. A watchdog that never comes up abandons the start: the starter stops
the daemon before it lets the watchdog go, and appends a failed stop to the same report.

The backend runner already stops itself when its owner dies, but the native front door treats
that exit as a crash and starts the backend again, and the run's terminal host outlives both by
design, so neither goes away without someone left to stop it.
"""

from __future__ import annotations

import importlib
import selectors
import signal
import subprocess
import sys
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

import psutil

REPO_ROOT = Path(__file__).resolve().parents[2]
READY_LINE = b"ready\n"
STOP_LINE = b"stop\n"
READY_SECONDS = 30.0
EXIT_SECONDS = 10.0
# Each stage of the watchdog's teardown gets this budget, so the daemon tree and the hosts are
# gone well within the time a test allows a killed starter's run to linger.
STAGE_SECONDS = 15.0
# A starter handing the run over waits out both stages, the final kill and the exit.
HANDOVER_SECONDS = 2 * STAGE_SECONDS + 2 * EXIT_SECONDS
TEARDOWN_MODULES = ("tests.contracts.pilot_teardown", "tests.e2e.conftest")


class LifelineError(RuntimeError):
    """The watchdog did not come up, so the daemon would have no one to stop it."""


@contextmanager
def daemon_lifeline(
    pid: int, *, run_root: Path, socket_dir: Path | None, report: Path
) -> Iterator[None]:
    """Keep a watchdog over the daemon ``pid`` for the scope.

    The scope must end only after the caller's own teardown of the daemon and its hosts has
    run. A clean exit releases the watchdog, which then stops nothing. An exception leaving the
    scope means that teardown failed, so the watchdog runs its own before the exception goes on,
    and appends anything it could not stop to ``report``. A watchdog that is not ready fails
    the start only once the daemon is stopped and the watchdog released.
    """
    created = psutil.Process(pid).create_time()
    command = [
        sys.executable,
        "-m",
        "tests.contracts.pilot_lifeline",
        str(pid),
        repr(created),
        str(run_root.resolve()),
        str(socket_dir.resolve()) if socket_dir is not None else "",
    ]
    with report.open("ab") as report_stream:
        watchdog = subprocess.Popen(
            command,
            cwd=REPO_ROOT,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=report_stream,
            close_fds=True,
            start_new_session=True,
        )
    try:
        _await_ready(watchdog)
    except BaseException as error:
        try:
            _abandon_start(pid, report, error)
        finally:
            _release(watchdog)
        raise
    try:
        yield
    except BaseException:
        _hand_over(watchdog)
        raise
    _release(watchdog)


def _await_ready(watchdog: subprocess.Popen[bytes]) -> None:
    assert watchdog.stdout is not None
    with selectors.DefaultSelector() as selector:
        selector.register(watchdog.stdout, selectors.EVENT_READ)
        if not selector.select(timeout=READY_SECONDS):
            raise LifelineError(f"the daemon's watchdog was not ready within {READY_SECONDS:.0f}s")
    line = watchdog.stdout.readline()
    if line != READY_LINE:
        raise LifelineError(f"the daemon's watchdog exited before it was ready ({watchdog.poll()})")


def _abandon_start(pid: int, report: Path, cause: BaseException) -> None:
    """Stop the daemon of a start whose watchdog never came up, while the watchdog still runs.

    A stop that fails is appended to ``report`` and noted on ``cause``, which goes on.
    """
    from tests.contracts import pilot_teardown

    try:
        pilot_teardown.stop_daemon_tree(pid)
    except Exception as error:
        message = f"the abandoned start's daemon {pid} did not stop: {error!r}"
        with report.open("a") as stream:
            print(f"daemon watchdog: {message}", file=stream, flush=True)
        cause.add_note(message)


def _release(watchdog: subprocess.Popen[bytes]) -> None:
    assert watchdog.stdin is not None
    try:
        watchdog.stdin.write(STOP_LINE)
        watchdog.stdin.close()
    except BrokenPipeError:
        pass
    try:
        watchdog.wait(timeout=EXIT_SECONDS)
    except subprocess.TimeoutExpired:
        watchdog.kill()
        watchdog.wait(timeout=EXIT_SECONDS)
    if watchdog.stdout is not None:
        watchdog.stdout.close()


def _hand_over(watchdog: subprocess.Popen[bytes]) -> None:
    """End the watchdog's input without ``stop`` and wait for the teardown that starts.

    A watchdog still working after the wait is left to finish in its own session: killing it
    would take the run's last backstop away.
    """
    assert watchdog.stdin is not None
    try:
        watchdog.stdin.close()
    except BrokenPipeError:
        pass
    try:
        watchdog.wait(timeout=HANDOVER_SECONDS)
    except subprocess.TimeoutExpired:
        pass
    if watchdog.stdout is not None:
        watchdog.stdout.close()


def _report(message: str) -> None:
    print(f"daemon watchdog: {message}", file=sys.stderr, flush=True)


def _same_process(pid: int, created: float) -> psutil.Process | None:
    """The process ``pid`` names when it is the daemon started at ``created``, else None.

    The create time must match exactly: a process started on a reused pid, however soon after
    the daemon, is not the daemon. ``created`` crosses to the watchdog as its ``repr``, which
    round-trips the float exactly. psutil reads one process start the same way in every process
    on macOS; on Linux it adds the boot time each process reads once and then caches, so the
    watchdog checks the daemon before it reports ready, milliseconds after the starter's read,
    and every later check in the watchdog uses that same boot time. That is why exact comparison
    holds on Linux too, where the starter's and the watchdog's boot-time reads could only differ
    across a wall-clock step in those milliseconds; no record says why the earlier one-second
    tolerance existed.
    """
    try:
        process = psutil.Process(pid)
        return process if process.create_time() == created else None
    except psutil.Error:
        return None


def _kill_run_processes(run_root: Path) -> None:
    from tests.contracts import pilot_teardown

    leftovers: list[psutil.Process] = []
    for process in pilot_teardown.living_run_processes(run_root):
        try:
            process.kill()
        except psutil.Error:
            continue
        leftovers.append(process)
    if leftovers:
        _report(f"killed processes {sorted(p.pid for p in leftovers)} still working in {run_root}")
    _gone, alive = psutil.wait_procs(leftovers, timeout=pilot_teardown.REAP_SECONDS)
    if alive:
        _report(f"processes {sorted(p.pid for p in alive)} survived the kill in {run_root}")


def stop_orphaned_run(pid: int, created: float, run_root: Path, socket_dir: Path | None) -> None:
    """The teardown the starter owed: the daemon tree, then the run's hosts."""
    from tests.contracts import pilot_teardown

    daemon = _same_process(pid, created)
    if daemon is not None:
        try:
            pilot_teardown.stop_process_tree(daemon, timeout=STAGE_SECONDS)
        except RuntimeError as error:
            _report(f"the daemon tree did not stop: {error}")
    if socket_dir is not None:
        try:
            pilot_teardown.stop_run_hosts(socket_dir, run_root, timeout=STAGE_SECONDS)
        except RuntimeError as error:
            _report(f"the run's terminal hosts did not stop: {error}")
    _kill_run_processes(run_root)


def main(argv: list[str]) -> int:
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, signal.SIG_IGN)
    pid, created, run_root, socket_dir = int(argv[0]), float(argv[1]), Path(argv[2]), argv[3]
    # Importing the teardown and the host drain before the ready line means a watchdog that
    # cannot run them fails the start instead of failing silently later.
    for module in TEARDOWN_MODULES:
        importlib.import_module(module)
    if _same_process(pid, created) is None:
        _report(f"pid {pid} is not the daemon started at {created!r}, so nothing guards it")
        return 1
    sys.stdout.buffer.write(READY_LINE)
    sys.stdout.buffer.flush()
    if sys.stdin.buffer.readline() == STOP_LINE:
        return 0
    stop_orphaned_run(pid, created, run_root, Path(socket_dir) if socket_dir else None)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
