"""The harness daemon stop: front door first, the runner's budget, stragglers hard-killed.

Every tree here is a synthetic tree of Python processes started by the test; no daemon runs.
The root stands in for the front door: it forwards SIGTERM to its child and then keeps running
without reaping it, so the exited child stays a zombie, as the backend runner does under the
front door's grace. The denied-signal tests use a synthetic process object instead, with the
group kill replaced by a recorder, so nothing is signalled.

The host-stop tests run on a fake clock that only the stop's sleeps advance, so no test waits out
a settle in wall time; the drained-host case stands in a recorder for the host and its drain.
"""

from __future__ import annotations

import ctypes
import ctypes.util
import errno
import json
import os
import signal
import subprocess
import sys
import time
from collections.abc import Callable, Iterator
from pathlib import Path

import psutil
import pytest

from tests.contracts import pilot_teardown, recorder_v3_isolation
from tests.e2e import conftest as e2e

READY_SECONDS = 10.0
SETTLE_SECONDS = 2.0

GRANDCHILD = """
import signal, sys, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
Path(sys.argv[1]).write_text("ready")
while True:
    time.sleep(1)
"""

CHILD = """
import os, signal, subprocess, sys, time
from pathlib import Path
marker, ready, grandchild = sys.argv[1], Path(sys.argv[2]), sys.argv[3]

def cleanup(_signum, _frame):
    time.sleep(3)
    Path(marker).write_text("cleaned")
    os._exit(0)

signal.signal(signal.SIGTERM, cleanup)
ready_grandchild = ready.with_suffix(".grandchild")
held = subprocess.Popen([sys.executable, "-c", grandchild, str(ready_grandchild)])
while not ready_grandchild.exists():
    time.sleep(0.05)
ready.write_text(str(held.pid))
while True:
    time.sleep(1)
"""

ROOT = """
import os, signal, subprocess, sys, time
from pathlib import Path
ready = Path(sys.argv[1])
child_ready = ready.with_suffix(".child")
held = subprocess.Popen(
    [sys.executable, "-c", sys.argv[2], sys.argv[3], str(child_ready), sys.argv[4]]
)
stopping = []

def forward(_signum, _frame):
    os.kill(held.pid, signal.SIGTERM)
    stopping.append(True)

signal.signal(signal.SIGTERM, forward)
while not child_ready.exists():
    time.sleep(0.05)
ready.write_text(f"{held.pid} {child_ready.read_text()}")
while not stopping:
    time.sleep(0.05)
time.sleep(30)
"""

STUBBORN_ROOT = """
import signal, sys, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
Path(sys.argv[1]).write_text("ready")
while True:
    time.sleep(1)
"""


POOL_OWNER = """
import json, multiprocessing, os, sys, time
from concurrent.futures import ProcessPoolExecutor
from multiprocessing import resource_tracker
from pathlib import Path
pool = ProcessPoolExecutor(2, mp_context=multiprocessing.get_context("spawn"))
pool.submit(pow, 2, 5).result()
calls, results = pool._call_queue, pool._result_queue
locks = [calls._rlock, calls._wlock, calls._sem, results._rlock, results._wlock]
report = {
    "names": [lock._semlock.name for lock in locks],
    "tracker": resource_tracker._resource_tracker._pid,
    "workers": list(pool._processes),
}
ready = Path(sys.argv[1])
ready.with_suffix(".partial").write_text(json.dumps(report))
os.replace(ready.with_suffix(".partial"), ready)
while True:
    time.sleep(1)
"""


@pytest.fixture
def started() -> Iterator[list[psutil.Process]]:
    """Processes the test started; any still running at teardown is killed."""
    processes: list[psutil.Process] = []
    yield processes
    for process in processes:
        if process.is_running():
            process.kill()


def _wait_ready(path: Path) -> str:
    deadline = time.monotonic() + READY_SECONDS
    while not path.exists() or not path.read_text():
        if time.monotonic() > deadline:
            raise TimeoutError(f"{path.name} was not written")
        time.sleep(0.05)
    return path.read_text()


def _exited(process: psutil.Process) -> bool:
    try:
        status: str = process.status()
    except psutil.NoSuchProcess:
        return True
    return status == str(psutil.STATUS_ZOMBIE)


