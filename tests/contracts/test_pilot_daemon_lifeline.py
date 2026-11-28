"""An isolated daemon started for a recording or a replay does not outlive its starter.

The starter is a helper process that opens the daemon through the recorder's own entry point on
a run database this test owns, so the helper is the process that started the daemon. The test
kills the helper hard, then watches the daemon's front door, every process under it, and every
process whose working directory lies under the run root. Whatever is still alive afterwards is
stopped by the test, and the run database is dropped when its scope ends.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

import psutil
import pytest

from tests.contracts import pilot_teardown, recorder_v3, recorder_v3_isolation

REPO_ROOT = Path(__file__).resolve().parents[2]
# Killing the starter closes the write end of the watchdog's input pipe. On that end of input the
# watchdog stops the daemon's tree, front door first, then the run's hosts, each within one stage
# of its budget; the backend runner also shuts down on end of input on the supervisor pipe the
# front door holds, so it goes when the front door does. The bound covers both stages.
LIFELINE_BOUND_SECONDS = 45.0
STARTER_READY_SECONDS = 240.0
STARTER_EXIT_SECONDS = pilot_teardown.REAP_SECONDS * 10
# The stop of whatever the killed starter left: the daemon tree, the leftover kill, the hosts.
LEFTOVER_STOP_SECONDS = 2 * pilot_teardown.DEFAULT_TIMEOUT_SECONDS + 2 * pilot_teardown.REAP_SECONDS
# Creating and dropping the run database.
RUN_DATABASE_SECONDS = 60.0
# Above every wait the test can make: the native build, the starter's start, two starter exits,
# the lifeline bound and the leftover stop.
TEST_TIMEOUT_SECONDS = (
    recorder_v3_isolation.CARGO_BUILD_TIMEOUT_SECONDS
    + STARTER_READY_SECONDS
    + 2 * STARTER_EXIT_SECONDS
    + LIFELINE_BOUND_SECONDS
    + LEFTOVER_STOP_SECONDS
    + RUN_DATABASE_SECONDS
)
POLL_SECONDS = 0.1
RUN_NAME_ENV = "GOBBY_LIFELINE_RUN_NAME"
RUN_URL_ENV = "GOBBY_LIFELINE_RUN_URL"
DAEMON_FILE = "daemon.json"
SOCKET_DIR_FILE = "socket-dir"

STARTER = f"""
import json, os, sys, time
from pathlib import Path
from tests.contracts import pilot_replay, recorder_v3, recorder_v3_isolation
from tests.e2e import conftest as e2e

scratch = Path(sys.argv[1])
parent = os.getppid()
made = e2e.create_host_socket_dir

def recorded_socket_dir(*args, **kwargs):
    directory = made(*args, **kwargs)
    (scratch / {SOCKET_DIR_FILE!r}).write_text(str(directory))
    return directory

e2e.create_host_socket_dir = recorded_socket_dir
run = recorder_v3.RunDatabase(
    name=os.environ[{RUN_NAME_ENV!r}],
    url=os.environ[{RUN_URL_ENV!r}],
    base_url=os.environ["DATABASE_URL"],
)
run_root = scratch / "run"
home = run_root / recorder_v3_isolation.HOME_NAME
with pilot_replay.provider_edge(scratch / "edge") as edge:
    with recorder_v3_isolation.isolated_recorder_daemon(
        run, run_root=run_root, audit_root=home, edge=edge
    ) as daemon:
        (scratch / {DAEMON_FILE!r}).write_text(json.dumps({{"pid": daemon.pid}}))
        # A test cut off before its kill leaves no starter behind: it ends with its parent.
        while os.getppid() == parent:
            time.sleep(1)
