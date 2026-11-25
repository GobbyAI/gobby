"""Keep a harness build from failing the test that triggered it.

pytest-timeout bounds every test, setup included. Two harness paths build this checkout's
Rust binaries on first use, inside whichever test reaches them first, and each build is
bounded by its own cargo subprocess timeout. Running a build inside
``outside_test_timeout()`` lifts the running test's limit for the duration of that build
only, so a cold build cannot kill the test. Register this module as a pytest plugin in
every run whose tests can reach such a build.

The plugin observes pytest-timeout's own timer hooks, so marker limits, ``func_only`` and
either timeout method are honoured as configured. Without pytest-timeout, or with no timer
armed for the running test, the helper does nothing.

PYTEST_DONT_REWRITE: a conftest that imports a build helper before it registers this plugin
has already imported this module, so pytest cannot rewrite it and would warn "Module already
imported so cannot be rewritten"; this token opts the module out of rewriting, which it does
not need because it holds no assertions.
"""

from __future__ import annotations

import time
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Any

import pytest


@dataclass(frozen=True)
class _ArmedTimer:
    item: pytest.Item
    settings: Any
    started: float


_armed: _ArmedTimer | None = None


@pytest.hookimpl(tryfirst=True, optionalhook=True)
def pytest_timeout_set_timer(item: pytest.Item, settings: Any) -> None:
    """Remember the timer pytest-timeout is about to arm; its own hook still arms it."""
    global _armed
    _armed = _ArmedTimer(item, settings, time.monotonic())


@pytest.hookimpl(tryfirst=True, optionalhook=True)
def pytest_timeout_cancel_timer(item: pytest.Item) -> None:
    """Forget the timer pytest-timeout is about to cancel; its own hook still cancels it."""
    global _armed
    if _armed is not None and _armed.item is item:
        _armed = None


@contextmanager
def outside_test_timeout() -> Iterator[None]:
    """Run the enclosed build without the running test's per-test limit.

    The timer is cancelled before the build and re-armed afterwards with the time the test
    had left when the build started, so the build's own subprocess timeout is its only bound.
    """
    armed = _armed
    if armed is None:
        yield
        return
    hook = armed.item.config.pluginmanager.hook
    hook.pytest_timeout_cancel_timer(item=armed.item)
    paused = time.monotonic()
    try:
        yield
    finally:
        remaining = armed.settings.timeout - (paused - armed.started)
        hook.pytest_timeout_set_timer(
            item=armed.item, settings=armed.settings._replace(timeout=max(remaining, 1.0))
        )