def _survivors(processes: list[psutil.Process]) -> list[int]:
    """The pids of ``processes`` that stay alive, neither gone nor a zombie, after a settle."""
    deadline = time.monotonic() + SETTLE_SECONDS
    while time.monotonic() < deadline:
        if all(_exited(process) for process in processes):
            return []
        time.sleep(0.05)
    return [process.pid for process in processes if not _exited(process)]


def _spawn(script: str, *args: str) -> subprocess.Popen[bytes]:
    return subprocess.Popen(
        [sys.executable, "-c", script, *args], stdin=subprocess.DEVNULL, start_new_session=True
    )


def test_stop_gives_the_runner_its_cleanup_and_kills_the_straggler(
    tmp_path: Path, started: list[psutil.Process]
) -> None:
    marker, ready = tmp_path / "cleaned", tmp_path / "tree.ready"
    root = _spawn(ROOT, str(ready), CHILD, str(marker), GRANDCHILD)
    started.append(psutil.Process(root.pid))
    started.extend(psutil.Process(int(pid)) for pid in _wait_ready(ready).split())
    begun = time.monotonic()
    pilot_teardown.stop_daemon_tree(root.pid)
    elapsed = time.monotonic() - begun
    root.wait(timeout=SETTLE_SECONDS)
    assert marker.exists(), "the runner was not given the time to finish its cleanup"
    assert elapsed < 10.0, "the stop waited past the runner's exit"
    assert _survivors(started) == [], "a process of the tree survived the stop"


def test_stop_kills_a_term_ignoring_root_once_its_budget_is_spent(
    tmp_path: Path, started: list[psutil.Process]
) -> None:
    ready = tmp_path / "root.ready"
    root = _spawn(STUBBORN_ROOT, str(ready))
    started.append(psutil.Process(root.pid))
    _wait_ready(ready)
    begun = time.monotonic()
    pilot_teardown.stop_daemon_tree(root.pid, timeout=2.0)
    elapsed = time.monotonic() - begun
    root.wait(timeout=SETTLE_SECONDS)
    assert elapsed < 5.0, "the stop overran its budget"
    assert elapsed >= 1.5, "the root was killed before its budget was spent"


