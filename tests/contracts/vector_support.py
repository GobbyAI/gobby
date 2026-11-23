"""Shared support for the in-process vector families (sessions, agents, worktrees).

- ``isolated_hub_database``: a migrated, empty schema on the isolated test hub per case.
- ``CallLog``: collaborator calls recorded in order as a case's side effects, with an
  optional injected failure per (collaborator, method).
- ``IdNormalizer``: UUIDs written as first-appearance ordinals (``@uuid:<n>@``, the v3
  ``uuid_ordinal`` spelling) or as a seeded alias (``@<name>@``); UUIDs are never patched.
- ``ProcessGlobalReset``: process-global containers and public reset calls cleared before
  each case. ``DEFAULT_RESET`` holds the known ones; a family adds its own from its files.
"""

from __future__ import annotations

import contextlib
from collections.abc import Callable, Coroutine, Iterator, Mapping
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.fixtures.hub_guard import hub_database_url
from tests.fixtures.postgres import isolated_test_schema


class InjectedFailure(RuntimeError):
    """The failure a case injects into one collaborator method."""


@contextlib.contextmanager
def isolated_hub_database(label: str) -> Iterator[PostgresHubDatabase]:
    """Yield a database on a migrated, empty test-hub schema; drop the schema on exit.

    ``label`` names the schema's owner and must not contain underscores.
    """
    base = hub_database_url()
    with isolated_test_schema(base, label) as schema:
        db = PostgresHubDatabase(base + f"?options=-csearch_path%3D{schema}")
        try:
            yield db
        finally:
            db.close()


class CallLog:
    """Ordered collaborator calls for one case."""

    def __init__(self) -> None:
        self._entries: list[dict[str, Any]] = []

    def record(
        self,
        collaborator: str,
        method: str,
        args: tuple[Any, ...] = (),
        kwargs: Mapping[str, Any] | None = None,
        *,
        outcome: str = "ok",
    ) -> None:
        """Append one call entry."""

    def fail(self, collaborator: str, method: str, message: str) -> None:
        """Make every later call of ``collaborator.method`` raise ``InjectedFailure``."""

    def recorder(self, collaborator: str, method: str, result: Any = None) -> Callable[..., Any]:
        """A callable that logs each call and returns a copy of ``result``."""
        return lambda *args, **kwargs: None

    def async_recorder(
        self, collaborator: str, method: str, result: Any = None
    ) -> Callable[..., Coroutine[Any, Any, Any]]:
        """A coroutine function that logs each call and returns a copy of ``result``."""

        async def call(*args: Any, **kwargs: Any) -> Any:
            return None

        return call

    def entries(self) -> list[dict[str, Any]]:
        """A copy of the entries in call order."""
        return []


class IdNormalizer:
    """Replaces UUIDs with ordinals by first appearance in traversal order.

    Traversal is mapping insertion order (each key before its value) and sequence order. A
    UUID matches case-insensitively, as a ``uuid.UUID`` object, a whole string or a
    substring of one. An aliased UUID is written as its alias and takes no ordinal.
    """

    def alias(self, value: str, name: str) -> None:
        """Write ``value`` as ``@<name>@`` wherever it appears."""

    def normalize(self, value: Any) -> Any:
        """Return a copy of ``value`` with every UUID replaced."""
        return value


class ProcessGlobalReset:
    """Process-global containers and reset calls, cleared in registration order."""

    def __init__(self) -> None:
        self._names: list[str] = []

    def register_container(self, module: str, attribute: str) -> None:
        """Clear ``module.attribute`` (a dict, set or other ``clear``-able) on each reset."""

    def register_hook(self, name: str, hook: Callable[[], None]) -> None:
        """Call ``hook`` on each reset."""

    def names(self) -> list[str]:
        """Registered names: ``module.attribute`` for containers, the hook's name otherwise."""
        return list(self._names)

    def reset(self) -> list[str]:
        """Clear every container and run every hook; return the names in order.

        A container whose module lacks the attribute, or whose value has no ``clear``, is
        refused with ``ValueError`` naming it.
        """
        return []


DEFAULT_RESET = ProcessGlobalReset()


def reset_process_globals() -> list[str]:
    """Reset ``DEFAULT_RESET`` and return the names it reset."""
    return DEFAULT_RESET.reset()
