"""Standalone shutdown must finish before interpreter module finalization."""

import subprocess
import sys
import textwrap
import time
from pathlib import Path

import pytest

from tests._timing import wait_for_condition


@pytest.mark.parametrize("standalone", [True, False])
@pytest.mark.parametrize("exit_code", [0, 1, 2])
def test_standalone_shutdown_exits_without_module_finalization(
    tmp_path: Path, exit_code: int, standalone: bool
) -> None:
    ready = tmp_path / "ready"
    cleanup = tmp_path / "cleanup"
    finalizing = tmp_path / "finalizing"
    resumed = tmp_path / "resumed"
    script = textwrap.dedent(
        f"""
        import atexit
        import gc
        import os
        import sys
        import time
        from pathlib import Path
        from unittest.mock import patch

        import gobby.runner as runner
        from gobby.worker.channel import WorkerBoot
        # Import the existing exit backstop before starting the exit deadline.
        runner._force_exit_after_expired_settlement()

        ready = Path({str(ready)!r})
        cleanup = Path({str(cleanup)!r})
        finalizing = Path({str(finalizing)!r})
        resumed = Path({str(resumed)!r})
        atexit.register(lambda: cleanup.write_text('exit cleanup ran'))

        # Model the observed delay after Py_RunMain enters finalize_modules.
        # A cycle survives refcount cleanup and is collected at interpreter exit.
        gc.disable()
        class ModuleFinalizer:
            def __del__(self, marker=finalizing, sleep=time.sleep):
                marker.write_text('module finalization entered')
                sleep(60)
        if {standalone}:
            victim = ModuleFinalizer()
            victim.cycle = victim

        class FatalShutdown(BaseException):
            pass

        async def completed_daemon(**kwargs):
            ready.write_text('daemon cleanup completed')
            print('shutdown output flushed')
            if {exit_code} == 2:
                raise FatalShutdown('isolated fatal shutdown')
            if {exit_code}:
                raise RuntimeError('isolated startup failure')

        with (
            patch('gobby.utils.spawn.seal_inherited_descriptors'),
            patch('gobby.utils.dev.worktree_daemon_refusal', return_value=None),
            patch('gobby.worker.channel.take_worker_boot', return_value=WorkerBoot(3, 1, 'test-worker')),
            patch.object(runner, 'run_gobby', completed_daemon),
        ):
            try:
                if {standalone}:
                    runner._standalone_main()
                else:
                    runner.main()
            except SystemExit as exc:
                if {standalone}:
                    raise
                assert exc.code == {exit_code}
            except FatalShutdown:
                if {standalone}:
                    raise
            resumed.write_text('main caller resumed')
            # The embedding caller owns its process. End this probe after
            # observing main's return, without measuring interpreter GC again.
            sys.stdout.flush()
            sys.stderr.flush()
            os._exit({min(exit_code, 1)})
        """
    )
    process = subprocess.Popen(
        [sys.executable, "-c", script], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    )
    try:
        wait_for_condition(
            lambda: ready.exists() or process.poll() is not None,
            timeout=60.0,
            description="isolated standalone shutdown reached its exit boundary",
        )
        assert ready.exists(), process.communicate(timeout=5.0)
        try:
            process.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            assert cleanup.exists(), "Delay occurred before exit callbacks completed"
            raise
        stdout, stderr = process.communicate(timeout=5.0)
        assert process.returncode == min(exit_code, 1), (stdout, stderr)
        assert "shutdown output flushed" in stdout
        if exit_code == 1:
            assert "isolated startup failure" in stderr
        if exit_code == 2 and standalone:
            assert "FatalShutdown: isolated fatal shutdown" in stderr
        if standalone:
            assert cleanup.read_text() == "exit cleanup ran"
        else:
            assert not cleanup.exists()
        assert not finalizing.exists()
        assert resumed.exists() is not standalone
    finally:
        if process.poll() is None:
            process.kill()
        process.communicate(timeout=5.0)


def test_standalone_exit_stops_joining_executor_workers_at_shutdown_deadline(
    tmp_path: Path,
) -> None:
    ready = tmp_path / "ready"
    finished = tmp_path / "finished"
    script = textwrap.dedent(
        f"""
        import asyncio
        import threading
        import time
        from pathlib import Path
        from unittest.mock import patch

        import gobby.runner as runner
        import gobby.runner_lifecycle_shutdown as shutdown
        from gobby.worker.channel import WorkerBoot

        ready = Path({str(ready)!r})
        finished = Path({str(finished)!r})

        def finishing_worker():
            time.sleep(0.2)
            finished.write_text('finishing worker completed')

        # Far above the injected 3 s budget, so a join capped by the constant
        # instead of the remaining budget misses the exit deadline.
        shutdown._OVERALL_SHUTDOWN_DEADLINE_SECONDS = 120.0

        async def daemon_with_wedged_worker(**kwargs):
            loop = asyncio.get_running_loop()
            # Shutdown leaves 3 s of its overall budget for the final executor join.
            shutdown._overall_shutdown_deadline = loop.time() + 3.0
            loop.run_in_executor(None, threading.Event().wait)
            loop.run_in_executor(None, finishing_worker)
            ready.write_text('daemon shutdown completed')

        with (
            patch('gobby.utils.spawn.seal_inherited_descriptors'),
            patch('gobby.utils.dev.worktree_daemon_refusal', return_value=None),
            patch('gobby.worker.channel.take_worker_boot', return_value=WorkerBoot(3, 1, 'test-worker')),
            patch.object(runner, 'run_gobby', daemon_with_wedged_worker),
        ):
            runner._standalone_main()
        """
    )
    process = subprocess.Popen(
        [sys.executable, "-c", script], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    )
    try:
        wait_for_condition(
            lambda: ready.exists() or process.poll() is not None,
            timeout=60.0,
            description="isolated daemon returned with a wedged executor worker",
        )
        assert ready.exists(), process.communicate(timeout=5.0)
        ready_at = time.monotonic()
        # asyncio.run would otherwise join the wedged worker for 300 s.
        stdout, stderr = process.communicate(timeout=45.0)
        exit_seconds = time.monotonic() - ready_at
        assert process.returncode == 0, (stdout, stderr)
        # 3 s injected budget plus 15 s slack for loop teardown on a loaded host.
        assert exit_seconds < 3.0 + 15.0, (exit_seconds, stderr)
        assert finished.read_text() == "finishing worker completed"
    finally:
        if process.poll() is None:
            process.kill()
        process.communicate(timeout=5.0)
