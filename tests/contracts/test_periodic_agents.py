"""The periodic monitor preserves the legacy loop's order and pass counter."""

import asyncio
import json
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from gobby import (
    runner_lifecycle_agents,
    runner_lifecycle_callbacks,
    runner_lifecycle_reconcile,
)
from gobby.worker.periodic import agents
from gobby.worker.periodic.runtime import AttemptRunner

ROOT = Path(__file__).resolve().parent / "periodic"
CASE = json.loads((ROOT / "cases" / "agents.json").read_text())
GROUP = CASE["group"]
NATIVE = CASE["native_step"]
CALLS = CASE["monitor_calls"]
SWEEP = "run_acknowledged_stale_sweeps"


@pytest.fixture
def monitor(monkeypatch: pytest.MonkeyPatch) -> tuple[SimpleNamespace, list[str]]:
    calls: list[str] = []

    def recorder(name: str) -> AsyncMock:
        async def record(*args: object, **kwargs: object) -> list[str]:
            calls.append(name)
            return []

        return AsyncMock(side_effect=record)

    monkeypatch.setattr(
        runner_lifecycle_reconcile, "_rotate_due_managed_credentials", recorder("rotate")
    )
    monkeypatch.setattr(runner_lifecycle_callbacks, "_tear_down_closed_teams", recorder("teardown"))
    monkeypatch.setattr(
        runner_lifecycle_agents, "_retry_parked_non_task_resumes", recorder("resume")
    )
    instance = SimpleNamespace(
        **{name: recorder(name) for name in [*CALLS, SWEEP]},
        # Only Python mode's init_subsystems sets this, and a worker never runs it.
        _non_task_resume_callback=None,
    )
    return SimpleNamespace(agent_lifecycle_monitor=instance), calls


def _runner(owner: SimpleNamespace) -> AttemptRunner:
    runner = AttemptRunner(7, agents.groups(owner))
    assert runner.schedule((NATIVE,)) == {
        "groups": [
            {
                "group": GROUP,
                "first_run_ms": CASE["first_run_ms"],
                "segments": [
                    {"segment": 0, "kind": "python"},
                    {"segment": 1, "kind": "native", "step": NATIVE},
                    {"segment": 2, "kind": "python"},
                ],
            }
        ]
    }
    return runner


RECONCILE = "reconcile-callback"


async def _segment(
    runner: AttemptRunner, seq: int, segment: int, skip_scopes: tuple[str, ...] = ()
) -> dict[str, object]:
    attempt = f"7:{GROUP}:{seq}"
    reply = await runner.start(GROUP, attempt, segment, None, skip_scopes)
    assert reply["status"] == "started"
    async with asyncio.timeout(2):
        while (reply := runner.poll(GROUP, attempt, segment))["status"] == "running":
            await asyncio.sleep(0)
    assert reply["status"] == "finished"
    return reply


@pytest.mark.asyncio
async def test_two_iterations_preserve_order_and_cadence(
    monitor: tuple[SimpleNamespace, list[str]],
) -> None:
    assert agents.groups(SimpleNamespace(agent_lifecycle_monitor=None)) == ()
    owner, calls = monitor
    runner = _runner(owner)
    expected = ["rotate", NATIVE, "teardown", "resume", *CALLS]
    try:
        for seq in (1, 2):
            assert (await _segment(runner, seq, 0))["ok"] is True
            calls.append(NATIVE)
            reply = await _segment(runner, seq, 2)
            assert reply["ok"] is True
            assert reply["next_delay_ms"] == CASE["next_delay_ms"]
        assert calls == expected * 2
        owner.agent_lifecycle_monitor.check_attention_agents.assert_awaited_with(
            reuse_for_idle=True
        )
    finally:
        await runner.close()


