"""The per-generation attempt runner behind ``periodic.schedule``, ``start`` and ``poll``.

One ``AttemptRunner`` serves one worker generation. Its state per group is the current attempt
(``<generation>:<group>:<seq>``), the next Python segment, the running segment and the
retained result of the last finished one. ``start`` begins a segment's task and answers
``started`` with the worker's own start wait; it never awaits the segment's body, because the
worker channel serves one frame at a time. ``poll`` answers ``running`` or the retained
``finished``; the result is retained until the group starts another segment. A stale or
out-of-order call is answered with a ``refused`` result rather than an exception, because an
op exception is ``OpFailed`` and retires the worker. A step's exception is captured as
``finished`` with ``ok`` false.

Every reply is a JSON object whose ``*_ms`` fields are whole integers, as the Rust driver
reads them with ``as_u64``.
"""

from __future__ import annotations

import asyncio
import time
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass, field

from gobby.worker.periodic.schedule import FirstRun, PlanSegment, first_run_ms, segment_plan
from gobby.worker.protocol import MAX_MESSAGE_CHARS

# A step's error is capped as every worker message is.
ERROR_CAP = MAX_MESSAGE_CHARS

Clock = Callable[[], float]
Reply = dict[str, object]

TIMED_OUT = "segment exceeded its iteration deadline"

# An attempt's generation and seq are the driver's u64 values: at most 20 decimal digits.
MAX_DECIMAL_DIGITS = 20


@dataclass(frozen=True, slots=True)
class StepContext:
    """What one step body sees: its group, its attempt and the attempt's config capture.

    ``stopping`` reads True once the runner is closing. A step that catches a cancellation
    reads it to tell a worker stop, which records nothing, from the iteration deadline.
    """

    group: str
    attempt: str
    capture: object
    stopping: Callable[[], bool]


StepBody = Callable[[StepContext], Awaitable[None]]


@dataclass(frozen=True, slots=True)
class StepDef:
    """One loop step.

    ``skip_rest_on_error`` makes the step's failure skip the later steps that share its
    ``error_scope`` in the same iteration, as the legacy loop's try block around them did.
    """

    name: str
    body: StepBody
    skip_rest_on_error: bool = False
    error_scope: str = "pass"


@dataclass(frozen=True, slots=True)
class GroupDef:
    """One periodic group: its ordered steps, first-run rule and per-attempt config capture.

    ``capture`` runs once per attempt, at the start of its first segment. ``next_delay_ms``
    reads the sleep after an iteration from that capture.
    """

    name: str
    steps: tuple[StepDef, ...]
    first_run: FirstRun
    capture: Callable[[], Awaitable[object]]
    next_delay_ms: Callable[[object], int]


def refused(reason: str) -> Reply:
    """A call the runner does not serve. The driver disables the group with ``reason``."""
    return {"status": "refused", "reason": reason}


RUNNING: Reply = {"status": "running"}


@dataclass(slots=True)
class _Group:
    """One group's attempt state for this generation."""

    definition: GroupDef
    plan: tuple[PlanSegment, ...]
    seq: int = 0
    attempt: str | None = None
    next: int | None = None
    running: int | None = None
    retained: tuple[int, Reply] | None = None
    task: asyncio.Task[None] | None = None
    captured: bool = False
    capture: object = None
    steps: dict[str, StepDef] = field(default_factory=dict)
    failed_scopes: set[str] = field(default_factory=set)

    def python_from(self, index: int) -> int | None:
        """The first Python segment at or after ``index``."""
        for segment in self.plan[index:]:
            if segment.kind == "python":
                return segment.segment
        return None

    def begin_attempt(self, attempt: str, seq: int) -> None:
        self.seq = seq
        self.attempt = attempt
        self.next = self.python_from(0)
        self.retained = None
        self.captured = False
        self.capture = None
        self.failed_scopes = set()

    def skips(self, name: str) -> bool:
        """Whether step ``name`` is in a scope a failure of this attempt has ended."""
        return self.steps[name].error_scope in self.failed_scopes

    def nothing_left(self, segment: int, after: int) -> bool:
        """Whether every step after the ``after``-th of ``segment`` is in an ended scope."""
        later = [*self.plan[segment].steps[after + 1 :]]
        for planned in self.plan[segment + 1 :]:
            later.extend(planned.steps)
        return all(self.skips(name) for name in later)


def _decimal(text: str) -> int | None:
    """``text`` as a canonical ASCII decimal: no sign, no leading zero, no other digit set,
    and at most ``MAX_DECIMAL_DIGITS`` digits, so ``int`` never meets its digit limit."""
    if len(text) > MAX_DECIMAL_DIGITS:
        return None
    if not text.isascii() or not text.isdigit() or (len(text) > 1 and text[0] == "0"):
        return None
    return int(text)


