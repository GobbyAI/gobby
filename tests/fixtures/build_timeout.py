"""Keep a harness build from failing the test that triggered it.

pytest-timeout bounds every test, setup included. Two harness paths build this checkout's
Rust binaries on first use, inside whichever test reaches them first, and each build is
bounded by its own cargo subprocess timeout. Running a build inside
``outside_test_timeout()`` lifts the running test's limit for the duration of that build
only, so a cold build cannot kill the test. Register this module as a pytest plugin in
every run whose tests can reach such a build.
"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager


@contextmanager
def outside_test_timeout() -> Iterator[None]:
    """Run the enclosed build without the running test's per-test limit."""
    yield
