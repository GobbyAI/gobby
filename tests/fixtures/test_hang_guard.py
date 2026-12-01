"""A hung test run fails fast with every thread's stack (#25645).

Each case runs an inner pytest in its own rootdir: a timeout exits that whole
process, and the inner run must not load this suite's conftest or database.
"""

from __future__ import annotations

import atexit
import faulthandler
import gc
import os
import subprocess
import sys
import textwrap
from pathlib import Path
from typing import cast

import pytest

from tests.fixtures import hang_guard

pytestmark = pytest.mark.integration

_REPO_ROOT = Path(__file__).resolve().parents[2]

_TEST_HANG = """
    import threading

    def _blocked_test_body() -> None:
        threading.Event().wait()

    def test_hangs() -> None:
        _blocked_test_body()
"""

_EXIT_HANG = """
    import threading

    _release = threading.Event()

    def _leaked_worker() -> None:
        _release.wait()

    def test_leaves_a_thread_running() -> None:
        threading.Thread(target=_leaked_worker).start()
"""

_SLOW_ATEXIT = """
    import atexit
    import time

    def test_passes() -> None:
        atexit.register(time.sleep, 3)
"""

_ATEXIT_HANG = """
    import atexit
    import threading

    def _blocked_atexit() -> None:
        threading.Event().wait()

    def test_passes() -> None:
        atexit.register(_blocked_atexit)
"""

_PASSING = """
    def test_passes() -> None:
        pass
"""

# Two workers take one test each, so the worker with the quick test finishes first and
# waits for the other. Each test records the worker that ran it.
_UNEVEN_WORKERS = """
    import os
    import time
    from pathlib import Path

    def _record(name: str) -> None:
        Path(name).write_text(os.environ["PYTEST_XDIST_WORKER"])

    def test_finishes_at_once() -> None:
        _record("quick.worker")

    def test_outlasts_the_exit_bound() -> None:
        _record("slow.worker")
        time.sleep(4)
"""


def _run_inner(
    pytestconfig: pytest.Config, tmp_path: Path, body: str, *overrides: str
) -> subprocess.CompletedProcess[str]:
    (tmp_path / "test_inner.py").write_text(textwrap.dedent(body))
    command = [
        sys.executable,
        "-m",
        "pytest",
        *pytestconfig.getini("addopts"),
        "-p",
        "no:cacheprovider",
        "-p",
        "tests.fixtures.hang_guard",
        "--rootdir",
        str(tmp_path),
        "-o",
        f"timeout_method={pytestconfig.getini('timeout_method')}",
        *overrides,
        "test_inner.py",
    ]
    environment = {**os.environ, "PYTHONPATH": str(_REPO_ROOT)}
    return subprocess.run(
        command,
        cwd=tmp_path,
        env=environment,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )


def test_project_bounds_each_test_with_a_stack_dump(pytestconfig: pytest.Config) -> None:
    assert float(pytestconfig.getini("timeout")) == 300
    assert pytestconfig.getini("timeout_method") == "thread"


def test_hung_test_exits_with_its_stack(pytestconfig: pytest.Config, tmp_path: Path) -> None:
    result = _run_inner(pytestconfig, tmp_path, _TEST_HANG, "-o", "timeout=1")

    output = result.stdout + result.stderr
    assert result.returncode != 0
    assert "Timeout" in output
    assert "_blocked_test_body" in output


def test_run_that_never_exits_dumps_its_threads(
    pytestconfig: pytest.Config, tmp_path: Path
) -> None:
    result = _run_inner(pytestconfig, tmp_path, _EXIT_HANG, "-o", "exit_watchdog_timeout=1")

    output = result.stdout + result.stderr
    assert "1 passed" in output
    assert result.returncode != 0
    assert "_leaked_worker" in output


def test_slow_atexit_cleanup_after_threads_join_is_not_a_hang(
    pytestconfig: pytest.Config, tmp_path: Path
) -> None:
    result = _run_inner(pytestconfig, tmp_path, _SLOW_ATEXIT, "-o", "exit_watchdog_timeout=1")

    output = result.stdout + result.stderr
    assert "1 passed" in output
    assert result.returncode == 0
    assert "Timeout" not in output


def test_atexit_callback_that_never_returns_dumps_and_exits(
    pytestconfig: pytest.Config, tmp_path: Path
) -> None:
    # The teardown bound also covers pytest's cleanup stack, which runs before atexit and
    # can take over a second under load. The bound must clear it, so the dump is the
    # atexit hang: the _blocked_atexit assertion fails if the dump landed in cleanup.
    result = _run_inner(
        pytestconfig,
        tmp_path,
        _ATEXIT_HANG,
        "-o",
        "exit_watchdog_timeout=5",
        "-o",
        "teardown_watchdog_timeout=10",
    )

    output = result.stdout + result.stderr
    assert "1 passed" in output
    assert result.returncode != 0
    assert "Timeout (0:00:10)!" in output
    assert "_blocked_atexit" in output