def test_isolated_daemon_is_stopped_by_the_harness_teardown(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: dict[str, list[int]] = {"harness": [], "shared": []}

    def spy(name: str) -> object:
        def stop(pid: int, *_args: object, **_kwargs: object) -> None:
            calls[name].append(pid)
            process = psutil.Process(pid)
            process.kill()
            process.wait(timeout=SETTLE_SECONDS)

        return stop

    command = [sys.executable, "-c", "import time; time.sleep(60)"]
    monkeypatch.setattr(e2e, "native_daemon_command", lambda _env, _backend: command)
    monkeypatch.setattr(e2e, "wait_for_daemon_health", lambda *_a, **_k: None)
    monkeypatch.setattr(e2e, "probe_daemon_websocket", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_startup_notice", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_restart_recovery", lambda *_a, **_k: None)
    monkeypatch.setattr(pilot_teardown, "stop_daemon_tree", spy("harness"))
    monkeypatch.setattr(e2e, "terminate_process_tree", spy("shared"))
    project = tmp_path / "project"
    project.mkdir()
    config = tmp_path / recorder_v3_isolation.HOME_NAME / "config.yaml"
    env = {"PATH": os.pathsep.join(recorder_v3_isolation.SYSTEM_PATH_DIRS)}
    with recorder_v3_isolation.start_isolated_daemon(project, (config, 1, 2), env=env) as daemon:
        assert daemon is not None
        pid = daemon.pid
    assert calls == {"harness": [pid], "shared": []}, (
        "the isolated daemon is not stopped by the harness teardown"
    )
    assert not psutil.pid_exists(pid), "the daemon survived"


UNREAL_PID = 999_999  # the test replaces os.killpg, so its group signals are recorded, never sent


class _DeniedRoot:
    """A synthetic root whose every signal and kill the host denies."""

    def __init__(self, *, enumerable: bool) -> None:
        self.pid = UNREAL_PID
        self.enumerable = enumerable

    def children(self, recursive: bool = False) -> list[psutil.Process]:
        if not self.enumerable:
            raise psutil.AccessDenied(self.pid)
        return []

    def send_signal(self, sig: int) -> None:
        raise psutil.AccessDenied(self.pid)

    def kill(self) -> None:
        raise psutil.AccessDenied(self.pid)

    def wait(self, timeout: float | None = None) -> None:
        return None

    def is_running(self) -> bool:
        return True

    def status(self) -> str:
        return str(psutil.STATUS_RUNNING)


@pytest.mark.parametrize("enumerable", [True, False], ids=["listed_children", "hidden_children"])
def test_a_denied_signal_falls_through_to_the_group_kill(
    monkeypatch: pytest.MonkeyPatch, enumerable: bool
) -> None:
    root = _DeniedRoot(enumerable=enumerable)
    killed: list[tuple[int, int]] = []

    def process(_pid: int) -> _DeniedRoot:
        return root

    def killpg(pgid: int, sig: int) -> None:
        killed.append((pgid, sig))

    def wait_procs(
        procs: list[object], timeout: float | None = None
    ) -> tuple[list[object], list[object]]:
        return [], list(procs)

    monkeypatch.setattr(psutil, "Process", process)
    monkeypatch.setattr(psutil, "wait_procs", wait_procs)
    monkeypatch.setattr(os, "killpg", killpg)
    try:
        pilot_teardown.stop_daemon_tree(UNREAL_PID, timeout=0.1)
    except psutil.AccessDenied:
        escaped = True
    else:
        escaped = False
    assert not escaped, "a denied signal escaped the stop"
    assert killed == [(UNREAL_PID, signal.SIGKILL)], "the denied root's group was not killed"


class _UnkillableRoot:
    """A synthetic root that takes every signal and kill and still runs."""

    def __init__(self, *, enumerable: bool) -> None:
        self.pid = UNREAL_PID
        self.enumerable = enumerable

    def children(self, recursive: bool = False) -> list[psutil.Process]:
        if not self.enumerable:
            raise psutil.AccessDenied(self.pid)
        return []

    def send_signal(self, sig: int) -> None:
        return None

    def kill(self) -> None:
        return None

    def wait(self, timeout: float | None = None) -> None:
        raise psutil.TimeoutExpired(timeout or 0.0, self.pid)

    def is_running(self) -> bool:
        return True

    def status(self) -> str:
        return str(psutil.STATUS_RUNNING)


@pytest.mark.parametrize("enumerable", [True, False], ids=["listed_children", "hidden_children"])
def test_a_process_that_survives_the_kill_fails_the_stop(
    monkeypatch: pytest.MonkeyPatch, enumerable: bool
) -> None:
    root = _UnkillableRoot(enumerable=enumerable)
    killed: list[tuple[int, int]] = []

    def process(_pid: int) -> _UnkillableRoot:
        return root

    def killpg(pgid: int, sig: int) -> None:
        killed.append((pgid, sig))

    def wait_procs(
        procs: list[object], timeout: float | None = None
    ) -> tuple[list[object], list[object]]:
        return [], list(procs)

    monkeypatch.setattr(psutil, "Process", process)
    monkeypatch.setattr(psutil, "wait_procs", wait_procs)
    monkeypatch.setattr(os, "killpg", killpg)
    monkeypatch.setattr(pilot_teardown, "KILL_SETTLE_SECONDS", 0.1)
    raised: RuntimeError | None = None
    try:
        pilot_teardown.stop_daemon_tree(UNREAL_PID, timeout=0.1)
    except RuntimeError as error:
        raised = error
    assert raised is not None, "the stop returned although a process of the tree survived the kill"
    assert str(UNREAL_PID) in str(raised), f"the survivor is not named: {raised}"
    assert "survived the kill" in str(raised), f"the stop raised another error: {raised}"
    expected_group_kills = [] if enumerable else [(UNREAL_PID, signal.SIGKILL)]
    assert killed == expected_group_kills, f"the stop sent group kills {killed}"


class _FakeClock:
    """A monotonic clock that only ``sleep`` advances, with a hook run after each sleep."""

    def __init__(self, on_sleep: Callable[[float], None] | None = None) -> None:
        self.now = 0.0
        self.on_sleep = on_sleep

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds
        if self.on_sleep is not None:
            self.on_sleep(self.now)


def _install_clock(monkeypatch: pytest.MonkeyPatch, clock: _FakeClock) -> None:
    monkeypatch.setattr(pilot_teardown, "time", clock)
    monkeypatch.setattr(e2e, "time", clock)


@pytest.mark.parametrize("host", [False, True], ids=["no_host", "drained_host"])
def test_the_host_stop_skips_the_settle_once_nothing_of_the_run_lives(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, host: bool
) -> None:
    # The daemon is stopped and no process runs in its working directory, so nothing can
    # still start a host: the stop drains what serves the directory and returns.
    run_root, socket_dir = tmp_path / "run", tmp_path / "sockets"
    run_root.mkdir()
    socket_dir.mkdir()
    clock = _FakeClock()
    _install_clock(monkeypatch, clock)
    drained: list[Path] = []
    monkeypatch.setattr(
        e2e, "_hosts_serving", lambda _dir: [UNREAL_PID] if host and not drained else []
    )
    monkeypatch.setattr(e2e, "_drain_terminal_host", drained.append)
    pilot_teardown.stop_run_hosts(socket_dir, run_root)
    assert drained == ([socket_dir.resolve()] if host else []), "the serving host was not drained"
    assert clock.now <= pilot_teardown.POLL_SECONDS, (
        f"the host stop waited {clock.now:.2f} s although no process of the run could still "
        "start a host"
    )


def test_the_host_stop_waits_while_a_process_of_the_run_lives(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, started: list[psutil.Process]
) -> None:
    # A process still running in the run's working directory could yet exec a host, so the
    # stop keeps watching until it is gone.
    run_root, socket_dir = tmp_path / "run", tmp_path / "sockets"
    run_root.mkdir()
    socket_dir.mkdir()
    lingering = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(60)"],
        cwd=run_root,
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    started.append(psutil.Process(lingering.pid))
    gone_at = 0.25

    def end_lingering(now: float) -> None:
        if now >= gone_at and lingering.poll() is None:
            lingering.kill()
            lingering.wait(timeout=SETTLE_SECONDS)

    clock = _FakeClock(end_lingering)
    _install_clock(monkeypatch, clock)
    pilot_teardown.stop_run_hosts(socket_dir, run_root)
    assert lingering.poll() is not None, (
        "the host stop returned while a process of the run could still start a host"
    )
    assert clock.now >= gone_at, "the host stop returned before the run's process was gone"


HOST_STOP_TIMEOUT = 5.0
DRAIN_SECONDS = 1.0
RESPAWN_CAP = 100  # the fake run stops starting hosts here, so an unbounded stop still returns


def test_the_host_stop_is_bounded_while_the_run_keeps_starting_hosts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A process of the run starts a new host after every drain, so a host serves the directory
    # each time the stop looks. Each drain costs clock time; the one deadline must still end the
    # stop with an error instead of draining on.
    run_root, socket_dir = tmp_path / "run", tmp_path / "sockets"
    run_root.mkdir()
    socket_dir.mkdir()
    clock = _FakeClock()
    _install_clock(monkeypatch, clock)
    drained: list[Path] = []

    def serving(_dir: Path) -> list[int]:
        return [UNREAL_PID + len(drained)] if len(drained) < RESPAWN_CAP else []

    def drain(directory: Path) -> None:
        drained.append(directory)
        clock.now += DRAIN_SECONDS

    monkeypatch.setattr(e2e, "_hosts_serving", serving)
    monkeypatch.setattr(e2e, "_drain_terminal_host", drain)
    raised: RuntimeError | None = None
    try:
        pilot_teardown.stop_run_hosts(socket_dir, run_root, timeout=HOST_STOP_TIMEOUT)
    except RuntimeError as error:
        raised = error
    assert raised is not None, (
        f"the host stop drained {len(drained)} respawned hosts over {clock.now:.1f} s without "
        f"raising at its {HOST_STOP_TIMEOUT:.1f} s deadline"
    )
    assert clock.now <= HOST_STOP_TIMEOUT + DRAIN_SECONDS, (
        f"the host stop ran {clock.now:.1f} s past its {HOST_STOP_TIMEOUT:.1f} s deadline"
    )
    assert "keeps starting them" in str(raised), f"the stop raised another error: {raised}"


def _run_dirs(tmp_path: Path) -> tuple[Path, Path]:
    run_root, socket_dir = tmp_path / "run", tmp_path / "sockets"
    run_root.mkdir()
    socket_dir.mkdir()
    return run_root, socket_dir


def test_the_host_stop_raises_when_a_host_survives_its_drain(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root, socket_dir = _run_dirs(tmp_path)
    _install_clock(monkeypatch, _FakeClock())
    drained: list[Path] = []
    monkeypatch.setattr(e2e, "_hosts_serving", lambda _dir: [UNREAL_PID])
    monkeypatch.setattr(e2e, "_drain_terminal_host", drained.append)
    with pytest.raises(RuntimeError, match=rf"gterm host \[{UNREAL_PID}\] survived drain"):
        pilot_teardown.stop_run_hosts(socket_dir, run_root, timeout=HOST_STOP_TIMEOUT)
    assert drained == [socket_dir.resolve()], f"the stop drained {drained} before raising"


def test_the_host_stop_raises_when_a_process_of_the_run_outlives_the_deadline(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root, socket_dir = _run_dirs(tmp_path)
    clock = _FakeClock()
    _install_clock(monkeypatch, clock)
    monkeypatch.setattr(e2e, "_hosts_serving", lambda _dir: [])
    monkeypatch.setattr(pilot_teardown, "_run_processes", lambda _root: [UNREAL_PID])
    with pytest.raises(RuntimeError, match=rf"processes \[{UNREAL_PID}\] still run in"):
        pilot_teardown.stop_run_hosts(socket_dir, run_root, timeout=HOST_STOP_TIMEOUT)
    assert HOST_STOP_TIMEOUT <= clock.now <= HOST_STOP_TIMEOUT + pilot_teardown.POLL_SECONDS, (
        f"the stop raised at {clock.now:.2f} s against its {HOST_STOP_TIMEOUT:.1f} s deadline"
    )


def test_a_last_drain_past_the_deadline_that_empties_the_directory_returns(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # The only host's drain runs past the deadline, but it leaves nothing that could start
    # another host, so the stop has nothing left to wait for and returns.
    run_root, socket_dir = _run_dirs(tmp_path)
    clock = _FakeClock()
    _install_clock(monkeypatch, clock)
    drained: list[Path] = []

    def drain(directory: Path) -> None:
        drained.append(directory)
        clock.now += HOST_STOP_TIMEOUT + DRAIN_SECONDS

    monkeypatch.setattr(e2e, "_hosts_serving", lambda _dir: [] if drained else [UNREAL_PID])
    monkeypatch.setattr(e2e, "_drain_terminal_host", drain)
    pilot_teardown.stop_run_hosts(socket_dir, run_root, timeout=HOST_STOP_TIMEOUT)
    assert drained == [socket_dir.resolve()], f"the stop drained {drained}"


class _ReplacedRoot:
    """A checked root whose pid another process took after the check, on a host hiding children.

    psutil's identity check makes every call on the checked object see the root as gone, while
    a bare-pid ``os.killpg`` would reach the group of whatever process now holds the pid.
    """

    def __init__(self) -> None:
        self.pid = UNREAL_PID

    def children(self, recursive: bool = False) -> list[psutil.Process]:
        raise psutil.AccessDenied(self.pid)

    def send_signal(self, sig: int) -> None:
        raise psutil.NoSuchProcess(self.pid)

    def wait(self, timeout: float | None = None) -> None:
        raise psutil.NoSuchProcess(self.pid)

    def is_running(self) -> bool:
        return False


def test_the_group_of_a_replaced_root_is_not_killed(monkeypatch: pytest.MonkeyPatch) -> None:
    """A root whose pid was reused after its check never has that pid's group signalled.

    The group id is the root's pid, and no call ties a process group to a checked
    ``psutil.Process`` more tightly than this: the stop signals the group only right after
    ``is_running()`` re-checks the root's pid and create time, so a pid reused in the short gap
    between that check and the group kill is the one case left open.
    """
    killed: list[tuple[int, int]] = []

    def killpg(pgid: int, sig: int) -> None:
        killed.append((pgid, sig))

    def process(_pid: int) -> _ReplacedRoot:
        return root

    root = _ReplacedRoot()
    monkeypatch.setattr(psutil, "Process", process)
    monkeypatch.setattr(os, "killpg", killpg)
    pilot_teardown.stop_daemon_tree(UNREAL_PID, timeout=0.1)
    assert killed == [], f"the stop killed the group of a replaced root: {killed}"


def _semaphore_present(name: str) -> bool:
    """Whether the named POSIX semaphore still exists; only ENOENT means it was unlinked."""
    libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
    libc.sem_open.restype = ctypes.c_void_p
    libc.sem_open.argtypes = [ctypes.c_char_p, ctypes.c_int]
    libc.sem_close.argtypes = [ctypes.c_void_p]
    handle = libc.sem_open(name.encode(), 0)
    if handle not in (None, ctypes.c_void_p(-1).value):
        libc.sem_close(handle)
        return True
    return ctypes.get_errno() != errno.ENOENT


def _unlink_semaphore(name: str) -> None:
    libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
    libc.sem_unlink.argtypes = [ctypes.c_char_p]
    libc.sem_unlink(name.encode())


def _stop_with_terminate_process_tree(pid: int) -> None:
    e2e.terminate_process_tree(pid)


def _stop_with_stop_daemon_tree(pid: int) -> None:
    pilot_teardown.stop_daemon_tree(pid)


@pytest.mark.parametrize(
    "stop",
    [_stop_with_terminate_process_tree, _stop_with_stop_daemon_tree],
    ids=["terminate_process_tree", "stop_daemon_tree"],
)
def test_a_torn_down_pool_owner_leaves_its_semaphore_names_unlinked(
    tmp_path: Path, started: list[psutil.Process], stop: Callable[[int], None]
) -> None:
    """The resource tracker outlives the first wave, so it sees EOF and unlinks the names.

    A tracker killed before every holder of its pipe is gone never unlinks, and each such stop
    leaks the pool's named semaphores until the host table is full.
    """
    try:
        os.sysconf("SC_SEM_NSEMS_MAX")
    except OSError as exc:
        pytest.skip(f"nested-SRT sandbox denies process-pool semaphore probe: {exc}")
    ready = tmp_path / "owner.ready"
    owner = _spawn(POOL_OWNER, str(ready))
    started.append(psutil.Process(owner.pid))
    report = json.loads(_wait_ready(ready))
    names: list[str] = report["names"]
    tracker = psutil.Process(report["tracker"])
    started.extend([tracker, *(psutil.Process(pid) for pid in report["workers"])])
    try:
        assert len(names) == 5
        assert all(_semaphore_present(name) for name in names)
        stop(owner.pid)
        owner.wait(timeout=SETTLE_SECONDS)
        leaked = [name for name in names if _semaphore_present(name)]
        assert leaked == [], "the stop killed the resource tracker before it could unlink"
        assert _survivors(started) == [], "a process of the tree survived the stop"
    finally:
        for name in names:
            _unlink_semaphore(name)


def test_a_parent_that_outlives_the_kill_is_reported(
    started: list[psutil.Process], monkeypatch: pytest.MonkeyPatch
) -> None:
    """A tree member still alive at the end of the reap window fails the teardown."""
    owner = _spawn("import time; time.sleep(30)")
    started.append(psutil.Process(owner.pid))
    real_kill, real_terminate = psutil.Process.kill, psutil.Process.terminate

    def unless_owner(
        signal_it: Callable[[psutil.Process], None],
    ) -> Callable[[psutil.Process], None]:
        def send(process: psutil.Process) -> None:
            if process.pid != owner.pid:
                signal_it(process)

        return send

    monkeypatch.setattr(psutil.Process, "kill", unless_owner(real_kill))
    monkeypatch.setattr(psutil.Process, "terminate", unless_owner(real_terminate))
    try:
        began = time.monotonic()
        with pytest.raises(RuntimeError, match=str(owner.pid)):
            e2e.terminate_process_tree(owner.pid, timeout=0.2)
        assert time.monotonic() - began < 0.2 + 1.0 + 0.5, "the teardown outran its budget"
    finally:
        owner.kill()
        owner.wait()
