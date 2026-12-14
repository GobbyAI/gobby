"""Runner side of the in-frame phase gate (docs/contracts/worker-protocol.md, phases).

Stdlib only, because the live runner imports this module from GobbyRunner.create. With no
gate active in the current context, every phase_scope returns at once and changes nothing,
so production startup runs exactly the statements it ran before the gate existed.
"""

from __future__ import annotations

import asyncio
from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from types import TracebackType
from typing import Any

from gobby.worker.phase_ids import InitPhase

_ACTIVE: ContextVar[PhaseGate | None] = ContextVar("gobby_worker_phase_gate", default=None)
_OWNER: ContextVar[object | None] = ContextVar("gobby_worker_owner", default=None)
# The process flag behind in_worker(); a marked start's serve_worker sets it while it serves.
_IN_WORKER = False


@dataclass(frozen=True, slots=True)
class ContentSteps:
    """The optional startup_content steps an initialize request runs. Both run by default."""

    sync_bundled: bool = True
    import_landed: bool = True


class PhaseGate:
    """State shared by one PhaseDriver and the single create task it runs."""

    def __init__(self) -> None:
        loop = asyncio.get_running_loop()
        self.content_steps = ContentSteps()
        self.check_bundled_content = True
        self.native_cron_handlers: frozenset[str] = frozenset()
        self.content_check_skipped = False
        self.owner: object | None = None
        self.parked: InitPhase | None = None
        self.completed: list[InitPhase] = []
        self.failure: tuple[InitPhase, BaseException] | None = None
        self.unusable = False
        self.changed = asyncio.Event()
        self.permits: dict[InitPhase, asyncio.Future[None]] = {
            phase: loop.create_future() for phase in InitPhase
        }


class _PhaseScope:
    """Async context manager around one phase body. Built by phase_scope."""

    def __init__(self, phase: InitPhase, owner: object) -> None:
        self._phase = phase
        self._owner = owner
        self._gate: PhaseGate | None = None

    async def __aenter__(self) -> None:
        gate = _ACTIVE.get()
        self._gate = gate
        if gate is None:
            return
        if gate.owner is None:
            gate.owner = self._owner
        gate.parked = self._phase
        gate.changed.set()
        # A cancellation at this await raises here, so the body never runs.
        await gate.permits[self._phase]
        gate.parked = None
        gate.changed.set()

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> bool:
        gate = self._gate
        if gate is None:
            return False
        if exc is None:
            gate.completed.append(self._phase)
        else:
            # Set before the exception reaches create's rollback, so the rollback sees the
            # gate already unusable.
            gate.failure = (self._phase, exc)
            gate.unusable = True
        gate.changed.set()
        return False


def phase_scope(phase: InitPhase, owner: object) -> _PhaseScope:
    """Wrap one phase body of GobbyRunner.create. A no-op unless a gate is active."""
    return _PhaseScope(phase, owner)


def current_content_steps() -> ContentSteps:
    """The startup_content steps of the active gate. With no gate, both steps run."""
    gate = _ACTIVE.get()
    return ContentSteps() if gate is None else gate.content_steps


def should_check_bundled_content() -> bool:
    """Run the refusal check unless the active worker requested a native owner."""
    gate = _ACTIVE.get()
    return gate is None or gate.check_bundled_content


def current_native_cron_handlers() -> frozenset[str]:
    """Read the native cron exclusions installed for runtime services."""
    gate = _ACTIVE.get()
    return frozenset() if gate is None else gate.native_cron_handlers


def worker_gate_active() -> bool:
    """Whether a worker phase gate is active in the current context."""
    return _ACTIVE.get() is not None


@contextmanager
def owner_scope(owner: object) -> Iterator[object]:
    """Bind ``owner`` as the worker owner for the enclosed op call and its await."""
    token = _OWNER.set(owner)
    try:
        yield owner
    finally:
        _OWNER.reset(token)


def mark_in_worker() -> None:
    """Record that this process serves a marked worker channel, before any phase runs."""
    global _IN_WORKER
    _IN_WORKER = True


def clear_in_worker() -> None:
    """Record that this process no longer serves a worker channel."""
    global _IN_WORKER
    _IN_WORKER = False


def in_worker() -> bool:
    """Whether this process serves a marked worker channel. An unmarked start never does."""
    return _IN_WORKER


def current_owner() -> Any:
    """The worker owner the enclosing op call runs for. Raises outside an owner scope."""
    owner = _OWNER.get()
    if owner is None:
        raise RuntimeError("no worker owner")
    return owner
