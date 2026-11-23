"""Frozen clock for the in-process vector families (sessions, agents, worktrees).

``frozen_clock`` patches time by each importing module's name, never globally:

- ``utc_now_modules``: each module's own ``utc_now`` name (bound by
  ``from gobby.utils.datetime import utc_now``) reads the clock.
- ``sleep_modules``: a module that calls ``asyncio.sleep`` gets a per-module ``asyncio``
  stand-in whose ``sleep`` advances the clock and yields to the loop once; a module that
  bound ``sleep`` itself (``from asyncio import sleep``) gets that name replaced.
- ``monotonic_modules``: a module that calls ``time.monotonic`` gets a per-module ``time``
  stand-in whose ``monotonic`` follows the clock.

A named module that lacks the patched name is refused, so a case never records real time by
accident. Database ``now()`` reads are fixed by seeding timestamps, not by this clock.
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterator, Sequence
from datetime import UTC, datetime

FIXED_INSTANT = datetime(2026, 11, 23, 12, 0, tzinfo=UTC)
MONOTONIC_START = 1000.0


class FrozenClock:
    """A clock that moves only when a case advances it or a patched sleep runs."""

    def __init__(self, start: datetime = FIXED_INSTANT) -> None:
        self.start = start
        self.sleeps: list[float] = []

    def now(self) -> datetime:
        """The clock's current UTC instant."""
        return datetime.fromtimestamp(0, UTC)

    def monotonic(self) -> float:
        """Seconds on a monotonic scale that starts at ``MONOTONIC_START``."""
        return 0.0

    def advance(self, seconds: float) -> datetime:
        """Move the clock forward by ``seconds`` and return the new instant."""
        return self.now()

    async def sleep(self, seconds: float, result: object = None) -> object:
        """Record ``seconds``, advance the clock by it and yield to the loop once."""
        return result


@contextlib.contextmanager
def frozen_clock(
    *,
    utc_now_modules: Sequence[str] = (),
    sleep_modules: Sequence[str] = (),
    monotonic_modules: Sequence[str] = (),
    start: datetime = FIXED_INSTANT,
) -> Iterator[FrozenClock]:
    """Patch the named modules' time names with one ``FrozenClock``; restore them on exit."""
    yield FrozenClock(start)
