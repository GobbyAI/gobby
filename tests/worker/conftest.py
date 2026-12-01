"""Fixtures shared by the worker tests: a temporary Gobby home and marked child workers."""

from tests.worker.worker_child import gobby_home, spawn_child

__all__ = ["gobby_home", "spawn_child"]
