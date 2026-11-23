"""The frozen clock the in-process vector families share (rulings R5)."""

from __future__ import annotations

import asyncio
import sys
import time
import types
from collections.abc import Coroutine
from datetime import UTC, timedelta
from typing import Any

import pytest

from gobby.utils.datetime import utc_now
from tests.contracts.vector_clock import FIXED_INSTANT, MONOTONIC_START, FrozenClock, frozen_clock

pytestmark = pytest.mark.unit

TARGET = "synthetic_vector_clock_target"
BYSTANDER = "synthetic_vector_clock_bystander"


def _module(monkeypatch: pytest.MonkeyPatch, name: str, **attributes: object) -> types.ModuleType:
    module = types.ModuleType(name)
    for attribute, value in attributes.items():
        setattr(module, attribute, value)
    monkeypatch.setitem(sys.modules, name, module)
    return module


async def _completes_within(awaitable: Coroutine[Any, Any, object], seconds: float) -> bool:
    try:
        await asyncio.wait_for(awaitable, timeout=seconds)
    except TimeoutError:
        return False
    return True


def test_frozen_clock_starts_at_the_fixed_instant_and_moves_only_when_advanced() -> None:
    clock = FrozenClock()

    assert clock.now() == FIXED_INSTANT, "a new clock reads its start instant"
    assert clock.now() == clock.now(), "the clock does not move between reads"
    assert clock.monotonic() == MONOTONIC_START, "the monotonic scale starts at its fixed value"
    advanced = clock.advance(90)
    assert advanced == FIXED_INSTANT + timedelta(seconds=90), "advance returns the new instant"
    assert clock.now() == advanced, "the clock reads the advanced instant"
    assert clock.now().tzinfo is UTC, "the clock reads UTC-aware instants"
    assert clock.monotonic() == MONOTONIC_START + 90, "monotonic moves with the clock"


def test_frozen_clock_patches_utc_now_by_module_name_and_restores_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module = _module(monkeypatch, TARGET, utc_now=utc_now)
    start = FIXED_INSTANT + timedelta(days=3)

    with frozen_clock(utc_now_modules=[TARGET], start=start) as clock:
        assert module.utc_now() == start, "the named module's utc_now reads the clock"
        clock.advance(5)
        assert module.utc_now() == start + timedelta(seconds=5), "utc_now follows the clock"

    assert module.utc_now is utc_now, "the module's own utc_now is restored on exit"


def test_frozen_clock_refuses_a_named_module_without_utc_now(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _module(monkeypatch, TARGET)

    with pytest.raises(ValueError, match=TARGET):
        with frozen_clock(utc_now_modules=[TARGET]):
            pass


def test_patched_asyncio_sleep_advances_the_clock_and_yields_without_waiting(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    module = _module(monkeypatch, TARGET, asyncio=asyncio)
    seen: list[str] = []

    async def case() -> bool:
        async def bystander() -> None:
            seen.append("ran")

        task = asyncio.create_task(bystander())
        completed = await _completes_within(module.asyncio.sleep(3600), 0.5)
        await task
        return completed

    with frozen_clock(sleep_modules=[TARGET]) as clock:
        completed = asyncio.run(case())
        assert completed, "an hour-long patched sleep returns at once"
        assert clock.now() == FIXED_INSTANT + timedelta(hours=1), "the sleep advanced the clock"
        assert clock.sleeps == [3600.0], "the clock records each sleep's seconds"
        assert seen == ["ran"], "the patched sleep yields to other tasks"

    assert module.asyncio is asyncio, "the module's asyncio is restored on exit"


def test_patched_sleep_is_scoped_to_the_named_module(monkeypatch: pytest.MonkeyPatch) -> None:
    real_sleep = asyncio.sleep
    target = _module(monkeypatch, TARGET, asyncio=asyncio)
    bound = _module(monkeypatch, f"{TARGET}_bound", sleep=asyncio.sleep)
    bystander = _module(monkeypatch, BYSTANDER, asyncio=asyncio)

    with frozen_clock(sleep_modules=[TARGET, f"{TARGET}_bound"]) as clock:
        assert target.asyncio.sleep is not real_sleep, "the named module's sleep is patched"
        assert target.asyncio.Event is asyncio.Event, "other asyncio names stay real"
        assert bound.sleep is not real_sleep, "a module that bound sleep itself is patched"
        asyncio.run(bound.sleep(2))
        assert clock.sleeps == [2.0], "the bound sleep reads the clock"
        assert bystander.asyncio.sleep is real_sleep, "an unnamed module keeps the real sleep"
        assert asyncio.sleep is real_sleep, "asyncio.sleep itself is never patched"

    assert bound.sleep is real_sleep, "the bound sleep is restored on exit"


def test_patched_monotonic_follows_the_clock(monkeypatch: pytest.MonkeyPatch) -> None:
    real_monotonic = time.monotonic
    module = _module(monkeypatch, TARGET, time=time)

    with frozen_clock(monotonic_modules=[TARGET]) as clock:
        first = module.time.monotonic()
        clock.advance(5)
        assert first == MONOTONIC_START, "the named module's monotonic reads the clock"
        assert module.time.monotonic() - first == 5.0, "monotonic moves with the clock"
        assert module.time.time is time.time, "other time names stay real"
        assert time.monotonic is real_monotonic, "time.monotonic itself is never patched"

    assert module.time is time, "the module's time is restored on exit"
