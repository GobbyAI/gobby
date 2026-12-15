"""Facade side of the phase gate: PhaseDriver runs GobbyRunner.create one phase at a time.

create runs as one task whose context carries the gate. Each initialize call
releases one phase's permit, then waits until create parks at the next phase scope, finishes,
or fails. Importing this module loads no runner code: gobby.runner and gobby.runner_init load
only inside the functions that need them.
"""

from __future__ import annotations

import asyncio
import contextvars
import functools
from collections.abc import Callable, Coroutine
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Final

from gobby.start_refusal import StartRefusal
from gobby.worker.gate import _ACTIVE, ContentSteps, PhaseGate
from gobby.worker.phase_ids import PHASE_ORDER, InitPhase, PhaseStatus

_MESSAGE_LIMIT: Final = 2048
# A create that returns before every phase scope ran. No exception exists for it, so its
# error type is this fixed name.
_EARLY_RETURN_MESSAGE: Final = "create returned before every phase ran"
_EARLY_RETURN_TYPE: Final = "IncompleteCreate"
# A create that parks at a phase scope the order does not allow.
_OUT_OF_ORDER_MESSAGE: Final = "create entered a phase out of order"
_OUT_OF_ORDER_TYPE: Final = "PhaseOrderViolation"


@dataclass(frozen=True, slots=True)
class PhaseOutcome:
    """The answer to an initialize call that ran a phase."""

    status: PhaseStatus
    next_phase: InitPhase | None
    message: str | None
    error_type: str | None


@dataclass(frozen=True, slots=True)
class _Sentinel:
    label: str

    def __repr__(self) -> str:
        return self.label


UNUSABLE: Final = _Sentinel("UNUSABLE")
OUT_OF_ORDER: Final = _Sentinel("OUT_OF_ORDER")
INVALID_CONTENT_STEPS: Final = _Sentinel("INVALID_CONTENT_STEPS")


def runner_create_factory(
    config_path: Path | None, verbose: bool
) -> Callable[[], Coroutine[Any, Any, object]]:
    """Return the zero-argument factory that runs the real GobbyRunner.create.

    The runner import happens here, so importing the worker package never loads the runner.
    """
    from gobby.runner import GobbyRunner

    return functools.partial(GobbyRunner.create, config_path, verbose)


def _is_start_refusal(exc: BaseException) -> bool:
    return isinstance(exc, StartRefusal)


