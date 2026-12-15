"""Fixtures shared by the worker tests: a temporary Gobby home and marked child workers."""

from collections.abc import Iterator

import pytest

from gobby.providers import version_gate
from tests.worker.worker_child import gobby_home, spawn_child

__all__ = ["gobby_home", "spawn_child"]


@pytest.fixture(autouse=True)
def no_installed_agy(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """Start each test with no version record, and never run the machine's own agy."""
    version_gate.reset_agy_support_for_tests()
    monkeypatch.setattr(version_gate, "_resolve_agy_identity", lambda: None)
    yield
    version_gate.reset_agy_support_for_tests()