def _parse_attempt(attempt: str) -> tuple[int, str, int] | None:
    """``<generation>:<group>:<seq>``, or ``None`` when it is not of that form."""
    generation_text, _, rest = attempt.partition(":")
    group, separator, seq_text = rest.rpartition(":")
    generation, seq = _decimal(generation_text), _decimal(seq_text)
    if not separator or generation is None or seq is None:
        return None
    return generation, group, seq


def _ms(seconds: float) -> int:
    return max(0, round(seconds * 1000))


def _message(exc: BaseException) -> str:
    return str(exc) or type(exc).__name__


class AttemptRunner:
    """The attempt state of every group for one worker generation."""

    def __init__(
        self,
        generation: int,
        groups: Sequence[GroupDef],
        *,
        clock: Clock = time.monotonic,
    ) -> None:
        names = [definition.name for definition in groups]
        if len(set(names)) != len(names):
            raise ValueError(f"duplicate periodic group names: {names}")
        for definition in groups:
            step_names = [step.name for step in definition.steps]
            if not step_names or len(set(step_names)) != len(step_names):
                raise ValueError(f"group {definition.name!r} needs unique steps: {step_names}")
        self.generation = generation
        self._groups = tuple(groups)
        self._clock = clock
        self._states: dict[str, _Group] | None = None
        self._closing = False

    def schedule(self, bound_natives: Sequence[str]) -> Reply:
        """Each group's first run and segment plan for this generation."""
        states: dict[str, _Group] = {}
        wire: list[object] = []
        for definition in self._groups:
            plan = segment_plan([step.name for step in definition.steps], set(bound_natives))
            state = _Group(
                definition=definition,
                plan=plan,
                steps={step.name: step for step in definition.steps},
            )
            state.next = state.python_from(0)
            states[definition.name] = state
            wire.append(
                {
                    "group": definition.name,
                    "first_run_ms": first_run_ms(definition.first_run),
                    "segments": [segment.to_json() for segment in plan],
                }
            )
        self._states = states
        return {"groups": wire}

    def _current(self, group: str, attempt: str) -> _Group | Reply:
        """The group's state when ``attempt`` is its current attempt, else the refusal."""
        if self._states is None:
            return refused("not_scheduled")
        state = self._states.get(group)
        if state is None:
            return refused("unknown_group")
        if state.attempt != attempt:
            return refused("stale_attempt")
        return state

    async def start(
        self,
        group: str,
        attempt: str,
        segment: int,
        deadline_ms: int | None,
        skip_scopes: Sequence[str] = (),
    ) -> Reply:
        """Start ``segment`` of ``attempt`` under the remaining budget ``deadline_ms``.

        ``skip_scopes`` names the scopes a failed native segment of this attempt ended; the
        segment skips their steps, as it skips those of its own attempt's failed steps.
        """
        received = self._clock()
        if self._states is None:
            return refused("not_scheduled")
        state = self._states.get(group)
        if state is None:
            return refused("unknown_group")
        parsed = _parse_attempt(attempt)
        if parsed is None or parsed[0] != self.generation or parsed[1] != group:
            return refused("stale_attempt")
        seq = parsed[2]
        if seq < state.seq:
            return refused("stale_attempt")
        if state.attempt is None or seq > state.seq:
            # A group's first attempt begins at any seq, 0 included.
            if state.running is not None:
                return refused("out_of_order")
            state.begin_attempt(attempt, seq)
        if segment == state.running:
            return dict(RUNNING)
        if state.retained is not None and state.retained[0] == segment:
            return state.retained[1]
        if state.running is not None or segment != state.next:
            return refused("out_of_order")
        state.retained = None
        state.running = segment
        state.next = state.python_from(segment + 1)
        state.failed_scopes.update(skip_scopes)
        began: asyncio.Future[Reply] = asyncio.get_running_loop().create_future()
        state.task = asyncio.create_task(
            self._run(state, segment, received, deadline_ms, began),
            name=f"periodic:{group}:{segment}",
        )
        return await began

    def poll(self, group: str, attempt: str, segment: int) -> Reply:
        """The state of ``segment`` of ``attempt``: running, or its retained result."""
        state = self._current(group, attempt)
        if not isinstance(state, _Group):
            return state
        if segment == state.running:
            return dict(RUNNING)
        if state.retained is not None and state.retained[0] == segment:
            return state.retained[1]
        return refused("stale_segment")

    async def close(self) -> None:
        """Cancel every running segment task and wait for it to end.

        The cancellation is a stop, not a timeout: a cancelled segment retains no result, and
        its steps read ``stopping`` as True, as the loop's own stop records no tick.
        """
        self._closing = True
        if self._states is None:
            return
        tasks = [state.task for state in self._states.values() if state.task is not None]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)

    async def _run(
        self,
        state: _Group,
        segment: int,
        received: float,
        deadline_ms: int | None,
        began: asyncio.Future[Reply],
    ) -> None:
        """One segment's task: the start wait, the budget, the capture and the steps."""
        begun = self._clock()
        start_wait_ms = _ms(begun - received)
        try:
            budget_ms = None if deadline_ms is None else deadline_ms - start_wait_ms
            if budget_ms is not None and budget_ms <= 0:
                # The wait used the whole budget: the segment times out without running.
                reply = self._finished(state, segment, begun, TIMED_OUT, True, True)
                self._retain(state, segment, reply)
                began.set_result(reply)
                return
            began.set_result({"status": "started", "start_wait_ms": start_wait_ms})
            timeout = None if budget_ms is None else budget_ms / 1000
            try:
                errors, skip_rest = await asyncio.wait_for(self._steps(state, segment), timeout)
            except TimeoutError:
                reply = self._finished(state, segment, begun, TIMED_OUT, True, True)
            else:
                error = "; ".join(errors) if errors else None
                reply = self._finished(state, segment, begun, error, skip_rest, False)
            self._retain(state, segment, reply)
        finally:
            if not began.done():
                began.cancel()
            state.task = None

    async def _steps(self, state: _Group, segment: int) -> tuple[list[str], bool]:
        """Run the segment's steps in order: each failure's message, and whether to skip.

        A step in an ended scope is skipped. The second value is true when a failure leaves
        no later step of the iteration to run.
        """
        definition = state.definition
        if not state.captured:
            try:
                state.capture = await definition.capture()
            except Exception as exc:
                # The iteration has no config, so none of its steps can run.
                return [_message(exc)], True
            state.captured = True
        context = StepContext(
            group=definition.name,
            attempt=state.attempt or "",
            capture=state.capture,
            stopping=self._is_closing,
        )
        errors: list[str] = []
        for index, name in enumerate(state.plan[segment].steps):
            if state.skips(name):
                continue
            step = state.steps[name]
            try:
                await step.body(context)
            except Exception as exc:
                errors.append(_message(exc))
                if step.skip_rest_on_error:
                    state.failed_scopes.add(step.error_scope)
                    if state.nothing_left(segment, index):
                        return errors, True
        return errors, False

    def _is_closing(self) -> bool:
        return self._closing

    def _finished(
        self,
        state: _Group,
        segment: int,
        begun: float,
        error: str | None,
        skip_rest: bool,
        timed_out: bool,
    ) -> Reply:
        next_delay_ms: int | None = None
        if state.captured:
            try:
                next_delay_ms = round(state.definition.next_delay_ms(state.capture))
            except Exception as exc:
                error = _message(exc) if error is None else f"{error}; {_message(exc)}"
        return {
            "status": "finished",
            "segment": segment,
            "ok": error is None,
            "error": None if error is None else error[:ERROR_CAP],
            "elapsed_ms": _ms(self._clock() - begun),
            "next_delay_ms": next_delay_ms,
            "skip_rest": skip_rest,
            "timed_out": timed_out,
        }

    @staticmethod
    def _retain(state: _Group, segment: int, reply: Reply) -> None:
        state.running = None
        state.retained = (segment, reply)