class PhaseDriver:
    """Runs one GobbyRunner.create task and advances it one init phase per initialize call."""

    def __init__(self, create: Callable[[], Coroutine[Any, Any, object]]) -> None:
        self._create = create
        self._gate = PhaseGate()
        self._next = 0
        self._task: asyncio.Task[object] | None = None
        self._lock = asyncio.Lock()

    @property
    def unusable(self) -> bool:
        return self._gate.unusable

    @property
    def content_check_skipped(self) -> bool:
        """Whether the refusal phase successfully skipped its bundled-content check."""
        return self._gate.content_check_skipped

    @property
    def ready(self) -> bool:
        return self._next == len(PHASE_ORDER) and not self._gate.unusable

    @property
    def owner(self) -> object | None:
        return self._gate.owner

    @property
    def runner(self) -> object | None:
        """The runner the create task returned once every phase ran, else None."""
        task = self._task
        if not self.ready or task is None or not task.done() or task.cancelled():
            return None
        if task.exception() is not None:
            return None
        return task.result()

    async def initialize(
        self,
        phase: InitPhase,
        steps: ContentSteps = ContentSteps(),
        *,
        check_bundled_content: bool = True,
        native_cron_handlers: tuple[str, ...] = (),
    ) -> PhaseOutcome | _Sentinel:
        """Run one phase or return the reason its permit was not released.

        ``steps`` selects the optional startup_content steps; it is read only by that phase.
        ``check_bundled_content`` applies only to content_refusal.
        ``native_cron_handlers`` applies only to runtime_services.
        """
        async with self._lock:
            if self._gate.unusable:
                return UNUSABLE
            if self._next == len(PHASE_ORDER) or PHASE_ORDER[self._next] != phase:
                return OUT_OF_ORDER
            if (
                phase is InitPhase.STARTUP_CONTENT
                and self.content_check_skipped
                and steps.sync_bundled
            ):
                return INVALID_CONTENT_STEPS
            if self._task is None:
                self._task = self._start_create()
            task = self._task
            if phase is InitPhase.STARTUP_CONTENT:
                # Set before the permit is released, so the phase body reads these steps.
                self._gate.content_steps = steps
            elif phase is InitPhase.CONTENT_REFUSAL:
                self._gate.check_bundled_content = check_bundled_content
            elif phase is InitPhase.RUNTIME_SERVICES:
                self._gate.native_cron_handlers = frozenset(native_cron_handlers)
            permit = self._gate.permits[phase]
            if not permit.done():
                permit.set_result(None)
            following = PHASE_ORDER[self._next + 1] if self._next + 1 < len(PHASE_ORDER) else None
            try:
                outcome = await self._settle(phase, following, task)
                if phase is InitPhase.CONTENT_REFUSAL and outcome.status is PhaseStatus.READY:
                    self._gate.content_check_skipped = not check_bundled_content
                return outcome
            except asyncio.CancelledError:
                # The waiter was cancelled: mark unusable, stop create, and let its rollback
                # finish before the cancellation propagates with no response.
                self._gate.unusable = True
                task.cancel()
                await asyncio.wait({task})
                raise

    def _start_create(self) -> asyncio.Task[object]:
        context = contextvars.copy_context()
        context.run(_ACTIVE.set, self._gate)
        task = asyncio.get_running_loop().create_task(self._create(), context=context)
        # A task that ends without a scope transition still wakes a waiting initialize.
        task.add_done_callback(lambda _done: self._gate.changed.set())
        return task

    async def _settle(
        self, phase: InitPhase, following: InitPhase | None, task: asyncio.Task[object]
    ) -> PhaseOutcome:
        gate = self._gate
        while True:
            failure = gate.failure
            if failure is not None:
                return await self._settle_failure(task, failure[1])
            if following is not None and gate.parked is following:
                self._next += 1
                return PhaseOutcome(PhaseStatus.READY, following, None, None)
            if task.done():
                if task.cancelled():
                    gate.unusable = True
                    raise asyncio.CancelledError
                error = task.exception()
                if error is None:
                    if phase is PHASE_ORDER[-1] and gate.completed == list(PHASE_ORDER):
                        self._next += 1
                        return PhaseOutcome(PhaseStatus.READY, None, None, None)
                    # create returned before every phase scope ran: this phase fails, and
                    # the facade is unusable from here on.
                    gate.unusable = True
                    return PhaseOutcome(
                        PhaseStatus.FAILED, None, _EARLY_RETURN_MESSAGE, _EARLY_RETURN_TYPE
                    )
                gate.unusable = True
                if not isinstance(error, Exception):
                    raise error
                gate.failure = (phase, error)
                continue
            parked = gate.parked
            if parked is not None and parked is not phase and parked is not following:
                return await self._settle_out_of_order(task)
            gate.changed.clear()
            await gate.changed.wait()

    async def _settle_out_of_order(self, task: asyncio.Task[object]) -> PhaseOutcome:
        """Stop a create that parked at a phase scope the order does not allow.

        The create is cancelled while it waits at that scope, so its rollback runs before the
        failure is reported. Nothing else would ever release that scope, so initialize would
        otherwise wait forever.
        """
        self._gate.unusable = True
        task.cancel()
        await asyncio.wait({task})
        if not task.cancelled():
            # Retrieve the outcome, so asyncio does not log an error that no one reads.
            task.exception()
        return PhaseOutcome(PhaseStatus.FAILED, None, _OUT_OF_ORDER_MESSAGE, _OUT_OF_ORDER_TYPE)

    async def _settle_failure(
        self, task: asyncio.Task[object], original: BaseException
    ) -> PhaseOutcome:
        """Report a failed phase once create's rollback has finished."""
        await asyncio.wait({task})
        if task.cancelled():
            raise asyncio.CancelledError
        error = task.exception()
        if error is not None and not isinstance(error, Exception):
            raise error
        if error is not None and error is not original:
            return PhaseOutcome(
                PhaseStatus.FAILED,
                None,
                f"rollback failed: {error}"[:_MESSAGE_LIMIT],
                type(error).__name__,
            )
        # The rollback finished and create re-raised the phase's own error.
        message = str(original)[:_MESSAGE_LIMIT]
        if _is_start_refusal(original):
            return PhaseOutcome(PhaseStatus.REFUSED, None, message, None)
        return PhaseOutcome(PhaseStatus.FAILED, None, message, type(original).__name__)