"""


def _await_daemon_pid(scratch: Path, starter: subprocess.Popen[bytes], log: Path) -> int:
    """The daemon pid the starter writes once its daemon is up; a starter that exits fails."""
    marker = scratch / DAEMON_FILE
    deadline = time.monotonic() + STARTER_READY_SECONDS
    while not marker.exists() or not marker.read_text():
        if starter.poll() is not None:
            raise RuntimeError(
                f"the starter exited with {starter.returncode} before its daemon was up; "
                f"its output is in {log}"
            )
        if time.monotonic() > deadline:
            raise TimeoutError(f"the starter's daemon was not up within {STARTER_READY_SECONDS}s")
        time.sleep(POLL_SECONDS)
    return int(json.loads(marker.read_text())["pid"])


def _alive(process: psutil.Process) -> bool:
    """Whether ``process`` still runs: neither gone nor a zombie (identity-checked by psutil)."""
    try:
        return bool(process.is_running() and process.status() != psutil.STATUS_ZOMBIE)
    except psutil.NoSuchProcess:
        return False


def _living(tree: list[psutil.Process], run_root: Path) -> dict[int, psutil.Process]:
    """The live processes of the daemon's tree and those working under the run root."""
    living = {process.pid: process for process in tree if _alive(process)}
    for pid in pilot_teardown._run_processes(run_root):
        try:
            process = psutil.Process(pid)
        except psutil.NoSuchProcess:
            continue
        if _alive(process):
            living.setdefault(pid, process)
    return living


def _living_after(
    tree: list[psutil.Process], run_root: Path, bound: float
) -> dict[int, psutil.Process]:
    """The processes of the run still alive once ``bound`` seconds have passed, or none sooner."""
    deadline = time.monotonic() + bound
    while time.monotonic() < deadline:
        if not _living(tree, run_root):
            return {}
        time.sleep(POLL_SECONDS)
    return _living(tree, run_root)


def _label(process: psutil.Process) -> str:
    try:
        return f"{process.pid}:{process.name()}"
    except psutil.Error:
        return f"{process.pid}:?"


def _stop_leftovers(tree: list[psutil.Process], scratch: Path, run_root: Path) -> None:
    """Stop what the killed starter left: the daemon's tree, the run's processes, its hosts."""
    if tree and _alive(tree[0]):
        pilot_teardown.stop_daemon_tree(tree[0].pid)
    leftovers = list(_living(tree, run_root).values())
    for process in leftovers:
        try:
            process.kill()
        except psutil.Error:
            pass
    psutil.wait_procs(leftovers, timeout=pilot_teardown.REAP_SECONDS)
    socket_file = scratch / SOCKET_DIR_FILE
    if socket_file.exists():
        socket_dir = Path(socket_file.read_text())
        pilot_teardown.stop_run_hosts(socket_dir, run_root)
        shutil.rmtree(socket_dir, ignore_errors=True)


@pytest.mark.integration
@pytest.mark.timeout(TEST_TIMEOUT_SECONDS)
def test_an_isolated_daemon_exits_when_its_starter_is_killed(tmp_path: Path) -> None:
    # Build the native members here first, so the starter's own build is already current.
    recorder_v3_isolation.prebuild_native_bin(tmp_path / "warm")
    scratch = tmp_path / "starter"
    scratch.mkdir()
    run_root = scratch / "run"
    log = scratch / "starter.log"
    tree: list[psutil.Process] = []
    living: dict[int, psutil.Process] = {}
    labels: list[str] = []
    with recorder_v3.open_run_database() as run:
        env = {**os.environ, RUN_NAME_ENV: run.name, RUN_URL_ENV: run.url}
        with log.open("wb") as output:
            starter = subprocess.Popen(
                [sys.executable, "-c", STARTER, str(scratch)],
                cwd=REPO_ROOT,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        try:
            daemon = psutil.Process(_await_daemon_pid(scratch, starter, log))
            tree = [daemon, *daemon.children(recursive=True)]
            starter.kill()
            starter.wait(timeout=STARTER_EXIT_SECONDS)
            living = _living_after(tree, run_root, LIFELINE_BOUND_SECONDS)
            labels = sorted(_label(process) for process in living.values())
        finally:
            if starter.poll() is None:
                starter.kill()
                starter.wait(timeout=STARTER_EXIT_SECONDS)
            _stop_leftovers(tree, scratch, run_root)
    assert not living, (
        f"{len(labels)} process(es) of the isolated daemon outlived the killed starter by "
        f"{LIFELINE_BOUND_SECONDS:.0f}s: {labels}"
    )
