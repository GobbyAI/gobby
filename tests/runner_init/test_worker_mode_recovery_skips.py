"""Construction skips the dream reconcile and the feedback mark and registration in worker form.

A worker runs those two recovery steps as ops, in the order its driver sends, so construction
must leave them alone there. ``GobbyRunner.create`` reads the worker form once, before its
first phase, and stores it on the runner; ``_prepare_base_state`` sets the full form. A runner
whose ``worker_form`` is ``True`` skips both steps, one whose ``worker_form`` is ``False`` runs
each once, and a ``MagicMock`` runner, whose attribute is truthy but not ``True``, keeps the full
form.
"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import ExitStack, contextmanager
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

pytestmark = pytest.mark.unit

_DREAM_RECONCILE = "gobby.memory.dream.cron.reconcile_interrupted_dream_runs"
_REGISTER = "gobby.feedback.cron.register_feedback_review_cron"
_PROJECT_ID = "worker-form-probe-project"
_MISSING = object()


class _FormSentinel(Exception):
    """Raised by the phase recorder to stop ``create`` at its first phase."""


class _Store:
    """A feedback run store that records each mark."""

    def __init__(self, events: list[str]) -> None:
        self._events = events

    def mark_running_interrupted(self) -> int:
        self._events.append("mark")
        return 0


class _Register:
    """A cron registration that records each call."""

    def __init__(self, events: list[str]) -> None:
        self._events = events
        self.calls: list[dict[str, object]] = []

    def __call__(self, **kwargs: object) -> list[str]:
        self._events.append("register")
        self.calls.append(kwargs)
        return []


class _DreamReconcile:
    """Stands in for the dream reconcile and records the manager of each call."""

    def __init__(self) -> None:
        self.calls: list[object] = []

    def __call__(self, memory_manager: object) -> list[str]:
        self.calls.append(memory_manager)
        return []


@contextmanager
def _init_cron_world(events: list[str]) -> Iterator[SimpleNamespace]:
    """Stand-ins for every dependency ``init_cron`` builds, so it reaches the feedback step.

    Yields the feedback service ``init_cron`` will build, the executor it will build and the
    registration it will call.
    """
    service = SimpleNamespace(store=_Store(events))
    executor = object()
    register = _Register(events)
    with ExitStack() as stack:
        for target in (
            "gobby.storage.cron.CronJobStorage",
            "gobby.scheduler.scheduler.CronScheduler",
            "gobby.system_automation.SystemAutomationLoop",
            "gobby.storage.projects.LocalProjectManager",
            "gobby.runner_init.cron.init_project_purge",
            "gobby.runner_init.cron._init_pipeline_heartbeat",
            "gobby.agents.workspace_backups.register_agent_workspace_cron",
        ):
            stack.enter_context(patch(target))
        stack.enter_context(patch("gobby.scheduler.executor.CronExecutor", return_value=executor))
        stack.enter_context(
            patch("gobby.feedback.service.FeedbackReviewService", return_value=service)
        )
        stack.enter_context(patch(_REGISTER, new=register))
        yield SimpleNamespace(service=service, executor=executor, register=register)


def _namespace_runner(*, worker_form: bool) -> SimpleNamespace:
    """A runner as ``_prepare_base_state`` leaves the two worker-form members."""
    return SimpleNamespace(
        database=object(),
        db_executor=SimpleNamespace(run=MagicMock()),
        config_runtime=SimpleNamespace(capture=MagicMock()),
        agent_runner=None,
        pipeline_executor=None,
        session_manager=SimpleNamespace(_notify_status_transition=MagicMock()),
        managed_credential_manager=None,
        task_manager=None,
        project_id=_PROJECT_ID,
        memory_dream_coordinator=None,
        completion_registry=None,
        git_manager=None,
        code_indexer=None,
        degraded_services=set(),
        worker_form=worker_form,
        feedback_cron_executor=None,
    )


def _cron_config() -> MagicMock:
    config = MagicMock()
    config.memory.dream = None
    config.code_index.enabled = False
    return config


def _orchestration_config() -> MagicMock:
    config = MagicMock()
    config.memory.dream = None
    config.communications.enabled = False
    return config


def _run_dream_block(runner: MagicMock) -> _DreamReconcile:
    """Run ``init_orchestration`` with its cron and terminal wiring stubbed out."""
    from gobby.runner_init import orchestration

    reconcile = _DreamReconcile()
    with (
        patch("gobby.runner_init.orchestration.init_cron"),
        patch("gobby.runner_init.orchestration.init_terminal_wiring"),
        patch(_DREAM_RECONCILE, new=reconcile),
    ):
        orchestration.init_orchestration(runner, _orchestration_config())
    return reconcile


def _orchestration_runner(*, worker_form: object) -> MagicMock:
    runner = MagicMock()
    runner.memory_manager = object()
    if worker_form is not _MISSING:
        runner.worker_form = worker_form
    return runner


def test_worker_form_skips_the_dream_reconcile() -> None:
    reconcile = _run_dream_block(_orchestration_runner(worker_form=True))

    assert reconcile.calls == []


def test_full_form_runs_the_dream_reconcile_once() -> None:
    runner = _orchestration_runner(worker_form=False)

    reconcile = _run_dream_block(runner)

    assert reconcile.calls == [runner.memory_manager]


def test_worker_form_skips_the_feedback_mark_and_registration_and_keeps_the_executor() -> None:
    from gobby.runner_init import cron

    events: list[str] = []
    runner = _namespace_runner(worker_form=True)

    with _init_cron_world(events) as world:
        cron.init_cron(cast("GobbyRunner", runner), _cron_config())

    assert events == []
    assert world.register.calls == []
    assert runner.feedback_review_service is world.service
    assert runner.feedback_cron_executor is world.executor
    assert "feedback_review_cron" not in runner.degraded_services


def test_full_form_marks_then_registers_the_feedback_cron_once() -> None:
    from gobby.runner_init import cron

    events: list[str] = []
    runner = _namespace_runner(worker_form=False)

    with _init_cron_world(events) as world:
        cron.init_cron(cast("GobbyRunner", runner), _cron_config())

    assert events == ["mark", "register"]
    assert len(world.register.calls) == 1
    assert world.register.calls[0]["cron_executor"] is world.executor
    assert runner.feedback_review_service is world.service
    assert runner.feedback_cron_executor is None


def test_a_mock_runner_keeps_the_full_form() -> None:
    from gobby.runner_init import cron

    dream_runner = _orchestration_runner(worker_form=_MISSING)
    assert dream_runner.worker_form
    reconcile = _run_dream_block(dream_runner)

    events: list[str] = []
    cron_runner = MagicMock()
    cron_runner.code_indexer = None
    cron_runner.memory_dream_coordinator = None
    cron_runner.git_manager = None
    cron_runner.degraded_services = set()
    assert cron_runner.worker_form
    with _init_cron_world(events) as world:
        cron.init_cron(cast("GobbyRunner", cron_runner), _cron_config())

    assert reconcile.calls == [dream_runner.memory_manager]
    assert events == ["mark", "register"]
    assert len(world.register.calls) == 1


async def _form_seen_by_the_first_phase(gate_active: bool) -> list[object]:
    """Run ``GobbyRunner.create`` until its first phase and return the form that phase saw."""
    from gobby.runner import GobbyRunner

    seen: list[object] = []

    def recorder(phase: object, owner: object) -> Any:
        seen.append(getattr(owner, "worker_form", _MISSING))
        raise _FormSentinel(str(phase))

    with (
        patch("gobby.worker.gate.worker_gate_active", return_value=gate_active),
        patch("gobby.worker.gate.phase_scope", new=recorder),
        patch("gobby.runner_rollback.rollback_runner_resources_async", new=AsyncMock()),
        pytest.raises(_FormSentinel),
    ):
        await GobbyRunner.create()
    return seen


async def test_create_reads_the_worker_form_before_its_first_phase() -> None:
    assert await _form_seen_by_the_first_phase(True) == [True]
    assert await _form_seen_by_the_first_phase(False) == [False]


def test_prepare_base_state_sets_the_full_form() -> None:
    from gobby.runner import GobbyRunner

    runner = GobbyRunner.__new__(GobbyRunner)
    runner._prepare_base_state()

    assert getattr(runner, "worker_form", _MISSING) is False
    assert getattr(runner, "feedback_cron_executor", _MISSING) is None
