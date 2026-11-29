"""The construction helpers the feedback cron and memory dream recovery steps share.

Construction and the worker's recovery ops call the same two helpers, so the mark, the
registration, the log lines and the degraded names exist once, in ``gobby.runner_init``.
Each helper module is imported inside the test that uses it, so collection never depends
on a helper existing.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Iterator
from contextlib import ExitStack, contextmanager
from types import ModuleType, SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import MagicMock, patch

import pytest

from gobby.events.completion_registry import CompletionEventRegistry

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

pytestmark = pytest.mark.unit

_CRON_LOGGER = "gobby.runner_init.cron"
_ORCHESTRATION_LOGGER = "gobby.runner_init.orchestration"
_FEEDBACK_HELPER = "recover_feedback_cron"
_DREAM_HELPER = "reconcile_orphaned_memory_dream_runs"
_DREAM_RECONCILE = "gobby.memory.dream.cron.reconcile_interrupted_dream_runs"
_REGISTER = "gobby.feedback.cron.register_feedback_review_cron"
_PROJECT_ID = "r3-probe-project"
_MARKED_TEMPLATE = "Marked %d orphaned feedback run(s) interrupted"
_REGISTERED_TEMPLATE = "Feedback cron handlers registered: %s"
_FAILED_TEMPLATE = "Failed to register feedback cron handler"


def _defined(module: ModuleType, name: str) -> Callable[..., Any]:
    """The module's function ``name``; the assertion names it when it is not defined."""
    found: object = getattr(module, name, None)
    assert callable(found), f"{module.__name__}.{name} is not defined"
    return found


class _Store:
    """A feedback run store whose mark returns ``count`` or raises ``error``."""

    def __init__(self, events: list[str], *, count: int, error: Exception | None) -> None:
        self._events = events
        self._count = count
        self._error = error

    def mark_running_interrupted(self) -> int:
        self._events.append("mark")
        if self._error is not None:
            raise self._error
        return self._count


class _Register:
    """A cron registration that records its keyword arguments, or raises ``error``."""

    def __init__(self, events: list[str], *, error: Exception | None = None) -> None:
        self._events = events
        self._error = error
        self.calls: list[dict[str, object]] = []
        self.registered = ["r3-probe-job"]

    def __call__(self, **kwargs: object) -> list[str]:
        self._events.append("register")
        self.calls.append(kwargs)
        if self._error is not None:
            raise self._error
        return self.registered


def _service(
    events: list[str], *, count: int = 0, error: Exception | None = None
) -> SimpleNamespace:
    return SimpleNamespace(
        store=_Store(events, count=count, error=error), config=object(), name="r3-probe-agent"
    )


def _cron_runner() -> SimpleNamespace:
    return SimpleNamespace(cron_storage=object(), project_id=_PROJECT_ID, degraded_services=set())


def _run_feedback_helper(
    *, count: int = 0, mark_error: Exception | None = None, register_error: Exception | None = None
) -> tuple[SimpleNamespace, _Register, int]:
    from gobby.runner_init import cron

    helper = _defined(cron, _FEEDBACK_HELPER)
    events: list[str] = []
    runner = _cron_runner()
    service = _service(events, count=count, error=mark_error)
    register = _Register(events, error=register_error)
    returned = helper(
        runner,
        service=service,
        cron_executor=object(),
        config=service.config,
        register=register,
    )
    return runner, register, returned


def _records(caplog: pytest.LogCaptureFixture, name: str) -> list[logging.LogRecord]:
    return [record for record in caplog.records if record.name == name]


@contextmanager
def _init_cron_world(events: list[str], register: _Register) -> Iterator[SimpleNamespace]:
    """Stand-ins for every dependency ``init_cron`` builds, so it reaches the feedback step."""
    service = _service(events, count=2)
    with ExitStack() as stack:
        for target in (
            "gobby.storage.cron.CronJobStorage",
            "gobby.scheduler.executor.CronExecutor",
            "gobby.scheduler.scheduler.CronScheduler",
            "gobby.system_automation.SystemAutomationLoop",
            "gobby.storage.projects.LocalProjectManager",
            "gobby.runner_init.cron.init_project_purge",
            "gobby.runner_init.cron._init_pipeline_heartbeat",
            "gobby.agents.workspace_backups.register_agent_workspace_cron",
            "gobby.feedback.agent.FeedbackReviewerAgent",
        ):
            stack.enter_context(patch(target))
        stack.enter_context(
            patch("gobby.feedback.service.FeedbackReviewService", return_value=service)
        )
        stack.enter_context(patch(_REGISTER, new=register))
        yield service


def _namespace_runner() -> SimpleNamespace:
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


def test_init_cron_marks_then_registers_through_the_helper() -> None:
    from gobby.runner_init import cron

    helper = _defined(cron, _FEEDBACK_HELPER)
    events: list[str] = []
    register = _Register(events)
    runner = _namespace_runner()

    with (
        _init_cron_world(events, register) as service,
        patch.object(cron, _FEEDBACK_HELPER, wraps=helper) as spy,
    ):
        cron.init_cron(cast("GobbyRunner", runner), _cron_config())

    assert spy.call_count == 1
    assert spy.call_args.args == (runner,)
    assert spy.call_args.kwargs["service"] is service
    assert events == ["mark", "register"]
    assert "feedback_review_cron" not in runner.degraded_services


