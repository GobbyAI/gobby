"""The daemon watchdog stops a run only when its starter's own teardown did not.

These tests need no daemon: a sleeping process working in a temporary run root stands in for
the daemon, so each test sees what the watchdog stops and what it leaves alone.
"""

from __future__ import annotations

import fcntl
import io
import os
import signal
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import psutil
import pytest

from tests.contracts import pilot_lifeline, pilot_teardown, recorder_v3_isolation
from tests.e2e import conftest as e2e

STAND_IN_SECONDS = 120
WAIT_SECONDS = 10.0
STAND_IN_COMMAND = [sys.executable, "-c", f"import time; time.sleep({STAND_IN_SECONDS})"]


@pytest.fixture
def stand_in(tmp_path: Path) -> Iterator[subprocess.Popen[bytes]]:
    """A process working in the run root, in place of the daemon."""
    run_root = tmp_path / "run"
    run_root.mkdir()
    process = subprocess.Popen(
        STAND_IN_COMMAND,
        cwd=run_root,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        yield process
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=WAIT_SECONDS)


def test_a_clean_scope_leaves_the_daemon_to_its_starter(
    tmp_path: Path, stand_in: subprocess.Popen[bytes]
) -> None:
    report = tmp_path / "report.log"
    with pilot_lifeline.daemon_lifeline(
        stand_in.pid, run_root=tmp_path / "run", socket_dir=None, report=report
    ):
        pass
    assert stand_in.poll() is None, "the released watchdog stopped the daemon"
    assert report.read_text() == "", "the released watchdog reported a teardown"


def test_a_failed_teardown_hands_the_run_to_the_watchdog(
    tmp_path: Path, stand_in: subprocess.Popen[bytes]
) -> None:
    report = tmp_path / "report.log"
    with pytest.raises(RuntimeError, match="synthetic teardown failure"):
        with pilot_lifeline.daemon_lifeline(
            stand_in.pid, run_root=tmp_path / "run", socket_dir=None, report=report
        ):
            raise RuntimeError("synthetic teardown failure")
    # The hand-over waits for the watchdog's teardown, so the daemon is already stopped.
    assert stand_in.wait(timeout=WAIT_SECONDS) < 0, "the daemon was not stopped by a signal"
    assert pilot_teardown._run_processes(tmp_path / "run") == [], "a run process is left"


