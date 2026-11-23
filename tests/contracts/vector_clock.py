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

import asyncio
import contextlib
import importlib
import time
import types
from collections.abc import Callable, Iterator, Sequence
from datetime import UTC, datetime, timedelta

FIXED_INSTANT = datetime(2026, 11, 23, 12, 0, tzinfo=UTC)
MONOTONIC_START = 1000.0

_REAL_SLEEP = asyncio.sleep

_Patch = tuple[object, str, object]


class FrozenClock:
    """A clock that moves only when a case advances it or a patched sleep runs."""

    def __init__(self, start: datetime = FIXED_INSTANT) -> None:
        self.start = start
        self.sleeps: list[float] = []
        self._elapsed = 0.0

    def now(self) -> datetime:
        """The clock's current UTC instant."""
        return self.start + timedelta(seconds=self._elapsed)

    def monotonic(self) -> float:
        """Seconds on a monotonic scale that starts at ``MONOTONIC_START``."""
        return MONOTONIC_START + self._elapsed

    def advance(self, seconds: float) -> datetime:
        """Move the clock forward by ``seconds`` and return the new instant."""
        if seconds < 0:
            raise ValueError(f"a frozen clock never moves backwards: {seconds}")
        self._elapsed += seconds
        return self.now()

    async def sleep(self, seconds: float, result: object = None) -> object:
        """Record ``seconds``, advance the clock by it and yield to the loop once."""
        self.sleeps.append(float(seconds))
        self.advance(max(float(seconds), 0.0))
        await _REAL_SLEEP(0)
        return result


class _StandIn(types.ModuleType):
    """A per-module view of a real module with one name replaced."""

    def __init__(self, real: types.ModuleType, name: str, value: object) -> None:
        super().__init__(real.__name__, real.__doc__)
        self._real = real
        setattr(self, name, value)

    def __getattr__(self, name: str) -> object:
        return getattr(self._real, name)


def _utc_now_patches(name: str, clock: FrozenClock) -> list[_Patch]:
    module = importlib.import_module(name)
    if not hasattr(module, "utc_now"):
        raise ValueError(f"{name} has no utc_now to patch")
    return [(module, "utc_now", clock.now)]


def _stand_in_patches(
    name: str, real: types.ModuleType, attribute: str, value: Callable[..., object]
) -> list[_Patch]:
    """Patch the module's ``real`` reference with a stand-in, or its own bound name."""
    module = importlib.import_module(name)
    patches: list[_Patch] = []
    if getattr(module, real.__name__, None) is real:
        patches.append((module, real.__name__, _StandIn(real, attribute, value)))
    if hasattr(module, attribute):
        patches.append((module, attribute, value))
    if not patches:
        raise ValueError(f"{name} has neither {real.__name__} nor {attribute} to patch")
    return patches


@contextlib.contextmanager
def frozen_clock(
    *,
    utc_now_modules: Sequence[str] = (),
    sleep_modules: Sequence[str] = (),
    monotonic_modules: Sequence[str] = (),
    start: datetime = FIXED_INSTANT,
) -> Iterator[FrozenClock]:
    """Patch the named modules' time names with one ``FrozenClock``; restore them on exit."""
    clock = FrozenClock(start)
    patches: list[_Patch] = []
    for name in utc_now_modules:
        patches.extend(_utc_now_patches(name, clock))
    for name in sleep_modules:
        patches.extend(_stand_in_patches(name, asyncio, "sleep", clock.sleep))
    for name in monotonic_modules:
        patches.extend(_stand_in_patches(name, time, "monotonic", clock.monotonic))

    saved: list[_Patch] = []
    try:
        for target, attribute, value in patches:
            saved.append((target, attribute, getattr(target, attribute)))
            setattr(target, attribute, value)
        yield clock
    finally:
        for target, attribute, original in reversed(saved):
            setattr(target, attribute, original)
