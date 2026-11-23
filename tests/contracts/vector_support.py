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
import copy
import importlib
import re
import uuid
from collections.abc import Callable, Coroutine, Iterator, Mapping
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.schema_contract import apply_schema
from tests.fixtures.hub_guard import hub_database_url
from tests.fixtures.postgres import isolated_test_schema

_UUID = re.compile(
    r"(?<![0-9a-f])[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?![0-9a-f])",
    re.IGNORECASE,
)


class InjectedFailure(RuntimeError):
    """The failure a case injects into one collaborator method."""


@contextlib.contextmanager
def isolated_hub_database(label: str) -> Iterator[PostgresHubDatabase]:
    """Yield a database on a migrated, empty test-hub schema; drop the schema on exit.

    ``label`` names the schema's owner and must not contain underscores.
    """
    base = hub_database_url()
    with isolated_test_schema(base, label) as schema:
        apply_schema(base, schema=schema)
        db = PostgresHubDatabase(base + f"?options=-csearch_path%3D{schema}")
        try:
            yield db
        finally:
            db.close()


class CallLog:
    """Ordered collaborator calls for one case."""

    def __init__(self) -> None:
        self._entries: list[dict[str, Any]] = []
        self._failures: dict[tuple[str, str], str] = {}

    def record(
        self,
        collaborator: str,
        method: str,
        args: tuple[Any, ...] = (),
        kwargs: Mapping[str, Any] | None = None,
        *,
        outcome: str = "ok",
    ) -> None:
        """Append one call entry, copying the arguments as they are at the call."""
        self._entries.append(
            {
                "collaborator": collaborator,
                "method": method,
                "args": copy.deepcopy(list(args)),
                "kwargs": copy.deepcopy(dict(kwargs or {})),
                "outcome": outcome,
            }
        )

    def fail(self, collaborator: str, method: str, message: str) -> None:
        """Make every later call of ``collaborator.method`` raise ``InjectedFailure``."""
        self._failures[(collaborator, method)] = message

    def _call(
        self, collaborator: str, method: str, result: Any, args: tuple[Any, ...], kwargs: Any
    ) -> Any:
        message = self._failures.get((collaborator, method))
        if message is not None:
            self.record(collaborator, method, args, kwargs, outcome="failed")
            raise InjectedFailure(message)
        self.record(collaborator, method, args, kwargs)
        return copy.deepcopy(result)

    def recorder(self, collaborator: str, method: str, result: Any = None) -> Callable[..., Any]:
        """A callable that logs each call and returns a copy of ``result``."""

        def call(*args: Any, **kwargs: Any) -> Any:
            return self._call(collaborator, method, result, args, kwargs)

        return call

    def async_recorder(
        self, collaborator: str, method: str, result: Any = None
    ) -> Callable[..., Coroutine[Any, Any, Any]]:
        """A coroutine function that logs each call and returns a copy of ``result``."""

        async def call(*args: Any, **kwargs: Any) -> Any:
            return self._call(collaborator, method, result, args, kwargs)

        return call

    def entries(self) -> list[dict[str, Any]]:
        """A copy of the entries in call order."""
        return copy.deepcopy(self._entries)


class IdNormalizer:
    """Replaces UUIDs with ordinals by first appearance in traversal order.

    Traversal is mapping insertion order (each key before its value) and sequence order. A
    UUID matches case-insensitively, as a ``uuid.UUID`` object, a whole string or a
    substring of one. An aliased UUID is written as its alias and takes no ordinal. Values
    are JSON-shaped: mappings, lists, tuples, strings, UUIDs, numbers, booleans and None.
    Any other value, a set included (it has no stable traversal order), raises ``TypeError``.
    """

    def __init__(self) -> None:
        self._aliases: dict[str, str] = {}
        self._ordinals: dict[str, int] = {}

    def alias(self, value: str, name: str) -> None:
        """Write ``value`` as ``@<name>@`` wherever it appears."""
        self._aliases[str(value).lower()] = name

    def _token(self, match: re.Match[str]) -> str:
        key = match.group(0).lower()
        alias = self._aliases.get(key)
        if alias is not None:
            return f"@{alias}@"
        ordinal = self._ordinals.setdefault(key, len(self._ordinals) + 1)
        return f"@uuid:{ordinal}@"

    def normalize(self, value: Any) -> Any:
        """Return a copy of ``value`` with every UUID replaced."""
        if isinstance(value, uuid.UUID):
            value = str(value)
        if isinstance(value, str):
            return _UUID.sub(self._token, value)
        if isinstance(value, Mapping):
            normalized: dict[Any, Any] = {}
            for key, item in value.items():
                new_key = self.normalize(key)
                normalized[new_key] = self.normalize(item)
            return normalized
        if isinstance(value, list | tuple):
            items = [self.normalize(item) for item in value]
            return items if isinstance(value, list) else tuple(items)
        if value is None or isinstance(value, bool | int | float):
            return value
        raise TypeError(f"IdNormalizer cannot normalize a {type(value).__name__} value")


