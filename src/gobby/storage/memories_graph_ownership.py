"""Process-wide ownership of memory ids for knowledge-graph extraction.

A rebuild holds its memory ids and the background queue claims one id at a
time, and both record that here, in one registry per process. Every memory
storage instance reads the same registry, so ownership survives a
memory-services bundle replacement that brings a new storage instance. Holds and
claims live in this process only: a second process does not see them, and a
restart drops them and leaves the rows pending for the queue.

Holds and claims are taken and released on the event loop thread. The queue's
batch selection reads the held ids on the DB executor thread, so every access
takes the lock.
"""

from __future__ import annotations

import asyncio
import logging
import threading
from collections.abc import Awaitable, Iterable, Iterator
from contextlib import contextmanager

logger = logging.getLogger(__name__)

_lock = threading.Lock()
# Per memory id, the release event of every rebuild holding it, oldest first.
_rebuild_holds: dict[str, list[asyncio.Event]] = {}
# Per memory id, the release event of the queue extraction claiming it.
_queue_claims: dict[str, asyncio.Event] = {}


@contextmanager
def hold_graph_memories(memory_ids: Iterable[str]) -> Iterator[list[asyncio.Event]]:
    """Hold memories for a rebuild, so the queue neither selects nor claims them.

    Yields the release events of every queue claim and every earlier rebuild
    hold on these ids. The holder awaits them all before its own extraction, so
    two owners never extract one memory at once; a later owner extracts it again
    after the earlier one finishes. The hold is released when the block exits,
    on every exit path.
    """
    held = list(dict.fromkeys(str(memory_id) for memory_id in memory_ids))
    released = asyncio.Event()
    with _lock:
        earlier: dict[int, asyncio.Event] = {}
        for memory_id in held:
            claim = _queue_claims.get(memory_id)
            if claim is not None:
                earlier[id(claim)] = claim
            for holder in _rebuild_holds.get(memory_id, ()):
                earlier[id(holder)] = holder
            _rebuild_holds.setdefault(memory_id, []).append(released)
    try:
        yield list(earlier.values())
    finally:
        with _lock:
            for memory_id in held:
                holders = _rebuild_holds[memory_id]
                holders.remove(released)
                if not holders:
                    del _rebuild_holds[memory_id]
        released.set()


@contextmanager
def claim_graph_memory(memory_id: str) -> Iterator[bool]:
    """Claim one memory for a queue extraction.

    Yields False, and records nothing, when a rebuild holds the memory (including
    a rebuild still waiting for its turn) or another queue extraction has already
    claimed it. Otherwise yields True; the claim lasts until the block exits, on
    every exit path, and a rebuild that holds the memory meanwhile waits for it.
    """
    key = str(memory_id)
    with _lock:
        if key in _rebuild_holds or key in _queue_claims:
            claim = None
        else:
            claim = _queue_claims[key] = asyncio.Event()
    if claim is None:
        yield False
        return
    try:
        yield True
    finally:
        with _lock:
            del _queue_claims[key]
        claim.set()


def held_graph_memory_ids() -> list[str]:
    """The memory ids some rebuild holds now."""
    with _lock:
        return list(_rebuild_holds)


async def finish_before_release[T](write: Awaitable[T]) -> T:
    """Await a state write made under ownership, letting it land even when cancelled.

    A write submitted to a DB thread keeps running when its awaiter is cancelled.
    The owner must not release the memory until that write lands, or the write
    could overwrite the state the next owner's extraction leaves. So on
    cancellation this waits for the write to finish, then re-raises the
    cancellation.
    """
    task = asyncio.ensure_future(write)
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError:
        while not task.done():
            try:
                await asyncio.wait({task})
            except asyncio.CancelledError:
                continue
        if not task.cancelled() and task.exception() is not None:
            logger.warning(
                "Knowledge-graph state write failed after its owner was cancelled: %s",
                task.exception(),
            )
        raise


def reset_graph_ownership() -> None:
    """Drop every recorded hold and claim. For test isolation only."""
    with _lock:
        _rebuild_holds.clear()
        _queue_claims.clear()
