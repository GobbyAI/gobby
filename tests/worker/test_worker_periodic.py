"""Worker side of the periodic driver: ``periodic.schedule``, ``start`` and ``poll``.

The ``AttemptRunner`` is driven directly with synthetic groups and a fake monotonic clock, so
no test sleeps for a cadence. Its start wait is made by a callback that the event loop runs
before the segment's task begins, which is how a busy worker loop delays a segment in
production. One test checks that the three ops are allow-listed with their parameter
decoders, and one goes through ``WorkerFacade.handle`` to pin that a refusal and a body
failure both come back as results, not as ``op_failed``.

Wire shapes are the ones the Rust driver parses (``crates/gdaemon/src/periodic/driver.rs``
``parse_reply``, whose ``started``, ``running``, ``finished`` and ``refused`` arms cover every
reply here, and ``admission.rs`` ``parse_schedule``): every ``*_ms`` is a whole integer.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
from collections.abc import AsyncIterator, Awaitable, Mapping, Sequence
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, Mock

import pytest

from gobby.providers.capabilities.refresh import CapabilityRefreshCoordinator
from gobby.worker.decode import Int, Optional, Str, StrArray
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.periodic import agents, families, maintenance, steps
from gobby.worker.periodic.runtime import (
    ERROR_CAP,
    AttemptRunner,
    GroupDef,
    Reply,
    StepContext,
    StepDef,
)
from gobby.worker.periodic.schedule import (
    FirstRun,
    FixedDelay,
    Immediate,
    PlanSegment,
    StartupOffset,
    first_run_ms,
    segment_plan,
)
from gobby.worker.phase_ids import InitPhase

GENERATION = 7
NEXT_DELAY_MS = 60_000
CREDENTIAL = "periodic-credential"
ALPHA = "synthetic-alpha"
BETA = "synthetic-beta"
GAMMA = "synthetic-gamma"
SETTLE_TURNS = 200
# A bound on the wait for wait_for to cancel a held step, so a broken runner fails, not hangs.
CANCEL_BOUND_SECONDS = 5


class FakeClock:
    """A monotonic clock that moves only when a test advances it."""

    def __init__(self) -> None:
        self.now = 100.0

    def __call__(self) -> float:
        return self.now

    def advance(self, seconds: float) -> None:
        self.now += seconds


class Effects:
    """What the synthetic steps and config captures did, in order."""

    def __init__(self) -> None:
        self.calls: list[str] = []
        self.captures = 0
        self.seen: list[object] = []
        self.cancelled = asyncio.Event()
        # What ``stopping`` read when a held step was cancelled, once per cancellation.
        self.stopping_at_cancel: list[bool] = []


def step(
    effects: Effects,
    name: str,
    *,
    fail: str | None = None,
    skip_rest_on_error: bool = False,
    scope: str = "pass",
    hold: asyncio.Event | None = None,
    clock: FakeClock | None = None,
    takes: float = 0.0,
) -> StepDef:
    """A synthetic step that records its call, then optionally waits, takes time or raises."""

    async def body(context: StepContext) -> None:
        effects.calls.append(name)
        effects.seen.append(context.capture)
        if hold is not None:
            try:
                await hold.wait()
            except asyncio.CancelledError:
                effects.stopping_at_cancel.append(context.stopping())
                effects.cancelled.set()
                raise
        if clock is not None:
            clock.advance(takes)
        if fail is not None:
            raise RuntimeError(fail)

    return StepDef(name=name, body=body, skip_rest_on_error=skip_rest_on_error, error_scope=scope)


def group(
    effects: Effects,
    name: str,
    group_steps: Sequence[StepDef],
    *,
    first_run: FirstRun | None = None,
) -> GroupDef:
    """A synthetic group whose config capture is counted and carries the next delay."""

    async def capture() -> object:
        effects.captures += 1
        return {"capture": effects.captures, "delay_ms": NEXT_DELAY_MS}

    def next_delay_ms(captured: object) -> int:
        assert isinstance(captured, dict)
        delay: int = captured["delay_ms"]
        return delay

    return GroupDef(
        name=name,
        steps=tuple(group_steps),
        first_run=Immediate() if first_run is None else first_run,
        capture=capture,
        next_delay_ms=next_delay_ms,
    )


def attempt(name: str, seq: int, *, generation: int = GENERATION) -> str:
    return f"{generation}:{name}:{seq}"


def finished(
    segment: int,
    *,
    ok: bool = True,
    error: str | None = None,
    elapsed_ms: int = 0,
    skip_rest: bool = False,
    timed_out: bool = False,
    next_delay_ms: int = NEXT_DELAY_MS,
) -> Reply:
    return {
        "status": "finished",
        "segment": segment,
        "ok": ok,
        "error": error,
        "elapsed_ms": elapsed_ms,
        "next_delay_ms": next_delay_ms,
        "skip_rest": skip_rest,
        "timed_out": timed_out,
    }


def refused(reason: str) -> Reply:
    return {"status": "refused", "reason": reason}


@pytest.fixture
async def runners() -> AsyncIterator[list[AttemptRunner]]:
    """Every runner a test builds; each is closed at teardown, so no segment task leaks."""
    made: list[AttemptRunner] = []
    yield made
    for runner in made:
        await runner.close()


def build(made: list[AttemptRunner], groups: Sequence[GroupDef], clock: FakeClock) -> AttemptRunner:
    runner = AttemptRunner(GENERATION, groups, clock=clock)
    made.append(runner)
    return runner


async def settle(runner: AttemptRunner, name: str, attempt_id: str, segment: int) -> Reply:
    """Poll until the segment is no longer running, yielding to its task between polls."""
    reply = runner.poll(name, attempt_id, segment)
    for _ in range(SETTLE_TURNS):
        if reply.get("status") != "running":
            return reply
        await asyncio.sleep(0)
        reply = runner.poll(name, attempt_id, segment)
    return reply


async def start_after_wait(
    runner: AttemptRunner,
    clock: FakeClock,
    wait: float,
    name: str,
    attempt_id: str,
    segment: int,
    deadline_ms: int | None,
) -> Reply:
    """Start a segment whose task the busy loop delays by ``wait`` seconds.

    The callback is queued before ``start`` creates the segment's task, so the loop runs it,
    and moves the clock, before that task's first step.
    """
    asyncio.get_running_loop().call_soon(clock.advance, wait)
    return await runner.start(name, attempt_id, segment, deadline_ms)


# periodic.schedule


def test_first_run_rules_follow_each_python_loop() -> None:
    digest = hashlib.blake2s(GAMMA.encode(), digest_size=4).digest()
    offset_ms = (1 + int.from_bytes(digest) % 300) * 1000
    rules: list[tuple[FirstRun, int]] = [
        (Immediate(), 0),
        (FixedDelay(delay_ms=5_000), 5_000),
        (StartupOffset(name=GAMMA), offset_ms),
        (StartupOffset(name=GAMMA, window_seconds=0), 0),
    ]
    assert [first_run_ms(rule) for rule, _ in rules] == [expected for _, expected in rules]
    assert all(type(first_run_ms(rule)) is int for rule, _ in rules)


def test_segment_plan_splits_at_each_bound_native() -> None:
    names = ("a", "b", "c", "d", "e")
    assert segment_plan(names, {"b", "c"}) == (
        PlanSegment(segment=0, kind="python", steps=("a",)),
        PlanSegment(segment=1, kind="native", steps=("b",)),
        PlanSegment(segment=2, kind="native", steps=("c",)),
        PlanSegment(segment=3, kind="python", steps=("d", "e")),
    )
    assert segment_plan(names, {"a", "unrelated"}) == (
        PlanSegment(segment=0, kind="native", steps=("a",)),
        PlanSegment(segment=1, kind="python", steps=("b", "c", "d", "e")),
    )
    assert segment_plan(names, ()) == (PlanSegment(segment=0, kind="python", steps=names),)


async def test_schedule_returns_each_group_plan_given_bound_natives(
    runners: list[AttemptRunner],
) -> None:
    effects = Effects()
    groups = [
        group(effects, ALPHA, [step(effects, "a1"), step(effects, "a2"), step(effects, "a3")]),
        group(effects, BETA, [step(effects, "b1")], first_run=FixedDelay(delay_ms=5_000)),
    ]
    runner = build(runners, groups, FakeClock())

    reply = runner.schedule(["a2"])

    assert reply == {
        "groups": [
            {
                "group": ALPHA,
                "first_run_ms": 0,
                "segments": [
                    {"segment": 0, "kind": "python"},
                    {"segment": 1, "kind": "native", "step": "a2"},
                    {"segment": 2, "kind": "python"},
                ],
            },
            {
                "group": BETA,
                "first_run_ms": 5_000,
                "segments": [{"segment": 0, "kind": "python"}],
            },
        ]
    }
    assert effects.calls == []
    assert effects.captures == 0


async def _record_selection_case(
    runners: list[AttemptRunner],
    groups: Sequence[GroupDef],
    clock: FakeClock,
    bound: list[str],
    attempts: Sequence[tuple[str, int, int]],
) -> Reply:
    runner = build(runners, groups, clock)
    schedule = {
        "request": {"generation": GENERATION, "bound_natives": bound},
        "reply": runner.schedule(bound),
    }
    rows = {
        definition.name: {
            "first_run_ms": first_run_ms(definition.first_run),
            "partition": [
                {**segment.to_json(), "steps": list(segment.steps)}
                for segment in segment_plan([step.name for step in definition.steps], bound)
            ],
        }
        for definition in groups
    }
    calls = []
    for name, seq, segment in attempts:
        attempt_id = attempt(name, seq)
        request = {"group": name, "attempt": attempt_id, "segment": segment}
        start_request = {**request, "deadline_ms": None, "skip_scopes": []}
        start = await start_after_wait(runner, clock, 0.125, name, attempt_id, segment, None)
        result = await settle(runner, name, attempt_id, segment)
        calls.append(
            {
                "start": {"request": start_request, "reply": start},
                "poll": {"request": request, "reply": result},
            }
        )
    return {"schedule": schedule, "rows": rows, "calls": calls}


async def record_native_selection_vectors(runners: list[AttemptRunner]) -> Reply:
    """Record the worker boundary with fake owners and a fixed monotonic clock per case."""
    effects = Effects()
    clock = FakeClock()
    mixed = group(
        effects,
        ALPHA,
        [
            step(effects, "a1", clock=clock, takes=0.25),
            step(effects, "a2"),
            step(effects, "a3", fail="synthetic step failed", skip_rest_on_error=True),
        ],
    )
    sole = group(effects, BETA, [step(effects, "b1")], first_run=FixedDelay(delay_ms=5_000))

    manager = SimpleNamespace(
        reconcile_stores=AsyncMock(
            side_effect=[
                {},
                RuntimeError("synthetic memory failure"),
                {"qdrant": {"error": "offline"}},
            ]
        )
    )
    memory_owner = SimpleNamespace(
        bootstrap_config=SimpleNamespace(run_mode=lambda: "hub"),
        database=Mock(),
        memory_manager=manager,
        config_runtime=SimpleNamespace(capture=lambda: SimpleNamespace(services={})),
    )
    memory = next(row for row in maintenance.groups(memory_owner) if row.name == "memory-reconcile")

    (monitor,) = agents.groups(SimpleNamespace(agent_lifecycle_monitor=AsyncMock()))
    # Keep the worker declaration's order and timing, replacing the monitor bodies with probes.
    monitor = replace(
        monitor,
        steps=tuple(replace(row, body=step(effects, row.name).body) for row in monitor.steps),
    )
    monitor_natives = [row.name for row in monitor.steps[:2]]

    refresh_config = SimpleNamespace(provider_capabilities=SimpleNamespace(refresh_enabled=False))
    refresh_snapshot = SimpleNamespace(snapshot=SimpleNamespace(active=refresh_config))
    refresh_owner = SimpleNamespace(
        config_runtime=SimpleNamespace(capture=lambda: refresh_snapshot),
        http_server=SimpleNamespace(
            services=SimpleNamespace(
                provider_capability_service=Mock(spec=CapabilityRefreshCoordinator)
            )
        ),
    )

    return {
        "version": 1,
        "vectors": {
            "empty_bound": await _record_selection_case(
                runners, [sole], FakeClock(), [], [(BETA, 1, 0)]
            ),
            "sole_split": await _record_selection_case(
                runners, [sole], FakeClock(), ["b1"], [(BETA, 1, 0)]
            ),
            "mixed_split": await _record_selection_case(
                runners, [mixed, sole], clock, ["a2"], [(ALPHA, 1, 0), (ALPHA, 1, 2)]
            ),
            "memory_offset": await _record_selection_case(
                runners, [memory], FakeClock(), [], [(memory.name, seq, 0) for seq in (1, 2, 3)]
            ),
            "agent_monitor_order": await _record_selection_case(
                runners, [monitor], FakeClock(), monitor_natives, [(monitor.name, 1, 2)]
            ),
            "disabled_omitted_row": await _record_selection_case(
                runners,
                families.groups(refresh_owner),
                FakeClock(),
                [families.CAPABILITY_REFRESH],
                [(families.CAPABILITY_REFRESH, 1, 0)],
            ),
        },
    }


async def test_recorded_native_selection_vectors_match_worker(runners: list[AttemptRunner]) -> None:
    path = Path(__file__).resolve().parents[1] / "contracts/periodic/cases/native_selection.json"
    expected = json.loads(path.read_text(encoding="utf-8"))
    assert await record_native_selection_vectors(runners) == expected


# periodic.start and periodic.poll


async def test_start_answers_started_without_awaiting_the_body(
    runners: list[AttemptRunner],
) -> None:
    effects, clock, hold = Effects(), FakeClock(), asyncio.Event()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1", hold=hold)])], clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    started = await runner.start(ALPHA, first, 0, None)
    await asyncio.sleep(0)

    assert started == {"status": "started", "start_wait_ms": 0}
    assert runner.poll(ALPHA, first, 0) == {"status": "running"}
    hold.set()
    assert await settle(runner, ALPHA, first, 0) == finished(0)
    assert effects.calls == ["a1"]


async def test_finished_reports_elapsed_from_the_segment_start(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(
        runners, [group(effects, ALPHA, [step(effects, "a1", clock=clock, takes=2.5)])], clock
    )
    runner.schedule([])
    first = attempt(ALPHA, 1)

    await start_after_wait(runner, clock, 1.0, ALPHA, first, 0, None)
    reply = await settle(runner, ALPHA, first, 0)

    assert reply == finished(0, elapsed_ms=2_500)
    assert type(reply["elapsed_ms"]) is int
    assert type(reply["next_delay_ms"]) is int


async def test_started_reports_the_start_wait(runners: list[AttemptRunner]) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])

    started = await start_after_wait(runner, clock, 4.0, ALPHA, attempt(ALPHA, 1), 0, None)

    assert started == {"status": "started", "start_wait_ms": 4_000}
    assert type(started["start_wait_ms"]) is int


async def test_wait_for_gets_the_deadline_less_the_start_wait(
    runners: list[AttemptRunner], monkeypatch: pytest.MonkeyPatch
) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])
    timeouts: list[float | None] = []
    real_wait_for = asyncio.wait_for

    async def spy(awaitable: Awaitable[Any], timeout: float | None) -> Any:
        timeouts.append(timeout)
        return await real_wait_for(awaitable, timeout)

    monkeypatch.setattr(asyncio, "wait_for", spy)
    first = attempt(ALPHA, 1)

    started = await start_after_wait(runner, clock, 4.0, ALPHA, first, 0, 10_000)
    reply = await settle(runner, ALPHA, first, 0)

    assert started == {"status": "started", "start_wait_ms": 4_000}
    assert reply == finished(0)
    assert timeouts == [pytest.approx(6.0)]


async def test_start_wait_at_the_deadline_times_out_without_running(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    reply = await start_after_wait(runner, clock, 10.0, ALPHA, first, 0, 10_000)

    timed_out = finished(0, ok=False, skip_rest=True, timed_out=True)
    assert {
        key: reply.get(key) for key in ("status", "segment", "ok", "skip_rest", "timed_out")
    } == {key: timed_out[key] for key in ("status", "segment", "ok", "skip_rest", "timed_out")}
    assert runner.poll(ALPHA, first, 0) == reply
    assert effects.calls == []


async def test_segment_over_its_budget_times_out_and_skips_the_rest(
    runners: list[AttemptRunner],
) -> None:
    effects, clock, never = Effects(), FakeClock(), asyncio.Event()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1", hold=never)])], clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    started = await runner.start(ALPHA, first, 0, 20)
    assert started == {"status": "started", "start_wait_ms": 0}
    async with asyncio.timeout(CANCEL_BOUND_SECONDS):
        await effects.cancelled.wait()
    reply = await settle(runner, ALPHA, first, 0)

    assert {key: reply.get(key) for key in ("status", "ok", "skip_rest", "timed_out")} == {
        "status": "finished",
        "ok": False,
        "skip_rest": True,
        "timed_out": True,
    }
    assert effects.calls == ["a1"]
    assert effects.stopping_at_cancel == [False]


async def test_a_segment_cancelled_by_close_is_a_stop_not_a_timeout(
    runners: list[AttemptRunner],
) -> None:
    effects, clock, never = Effects(), FakeClock(), asyncio.Event()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1", hold=never)])], clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    started = await runner.start(ALPHA, first, 0, 120_000)
    async with asyncio.timeout(CANCEL_BOUND_SECONDS):
        await runner.close()

    assert started == {"status": "started", "start_wait_ms": 0}
    assert effects.calls == ["a1"]
    assert effects.stopping_at_cancel == [True]
    # Closed mid-run, the segment retains no finished reply, timed out or otherwise.
    assert runner.poll(ALPHA, first, 0) == {"status": "running"}


async def test_stale_attempt_is_refused(runners: list[AttemptRunner]) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])
    second = attempt(ALPHA, 2)
    assert await runner.start(ALPHA, second, 0, None) == {"status": "started", "start_wait_ms": 0}
    await settle(runner, ALPHA, second, 0)

    assert await runner.start(ALPHA, attempt(ALPHA, 1), 0, None) == refused("stale_attempt")
    old_generation = attempt(ALPHA, 3, generation=GENERATION - 1)
    assert await runner.start(ALPHA, old_generation, 0, None) == refused("stale_attempt")
    assert runner.poll(ALPHA, attempt(ALPHA, 1), 0) == refused("stale_attempt")
    assert effects.calls == ["a1"]


@pytest.mark.parametrize(
    "malformed",
    [
        f"{GENERATION}:{ALPHA}:²",
        f"٧:{ALPHA}:1",
        f"{GENERATION}:{ALPHA}:١",
        f"{GENERATION}:{ALPHA}:01",
        f"{GENERATION}:{ALPHA}:+1",
        f"{GENERATION}:{ALPHA}:",
        f"{'9' * 5000}:{ALPHA}:1",
        f"{GENERATION}:{ALPHA}:{'9' * 5000}",
        f"{GENERATION}:{ALPHA}:{'1' * 21}",
    ],
)
async def test_a_malformed_attempt_id_is_refused(
    runners: list[AttemptRunner], malformed: str
) -> None:
    """Only ``<ASCII decimal>:<group>:<ASCII decimal>`` with no leading zero and at most 20
    digits in each number is an attempt."""
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])

    assert await runner.start(ALPHA, malformed, 0, None) == refused("stale_attempt")
    assert runner.poll(ALPHA, malformed, 0) == refused("stale_attempt")
    assert effects.calls == []


async def test_a_first_attempt_at_seq_zero_starts_and_polls(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])
    zeroth = attempt(ALPHA, 0)

    assert await runner.start(ALPHA, zeroth, 0, None) == {"status": "started", "start_wait_ms": 0}
    assert await settle(runner, ALPHA, zeroth, 0) == finished(0)
    assert effects.calls == ["a1"]
    assert effects.captures == 1


async def test_out_of_order_start_is_refused(runners: list[AttemptRunner]) -> None:
    effects, clock = Effects(), FakeClock()
    groups = [
        group(effects, ALPHA, [step(effects, "a1"), step(effects, "a2"), step(effects, "a3")])
    ]
    runner = build(runners, groups, clock)
    runner.schedule(["a2"])
    first = attempt(ALPHA, 1)

    assert await runner.start(ALPHA, first, 2, None) == refused("out_of_order")
    assert await runner.start(ALPHA, first, 0, None) == {"status": "started", "start_wait_ms": 0}
    assert await settle(runner, ALPHA, first, 0) == finished(0)
    assert await runner.start(ALPHA, first, 1, None) == refused("out_of_order")
    assert effects.calls == ["a1"]


async def test_repeated_start_of_a_running_segment_does_not_rerun(
    runners: list[AttemptRunner],
) -> None:
    effects, clock, hold = Effects(), FakeClock(), asyncio.Event()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1", hold=hold)])], clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    assert await runner.start(ALPHA, first, 0, None) == {"status": "started", "start_wait_ms": 0}
    await asyncio.sleep(0)
    assert await runner.start(ALPHA, first, 0, None) == {"status": "running"}
    hold.set()
    assert await settle(runner, ALPHA, first, 0) == finished(0)
    assert effects.calls == ["a1"]


async def test_repeated_start_of_a_completed_segment_returns_the_retained_result(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)
    await runner.start(ALPHA, first, 0, None)
    result = await settle(runner, ALPHA, first, 0)

    assert result == finished(0)
    assert await runner.start(ALPHA, first, 0, None) == result
    assert runner.poll(ALPHA, first, 0) == result
    assert runner.poll(ALPHA, first, 0) == result
    assert effects.calls == ["a1"]


async def test_poll_of_a_previous_segment_is_refused(runners: list[AttemptRunner]) -> None:
    """A result is retained only until the group starts another segment, in any attempt.

    Once segment 2 starts, segment 0's result is no longer retained, so a poll of segment 0 or
    of the native segment 1 is a poll of a previous segment and is refused.
    """
    effects, clock, hold = Effects(), FakeClock(), asyncio.Event()
    groups = [
        group(
            effects,
            ALPHA,
            [step(effects, "a1"), step(effects, "a2"), step(effects, "a3", hold=hold)],
        )
    ]
    runner = build(runners, groups, clock)
    runner.schedule(["a2"])
    first = attempt(ALPHA, 1)
    await runner.start(ALPHA, first, 0, None)
    assert await settle(runner, ALPHA, first, 0) == finished(0)

    assert await runner.start(ALPHA, first, 2, None) == {"status": "started", "start_wait_ms": 0}

    assert runner.poll(ALPHA, first, 0) == refused("stale_segment")
    assert runner.poll(ALPHA, first, 1) == refused("stale_segment")
    hold.set()
    assert await settle(runner, ALPHA, first, 2) == finished(2)


async def test_a_new_attempt_clears_the_retained_result_and_starts_at_segment_zero(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    runner = build(runners, [group(effects, ALPHA, [step(effects, "a1")])], clock)
    runner.schedule([])
    first, second = attempt(ALPHA, 1), attempt(ALPHA, 2)
    await runner.start(ALPHA, first, 0, None)
    assert await settle(runner, ALPHA, first, 0) == finished(0)

    assert await runner.start(ALPHA, second, 0, None) == {"status": "started", "start_wait_ms": 0}
    assert await settle(runner, ALPHA, second, 0) == finished(0)
    assert runner.poll(ALPHA, first, 0) == refused("stale_attempt")
    assert effects.calls == ["a1", "a1"]
    assert effects.captures == 2


async def test_one_config_capture_serves_every_segment_of_an_attempt(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    groups = [
        group(effects, ALPHA, [step(effects, "a1"), step(effects, "a2"), step(effects, "a3")])
    ]
    runner = build(runners, groups, clock)
    runner.schedule(["a2"])
    first = attempt(ALPHA, 1)

    await runner.start(ALPHA, first, 0, None)
    head = await settle(runner, ALPHA, first, 0)
    await runner.start(ALPHA, first, 2, None)
    tail = await settle(runner, ALPHA, first, 2)

    assert (head, tail) == (finished(0), finished(2))
    assert effects.calls == ["a1", "a3"]
    assert effects.captures == 1
    assert effects.seen == [{"capture": 1, "delay_ms": NEXT_DELAY_MS}] * 2
    assert effects.seen[0] is effects.seen[1]


async def test_step_exception_is_captured_and_capped(runners: list[AttemptRunner]) -> None:
    effects, clock = Effects(), FakeClock()
    message = "x" * (ERROR_CAP * 2)
    runner = build(
        runners,
        [group(effects, ALPHA, [step(effects, "a1", fail=message), step(effects, "a2")])],
        clock,
    )
    runner.schedule([])
    first = attempt(ALPHA, 1)

    await runner.start(ALPHA, first, 0, None)
    reply = await settle(runner, ALPHA, first, 0)

    assert {key: reply.get(key) for key in ("status", "ok", "skip_rest", "timed_out")} == {
        "status": "finished",
        "ok": False,
        "skip_rest": False,
        "timed_out": False,
    }
    error = reply.get("error")
    assert isinstance(error, str)
    assert len(error) == ERROR_CAP
    assert error.endswith("x")
    assert effects.calls == ["a1", "a2"]


async def test_a_failing_skip_rest_step_ends_the_iteration(runners: list[AttemptRunner]) -> None:
    effects, clock = Effects(), FakeClock()
    groups = [
        group(
            effects,
            ALPHA,
            [step(effects, "a1", fail="boom", skip_rest_on_error=True), step(effects, "a2")],
        )
    ]
    runner = build(runners, groups, clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    await runner.start(ALPHA, first, 0, None)
    reply = await settle(runner, ALPHA, first, 0)

    assert {key: reply.get(key) for key in ("status", "ok", "skip_rest")} == {
        "status": "finished",
        "ok": False,
        "skip_rest": True,
    }
    assert "boom" in str(reply.get("error"))
    assert effects.calls == ["a1"]


async def test_a_failing_skip_rest_step_ends_only_its_error_scope(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    groups = [
        group(
            effects,
            ALPHA,
            [
                step(effects, "a1", fail="boom", skip_rest_on_error=True, scope="one"),
                step(effects, "a2", scope="one"),
                step(effects, "b1", scope="two"),
            ],
        )
    ]
    runner = build(runners, groups, clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    await runner.start(ALPHA, first, 0, None)
    reply = await settle(runner, ALPHA, first, 0)

    assert {key: reply.get(key) for key in ("ok", "skip_rest")} == {"ok": False, "skip_rest": False}
    assert effects.calls == ["a1", "b1"]


async def test_a_start_skips_the_steps_of_scopes_already_failed(
    runners: list[AttemptRunner],
) -> None:
    effects, clock = Effects(), FakeClock()
    groups = [
        group(effects, ALPHA, [step(effects, "a1", scope="one"), step(effects, "b1", scope="two")])
    ]
    runner = build(runners, groups, clock)
    runner.schedule([])
    first = attempt(ALPHA, 1)

    await runner.start(ALPHA, first, 0, None, ("one",))
    reply = await settle(runner, ALPHA, first, 0)

    assert {key: reply.get(key) for key in ("ok", "skip_rest")} == {"ok": True, "skip_rest": False}
    assert effects.calls == ["b1"]

    # The next attempt starts with no failed scope.
    second = attempt(ALPHA, 2)
    await runner.start(ALPHA, second, 0, None)
    await settle(runner, ALPHA, second, 0)
    assert effects.calls == ["b1", "a1", "b1"]


# Through the facade


def envelope(command: str, body: object, operation: int) -> bytes:
    obj = {
        "protocol_version": 1,
        "generation": GENERATION,
        "operation_id": f"{GENERATION}:{operation}",
        "command": command,
        "body": body,
    }
    return json.dumps(obj, separators=(",", ":")).encode("utf-8")


class Wire:
    """A ready facade with the real op table, driven by bytes as the Rust client drives it."""

    def __init__(self, facade: WorkerFacade) -> None:
        self.facade = facade
        self.operation = 0

    async def send(self, command: str, body: object) -> dict[str, Any]:
        self.operation += 1
        raw = await self.facade.handle(envelope(command, body, self.operation))
        reply: dict[str, Any] = json.loads(raw)
        return reply

    async def invoke(self, op: str, params: Mapping[str, object]) -> dict[str, Any]:
        return await self.send("invoke", {"op": op, "params": dict(params)})


async def ready_wire() -> Wire:
    async def create() -> object:
        owner = object()
        for phase in InitPhase:
            async with phase_scope(phase, owner):
                pass
        return owner

    wire = Wire(WorkerFacade(credential=CREDENTIAL, ops=OPS, create=create))
    handshake = await wire.send("handshake", {"credential": CREDENTIAL})
    assert "result" in handshake, handshake
    for phase in InitPhase:
        reply = await wire.send("initialize", {"phase": phase.value})
        assert reply["result"]["status"] == "ready", reply
    return wire


def test_the_three_periodic_ops_are_allow_listed() -> None:
    declared = {
        name: {key: type(spec) for key, spec in OPS[name].params.items()}
        for name in ("periodic.schedule", "periodic.start", "periodic.poll")
        if name in OPS
    }
    assert declared == {
        "periodic.schedule": {"generation": Int, "bound_natives": StrArray},
        "periodic.start": {
            "group": Str,
            "attempt": Str,
            "segment": Int,
            "deadline_ms": Optional,
            "skip_scopes": StrArray,
        },
        "periodic.poll": {"group": Str, "attempt": Str, "segment": Int},
    }


async def test_refusals_and_body_failures_come_back_as_results_through_the_facade(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    effects = Effects()
    synthetic = (group(effects, ALPHA, [step(effects, "a1", fail="body failed")]),)
    monkeypatch.setattr(steps, "build_groups", lambda owner: synthetic)
    wire = await ready_wire()
    first = attempt(ALPHA, 1)

    schedule = await wire.invoke(
        "periodic.schedule", {"generation": GENERATION, "bound_natives": []}
    )
    start: dict[str, object] = {
        "group": ALPHA,
        "attempt": first,
        "deadline_ms": None,
        "skip_scopes": [],
    }
    out_of_order = await wire.invoke("periodic.start", {**start, "segment": 3})
    started = await wire.invoke("periodic.start", {**start, "segment": 0})
    poll = {"group": ALPHA, "attempt": first, "segment": 0}
    reply = await wire.invoke("periodic.poll", poll)
    for _ in range(SETTLE_TURNS):
        if reply.get("result", {}).get("status") != "running":
            break
        await asyncio.sleep(0)
        reply = await wire.invoke("periodic.poll", poll)

    assert schedule.get("result") == {
        "groups": [
            {"group": ALPHA, "first_run_ms": 0, "segments": [{"segment": 0, "kind": "python"}]}
        ]
    }
    assert out_of_order.get("result") == refused("out_of_order")
    started_result = started.get("result", {})
    assert started_result.get("status") == "started"
    assert type(started_result.get("start_wait_ms")) is int
    result = dict(reply.get("result", {}))
    assert type(result.pop("elapsed_ms", None)) is int
    expected = finished(0, ok=False, error="body failed")
    expected.pop("elapsed_ms")
    assert result == expected
    assert effects.calls == ["a1"]