class ProcessGlobalReset:
    """Process-global containers and reset calls, cleared in registration order."""

    def __init__(self) -> None:
        self._names: list[str] = []
        self._actions: list[Callable[[], None]] = []

    def register_container(self, module: str, attribute: str) -> None:
        """Clear ``module.attribute`` (a dict, set or other ``clear``-able) on each reset."""
        name = f"{module}.{attribute}"

        def clear() -> None:
            container = getattr(importlib.import_module(module), attribute, None)
            clear_method = getattr(container, "clear", None)
            if container is None or not callable(clear_method):
                raise ValueError(f"{name} is not a clearable process global")
            clear_method()

        self._names.append(name)
        self._actions.append(clear)

    def register_hook(self, name: str, hook: Callable[[], None]) -> None:
        """Call ``hook`` on each reset."""
        self._names.append(name)
        self._actions.append(hook)

    def names(self) -> list[str]:
        """Registered names: ``module.attribute`` for containers, the hook's name otherwise."""
        return list(self._names)

    def reset(self) -> list[str]:
        """Clear every container and run every hook; return the names in order.

        A container whose module lacks the attribute, or whose value has no ``clear``, is
        refused with ``ValueError`` naming it.
        """
        for action in self._actions:
            action()
        return self.names()


def _reset_session_activity() -> None:
    from gobby.sessions import activity

    activity.reset_for_tests()


def _reset_terminal_delivery_offload() -> None:
    from gobby.agents.terminal_delivery import reset_terminal_delivery_offload

    reset_terminal_delivery_offload()


def _unbind_composer_ledger() -> None:
    from gobby.terminals.composer_ledger import bind_composer_ledger

    bind_composer_ledger(None)


def _clear_transcript_index_cache() -> None:
    from gobby.sessions.transcript_index_sidecar import clear_index_cache

    clear_index_cache()


def _clear_transcript_archive_cache() -> None:
    from gobby.sessions.transcript_io import clear_archive_cache

    clear_archive_cache()


_DEFAULT_CONTAINERS = (
    ("gobby.agents.terminal_delivery", "_in_flight_terminal_deliveries"),
    ("gobby.agents.terminal_delivery", "_in_flight_run_deliveries"),
    ("gobby.agents.spawn_executor", "_TIMEOUT_CLEANUP_TASKS"),
    ("gobby.agents.spawn_executor", "_REAP_TASKS"),
    ("gobby.agents.spawn_executor_support", "_CODEX_PROMPT_DELIVERY_TASKS"),
    ("gobby.agents.team_teardown", "_last_refusals"),
    ("gobby.sessions.compact_continuation", "_HANDOFF_COMPACT_CONTINUATION_TASKS"),
    ("gobby.sessions.compact_continuation", "_COMPACT_BOUNDARY_WAITERS"),
    ("gobby.sessions.handoff_shutdown", "_closed_machines"),
    ("gobby.sessions.summarize", "_summary_tasks"),
    ("gobby.hooks.terminal_handoff_delivery", "_delivery_futures"),
    ("gobby.hooks.pending_message_reservations", "_reserved"),
)
_DEFAULT_HOOKS: tuple[tuple[str, Callable[[], None]], ...] = (
    ("session_activity", _reset_session_activity),
    ("terminal_delivery_offload", _reset_terminal_delivery_offload),
    ("composer_ledger", _unbind_composer_ledger),
    ("transcript_index_cache", _clear_transcript_index_cache),
    ("transcript_archive_cache", _clear_transcript_archive_cache),
)

DEFAULT_RESET = ProcessGlobalReset()
for _module_name, _attribute in _DEFAULT_CONTAINERS:
    DEFAULT_RESET.register_container(_module_name, _attribute)
for _hook_name, _hook in _DEFAULT_HOOKS:
    DEFAULT_RESET.register_hook(_hook_name, _hook)


def reset_process_globals() -> list[str]:
    """Reset ``DEFAULT_RESET`` and return the names it reset."""
    return DEFAULT_RESET.reset()