class _Current:
    """The runner of this worker process's generation, built by ``periodic.schedule``."""

    runner: AttemptRunner | None = None


_CURRENT = _Current()


async def close_current() -> None:
    """Close and forget the current generation's runner."""
    runner, _CURRENT.runner = _CURRENT.runner, None
    if runner is not None:
        await runner.close()


async def periodic_schedule(*, generation: int, bound_natives: tuple[str, ...]) -> Reply:
    """The ``periodic.schedule`` op: build this generation's runner and return its plans."""
    # Imported here: the group modules import this module for its step types.
    from gobby.worker.gate import current_owner
    from gobby.worker.periodic import steps

    await close_current()
    runner = AttemptRunner(generation, steps.build_groups(current_owner()))
    reply = runner.schedule(bound_natives)
    _CURRENT.runner = runner
    return reply


async def periodic_start(
    *,
    group: str,
    attempt: str,
    segment: int,
    deadline_ms: int | None,
    skip_scopes: tuple[str, ...] = (),
) -> Reply:
    """The ``periodic.start`` op on the current generation's runner."""
    runner = _CURRENT.runner
    if runner is None:
        return refused("not_scheduled")
    return await runner.start(group, attempt, segment, deadline_ms, skip_scopes)


async def periodic_poll(*, group: str, attempt: str, segment: int) -> Reply:
    """The ``periodic.poll`` op on the current generation's runner."""
    runner = _CURRENT.runner
    if runner is None:
        return refused("not_scheduled")
    return runner.poll(group, attempt, segment)