@pytest.mark.asyncio
async def test_the_worker_retries_parked_non_task_runs_without_a_monitor_callback(
    monitor: tuple[SimpleNamespace, list[str]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # The step calls the retry with the worker's runner, and a failure is reported in the
    # segment's reply without ending the monitor pass.
    owner, calls = monitor
    retry = AsyncMock(side_effect=RuntimeError("resume failed"))
    monkeypatch.setattr(runner_lifecycle_agents, "_retry_parked_non_task_resumes", retry)
    runner = _runner(owner)
    try:
        assert (await _segment(runner, 1, 0))["ok"] is True
        reply = await _segment(runner, 1, 2)
        retry.assert_awaited_once_with(owner)
        assert reply["error"] == "resume failed"
        assert reply["skip_rest"] is False
        assert calls == ["rotate", "teardown", *CALLS]
    finally:
        await runner.close()


@pytest.mark.asyncio
async def test_rotation_failure_ends_only_the_reconcile_callback(
    monitor: tuple[SimpleNamespace, list[str]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # The legacy loop catches a reconciliation failure inside its own callback: the rest of
    # that callback is skipped, and the monitor pass runs. This test starts segments 0 and 2
    # directly, so it shows the worker skipping teardown; the native reclassify between them
    # still runs in Rust mode (a recorded difference).
    owner, calls = monitor
    monkeypatch.setattr(
        runner_lifecycle_reconcile,
        "_rotate_due_managed_credentials",
        AsyncMock(side_effect=RuntimeError("rotation failed")),
    )
    runner = _runner(owner)
    try:
        reply = await _segment(runner, 1, 0)
        assert reply["error"] == "rotation failed"
        assert reply["skip_rest"] is False
        # The worker carries the attempt's failed scope into its next segment by itself.
        assert (await _segment(runner, 1, 2))["ok"] is True
        assert calls == ["resume", *CALLS]
    finally:
        await runner.close()


@pytest.mark.asyncio
async def test_a_failed_native_reclassify_skips_teardown_and_the_pass_counter_advances(
    monitor: tuple[SimpleNamespace, list[str]],
) -> None:
    # The driver passes the native's failed scope to the next segment's start.
    owner, calls = monitor
    instance = owner.agent_lifecycle_monitor
    runner = _runner(owner)
    try:
        for seq in range(1, 12):
            assert (await _segment(runner, seq, 0))["ok"] is True
            reply = await _segment(runner, seq, 2, (RECONCILE,))
            assert reply["ok"] is True
        assert [call for call in calls if call != SWEEP] == ["rotate", "resume", *CALLS] * 11
        instance.run_acknowledged_stale_sweeps.assert_awaited_once_with(
            running_timeout_minutes=30, pending_timeout_minutes=60
        )
    finally:
        await runner.close()


@pytest.mark.asyncio
async def test_python_mode_reclassify_failure_skips_teardown_and_runs_the_monitor_pass(
    monitor: tuple[SimpleNamespace, list[str]],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    owner, calls = monitor
    monkeypatch.setattr(
        runner_lifecycle_reconcile,
        "_reclassify_reconciliation_pending_runs",
        AsyncMock(side_effect=RuntimeError("reclassify failed")),
    )
    runner = AttemptRunner(7, agents.groups(owner))
    runner.schedule(())
    try:
        reply = await _segment(runner, 1, 0)
        assert reply["error"] == "reclassify failed"
        assert reply["skip_rest"] is False
        assert calls == ["rotate", "resume", *CALLS]
    finally:
        await runner.close()


@pytest.mark.asyncio
async def test_sweep_counter_advances_only_after_a_completed_monitor_pass(
    monitor: tuple[SimpleNamespace, list[str]],
) -> None:
    owner, calls = monitor
    instance = owner.agent_lifecycle_monitor
    runner = _runner(owner)
    try:
        for seq in range(1, 13):
            if seq == 1:
                instance.check_trust_prompts.side_effect = RuntimeError("check failed")
            assert (await _segment(runner, seq, 0))["ok"] is True
            reply = await _segment(runner, seq, 2)
            if seq == 1:
                assert reply["error"] == "check failed"
                assert reply["skip_rest"] is True
                assert "check_loop_prompts" not in calls
                instance.check_trust_prompts.side_effect = None
            elif seq <= 11:
                instance.run_acknowledged_stale_sweeps.assert_not_awaited()
        instance.run_acknowledged_stale_sweeps.assert_awaited_once_with(
            running_timeout_minutes=30, pending_timeout_minutes=60
        )
    finally:
        await runner.close()