def test_feedback_helper_degrades_with_pythons_name_and_logger(
    caplog: pytest.LogCaptureFixture,
) -> None:
    with caplog.at_level(logging.DEBUG, logger=_CRON_LOGGER):
        runner, register, returned = _run_feedback_helper(mark_error=RuntimeError("mark failed"))

    errors = [
        record for record in _records(caplog, _CRON_LOGGER) if record.levelno == logging.ERROR
    ]
    assert returned == 0
    assert "feedback_review_cron" in runner.degraded_services
    assert register.calls == []
    assert len(errors) == 1
    assert errors[0].exc_info is not None


def test_feedback_helper_logs_the_mark_count_and_the_registration_at_pythons_levels(
    caplog: pytest.LogCaptureFixture,
) -> None:
    with caplog.at_level(logging.DEBUG, logger=_CRON_LOGGER):
        runner, register, returned = _run_feedback_helper(count=2)

    records = _records(caplog, _CRON_LOGGER)
    assert returned == 2
    assert [(record.levelno, record.args) for record in records] == [
        (logging.INFO, (2,)),
        (logging.DEBUG, (register.registered,)),
    ]
    assert runner.degraded_services == set()


def test_feedback_helper_logs_exactly_the_three_reworded_strings(
    caplog: pytest.LogCaptureFixture,
) -> None:
    runs: list[list[logging.LogRecord]] = []
    for count, mark_error, register_error in (
        (2, None, None),
        (0, RuntimeError("mark failed"), None),
        (0, None, RuntimeError("registration failed")),
    ):
        caplog.clear()
        with caplog.at_level(logging.DEBUG, logger=_CRON_LOGGER):
            _run_feedback_helper(count=count, mark_error=mark_error, register_error=register_error)
        runs.append(_records(caplog, _CRON_LOGGER))

    success, mark_failure, registration_failure = runs
    assert [record.msg for record in success] == [_MARKED_TEMPLATE, _REGISTERED_TEMPLATE]
    for failure in (mark_failure, registration_failure):
        errors = [record.msg for record in failure if record.levelno == logging.ERROR]
        assert errors == [_FAILED_TEMPLATE]


def test_feedback_helper_logs_no_mark_line_when_nothing_was_marked(
    caplog: pytest.LogCaptureFixture,
) -> None:
    with caplog.at_level(logging.DEBUG, logger=_CRON_LOGGER):
        _runner, register, returned = _run_feedback_helper(count=0)

    records = _records(caplog, _CRON_LOGGER)
    assert returned == 0
    assert len(register.calls) == 1
    assert [record.levelno for record in records] == [logging.DEBUG]


def test_dream_helper_returns_the_ids_and_degrades_on_failure() -> None:
    from gobby.runner_init import orchestration

    helper = _defined(orchestration, _DREAM_HELPER)
    manager = object()
    received: list[object] = []

    def interrupted(memory_manager: object) -> list[str]:
        received.append(memory_manager)
        return ["r3-probe-dream-1", "r3-probe-dream-2"]

    runner = SimpleNamespace(degraded_services=set())
    with patch(_DREAM_RECONCILE, new=interrupted):
        ids = helper(runner, manager)

    assert ids == ["r3-probe-dream-1", "r3-probe-dream-2"]
    assert received == [manager]
    assert runner.degraded_services == set()

    with patch(_DREAM_RECONCILE, side_effect=RuntimeError("dream store unavailable")):
        failed = helper(runner, manager)

    assert failed == []
    assert "memory_dream_reconciliation" in runner.degraded_services


def test_dream_helper_logs_no_line_when_nothing_was_interrupted(
    caplog: pytest.LogCaptureFixture,
) -> None:
    from gobby.runner_init import orchestration

    helper = _defined(orchestration, _DREAM_HELPER)
    runner = SimpleNamespace(degraded_services=set())

    with (
        caplog.at_level(logging.DEBUG, logger=_ORCHESTRATION_LOGGER),
        patch(_DREAM_RECONCILE, return_value=[]),
    ):
        ids = helper(runner, object())

    infos = [
        record
        for record in _records(caplog, _ORCHESTRATION_LOGGER)
        if record.levelno == logging.INFO
    ]
    assert ids == []
    assert infos == []


def test_init_orchestration_reconciles_through_the_helper() -> None:
    from gobby.runner_init import orchestration

    runner = MagicMock()
    runner.memory_manager = object()
    recorded: list[tuple[object, ...]] = []

    def through_helper(*args: object) -> list[str]:
        recorded.append(args)
        return []

    with (
        patch("gobby.runner_init.orchestration.init_cron"),
        patch("gobby.runner_init.orchestration.init_terminal_wiring"),
        patch(_DREAM_RECONCILE, return_value=[]),
        patch.object(orchestration, _DREAM_HELPER, new=through_helper, create=True),
    ):
        orchestration.init_orchestration(runner, _orchestration_config())

    assert isinstance(runner.completion_registry, CompletionEventRegistry)
    assert recorded == [(runner, runner.memory_manager)]
