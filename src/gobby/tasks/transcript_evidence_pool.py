"""Process-pool offload for CPU-bound transcript evidence derivation."""

from __future__ import annotations

import asyncio
import logging
import multiprocessing
import os
import threading
from collections.abc import Callable
from concurrent.futures import ProcessPoolExecutor
from concurrent.futures.process import BrokenProcessPool
from time import monotonic, sleep

from gobby import shutdown_budget

logger = logging.getLogger(__name__)

_pool: ProcessPoolExecutor | None = None
_pool_lock = threading.Lock()
_fallback_warning_logged = False
_POOL_WORKERS = 4
_PARENT_POLL_SECONDS = 1.0


def _exit_with_parent(parent_pid: int) -> None:
    """Worker initializer: exit once the daemon is gone, however it died.

    Spawn workers hold both ends of the call queue's pipe, so a SIGKILLed daemon never
    gives them EOF; without this watch they block forever as PPID-1 orphans.
    """

    def watch() -> None:
        while os.getppid() == parent_pid:
            sleep(_PARENT_POLL_SECONDS)
        os._exit(0)

    threading.Thread(target=watch, name="parent-watch", daemon=True).start()


def _get_pool() -> ProcessPoolExecutor:
    global _pool
    with _pool_lock:
        if _pool is None:
            _pool = ProcessPoolExecutor(
                max_workers=_POOL_WORKERS,
                mp_context=multiprocessing.get_context("spawn"),
                initializer=_exit_with_parent,
                initargs=(os.getpid(),),
            )
        return _pool


def _discard_pool(pool: ProcessPoolExecutor) -> None:
    global _pool
    with _pool_lock:
        if _pool is pool:
            _pool = None
    pool.shutdown(wait=False, cancel_futures=True)


def _warn_fallback_once(exc: BrokenProcessPool | OSError) -> None:
    global _fallback_warning_logged
    with _pool_lock:
        if _fallback_warning_logged:
            return
        _fallback_warning_logged = True
    logger.warning(
        "Transcript evidence process pool unavailable; falling back to a daemon thread: %s: %s",
        type(exc).__name__,
        exc,
    )


def _handle_pool_failure(
    pool: ProcessPoolExecutor | None,
    exc: BrokenProcessPool | OSError,
) -> None:
    if pool is not None:
        _discard_pool(pool)
    _warn_fallback_once(exc)


async def run_in_transcript_evidence_pool[T](
    function: Callable[..., T],
    /,
    *args: object,
) -> T:
    """Run one picklable derivation outside the daemon process."""
    pool: ProcessPoolExecutor | None = None
    try:
        pool = _get_pool()
        pending = asyncio.get_running_loop().run_in_executor(pool, function, *args)
    except (BrokenProcessPool, OSError) as exc:
        _handle_pool_failure(pool, exc)
        return await asyncio.to_thread(function, *args)
    try:
        return await pending
    except BrokenProcessPool as exc:
        _handle_pool_failure(pool, exc)
        return await asyncio.to_thread(function, *args)


POOL_EXIT_TIMEOUT_SECONDS = shutdown_budget.TRANSCRIPT_POOL_EXIT_SECONDS
# SIGKILL ends a worker within milliseconds; this bounds the reap that follows it.
_POOL_KILL_REAP_SECONDS = shutdown_budget.TRANSCRIPT_POOL_KILL_REAP_SECONDS


def _stop_resource_tracker() -> None:
    """Stop the multiprocessing resource tracker once no pool process needs it.

    The tracker ignores SIGTERM, so leaving it running hands it to the shutdown
    reaper's force-kill path. ``ResourceTracker._stop`` is CPython-private
    (3.13+); its absence or failure is tolerated.
    """
    from multiprocessing import resource_tracker

    stop = getattr(getattr(resource_tracker, "_resource_tracker", None), "_stop", None)
    if not callable(stop):
        return
    try:
        stop()
    except Exception:
        logger.debug("Resource tracker stop failed", exc_info=True)


def _drain_pool_and_stop_tracker(pool: ProcessPoolExecutor, done: threading.Event) -> None:
    # One waiting shutdown: ``ProcessPoolExecutor.shutdown`` drops its manager
    # thread reference on the first call, so a preceding ``wait=False`` call
    # would make this one return before the worker, the queue feeder thread,
    # and the queue semaphores are gone -- and a semaphore finalized after the
    # tracker stop relaunches the tracker.
    try:
        pool.shutdown(wait=True, cancel_futures=True)
        _stop_resource_tracker()
    finally:
        done.set()


def shutdown_transcript_evidence_pool(*, timeout: float = POOL_EXIT_TIMEOUT_SECONDS) -> None:
    """Stop accepting derivations, wait for the worker to exit, then stop the tracker.

    The wait is bounded by ``timeout``. A worker still alive after it is killed and
    reaped within ``_POOL_KILL_REAP_SECONDS``: it is never an agent process, and
    interpreter finalization joins it without bound, so it cannot wait for the shutdown
    reaper, which may not run on every path.
    """
    global _pool
    with _pool_lock:
        pool, _pool = _pool, None
    if pool is None:
        return
    # Snapshot first: shutdown clears the executor's worker map.
    workers = list((getattr(pool, "_processes", None) or {}).values())
    done = threading.Event()
    threading.Thread(
        target=_drain_pool_and_stop_tracker,
        args=(pool, done),
        name="transcript-evidence-pool-exit",
        daemon=True,
    ).start()
    if done.wait(timeout):
        return
    logger.info(
        "Transcript evidence pool worker did not exit within %.1fs; killing %d worker(s)",
        timeout,
        len(workers),
    )
    killed: list[multiprocessing.Process] = []
    for worker in workers:
        try:
            if worker.is_alive():
                worker.kill()
                killed.append(worker)
        except (OSError, ValueError):
            logger.debug("Transcript evidence pool worker kill failed", exc_info=True)
    # A killed worker stays listed until reaped; join them before returning.
    reap_deadline = monotonic() + _POOL_KILL_REAP_SECONDS
    for worker in killed:
        try:
            worker.join(max(0.0, reap_deadline - monotonic()))
        except (OSError, ValueError):
            logger.debug("Transcript evidence pool worker reap failed", exc_info=True)
    # With its workers gone the drain ends at once and stops the tracker, which unlinks the
    # pool's named semaphores. A process killed after an early return would leak them.
    if not done.wait(max(0.0, reap_deadline - monotonic())):
        logger.info("Transcript evidence pool drain did not finish within the reap budget")


__all__ = [
    "run_in_transcript_evidence_pool",
    "shutdown_transcript_evidence_pool",
]