def test_stdio_is_flushed_before_the_watchdog_arms(tmp_path: Path) -> None:
    # faulthandler's exit skips stdio flushing. A write still buffered when the watchdog
    # fires would be lost, so arming flushes first. The probe's stdout is a block-buffered
    # pipe, as it is under pytest's runners.
    probe = textwrap.dedent(
        """
        import sys
        import time

        from tests.fixtures.hang_guard import _arm_exit_watchdog

        sys.stdout.write("written before the watchdog arms\\n")
        _arm_exit_watchdog(1)
        time.sleep(30)
        """
    )
    result = subprocess.run(
        [sys.executable, "-c", probe],
        cwd=tmp_path,
        env={**os.environ, "PYTHONPATH": str(_REPO_ROOT)},
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )

    assert result.returncode != 0
    assert "written before the watchdog arms" in result.stdout


def test_slow_cleanup_stack_after_the_pass_summary_is_not_a_hang(
    pytestconfig: pytest.Config, tmp_path: Path
) -> None:
    # pytest's cleanup stack runs after the pass summary and before the thread join. Slow
    # cleanup there is bounded work, so it must not trip the 1 s thread-join bound.
    (tmp_path / "slow_cleanup.py").write_text(
        "import time\n\n"
        "def pytest_configure(config):\n"
        "    config.add_cleanup(_slow_cleanup)\n\n"
        "def _slow_cleanup():\n"
        "    time.sleep(3)\n"
    )
    result = _run_inner(
        pytestconfig,
        tmp_path,
        _PASSING,
        "-o",
        "exit_watchdog_timeout=1",
        "-p",
        "slow_cleanup",
    )

    output = result.stdout + result.stderr
    assert "1 passed" in output
    assert result.returncode == 0
    assert "Timeout" not in output


def test_xdist_worker_waiting_for_the_controller_is_not_a_hang(
    pytestconfig: pytest.Config, tmp_path: Path
) -> None:
    # A worker that finishes early idles until the controller ends the run, which waits on
    # the slowest worker. That wait is the controller's to bound, so it must not trip the
    # finished worker's 1 s thread-join bound.
    result = _run_inner(
        pytestconfig, tmp_path, _UNEVEN_WORKERS, "-o", "exit_watchdog_timeout=1", "-n", "2"
    )

    output = result.stdout + result.stderr
    workers = {(tmp_path / name).read_text() for name in ("quick.worker", "slow.worker")}
    assert len(workers) == 2, f"both tests ran on one worker {workers}; no worker waited"
    assert "2 passed" in output
    assert result.returncode == 0
    assert "Timeout" not in output, output
    assert "pytest-xdist idle" not in output, output


class _WorkerConfig:
    """An xdist worker's config: it carries ``workerinput`` and reads no exit bound."""

    workerinput: dict[str, str] = {"workerid": "gw0"}

    def __init__(self) -> None:
        self.cleanups: list[object] = []

    def getini(self, name: str) -> str:
        raise AssertionError(f"a worker read the exit bound {name}")

    def add_cleanup(self, func: object) -> None:
        self.cleanups.append(func)


@pytest.mark.unit
def test_xdist_worker_arms_no_exit_watchdog(monkeypatch: pytest.MonkeyPatch) -> None:
    # The controller ends a worker and kills one that does not come down, so the worker
    # arms no timer of its own that would count its wait for the controller.
    calls: list[tuple[object, ...]] = []
    monkeypatch.setattr(gc, "freeze", lambda: calls.append(("freeze",)))
    monkeypatch.setattr(
        faulthandler,
        "dump_traceback_later",
        lambda seconds, *, exit, file: calls.append(("arm", seconds, exit, file)),
    )
    monkeypatch.setattr(atexit, "register", lambda fn, *args: calls.append(("atexit", fn, *args)))
    config = _WorkerConfig()

    hang_guard.pytest_configure(cast(pytest.Config, config))
    hang_guard.pytest_unconfigure(cast(pytest.Config, config))

    assert config.cleanups == []
    assert calls == [("freeze",)]


@pytest.mark.unit
def test_exit_watchdog_freezes_the_session_heap_before_it_arms(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Finalization garbage-collects every live object once the process exits, and
    # that work is what overran the watchdog. The freeze must come before the timer
    # arms so the exit passes skip the session's objects, not after.
    calls: list[tuple[object, ...]] = []
    monkeypatch.setattr(gc, "freeze", lambda: calls.append(("freeze",)))
    monkeypatch.setattr(
        faulthandler,
        "dump_traceback_later",
        lambda seconds, *, exit, file: calls.append(("arm", seconds, exit, file)),
    )
    # Keep the atexit re-arm out of this process's real exit.
    monkeypatch.setattr(atexit, "register", lambda fn, *args: calls.append(("atexit", fn, *args)))
    read: list[str] = []

    class _Config:
        def getini(self, name: str) -> str:
            read.append(name)
            return "600"

    hang_guard.pytest_unconfigure(cast(pytest.Config, _Config()))

    assert read == ["teardown_watchdog_timeout"]
    assert calls == [
        ("freeze",),
        ("arm", 600.0, True, 2),
        ("atexit", hang_guard._arm_exit_watchdog, 600.0),
    ]


def test_import_heap_is_frozen_before_tests_run() -> None:
    # Exit forces full GC passes over every tracked object. The import-time heap is
    # ~370k objects, so under load five such passes overran the exit watchdog (#25804).
    assert gc.get_freeze_count() > 0
