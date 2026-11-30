"""Shared helpers for the sessions lifecycle recorder and its replay modules.

- ``CaseContext``: the case home and frozen clock a replay runs under.
- ``seeded_world``: an isolated test-hub schema with the case's rows seeded, the case's
  synthetic process table, and the status transitions the session manager announces while
  the case runs.
- ``lifecycle_manager``: a ``SessionLifecycleManager`` whose runtime bundle holds a
  ``DaemonConfig`` built from the case's ``config`` (session lifecycle fields).
- ``Marker`` and ``describe``: collaborator arguments in JSON form for the call log, with a
  marker's label in place of an object a call passes through.
"""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast

from gobby.config.app import DaemonConfig
from gobby.config.sessions import SessionLifecycleConfig
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.sessions.status_events import SessionStatusTransition
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from tests.contracts.sessions_lifecycle_seed import World, seed_world, synthetic_process_table
from tests.contracts.vector_clock import FrozenClock
from tests.contracts.vector_support import isolated_hub_database

SCHEMA_LABEL = "lifecycle"


@dataclass
class CaseContext:
    home: Path
    clock: FrozenClock


Replay = Callable[[Mapping[str, Any], CaseContext], dict[str, Any]]


@dataclass
class SeededWorld:
    world: World
    manager: SessionManager
    transitions: list[tuple[str, str]] = field(default_factory=list)

    def sorted_transitions(self) -> list[list[str]]:
        """Announced transitions as ``[session name, status]``, sorted (row order varies)."""
        return sorted([name, status] for name, status in self.transitions)


@contextlib.contextmanager
def seeded_world(case: Mapping[str, Any], context: CaseContext) -> Iterator[SeededWorld]:
    """Seed the case's rows on an isolated schema; record announced status transitions.

    The recorded-process probe answers only from the case's synthetic ``processes``.
    """
    with isolated_hub_database(SCHEMA_LABEL) as db, synthetic_process_table(case):
        world = seed_world(db, context.home, case)
        seeded = SeededWorld(world=world, manager=SessionManager(db))

        def listener(transition: SessionStatusTransition) -> None:
            seeded.transitions.append(
                (world.session_name(transition.session_id), transition.status)
            )

        seeded.manager.register_status_transition_listener(listener)
        yield seeded


def daemon_config(case: Mapping[str, Any]) -> DaemonConfig:
    """A default ``DaemonConfig`` with the case's session lifecycle settings."""
    return DaemonConfig(session_lifecycle=SessionLifecycleConfig(**case.get("config", {})))


def lifecycle_manager(db: HubDatabase | object, config: DaemonConfig) -> SessionLifecycleManager:
    """A lifecycle manager over ``db`` whose runtime bundle serves ``config``."""
    bundle = SimpleNamespace(snapshot=SimpleNamespace(active=config), services={})

    def capture_bundle() -> Any:
        return bundle

    return SessionLifecycleManager(cast("HubDatabase", db), capture_bundle)


@dataclass(frozen=True)
class Marker:
    """An object passed through a collaborator call, written as its label."""

    label: str


def describe(value: Any, markers: Mapping[int, str] | None = None) -> Any:
    """``value`` in JSON form; an object in ``markers`` (by identity) becomes its label."""
    labels = markers or {}
    if id(value) in labels:
        return labels[id(value)]
    if isinstance(value, Marker):
        return value.label
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return describe(dataclasses.asdict(value), labels)
    if isinstance(value, SimpleNamespace) and hasattr(value, "id"):
        return f"session:{value.id}"
    if isinstance(value, datetime):
        return value.isoformat()
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, Mapping):
        return {str(key): describe(item, labels) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [describe(item, labels) for item in value]
    return value


def run(coroutine: Any) -> Any:
    """Run one replay coroutine on a fresh event loop."""
    return asyncio.run(coroutine)