def test_an_unstopped_host_is_reported_by_the_watchdog(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    run_root = tmp_path / "run"
    run_root.mkdir()

    def surviving_host(*_args: object, **_kwargs: object) -> None:
        raise RuntimeError("synthetic host survived its drain")

    monkeypatch.setattr(pilot_teardown, "stop_run_hosts", surviving_host)
    # A create time this process does not have, so the daemon tree stage is skipped.
    pilot_lifeline.stop_orphaned_run(os.getpid(), 0.0, run_root, tmp_path / "sockets")
    assert "synthetic host survived its drain" in capsys.readouterr().err, "nothing reported"


def test_a_surviving_daemon_tree_is_reported_and_the_hosts_still_stopped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    run_root, socket_dir = tmp_path / "run", tmp_path / "sockets"
    run_root.mkdir()
    hosts_stopped: list[Path] = []

    def surviving_tree(*_args: object, **_kwargs: object) -> None:
        raise RuntimeError("synthetic daemon process survived the kill")

    def stop_hosts(directory: Path, *_args: object, **_kwargs: object) -> None:
        hosts_stopped.append(directory)

    daemon = FakeProcess(CREATED)
    monkeypatch.setattr(pilot_lifeline, "_same_process", lambda _pid, _created: daemon)
    monkeypatch.setattr(pilot_teardown, "stop_process_tree", surviving_tree)
    monkeypatch.setattr(pilot_teardown, "stop_run_hosts", stop_hosts)
    pilot_lifeline.stop_orphaned_run(os.getpid(), 0.0, run_root, socket_dir)
    assert "synthetic daemon process survived the kill" in capsys.readouterr().err, (
        "the watchdog did not report the daemon tree that survived its stop"
    )
    assert hosts_stopped == [socket_dir], "the run's hosts were not stopped after the failure"


def _watchdog_never_ready(_watchdog: subprocess.Popen[bytes]) -> None:
    raise pilot_lifeline.LifelineError("synthetic watchdog not ready")


def test_an_unready_watchdog_is_released_only_after_the_daemon_is_stopped(
    tmp_path: Path, stand_in: subprocess.Popen[bytes], monkeypatch: pytest.MonkeyPatch
) -> None:
    daemon_running_at_release: list[bool] = []
    release = pilot_lifeline._release

    def recorded_release(watchdog: subprocess.Popen[bytes]) -> None:
        daemon_running_at_release.append(stand_in.poll() is None)
        release(watchdog)

    monkeypatch.setattr(pilot_lifeline, "_await_ready", _watchdog_never_ready)
    monkeypatch.setattr(pilot_lifeline, "_release", recorded_release)
    with pytest.raises(pilot_lifeline.LifelineError, match="synthetic watchdog not ready"):
        with pilot_lifeline.daemon_lifeline(
            stand_in.pid, run_root=tmp_path / "run", socket_dir=None, report=tmp_path / "r.log"
        ):
            pass
    assert daemon_running_at_release == [False], (
        f"the watchdog was released while the abandoned daemon still ran "
        f"(running at each release: {daemon_running_at_release})"
    )


def test_a_failed_stop_of_an_abandoned_start_is_reported(
    tmp_path: Path, stand_in: subprocess.Popen[bytes], monkeypatch: pytest.MonkeyPatch
) -> None:
    def failing_stop(*_args: object, **_kwargs: object) -> None:
        raise RuntimeError("synthetic daemon stop failure")

    report = tmp_path / "report.log"
    monkeypatch.setattr(pilot_lifeline, "_await_ready", _watchdog_never_ready)
    monkeypatch.setattr(pilot_teardown, "stop_daemon_tree", failing_stop)
    with pytest.raises(pilot_lifeline.LifelineError, match="synthetic watchdog not ready"):
        with pilot_lifeline.daemon_lifeline(
            stand_in.pid, run_root=tmp_path / "run", socket_dir=None, report=report
        ):
            pass
    assert "synthetic daemon stop failure" in report.read_text(), (
        "the abandoned start's failed daemon stop is missing from the report"
    )


def test_every_writer_of_the_daemon_error_log_appends(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    project = tmp_path / "project"
    project.mkdir()
    config = tmp_path / recorder_v3_isolation.HOME_NAME / "config.yaml"
    _log, error_log = recorder_v3_isolation.launcher_capture_files(tmp_path)
    writers: list[tuple[str, bool]] = []

    class SpyingPopen(subprocess.Popen[bytes]):
        """Notes, for each child given the error log as stderr, whether it appends."""

        def __init__(self, args: Any, **kwargs: Any) -> None:
            stream = kwargs.get("stderr")
            if isinstance(stream, io.IOBase) and error_log.exists():
                descriptor = stream.fileno()
                if os.path.samestat(os.fstat(descriptor), error_log.stat()):
                    appends = bool(fcntl.fcntl(descriptor, fcntl.F_GETFL) & os.O_APPEND)
                    writers.append((" ".join(map(str, args))[-60:], appends))
            super().__init__(args, **kwargs)

    monkeypatch.setattr(subprocess, "Popen", SpyingPopen)
    monkeypatch.setattr(e2e, "native_daemon_command", lambda _env, _backend: STAND_IN_COMMAND)
    monkeypatch.setattr(e2e, "wait_for_daemon_health", lambda *_a, **_k: None)
    monkeypatch.setattr(e2e, "probe_daemon_websocket", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_startup_notice", lambda *_a, **_k: None)
    monkeypatch.setattr(recorder_v3_isolation, "await_restart_recovery", lambda *_a, **_k: None)
    env = {"PATH": os.pathsep.join(recorder_v3_isolation.SYSTEM_PATH_DIRS)}
    with recorder_v3_isolation.start_isolated_daemon(project, (config, 1, 2), env=env):
        pass
    assert len(writers) >= 2, f"the daemon and its watchdog were not both seen: {writers}"
    assert all(appends for _command, appends in writers), (
        f"a writer opened the daemon error log without append, so it can overwrite the "
        f"watchdog's report: {writers}"
    )


REUSED_PID = 424242
CREATED = 1_800_000_000.25


class FakeProcess:
    """A process the watchdog may meet under a reused pid; it records the signals it is sent.

    ``gone`` stands for a process whose pid now names another one: psutil re-checks identity
    before it signals, so every call on it raises ``NoSuchProcess``.
    """

    def __init__(self, created: float, cwd: Path | None = None, *, gone: bool = False) -> None:
        self.pid = REUSED_PID
        self.info = {"cwd": str(cwd) if cwd is not None else None}
        self.created = created
        self.gone = gone
        self.signals: list[str] = []

    def _check(self) -> None:
        if self.gone:
            raise psutil.NoSuchProcess(self.pid)

    def create_time(self) -> float:
        return self.created

    def children(self, recursive: bool = False) -> list[FakeProcess]:
        self._check()
        return []

    def send_signal(self, number: int) -> None:
        self._check()
        self.signals.append(f"signal {number}")

    def kill(self) -> None:
        self._check()
        self.signals.append("kill")

    def is_running(self) -> bool:
        return not self.gone

    def status(self) -> str:
        self._check()
        return str(psutil.STATUS_SLEEPING)


def _serve_processes(monkeypatch: pytest.MonkeyPatch, *served: FakeProcess) -> None:
    """``psutil.Process(pid)`` returns each of ``served`` in turn, the last one from then on."""
    queue = list(served)

    def lookup(_pid: int) -> FakeProcess:
        return queue.pop(0) if len(queue) > 1 else queue[0]

    monkeypatch.setattr(psutil, "Process", lookup)


def test_a_pid_reused_within_a_second_of_the_daemon_start_is_not_the_daemon(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _serve_processes(monkeypatch, FakeProcess(CREATED + 0.5))
    assert not pilot_lifeline._same_process(REUSED_PID, CREATED), (
        "a process started half a second after the daemon is taken for it"
    )
    _serve_processes(monkeypatch, FakeProcess(CREATED))
    assert pilot_lifeline._same_process(REUSED_PID, CREATED), (
        "the daemon at its exact create time is not recognised"
    )


def test_a_run_process_replaced_after_the_cwd_check_is_not_signalled(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root = tmp_path / "run"
    run_root.mkdir()
    checked = FakeProcess(CREATED, run_root, gone=True)
    replacement = FakeProcess(CREATED + 5.0, tmp_path / "elsewhere")
    monkeypatch.setattr(psutil, "process_iter", lambda *_args, **_kwargs: iter([checked]))
    _serve_processes(monkeypatch, replacement)
    monkeypatch.setattr(psutil, "wait_procs", lambda procs, **_kwargs: (list(procs), []))
    pilot_lifeline._kill_run_processes(run_root)
    assert replacement.signals == [], "the sweep signalled the process that took a run pid"


def test_a_daemon_replaced_after_its_identity_check_is_not_signalled(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root = tmp_path / "run"
    run_root.mkdir()
    checked = FakeProcess(CREATED, gone=True)
    replacement = FakeProcess(CREATED + 5.0)
    monkeypatch.setattr(psutil, "process_iter", lambda *_args, **_kwargs: iter([]))
    _serve_processes(monkeypatch, checked, replacement)
    monkeypatch.setattr(psutil, "wait_procs", lambda procs, **_kwargs: (list(procs), []))
    pilot_lifeline.stop_orphaned_run(REUSED_PID, CREATED, run_root, None)
    assert replacement.signals == [], "the daemon stop signalled the process that took its pid"


def test_a_watchdog_that_cannot_identify_the_daemon_fails_its_start(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(signal, "signal", lambda *_args: None)
    monkeypatch.setattr(sys, "stdin", io.TextIOWrapper(io.BytesIO(pilot_lifeline.STOP_LINE)))
    _serve_processes(monkeypatch, FakeProcess(CREATED + 0.5))
    argv = [str(REUSED_PID), repr(CREATED), str(tmp_path / "run"), ""]
    assert pilot_lifeline.main(argv) == 1, "a watchdog over a reused pid came up"
    captured = capsys.readouterr()
    assert captured.out == "", "a watchdog over a reused pid reported ready"
    assert f"pid {REUSED_PID}" in captured.err, "the refused start names no pid"
