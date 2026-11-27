"""The daemon watchdog stops a run only when its starter's own teardown did not.

These tests need no daemon: a sleeping process working in a temporary run root stands in for
the daemon, so each test sees what the watchdog stops and what it leaves alone.
"""

from __future__ import annotations

import os
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path

import pytest

from tests.contracts import pilot_lifeline, pilot_teardown

STAND_IN_SECONDS = 120
WAIT_SECONDS = 10.0


@pytest.fixture
def stand_in(tmp_path: Path) -> Iterator[subprocess.Popen[bytes]]:
    """A process working in the run root, in place of the daemon."""
    run_root = tmp_path / "run"
    run_root.mkdir()
    process = subprocess.Popen(
        [sys.executable, "-c", f"import time; time.sleep({STAND_IN_SECONDS})"],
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
