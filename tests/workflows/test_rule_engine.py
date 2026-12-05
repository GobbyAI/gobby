"""Tests for RuleEngine single-pass evaluation loop."""

from __future__ import annotations

import asyncio
import json
import threading
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import patch
from uuid import uuid4

import pytest
from jinja2.exceptions import SecurityError

from gobby.config.app import DaemonConfig
from gobby.config.runtime_models import ConfigSnapshot
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.mcp_proxy.metrics_events import MetricsEventStore
from gobby.skills.formatting import skill_fetch_batch_directive, skill_fetch_directive
from gobby.storage.definitions.agents import AgentDefinitionManager
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.projects import LocalProjectManager
from gobby.telemetry.rule_allow_audit import RuleAllowAudit
from gobby.utils.injected_context import INJECTED_CONTEXT_BEGIN
from gobby.workflows.definitions import (
    AgentSelector,
    RuleDefinitionBody,
    RuleEffect,
    RuleTriggerEvent,
)
from gobby.workflows.engine.core import RuleEngine
from gobby.workflows.engine.effects import MAX_OBSERVATIONS
from gobby.workflows.engine.event_utils import _resolve_rule_events
from tests.fixtures.agent_definitions import make_agent_definition, make_agent_workflows
from tests.fixtures.isolated_checkout import IsolatedCheckoutFactory
from tests.workflows.rule_arming import (
    SYNTHETIC_ESCALATION_PREFIX,
    SYNTHETIC_RETRY_LIMIT_RULE,
    install_retry_limit_rule,
)

pytestmark = pytest.mark.unit


@pytest.mark.asyncio
async def test_normalization_does_not_block_runtime_loop(db: HubDatabase) -> None:
    from contextvars import ContextVar

    from gobby.hooks.normalization import normalize_tool_fields

    loop = asyncio.get_running_loop()
    loop_thread = threading.get_ident()
    released = threading.Event()
    worker_threads: list[int] = []
    marker: ContextVar[str] = ContextVar("normalization-marker", default="missing")
    observed_context: list[str] = []

    def normalize(data: dict[str, Any], *, can_rewrite_input: bool = False) -> None:
        worker_threads.append(threading.get_ident())
        observed_context.append(marker.get())
        loop.call_soon_threadsafe(released.set)
        if threading.get_ident() != loop_thread:
            assert released.wait(5), "runtime loop did not progress during normalization"
        normalize_tool_fields(data, can_rewrite_input=can_rewrite_input)

    event = _make_event(data={"tool_name": "Bash", "tool_input": {"command": "echo hello"}})
    token = marker.set("delivery")
    try:
        with patch("gobby.workflows.engine.core.normalize_tool_fields", side_effect=normalize):
            response = await RuleEngine(db).evaluate(event, session_id=SESSION_ID, variables={})
    finally:
        marker.reset(token)
    assert response.decision == "allow"
    assert worker_threads and all(worker != loop_thread for worker in worker_threads)
    assert observed_context == ["delivery"]
    assert released.is_set()
    assert event.data["canonical_tool_kind"] == "execute"


# Session id columns are native uuid in PostgreSQL; synthetic ids like
# "sess-1" would fail with `invalid input syntax for type uuid`.
SESSION_ID = "11111111-1111-4111-8111-111111111111"
OTHER_SESSION_ID = "22222222-2222-4222-8222-222222222222"
NONEXISTENT_SESSION_ID = "33333333-3333-4333-8333-333333333333"


@pytest.fixture
def db(temp_db: HubDatabase) -> HubDatabase:
    database = temp_db
    return database


@pytest.fixture
def manager(db: HubDatabase) -> RuleDefinitionManager:
    return RuleDefinitionManager(db)


def _make_event(
    event_type: HookEventType = HookEventType.BEFORE_TOOL,
    data: dict[str, Any] | None = None,
    source: SessionSource = SessionSource.CLAUDE,
) -> HookEvent:
    return HookEvent(
        event_type=event_type,
        session_id=SESSION_ID,
        source=source,
        timestamp=datetime.now(UTC),
        data=data or {},
    )


def _insert_rule(
    manager: RuleDefinitionManager,
    name: str,
    body: RuleDefinitionBody,
    priority: int = 100,
    enabled: bool = True,
    sources: list[str] | None = None,
    tags: list[str] | None = None,
) -> str:
    """Helper to insert a rule into the database."""
    row = manager.create(
        name=name,
        definition_json=body.model_dump(),
        priority=priority,
        enabled=enabled,
        sources=sources,
        tags=["default"] if tags is None else tags,
    )
    return row.id


def _insert_agent(
    manager: RuleDefinitionManager,
    name: str,
    *,
    include: list[str],
    exclude: list[str] | None = None,
    rules: list[str] | None = None,
    project_id: str | None = None,
) -> str:
    body = make_agent_definition(
        prompts={"persona": "Interactive guidance.", "agent": "Run the assigned task."},
        name=name,
        workflows=make_agent_workflows(
            rules=rules or [],
            rule_selectors=AgentSelector(include=include, exclude=exclude or []),
        ),
    )
    row = AgentDefinitionManager(manager.db).create(
        name=name,
        definition_json=body.model_dump(),
        source="custom",
        project_id=project_id,
    )
    return row.id


@pytest.mark.asyncio
async def test_project_context_resolves_once_off_loop_for_multiple_rules(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    for name in ("project-context-one", "project-context-two"):
        _insert_rule(
            manager,
            name,
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="observe", message=name)],
            ),
        )

    loop_thread_id = threading.get_ident()
    resolver_threads: list[int] = []
    engine = RuleEngine(db)

    def resolve_project(_event: HookEvent, _existing: object) -> dict[str, str]:
        resolver_threads.append(threading.get_ident())
        return {"id": "project-id", "name": "project", "path": "/tmp/project"}

    event = _make_event()
    with patch.object(engine, "_resolve_project_info", side_effect=resolve_project):
        variables: dict[str, Any] = {}
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

    assert response.decision == "allow"
    assert len(resolver_threads) == 1
    assert resolver_threads[0] != loop_thread_id
    assert variables["project"] == {
        "id": "project-id",
        "name": "project",
        "path": "/tmp/project",
    }


@pytest.mark.asyncio
async def test_task_state_condition_runs_outside_event_loop_thread(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    loop_thread_id = threading.get_ident()
    task_access_threads: list[int] = []

    class TaskManager:
        def get_task(self, task_id: str) -> SimpleNamespace:
            task_access_threads.append(threading.get_ident())
            return SimpleNamespace(id=task_id, closed_at=datetime.now(UTC))

        def list_tasks(self, parent_task_id: str) -> list[object]:
            task_access_threads.append(threading.get_ident())
            assert parent_task_id == "root"
            return []

    _insert_rule(
        manager,
        "off-loop-task-state",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            when="task_state_in('root', 'closed')",
            effects=[RuleEffect(type="block", reason="task closed")],
        ),
    )
    engine = RuleEngine(db, task_manager=TaskManager())

    response = await engine.evaluate(
        _make_event(),
        session_id=SESSION_ID,
        variables={"project": {"id": "project-id", "path": "/tmp/project"}},
    )

    assert response.decision == "block"
    assert len(task_access_threads) == 1
    assert all(thread_id != loop_thread_id for thread_id in task_access_threads)


@pytest.mark.asyncio
async def test_rule_context_is_built_once_and_sees_earlier_variable_effects(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    _insert_rule(
        manager,
        "set-marker-first",
        RuleDefinitionBody(
            event=RuleTriggerEvent.AFTER_TOOL,
            effects=[RuleEffect(type="set_variable", variable="marker", value="{{ 1 }}")],
        ),
        priority=10,
    )
    _insert_rule(
        manager,
        "read-marker-second",
        RuleDefinitionBody(
            event=RuleTriggerEvent.AFTER_TOOL,
            when="marker == 1",
            effects=[RuleEffect(type="set_variable", variable="observed", value=True)],
        ),
        priority=20,
    )
    engine = RuleEngine(db)
    variables: dict[str, Any] = {"project": {"id": "project-id", "path": "/tmp/project"}}

    with (
        patch.object(
            engine, "_build_eval_context", wraps=engine._build_eval_context
        ) as context_build,
        patch.object(
            engine, "_build_allowed_funcs", wraps=engine._build_allowed_funcs
        ) as funcs_build,
    ):
        await engine.evaluate(_make_event(HookEventType.AFTER_TOOL), SESSION_ID, variables)

    assert variables["observed"] is True
    assert context_build.call_count == 1
    assert funcs_build.call_count == 1


@pytest.mark.asyncio
async def test_thirty_rule_conditions_use_constant_executor_hops(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    async def count_hops() -> int:
        loop = asyncio.get_running_loop()
        with patch.object(loop, "run_in_executor", wraps=loop.run_in_executor) as hop:
            await RuleEngine(db).evaluate(
                _make_event(HookEventType.AFTER_TOOL),
                SESSION_ID,
                {"project": {"id": "project-id", "path": "/tmp/project"}},
            )
        return hop.call_count

    for index in range(30):
        _insert_rule(
            manager,
            f"false-condition-{index}",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                when="False",
                effects=[RuleEffect(type="set_variable", variable="unused", value=index)],
            ),
        )
        if index == 0:
            one_rule_hops = await count_hops()

    thirty_rule_hops = await count_hops()
    assert thirty_rule_hops <= one_rule_hops + 2


@pytest.mark.asyncio
async def test_cancelled_rule_pass_does_not_apply_later_effects(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    for priority, name in enumerate(("stalled-condition", "later-effect"), start=1):
        _insert_rule(
            manager,
            name,
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                when="True",
                effects=[RuleEffect(type="set_variable", variable=name, value=True)],
            ),
            priority=priority,
        )
    entered = threading.Event()
    release = threading.Event()
    finished = threading.Event()
    engine = RuleEngine(db)
    original_condition = engine._evaluate_condition
    original_worker = engine._run_rule_loop_worker
    variables: dict[str, Any] = {"project": {"id": "project-id", "path": "/tmp/project"}}

    def stalled_condition(*args: Any, **kwargs: Any) -> bool:
        if not entered.is_set():
            entered.set()
            release.wait(2)
        return original_condition(*args, **kwargs)

    def tracked_worker(*args: Any, **kwargs: Any) -> Any:
        try:
            return original_worker(*args, **kwargs)
        finally:
            finished.set()

    with (
        patch.object(engine, "_evaluate_condition", side_effect=stalled_condition),
        patch.object(engine, "_run_rule_loop_worker", side_effect=tracked_worker),
    ):
        task = asyncio.create_task(
            engine.evaluate(_make_event(HookEventType.AFTER_TOOL), SESSION_ID, variables)
        )
        try:
            assert await asyncio.to_thread(entered.wait, 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            release.set()
        assert await asyncio.to_thread(finished.wait, 2)

    assert "later-effect" not in variables


@pytest.mark.asyncio
async def test_inline_mcp_effect_runs_on_daemon_loop(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    _insert_rule(
        manager,
        "inline-dispatch",
        RuleDefinitionBody(
            event=RuleTriggerEvent.AFTER_TOOL,
            effects=[
                RuleEffect(
                    type="mcp_call",
                    server="gobby-test",
                    tool="dispatch",
                    inject_result=True,
                )
            ],
        ),
    )
    loop = asyncio.get_running_loop()
    dispatch_loops: list[asyncio.AbstractEventLoop] = []

    async def dispatcher(
        _server: str, _tool: str, _args: dict[str, Any], _event: HookEvent
    ) -> dict[str, Any]:
        dispatch_loops.append(asyncio.get_running_loop())
        return {"success": True, "result": {}}

    await RuleEngine(db, mcp_dispatcher=dispatcher).evaluate(
        _make_event(HookEventType.AFTER_TOOL),
        SESSION_ID,
        {"project": {"id": "project-id", "path": "/tmp/project"}},
    )

    assert dispatch_loops == [loop]


async def _assert_evaluation(
    db: HubDatabase,
    event: HookEvent,
    expected_decision: str,
    variables: dict[str, Any] | None = None,
    expected_reason_contains: str | None = None,
    session_id: str = SESSION_ID,
) -> Any:
    """Helper to evaluate an event and check the decision."""

    engine = RuleEngine(db)
    if variables is None:
        variables = {}
    response = await engine.evaluate(event, session_id=session_id, variables=variables)
    assert response.decision == expected_decision
    if expected_reason_contains:
        assert expected_reason_contains in (response.reason or "")
    return response


@pytest.mark.asyncio
async def test_allow_rule_evaluations_do_not_write_historical_metrics(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    _insert_rule(
        manager,
        "metric-rule-one",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[RuleEffect(type="set_variable", variable="metric_one", value=True)],
        ),
    )
    _insert_rule(
        manager,
        "metric-rule-two",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[RuleEffect(type="set_variable", variable="metric_two", value=True)],
        ),
    )
    metrics = MetricsEventStore(db)
    engine = RuleEngine(db, metrics_event_store=metrics)
    event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

    with patch.object(metrics, "record_events", wraps=metrics.record_events) as record_events:
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

    assert response.decision == "allow"
    record_events.assert_not_called()
    assert metrics.query_events(event_type="rule_eval") == []


@pytest.mark.asyncio
async def test_rule_allow_audit_writer_stays_on_daemon_loop(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    for name in ("first-audit-rule", "second-audit-rule"):
        _insert_rule(
            manager,
            name,
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable=name, value=True)],
            ),
        )
    loop = asyncio.get_running_loop()
    written: list[tuple[asyncio.AbstractEventLoop, str]] = []
    complete = asyncio.Event()

    async def write_line(line: str) -> None:
        written.append((asyncio.get_running_loop(), json.loads(line)["rule_name"]))
        if len(written) == 2:
            complete.set()

    audit = RuleAllowAudit(capacity=10, shutdown_timeout_seconds=1.0, writer=write_line)
    engine = RuleEngine(db)
    event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
    try:
        with patch("gobby.telemetry.rule_allow_audit._configured_audit", audit):
            response = await engine.evaluate(event, session_id=SESSION_ID, variables={})
            await asyncio.wait_for(complete.wait(), timeout=1.0)
    finally:
        await audit.close()

    assert response.decision == "allow"
    assert written == [(loop, "first-audit-rule"), (loop, "second-audit-rule")]


@pytest.mark.asyncio
async def test_block_rule_evaluation_remains_in_historical_metrics(
    db: HubDatabase,
    manager: RuleDefinitionManager,
) -> None:
    _insert_rule(
        manager,
        "blocking-metric-rule",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[RuleEffect(type="block", reason="blocked")],
        ),
    )
    metrics = MetricsEventStore(db)
    engine = RuleEngine(db, metrics_event_store=metrics)

    response = await engine.evaluate(
        _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"}),
        session_id=SESSION_ID,
        variables={},
    )

    assert response.decision == "block"
    records = metrics.query_events(event_type="rule_eval")
    assert [(record["name"], record["result"]) for record in records] == [
        ("blocking-metric-rule", "block")
    ]


class TestRuleEngineLoadRules:
    @pytest.mark.asyncio
    async def test_loads_rules_by_event(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """RuleEngine should load only rules matching the event type."""

        _insert_rule(
            manager,
            "before-tool-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="blocked")],
            ),
        )
        _insert_rule(
            manager,
            "after-tool-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="set_variable", variable="x", value=True)],
            ),
        )

        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await _assert_evaluation(db, event, "block")

    @pytest.mark.asyncio
    async def test_skips_disabled_rules(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Disabled rules should not be evaluated."""

        _insert_rule(
            manager,
            "disabled-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="should not fire")],
            ),
            enabled=False,
        )

        event = _make_event(HookEventType.BEFORE_TOOL)
        await _assert_evaluation(db, event, "allow")

    def test_project_rows_load_only_for_their_project(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        body = RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[RuleEffect(type="block", reason="blocked")],
        ).model_dump()
        projects = LocalProjectManager(db)
        project_a, project_b = (projects.create(f"rules-{uuid4()}").id for _ in range(2))
        manager.create(name="global-rule", definition_json=body)
        manager.create(name="project-a-rule", definition_json=body, project_id=project_a)
        engine = RuleEngine(db)

        def loaded(project_id: str | None) -> list[str]:
            rows = engine._load_rules([RuleTriggerEvent.BEFORE_TOOL], project_id=project_id)
            return [row.name for row, _ in rows]

        assert loaded(None) == ["global-rule"]
        assert loaded(project_a) == ["global-rule", "project-a-rule"]
        assert loaded(project_b) == ["global-rule"]


class TestBlockEffect:
    def test_block_effect_accepts_acknowledge_variable(self) -> None:
        effect = RuleEffect(
            type="block",
            reason="blocked",
            acknowledge_variable="nudge_fired",
        )

        assert effect.acknowledge_variable == "nudge_fired"
        assert effect.model_dump()["acknowledge_variable"] == "nudge_fired"

    def test_acknowledge_variable_warns_on_non_block_effect(self) -> None:
        with pytest.warns(UserWarning, match="acknowledge_variable"):
            RuleEffect(
                type="set_variable",
                variable="flag",
                value=True,
                acknowledge_variable="flag",
            )

    @pytest.mark.asyncio
    async def test_block_returns_deny(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Block effect should return a block/deny decision."""

        _insert_rule(
            manager,
            "block-edit",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="No editing allowed", tools=["Edit"])],
            ),
        )

        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await _assert_evaluation(db, event, "block", expected_reason_contains="No editing allowed")

    @pytest.mark.asyncio
    async def test_block_non_matching_tool_allows(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Block rule with tools filter should not block non-matching tools."""

        _insert_rule(
            manager,
            "block-edit-only",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="No editing", tools=["Edit"])],
            ),
        )

        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        await _assert_evaluation(db, event, "allow")

    @pytest.mark.asyncio
    async def test_first_block_wins(self, db: HubDatabase, manager: RuleDefinitionManager) -> None:
        """When multiple rules block, the first (by priority) wins."""

        _insert_rule(
            manager,
            "high-priority-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="First block")],
            ),
            priority=10,
        )
        _insert_rule(
            manager,
            "low-priority-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="Second block")],
            ),
            priority=20,
        )

        event = _make_event(HookEventType.BEFORE_TOOL)
        await _assert_evaluation(db, event, "block", expected_reason_contains="First block")


_CACHE_ROOT = "/home/test-user/.gobby/cache/cargo-target-v2"
_CACHE_PROJECT = f"{_CACHE_ROOT}/12345678-abcd-1234-5678-abcdef012345"
_CACHE_ENTRY = f"{_CACHE_PROJECT}/checkout.01_test-A"


_BLOCK_UNLESS_EXACT_CACHE_COMMAND = """\
not (
  not event.metadata.get('approval_method')
  and not event.data.get('tool_input_truncated')
  and any(
    command == raw.get('command', raw.get('cmd', raw.get('CommandLine')))
    and invocation[0] in ('rm -rf', 'chmod -R u+w')
    and len(path) == 7
    and path[0] in ('Users', 'home')
    and path[2] == '.gobby' and path[3] == 'cache' and path[4] == 'cargo-target-v2'
    and all(
      name and name[0] != '-' and name != '.' and '..' not in name
      and all(
        char in 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._-'
        for char in name
      )
      for name in (path[1], path[6])
    )
    and [len(group) for group in path[5].split('-')] == [8, 4, 4, 4, 12]
    and all(char in '0123456789abcdefABCDEF-' for char in path[5])
    for command in [tool_input.get('command')] if isinstance(command, str)
    for raw in [event.data.get('_raw_tool_input', tool_input)] if isinstance(raw, dict)
    for invocation in [command.partition(' /')]
    for path in [invocation[2].split('/')]
  )
)
"""


@pytest.fixture
def cache_maintenance_rules(manager: RuleDefinitionManager) -> None:
    command_prefix = (
        r"(?x)(^|(?<=[;&|(\x60\n]))\s*(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*"
        r"(?:sudo\s+|command\s+|do\s+|then\s+|else\s+)*(?:[^\s;&|]*/)?"
    )
    command_arguments = (
        r"""(?:(?!--[ \t]|'--'[ \t]|"--"[ \t])(?:[^\s;&|()'"\\]|'[^']*'|"[^"]*")+[ \t]+)*"""
    )
    for name, command, short_flag, long_flag in (
        (
            "synthetic-cache-delete",
            "rm",
            "[rR]",
            "--(?:r|re|rec|recu|recur|recurs|recursi|recursiv|recursive)",
        ),
        (
            "synthetic-cache-permissions",
            "(?:chmod|chown)",
            "R",
            "--(?:rec|recu|recur|recurs|recursi|recursiv|recursive)",
        ),
    ):
        pattern = (
            rf"{command_prefix}{command}[ \t]+{command_arguments}"
            rf"(?:-[A-Za-z]*{short_flag}[A-Za-z]*|{long_flag})(?=\s|$)"
        )
        _insert_rule(
            manager,
            name,
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="block",
                        tools=["Bash"],
                        command_pattern=pattern,
                        when=_BLOCK_UNLESS_EXACT_CACHE_COMMAND,
                        reason="Recursive command rejected",
                    )
                ],
            ),
        )


@pytest.mark.usefixtures("cache_maintenance_rules")
@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("tool_name", "command"),
    [
        ("Bash", f"rm -rf {_CACHE_ENTRY}"),
        ("exec_command", f"chmod -R u+w {_CACHE_ENTRY.replace('/home/', '/Users/')}"),
        ("Bash", "rm -f /tmp/example"),
        ("Bash", "rm -- -r"),
        ("Bash", "echo rm -rf /tmp/example"),
        ("Bash", "chmod u+w /tmp/example"),
        ("Bash", "chmod -w /tmp/example"),
        ("Bash", "chmod u+w -- -R"),
    ],
)
async def test_cache_maintenance_allows_exact_and_nonrecursive_commands(
    db: HubDatabase, tool_name: str, command: str
) -> None:
    event = _make_event(
        HookEventType.BEFORE_TOOL, data={"tool_name": tool_name, "tool_input": {"command": command}}
    )
    await _assert_evaluation(db, event, "allow")


@pytest.mark.usefixtures("cache_maintenance_rules")
@pytest.mark.asyncio
@pytest.mark.parametrize("invocation", ["rm -rf", "chmod -R u+w"])
@pytest.mark.parametrize(
    "shape",
    [
        f"{{invocation}} {_CACHE_PROJECT}",
        f"{{invocation}} {_CACHE_ENTRY}/child",
        f"{{invocation}} {_CACHE_ROOT}/bad-uuid/checkout",
        f"{{invocation}} {_CACHE_PROJECT}/..",
        f"{{invocation}} {_CACHE_PROJECT}/.",
        f"{{invocation}} {_CACHE_PROJECT}//checkout",
        f"{{invocation}} {_CACHE_PROJECT}/-checkout",
        f"{{invocation}} {_CACHE_PROJECT}/chëckout",
        f"{{invocation}} {_CACHE_PROJECT}/checkout*",
        f"{{invocation}} {_CACHE_ENTRY}/",
        f"{{invocation}} {_CACHE_ENTRY}/*",
        f"{{invocation}} {_CACHE_ENTRY} /tmp/other",
        f"{{invocation}} {_CACHE_ENTRY} && true",
        f"{{invocation}} {_CACHE_ENTRY}; true",
        f"{{invocation}} {_CACHE_ENTRY} | cat",
        f"{{invocation}} {_CACHE_ENTRY};",
        f"{{invocation}} {_CACHE_ENTRY} &",
        f"{{invocation}} {_CACHE_ENTRY} # comment",
        f"{{invocation}} {_CACHE_ENTRY} > output.txt",
        f"{{invocation}} {_CACHE_ENTRY} 2>output.txt",
        f"{{invocation}} {_CACHE_ENTRY}\ntrue",
        f"{{invocation}}\t{_CACHE_ENTRY}",
        f"{{invocation}}  {_CACHE_ENTRY}",
        f" {{invocation}} {_CACHE_ENTRY}",
        f"{{invocation}} {_CACHE_ENTRY} ",
        f"{{invocation}} {_CACHE_PROJECT}/$(printf checkout)",
        f"MODE=1 {{invocation}} {_CACHE_ENTRY}",
        f"sh -c '{{invocation}} {_CACHE_ENTRY}; {{invocation}} /tmp/other'",
        "{invocation} /tmp/other",
    ],
)
async def test_cache_maintenance_rejects_other_commands(
    db: HubDatabase, invocation: str, shape: str
) -> None:
    event = _make_event(
        HookEventType.BEFORE_TOOL,
        data={"tool_name": "Bash", "tool_input": {"command": shape.format(invocation=invocation)}},
    )
    await _assert_evaluation(db, event, "block")


@pytest.mark.usefixtures("cache_maintenance_rules")
@pytest.mark.asyncio
@pytest.mark.parametrize(
    "invocation",
    [
        "rm -rf --no-preserve-root",
        "chmod -R 777",
        "rm -Rf",
        "rm -frf",
        "rm -f -r",
        "rm -r -f",
        "rm --r",
        "rm --rec",
        "rm --recursive",
        "rm -f --recursive",
        r"\rm -rf",
        "'rm' -rf",
        '"rm" -rf',
        "env rm -rf",
        "command rm -rf",
        "sudo rm -rf",
        "xargs rm -rf",
        "chmod --rec u+w",
        "chmod --recur u+w",
        "chmod --recursive u+w",
        "chmod -f --recursive u+w",
        "chmod -fR u+w",
        "chmod -Rf u+w",
        "chmod -f -R u+w",
        "chmod -R -f u+w",
        r"\chmod -R u+w",
        "'chmod' -R u+w",
        "env chmod -R u+w",
        "command chmod -R u+w",
        "sudo chmod -R u+w",
        "xargs chmod -R u+w",
        "chown --rec owner",
        "chown --recursive owner",
        "xargs chown -R owner",
    ],
)
async def test_cache_maintenance_rejects_other_flags(db: HubDatabase, invocation: str) -> None:
    event = _make_event(
        HookEventType.BEFORE_TOOL,
        data={"tool_name": "Bash", "tool_input": {"command": f"{invocation} {_CACHE_ENTRY}"}},
    )
    await _assert_evaluation(db, event, "block")


@pytest.mark.usefixtures("cache_maintenance_rules")
@pytest.mark.asyncio
@pytest.mark.parametrize(
    "tool_input",
    [{}, {"command": None}, {"command": ["rm", "-rf", _CACHE_ENTRY]}],
    ids=["missing", "none", "argv"],
)
async def test_cache_maintenance_rejects_non_string_input(
    db: HubDatabase, tool_input: dict[str, object]
) -> None:
    event = _make_event(
        HookEventType.BEFORE_TOOL, data={"tool_name": "Bash", "tool_input": tool_input}
    )
    await _assert_evaluation(db, event, "block")


@pytest.mark.usefixtures("cache_maintenance_rules")
@pytest.mark.asyncio
@pytest.mark.parametrize("source", [SessionSource.CODEX, SessionSource.GROK, SessionSource.CLAUDE])
async def test_cache_maintenance_rejects_projected_provider_input(
    db: HubDatabase, source: SessionSource
) -> None:
    event = _make_event(
        HookEventType.BEFORE_TOOL,
        data={
            "tool_name": "Bash",
            "tool_input": {"command": f"rm -rf {_CACHE_ENTRY}"},
            "tool_input_truncated": source == SessionSource.GROK,
        },
        source=source,
    )
    if source == SessionSource.CODEX:
        event.metadata["approval_method"] = "item/commandExecution/requestApproval"
    elif source == SessionSource.CLAUDE:
        event.data["_raw_tool_input"] = {"command": f"rm -rf {_CACHE_ENTRY}; true"}
    await _assert_evaluation(db, event, "block")


@pytest.mark.asyncio
async def test_block_effect_condition_failure_is_fail_closed(
    db: HubDatabase, manager: RuleDefinitionManager
) -> None:
    _insert_rule(
        manager,
        "synthetic-failing-condition",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[
                RuleEffect(
                    type="block",
                    tools=["Bash"],
                    command_pattern=r"^rm\s+-rf\s+",
                    when="not (tool_input.get('command')[1000] == 'x')",
                    reason="Invalid condition cannot exempt recursive delete",
                ),
            ],
        ),
    )
    event = _make_event(
        HookEventType.BEFORE_TOOL,
        data={"tool_name": "Bash", "tool_input": {"command": f"rm -rf {_CACHE_ENTRY}"}},
    )
    await _assert_evaluation(db, event, "block")


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("source", "finding", "evidence", "decision"),
    [
        ("fixture-review", {}, {}, "block"),
        ("fixture-review", {"topic": " ", "explanation": "detail"}, {"receipt": "r1"}, "block"),
        ("fixture-review", {"topic": "sample"}, {"receipt": "r1"}, "block"),
        ("fixture-review", {"topic": "sample", "explanation": "detail"}, {}, "block"),
        (
            "fixture-review",
            {"topic": "sample", "explanation": "detail"},
            {"receipt": "r1"},
            "allow",
        ),
        (
            "fixture-review",
            {"topic": "sample", "diagnosis": "detail"},
            {"revision": "v1"},
            "allow",
        ),
        ("fixture-other", {}, {}, "allow"),
    ],
)
async def test_nested_evidence_condition_blocks_only_incomplete_selected_input(
    db: HubDatabase,
    manager: RuleDefinitionManager,
    source: str,
    finding: dict[str, str],
    evidence: dict[str, str],
    decision: str,
) -> None:
    """Synthetic YAML conditions can require nested findings and alternative receipts."""
    _insert_rule(
        manager,
        "fixture-nested-evidence",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            when="""
                tool_input.get('source') == 'fixture-review'
                and (
                    not all(
                        str((tool_input.get('finding') or {}).get(field) or '').strip()
                        for field in ('topic',)
                    )
                    or not any(
                        str((tool_input.get('finding') or {}).get(field) or '').strip()
                        for field in ('explanation', 'diagnosis')
                    )
                    or not any(
                        (tool_input.get('evidence') or {}).get(field)
                        for field in ('receipt', 'revision')
                    )
                )
            """,
            effects=[RuleEffect(type="block", reason="Fixture evidence is incomplete")],
        ),
    )
    event = _make_event(
        data={
            "tool_name": "fixture_record",
            "tool_input": {"source": source, "finding": finding, "evidence": evidence},
        }
    )
    await _assert_evaluation(db, event, decision)


class TestSetVariableEffect:
    @pytest.mark.asyncio
    async def test_set_variable_literal(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """set_variable with a literal value should update variables."""

        _insert_rule(
            manager,
            "set-claimed",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="set_variable", variable="task_claimed", value=True)],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables.get("task_claimed") is True

    @pytest.mark.asyncio
    async def test_set_variable_expression(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """set_variable with a string expression should evaluate it."""

        _insert_rule(
            manager,
            "increment-counter",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[
                    RuleEffect(
                        type="set_variable",
                        variable="custom_counter",
                        value="variables.get('custom_counter', 0) + 1",
                    )
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"custom_counter": 2}
        event = _make_event(HookEventType.STOP)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["custom_counter"] == 3

    @pytest.mark.asyncio
    async def test_set_variable_jinja2_template(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """set_variable with Jinja2 template should render and coerce to native type."""

        _insert_rule(
            manager,
            "increment-via-jinja",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[
                    RuleEffect(
                        type="set_variable",
                        variable="template_counter",
                        value="{{ variables.get('template_counter', 0) + 1 }}",
                    )
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"template_counter": 2}
        event = _make_event(HookEventType.STOP)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["template_counter"] == 3

    @pytest.mark.parametrize(
        "name",
        [
            "enforce_tool_schema_check",
            "unlocked_tools",
            "listed_servers",
            "consecutive_tool_blocks",
            "_last_blocked_tool",
            "edit_write_pending",
        ],
    )
    @pytest.mark.asyncio
    async def test_user_rule_effect_cannot_write_runtime_managed_variable(
        self,
        db: HubDatabase,
        manager: RuleDefinitionManager,
        name: str,
    ) -> None:
        _insert_rule(
            manager,
            f"set-{name}",
            RuleDefinitionBody(
                event=RuleTriggerEvent.NOTIFICATION,
                effects=[RuleEffect(type="set_variable", variable=name, value="changed")],
            ),
            tags=["gobby", "user", "default"],
        )

        variables: dict[str, Any] = {name: "original"}
        await _assert_evaluation(
            db,
            _make_event(HookEventType.NOTIFICATION),
            "allow",
            variables=variables,
        )

        assert variables[name] == "original"

    @pytest.mark.asyncio
    async def test_bundled_rule_effect_can_write_runtime_managed_variable(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "track-unlocked-tool",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[
                    RuleEffect(
                        type="set_variable",
                        variable="unlocked_tools",
                        value=["gobby-tasks:create_task"],
                    )
                ],
            ),
            tags=["gobby", "default"],
        )

        variables: dict[str, Any] = {"unlocked_tools": []}
        await _assert_evaluation(
            db,
            _make_event(HookEventType.AFTER_TOOL),
            "allow",
            variables=variables,
        )

        assert variables["unlocked_tools"] == ["gobby-tasks:create_task"]


class TestOnReceiptDelivery:
    """Producer-declared on_receipt mutations stage instead of durable persist."""

    @pytest.mark.asyncio
    async def test_on_receipt_set_variable_stages_with_payload(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        from gobby.hooks.receipt_effects import STAGED_EFFECTS_FIELD

        _insert_rule(
            manager,
            "remind-once",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="inject_context",
                        template="Memory reminder.",
                        delivery="on_receipt",
                    ),
                    RuleEffect(
                        type="set_variable",
                        variable="one_shot_guard",
                        value=True,
                        delivery="on_receipt",
                    ),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.SESSION_START)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert "Memory reminder." in (response.context or "")
        assert variables.get("one_shot_guard") is True
        staged = response.metadata.get(STAGED_EFFECTS_FIELD)
        assert isinstance(staged, dict)
        assert staged.get("session_variables") == {"one_shot_guard": True}
        assert staged.get("session_id") == SESSION_ID

    @pytest.mark.asyncio
    async def test_mixed_eager_and_on_receipt_stage_only_on_receipt(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        from gobby.hooks.receipt_effects import STAGED_EFFECTS_FIELD

        _insert_rule(
            manager,
            "ordinary-state",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(type="set_variable", variable="brevity_counter", value=1),
                ],
            ),
            priority=10,
        )
        _insert_rule(
            manager,
            "one-shot-guard",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="set_variable",
                        variable="one_shot_guard",
                        value=True,
                        delivery="on_receipt",
                    ),
                ],
            ),
            priority=20,
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        response = await engine.evaluate(
            _make_event(HookEventType.SESSION_START),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert variables.get("brevity_counter") == 1
        assert variables.get("one_shot_guard") is True
        staged = response.metadata.get(STAGED_EFFECTS_FIELD)
        assert isinstance(staged, dict)
        assert staged.get("session_variables") == {"one_shot_guard": True}
        assert "brevity_counter" not in staged.get("session_variables", {})

    @pytest.mark.asyncio
    async def test_on_receipt_acknowledge_variable_is_staged(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        from gobby.hooks.receipt_effects import STAGED_EFFECTS_FIELD

        _insert_rule(
            manager,
            "nudge-once",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="block",
                        reason="Write memories after the plan.",
                        acknowledge_variable="plan_memory_write_nudge_fired",
                        delivery="on_receipt",
                    ),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        response = await engine.evaluate(
            _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"}),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert response.decision == "block"
        assert "Write memories after the plan." in (response.reason or "")
        assert variables.get("plan_memory_write_nudge_fired") is True
        staged = response.metadata.get(STAGED_EFFECTS_FIELD)
        assert isinstance(staged, dict)
        assert staged.get("session_variables") == {"plan_memory_write_nudge_fired": True}

    @pytest.mark.asyncio
    async def test_on_receipt_success_variable_is_staged(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        from gobby.hooks.receipt_effects import STAGED_EFFECTS_FIELD

        _insert_rule(
            manager,
            "discover-once",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_AGENT,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "loading-skills"},
                        inject_result=True,
                        success_variable="skill_discovery_instructions_shown",
                        delivery="on_receipt",
                    ),
                ],
            ),
        )

        async def mock_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            return {"success": True, "inject_result": True, "result": {"ok": True}}

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher)
        variables: dict[str, Any] = {}
        response = await engine.evaluate(
            _make_event(HookEventType.BEFORE_AGENT),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert response.decision == "allow"
        assert variables.get("skill_discovery_instructions_shown") is True
        staged = response.metadata.get(STAGED_EFFECTS_FIELD)
        assert isinstance(staged, dict)
        assert staged.get("session_variables") == {"skill_discovery_instructions_shown": True}


class TestInjectContextEffect:
    @pytest.mark.asyncio
    async def test_inject_context_adds_system_message(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """inject_context should add template to response context."""

        _insert_rule(
            manager,
            "inject-task-context",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="inject_context",
                        template="You are working on an important task.",
                    )
                ],
            ),
        )

        event = _make_event(HookEventType.SESSION_START)
        response = await _assert_evaluation(db, event, "allow")

        context = response.context or ""
        assert "important task" in context
        # Generic (non-handoff) inject_context must NOT be sentinel-fenced —
        # fencing lives only in the session_start handoff/compact templates.
        assert INJECTED_CONTEXT_BEGIN not in context

    async def test_installed_user_profile_rule_renders_seeded_content(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """An arbitrary template renders content seeded by session start."""
        _insert_rule(
            manager,
            "synthetic-session-content",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="inject_context", template="Profile: {{ user_profile_content }}"
                    )
                ],
            ),
            tags=["default"],
        )

        event = _make_event(
            HookEventType.SESSION_START,
            data={"source": "startup"},
        )
        response = await _assert_evaluation(
            db,
            event,
            "allow",
            variables={
                "user_profile_content": "Prefers concise status updates.",
                "is_spawned_agent": False,
            },
        )

        assert "Profile: " in (response.context or "")
        assert "Prefers concise status updates." in (response.context or "")

    @pytest.mark.asyncio
    async def test_multiple_inject_context_accumulate(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Multiple inject_context effects should accumulate."""

        _insert_rule(
            manager,
            "inject-a",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[RuleEffect(type="inject_context", template="Context A.")],
            ),
            priority=10,
        )
        _insert_rule(
            manager,
            "inject-b",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[RuleEffect(type="inject_context", template="Context B.")],
            ),
            priority=20,
        )

        event = _make_event(HookEventType.SESSION_START)
        response = await _assert_evaluation(db, event, "allow")

        context = response.context or ""
        assert "Context A" in context
        assert "Context B" in context
        assert INJECTED_CONTEXT_BEGIN not in context


class TestDisplayContentEffect:
    @pytest.mark.asyncio
    async def test_template_last_writer_transient_and_logged(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "replace-display-delta",
            RuleDefinitionBody(
                event=RuleTriggerEvent.MESSAGE_DISPLAY,
                effects=[
                    RuleEffect(type="set_display_content", template="first"),
                    RuleEffect(
                        type="set_display_content",
                        template="{{ event.data.delta }} -> replacement",
                    ),
                ],
            ),
        )
        variables: dict[str, Any] = {"persisted": True}
        event = _make_event(
            HookEventType.MESSAGE_DISPLAY,
            data={"delta": "original", "turn_id": "turn-1", "message_id": "message-1"},
        )

        with patch("gobby.workflows.engine.evaluation.record_rule_evaluation") as record_evaluation:
            response = await _assert_evaluation(db, event, "allow", variables=variables)

        assert response.display_content == "original -> replacement"
        assert variables["persisted"] is True
        assert "_display_content" not in variables
        record_evaluation.assert_called_once()
        assert record_evaluation.call_args.kwargs["rule_name"] == "replace-display-delta"
        assert record_evaluation.call_args.kwargs["result"] == "allow"


class TestWhenConditions:
    @pytest.mark.asyncio
    async def test_when_true_fires(self, db: HubDatabase, manager: RuleDefinitionManager) -> None:
        """Rule with when=True condition should fire."""

        _insert_rule(
            manager,
            "conditional-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="variables.get('require_uv')",
                effects=[RuleEffect(type="block", reason="Use uv")],
            ),
        )

        event = _make_event(HookEventType.BEFORE_TOOL)
        await _assert_evaluation(db, event, "block", variables={"require_uv": True})

    @pytest.mark.asyncio
    async def test_when_false_skips(self, db: HubDatabase, manager: RuleDefinitionManager) -> None:
        """Rule with when=False condition should not fire."""

        _insert_rule(
            manager,
            "conditional-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="variables.get('require_uv')",
                effects=[RuleEffect(type="block", reason="Use uv")],
            ),
        )

        event = _make_event(HookEventType.BEFORE_TOOL)
        await _assert_evaluation(db, event, "allow", variables={"require_uv": False})

    @pytest.mark.asyncio
    async def test_when_none_always_fires(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Rule without a when condition should always fire."""

        _insert_rule(
            manager,
            "unconditional-set",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="set_variable", variable="stop_attempts", value=0)],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"stop_attempts": 5}
        event = _make_event(HookEventType.STOP)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["stop_attempts"] == 0

    @pytest.mark.asyncio
    async def test_when_error_fails_closed_when_any_effect_blocks(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "conditional-mixed-effects",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="normalize_path(tool_input.get('file_path')).endswith('.py')",
                effects=[
                    RuleEffect(type="set_variable", variable="evaluated", value=True),
                    RuleEffect(type="mcp_call", server="gobby-tasks", tool="update_task"),
                    RuleEffect(type="block", reason="Invalid write input"),
                ],
            ),
        )

        engine = RuleEngine(db)
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={"tool_name": "Write", "tool_input": {"file_path": 42}},
        )
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        assert response.decision == "block"
        assert "Invalid write input" in (response.reason or "")


class TestPriorityOrdering:
    @pytest.mark.asyncio
    async def test_rules_evaluated_in_priority_order(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Rules should be evaluated from lowest priority number (highest priority) first."""

        # Priority 20 sets x=1, priority 10 sets x=2
        # Since 10 runs first, then 20 overwrites to 1
        _insert_rule(
            manager,
            "set-x-to-1",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="set_variable", variable="x", value=1)],
            ),
            priority=20,
        )
        _insert_rule(
            manager,
            "set-x-to-2",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="set_variable", variable="x", value=2)],
            ),
            priority=10,
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        # Priority 10 runs first (x=2), then priority 20 (x=1)
        assert variables["x"] == 1


@pytest.mark.asyncio
async def test_workflow_engine_evaluate_does_not_query_rule_overrides(
    db: HubDatabase, manager: RuleDefinitionManager
) -> None:
    """The concrete RuleEngine.evaluate workflow-engine path avoids override probes."""
    _insert_rule(
        manager,
        "block-rule",
        RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[RuleEffect(type="block", reason="Blocked!")],
        ),
    )

    engine = RuleEngine(db)
    event = _make_event(HookEventType.BEFORE_TOOL)
    with patch.object(db, "fetchall", wraps=db.fetchall) as fetchall:
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

    assert response.decision == "block"
    assert all("rule_overrides" not in str(call.args[0]) for call in fetchall.call_args_list)


class TestObserveEffect:
    @pytest.mark.asyncio
    async def test_observe_appends_to_observations(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """observe effect should append an entry to _observations in variables."""

        _insert_rule(
            manager,
            "observe-tool-use",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[
                    RuleEffect(
                        type="observe",
                        category="tool_use",
                        message="Tool was used",
                    )
                ],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        await _assert_evaluation(db, event, "allow", variables=variables)
        assert "_observations" in variables
        obs_list = variables["_observations"]
        assert len(obs_list) == 1
        assert obs_list[0]["category"] == "tool_use"
        assert obs_list[0]["message"] == "Tool was used"
        assert obs_list[0]["rule"] == "observe-tool-use"
        assert "timestamp" in obs_list[0]

    @pytest.mark.asyncio
    async def test_observe_accumulates(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Multiple observe effects should accumulate entries."""

        _insert_rule(
            manager,
            "observe-a",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="observe", category="a", message="first")],
            ),
            priority=10,
        )
        _insert_rule(
            manager,
            "observe-b",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="observe", category="b", message="second")],
            ),
            priority=20,
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert len(variables["_observations"]) == 2
        assert variables["_observations"][0]["category"] == "a"
        assert variables["_observations"][1]["category"] == "b"

    @pytest.mark.asyncio
    async def test_observe_keeps_only_newest_entries(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """An oversized observation log is trimmed to the newest entries on append."""

        _insert_rule(
            manager,
            "observe-claim",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="observe", category="claim", message="latest")],
            ),
        )
        stale = [
            {"category": "claim", "message": f"old-{i}", "timestamp": "t", "rule": "r"}
            for i in range(300)
        ]
        variables: dict[str, Any] = {"_observations": stale}

        await RuleEngine(db).evaluate(
            _make_event(HookEventType.AFTER_TOOL), session_id=SESSION_ID, variables=variables
        )

        messages = [entry["message"] for entry in variables["_observations"]]
        assert len(messages) == MAX_OBSERVATIONS
        assert messages[-1] == "latest"
        assert messages[0] == f"old-{300 - MAX_OBSERVATIONS + 1}"

    @pytest.mark.asyncio
    async def test_observe_defaults_category_to_general(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """observe with no category should default to 'general'."""

        _insert_rule(
            manager,
            "observe-no-cat",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="observe", message="no category")],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["_observations"][0]["category"] == "general"

    @pytest.mark.asyncio
    async def test_observe_with_template_message(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """observe with Jinja template in message should render it."""

        _insert_rule(
            manager,
            "observe-template",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[
                    RuleEffect(
                        type="observe",
                        category="tool_use",
                        message="Used {{ event.data.get('tool_name', 'unknown') }}",
                    )
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["_observations"][0]["message"] == "Used Edit"


class TestMcpCallEffect:
    @pytest.mark.asyncio
    async def test_mcp_call_records_pending_call(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """mcp_call effect should record the call for later execution."""

        _insert_rule(
            manager,
            "memory-recall",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_AGENT,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-memory",
                        tool="recall_with_synthesis",
                        arguments={"limit": 5},
                    )
                ],
            ),
        )

        event = _make_event(HookEventType.BEFORE_AGENT)
        response = await _assert_evaluation(db, event, "allow", variables={"servers_listed": True})
        # mcp_calls should be recorded in metadata
        assert len(response.metadata.get("mcp_calls", [])) == 1
        call = response.metadata["mcp_calls"][0]
        assert call["server"] == "gobby-memory"
        assert call["tool"] == "recall_with_synthesis"


class TestVariableRebuild:
    @pytest.mark.asyncio
    async def test_later_rules_see_earlier_variable_changes(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A rule that sets a variable should affect subsequent rule conditions."""

        # Rule at priority 10: set flag = true
        _insert_rule(
            manager,
            "set-flag",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="set_variable", variable="flag", value=True)],
            ),
            priority=10,
        )
        # Rule at priority 20: block only if flag is true
        _insert_rule(
            manager,
            "conditional-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                when="variables.get('flag')",
                effects=[RuleEffect(type="block", reason="Flag was set")],
            ),
            priority=20,
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.STOP)
        await _assert_evaluation(
            db, event, "block", variables=variables, expected_reason_contains="Flag was set"
        )


class TestMcpCallToolUnwrapping:
    """Tests for unwrapping nested MCP call_tool arguments in _build_eval_context."""

    @pytest.mark.asyncio
    async def test_call_tool_unwraps_dict_arguments(self, db: HubDatabase) -> None:
        """_build_eval_context should unwrap inner arguments for call_tool events."""

        engine = RuleEngine(db)
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": {"task_id": "#1", "commit_sha": "abc123"},
                },
            },
        )
        ctx = engine._build_eval_context(event, variables={})
        assert ctx["tool_input"] == {
            "task_id": "#1",
            "commit_sha": "abc123",
            "server_name": "gobby-tasks",
            "tool_name": "close_task",
        }

    @pytest.mark.asyncio
    async def test_call_tool_outer_routing_overwrites_inner_decoys(self, db: HubDatabase) -> None:
        """Outer routing fields are authoritative when nested arguments contain decoys."""

        engine = RuleEngine(db)
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": {
                        "task_id": "#1",
                        "server_name": "decoy-server",
                        "tool_name": "decoy-tool",
                    },
                },
            },
        )

        ctx = engine._build_eval_context(event, variables={})

        assert ctx["tool_input"] == {
            "task_id": "#1",
            "server_name": "gobby-tasks",
            "tool_name": "close_task",
        }

    @pytest.mark.asyncio
    async def test_mcp_prefixed_call_tool_unwraps(self, db: HubDatabase) -> None:
        """_build_eval_context should unwrap for mcp__gobby__call_tool too."""

        engine = RuleEngine(db)
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": {"task_id": "#2", "commit_sha": "def456"},
                },
            },
        )
        ctx = engine._build_eval_context(event, variables={})
        assert ctx["tool_input"] == {
            "task_id": "#2",
            "commit_sha": "def456",
            "server_name": "gobby-tasks",
            "tool_name": "close_task",
        }

    @pytest.mark.asyncio
    async def test_call_tool_unwraps_json_string_arguments(self, db: HubDatabase) -> None:
        """_build_eval_context should parse JSON string arguments for call_tool."""

        engine = RuleEngine(db)
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": '{"task_id": "#3", "commit_sha": "ghi789"}',
                },
            },
        )
        ctx = engine._build_eval_context(event, variables={})
        assert ctx["tool_input"] == {
            "task_id": "#3",
            "commit_sha": "ghi789",
            "server_name": "gobby-tasks",
            "tool_name": "close_task",
        }

    @pytest.mark.asyncio
    async def test_regular_tool_not_unwrapped(self, db: HubDatabase) -> None:
        """_build_eval_context should NOT unwrap arguments for regular tools."""

        engine = RuleEngine(db)
        original_input = {"file_path": "/foo/bar.py", "old_string": "x", "new_string": "y"}
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={"tool_name": "Edit", "tool_input": original_input},
        )
        ctx = engine._build_eval_context(event, variables={})
        assert ctx["tool_input"] == original_input

    @pytest.mark.asyncio
    async def test_non_dict_tool_input_becomes_empty_mapping(self, db: HubDatabase) -> None:
        """Rule conditions can safely call tool_input.get() for malformed hook input."""

        engine = RuleEngine(db)
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={"tool_name": "Edit", "tool_input": "not a mapping"},
        )

        ctx = engine._build_eval_context(event, variables={})

        assert ctx["tool_input"] == {}

    @pytest.mark.asyncio
    async def test_rule_condition_sees_unwrapped_args(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """End-to-end: a rule checking tool_input.get('commit_sha') should work on inner args."""

        _insert_rule(
            manager,
            "require-commit-before-close",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="not tool_input.get('commit_sha')",
                effects=[
                    RuleEffect(
                        type="block",
                        reason="Must provide commit_sha when closing a task",
                        tools=["call_tool"],
                    )
                ],
            ),
        )

        engine = RuleEngine(db)

        # With commit_sha → should allow
        event_with = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": {"task_id": "#1", "commit_sha": "abc123"},
                },
            },
        )
        response = await engine.evaluate(event_with, session_id=SESSION_ID, variables={})
        assert response.decision == "allow"

        # Without commit_sha → should block
        event_without = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": {"task_id": "#1"},
                },
            },
        )
        response = await engine.evaluate(event_without, session_id=SESSION_ID, variables={})
        assert response.decision == "block"
        assert "commit_sha" in (response.reason or "")


class TestToggleRuleRejectsTemplate:
    def test_toggle_rule_works_for_installed(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """toggle_rule should work for installed rules."""
        from gobby.mcp_proxy.tools.workflows._rules import toggle_rule

        manager.create(
            name="installed-rule",
            definition_json=RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="block", reason="installed")],
            ).model_dump(),
            source="installed",
            enabled=False,
        )

        result = toggle_rule(manager, name="installed-rule", enabled=True)
        assert result["success"] is True
        assert result["rule"]["enabled"] is True


class TestMultipleEffects:
    """Tests for rules with multiple effects (effects: [...])."""

    @pytest.mark.asyncio
    async def test_block_and_set_variable(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Multi-effect rule with block + set_variable: variable set AND block fires."""

        _insert_rule(
            manager,
            "block-and-set",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(type="set_variable", variable="was_blocked", value=True),
                    RuleEffect(type="block", reason="Blocked with side-effect"),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert "Blocked with side-effect" in (response.reason or "")
        # Non-block effect should have fired before the block
        assert variables.get("was_blocked") is True

    @pytest.mark.asyncio
    async def test_set_variable_and_inject_context(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Multi-effect rule with set_variable + inject_context: both apply."""

        _insert_rule(
            manager,
            "set-and-inject",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(type="set_variable", variable="initialized", value=True),
                    RuleEffect(type="inject_context", template="Welcome to the session."),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.SESSION_START)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert variables.get("initialized") is True
        assert "Welcome" in (response.context or "")

    @pytest.mark.asyncio
    async def test_per_effect_when_skips_false(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Per-effect when=false should skip that effect but fire others."""

        _insert_rule(
            manager,
            "conditional-effects",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="set_variable",
                        variable="always_set",
                        value=True,
                    ),
                    RuleEffect(
                        type="set_variable",
                        variable="conditionally_set",
                        value=True,
                        when="variables.get('should_set')",
                    ),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"should_set": False}
        event = _make_event(HookEventType.SESSION_START)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("always_set") is True
        assert variables.get("conditionally_set") is None

    @pytest.mark.asyncio
    async def test_per_effect_when_fires_true(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Per-effect when=true should fire that effect."""

        _insert_rule(
            manager,
            "conditional-effects",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="set_variable",
                        variable="always_set",
                        value=True,
                    ),
                    RuleEffect(
                        type="set_variable",
                        variable="conditionally_set",
                        value=True,
                        when="variables.get('should_set')",
                    ),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"should_set": True}
        event = _make_event(HookEventType.SESSION_START)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("always_set") is True
        assert variables.get("conditionally_set") is True

    def test_validation_no_effects_error(self) -> None:
        """Omitting effects should raise ValidationError."""
        import pydantic

        with pytest.raises(pydantic.ValidationError, match="required and must be non-empty"):
            RuleDefinitionBody(event=RuleTriggerEvent.STOP)

    def test_validation_multiple_block_effects_error(self) -> None:
        """Multiple block effects in effects list should raise ValidationError."""
        import pydantic

        with pytest.raises(pydantic.ValidationError, match="one.*block"):
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(type="block", reason="first"),
                    RuleEffect(type="block", reason="second"),
                ],
            )

    @pytest.mark.asyncio
    async def test_multiple_mcp_calls(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Multi-effect rule with multiple mcp_call effects should record all."""

        _insert_rule(
            manager,
            "multi-mcp",
            RuleDefinitionBody(
                event=RuleTriggerEvent.PRE_COMPACT,
                effects=[
                    RuleEffect(type="mcp_call", server="gobby-tasks", tool="backup_tasks"),
                    RuleEffect(type="mcp_call", server="gobby-memory", tool="backup_memories"),
                ],
            ),
        )

        engine = RuleEngine(db)
        event = _make_event(HookEventType.PRE_COMPACT)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        assert response.decision == "allow"
        calls = response.metadata.get("mcp_calls", [])
        assert len(calls) == 2
        assert [(call["server"], call["tool"]) for call in calls] == [
            ("gobby-tasks", "backup_tasks"),
            ("gobby-memory", "backup_memories"),
        ]


class TestBeforeToolBlockTracking:
    """Tests for engine tracking of blocked BEFORE_TOOL attempts."""

    @pytest.mark.asyncio
    async def test_before_tool_block_records_last_blocked_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A before_tool block should record the blocked tool name only."""

        _insert_rule(
            manager,
            "block-edit",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="No editing", tools=["Edit"])],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("_last_blocked_tool") == "Edit"
        assert variables.get("_last_blocked_rule_name") == "block-edit"
        assert variables.get("_last_blocked_reason") == (
            "Rule enforced by Gobby: [block-edit]\nNo editing"
        )
        assert variables.get("tool_block_pending") is None

    @pytest.mark.asyncio
    async def test_subagent_block_records_in_its_own_context(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A subagent's blocked call never becomes the parent's last blocked tool."""

        _insert_rule(
            manager,
            "block-edit",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="No editing", tools=["Edit"])],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit", "agent_id": "a1"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("_last_blocked_tool") is None
        assert variables["_last_blocked_scopes"]["a1"]["_last_blocked_tool"] == "Edit"

    @pytest.mark.asyncio
    async def test_tool_block_pending_not_set_on_stop_block(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending should NOT be set on stop event blocks."""

        _insert_rule(
            manager,
            "block-stop",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="block", reason="Cannot stop yet")],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.STOP)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("tool_block_pending") is None

    @pytest.mark.asyncio
    async def test_before_tool_block_with_multi_effect_tracks_tool_name(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A multi-effect before_tool block should still track the blocked tool."""

        _insert_rule(
            manager,
            "multi-with-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(type="set_variable", variable="x", value=42),
                    RuleEffect(type="block", reason="Blocked"),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("_last_blocked_tool") == "Edit"
        assert variables.get("_last_blocked_rule_name") == "multi-with-block"
        assert variables.get("_last_blocked_reason") == (
            "Rule enforced by Gobby: [multi-with-block]\nBlocked"
        )
        assert variables.get("tool_block_pending") is not True
        assert variables.get("x") == 42

    @pytest.mark.asyncio
    async def test_tool_block_pending_cleared_on_successful_after_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending should be auto-cleared by the engine on successful after_tool."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "tool_block_pending": True,
            "_last_blocked_tool": "Edit",
            "_last_blocked_rule_name": "block-edit",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-edit]\nNo editing",
        }
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is False
        assert variables["_last_blocked_tool"] == ""
        assert variables["_last_blocked_rule_name"] == ""
        assert variables["_last_blocked_reason"] == ""

    @pytest.mark.asyncio
    async def test_tool_block_pending_not_cleared_on_failed_after_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending should NOT be cleared on failed after_tool."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"tool_block_pending": True}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        event.metadata["is_failure"] = True
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is True

    @pytest.mark.asyncio
    async def test_subagent_tool_outcome_stays_in_its_own_context(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A subagent's failure never holds the parent's stop, and its success never clears it."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        failed = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit", "agent_id": "a1"})
        failed.metadata["is_failure"] = True
        await engine.evaluate(failed, session_id=SESSION_ID, variables=variables)

        assert variables.get("tool_block_pending") is None
        assert variables["_last_blocked_scopes"]["a1"]["tool_block_pending"] is True

        variables["tool_block_pending"] = True
        succeeded = _make_event(
            HookEventType.AFTER_TOOL, data={"tool_name": "Edit", "agent_id": "a2"}
        )
        await engine.evaluate(succeeded, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is True

    @pytest.mark.asyncio
    async def test_success_keeps_edit_state_while_this_context_failed(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A non-edit success keeps edit state while its own context has a failure pending."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True, "tool_block_pending": True}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["edit_write_pending"] is True
        assert variables["tool_block_pending"] is False

    @pytest.mark.parametrize(
        "payload,expected_pending",
        [
            pytest.param({"success": True}, False, id="payload-success"),
            pytest.param(
                {"success": False, "error": "close_review_required"},
                True,
                id="payload-failure",
            ),
        ],
    )
    async def test_provider_success_tracks_mcp_payload_despite_stale_error_alias(
        self,
        db: HubDatabase,
        manager: RuleDefinitionManager,
        payload: dict[str, Any],
        expected_pending: bool,
    ) -> None:
        """Provider success outranks stale aliases while preserving MCP payload failure."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"tool_block_pending": True}
        event = _make_event(
            HookEventType.AFTER_TOOL,
            data={
                "tool_name": "mcp__gobby__call_tool",
                "is_error": True,
                "tool_output": payload,
            },
        )
        event.metadata["is_failure"] = False
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is expected_pending


class TestConsecutiveToolBlocks:
    """Tests for consecutive tool block detection (engine-level safety)."""

    @pytest.mark.asyncio
    async def test_counter_increments_on_consecutive_block(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Counter should increment when the same blocked tool is retried."""

        _insert_rule(
            manager,
            "block-edit",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="No editing", tools=["Edit"])],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"_last_blocked_tool": "Edit"}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["consecutive_tool_blocks"] == 1

    @pytest.mark.asyncio
    async def test_short_circuit_fires_at_threshold(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """At the threshold the retry-limit rule blocks before other rules take effect."""
        install_retry_limit_rule(db)

        # Insert a rule with set_variable to prove its side effect never runs
        _insert_rule(
            manager,
            "block-edit-with-side-effect",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(type="set_variable", variable="rule_ran", value=True),
                    RuleEffect(type="block", reason="No editing", tools=["Edit"]),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "consecutive_tool_blocks": 3,
            "_last_blocked_tool": "Edit",
            "_last_blocked_rule_name": "block-edit",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-edit]\nNo editing",
            "max_consecutive_blocked_tool_attempts": 5,
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert response.reason is not None
        assert response.reason.startswith(
            f"Rule enforced by Gobby: [{SYNTHETIC_RETRY_LIMIT_RULE}]\n"
            f"{SYNTHETIC_ESCALATION_PREFIX}: Edit x5 | "
            "Rule enforced by Gobby: [block-edit]\nNo editing"
        )
        assert variables.get("rule_ran") is None

    @pytest.mark.asyncio
    async def test_short_circuit_fallback_when_original_reason_unavailable(
        self, db: HubDatabase
    ) -> None:
        """The threshold block still fires when no original reason was stored."""
        install_retry_limit_rule(db)
        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "consecutive_tool_blocks": 3,
            "_last_blocked_tool": "Edit",
            "max_consecutive_blocked_tool_attempts": 5,
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert response.reason is not None
        assert response.reason.endswith(f"{SYNTHETIC_ESCALATION_PREFIX}: Edit x5 | none")

    @pytest.mark.asyncio
    async def test_counter_resets_on_successful_after_tool(self, db: HubDatabase) -> None:
        """Counter should reset to 0 on successful after_tool."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "consecutive_tool_blocks": 3,
            "_last_blocked_tool": "Edit",
            "_last_blocked_rule_name": "block-edit",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-edit]\nNo editing",
        }
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["consecutive_tool_blocks"] == 0
        assert variables["_last_blocked_tool"] == ""
        assert variables["_last_blocked_rule_name"] == ""
        assert variables["_last_blocked_reason"] == ""

    @pytest.mark.asyncio
    async def test_counter_resets_on_turn_start_boundary(self, db: HubDatabase) -> None:
        """Counter should reset to 0 on the semantic turn_start boundary."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "consecutive_tool_blocks": 5,
            "_last_blocked_tool": "Edit",
            "_last_blocked_rule_name": "block-edit",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-edit]\nNo editing",
        }
        event = _make_event(HookEventType.BEFORE_AGENT)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["consecutive_tool_blocks"] == 0
        assert variables["_last_blocked_tool"] == ""
        assert variables["_last_blocked_rule_name"] == ""
        assert variables["_last_blocked_reason"] == ""

    @pytest.mark.asyncio
    async def test_counter_not_incremented_when_block_pending_false(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """First block should NOT touch the counter when no blocked tool is tracked."""

        _insert_rule(
            manager,
            "block-edit",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="No editing", tools=["Edit"])],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("consecutive_tool_blocks", 0) == 0

    @pytest.mark.asyncio
    async def test_counter_not_reset_on_failed_after_tool(self, db: HubDatabase) -> None:
        """Counter should NOT reset on failed after_tool."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "consecutive_tool_blocks": 2,
            "_last_blocked_tool": "Edit",
            "_last_blocked_rule_name": "block-edit",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-edit]\nNo editing",
        }
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        event.metadata["is_failure"] = True
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["consecutive_tool_blocks"] == 2
        assert variables["_last_blocked_tool"] == "Edit"
        assert variables["_last_blocked_rule_name"] == "block-edit"
        assert variables["_last_blocked_reason"] == (
            "Rule enforced by Gobby: [block-edit]\nNo editing"
        )


class TestNoRules:
    @pytest.mark.asyncio
    async def test_no_matching_rules_allows(self, db: HubDatabase) -> None:
        """When no rules match the event, the response should allow."""

        engine = RuleEngine(db)
        event = _make_event(HookEventType.BEFORE_TOOL)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        assert response.decision == "allow"


class TestOverrideCollectsMcpCalls:
    """Tests that mcp_call effects fire even when override decisions apply."""

    @pytest.mark.asyncio
    async def test_tool_block_pending_still_collects_mcp_calls(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """When tool_block_pending blocks a stop, mcp_call effects should still be collected."""

        _insert_rule(
            manager,
            "background-on-response",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-memory",
                        tool="surface_memories",
                        arguments={"session_id": "test"},
                        background=True,
                    )
                ],
            ),
            priority=11,
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"tool_block_pending": True}
        event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert "tool-failure-recovery" in (response.reason or "")
        # The critical assertion: mcp_calls must be collected despite the override block
        calls = response.metadata.get("mcp_calls", [])
        assert len(calls) == 1
        assert calls[0]["tool"] == "surface_memories"
        # tool_block_pending should still be cleared
        assert variables["tool_block_pending"] is False

    @pytest.mark.asyncio
    async def test_force_allow_stop_still_collects_mcp_calls(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """When force_allow_stop allows a stop, mcp_call effects should still be collected."""

        _insert_rule(
            manager,
            "background-on-response",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-memory",
                        tool="surface_memories",
                        arguments={"session_id": "test"},
                        background=True,
                    )
                ],
            ),
            priority=11,
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"force_allow_stop": True}
        event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        calls = response.metadata.get("mcp_calls", [])
        assert len(calls) == 1
        assert calls[0]["tool"] == "surface_memories"
        assert variables["force_allow_stop"] is False

    @pytest.mark.asyncio
    async def test_override_block_trumps_rule_evaluated_allow(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending override should block even when no rules produce a block."""

        # Only a set_variable rule — no block rules
        _insert_rule(
            manager,
            "harmless-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="set_variable", variable="ran", value=True)],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"tool_block_pending": True}
        event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert variables.get("ran") is True  # rule loop still ran

    @pytest.mark.asyncio
    async def test_force_allow_trumps_rule_evaluated_block(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """force_allow_stop override should allow even when rules produce a block."""

        _insert_rule(
            manager,
            "block-stop",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="block", reason="Cannot stop yet")],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"force_allow_stop": True}
        event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"


class TestMcpCallTemplateRendering:
    """Tests for Jinja2 template rendering in mcp_call effect arguments."""

    @pytest.mark.asyncio
    async def test_mcp_call_template_rendering(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Template expressions in mcp_call arguments should be rendered."""

        _insert_rule(
            manager,
            "synthetic-background-template",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                when="variables.get('fixture_target')",
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-workflows",
                        tool="run_pipeline",
                        arguments={"name": "{{ fixture_target }}"},
                        background=True,
                    ),
                ],
            ),
        )

        event = _make_event(HookEventType.SESSION_START)
        engine = RuleEngine(db)
        variables: dict[str, Any] = {"fixture_target": "fixture-value"}
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        mcp_calls = response.metadata.get("mcp_calls", [])
        assert len(mcp_calls) == 1
        call = mcp_calls[0]
        assert call["server"] == "gobby-workflows"
        assert call["tool"] == "run_pipeline"
        assert call["arguments"]["name"] == "fixture-value"
        assert call["background"] is True

    @pytest.mark.asyncio
    async def test_mcp_call_static_args_passthrough(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Non-template arguments should pass through unchanged."""

        _insert_rule(
            manager,
            "static-mcp-call",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-tasks",
                        tool="list_tasks",
                        arguments={"status": "open", "limit": 10},
                    ),
                ],
            ),
        )

        event = _make_event(HookEventType.SESSION_START)
        engine = RuleEngine(db)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        mcp_calls = response.metadata.get("mcp_calls", [])
        assert len(mcp_calls) == 1
        call = mcp_calls[0]
        assert call["arguments"]["status"] == "open"
        assert call["arguments"]["limit"] == 10


class TestToolBlockPendingScopeAware:
    """Tests for scope-aware tool_block_pending clearing."""

    @pytest.mark.asyncio
    async def test_tool_block_pending_clears_for_any_successful_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending SHOULD clear when any tool succeeds (scope-agnostic)."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "tool_block_pending": True,
            "_last_blocked_tool": "Write",
            "_last_blocked_rule_name": "block-write",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-write]\nNo writing",
        }
        # A different tool (Read) succeeds — should still clear the pending flag
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is False
        assert variables["_last_blocked_tool"] == ""
        assert variables["_last_blocked_rule_name"] == ""
        assert variables["_last_blocked_reason"] == ""

    @pytest.mark.asyncio
    async def test_tool_block_pending_clears_for_matching_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending should clear when the same tool succeeds."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "tool_block_pending": True,
            "_last_blocked_tool": "Write",
            "_last_blocked_rule_name": "block-write",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-write]\nNo writing",
        }
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Write"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is False
        assert variables["_last_blocked_tool"] == ""
        assert variables["_last_blocked_rule_name"] == ""
        assert variables["_last_blocked_reason"] == ""

    @pytest.mark.asyncio
    async def test_tool_block_pending_clears_when_no_last_blocked_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """tool_block_pending should clear when _last_blocked_tool is empty (legacy compat)."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "tool_block_pending": True,
            "_last_blocked_tool": "",
            "_last_blocked_rule_name": "legacy-block",
            "_last_blocked_reason": "Rule enforced by Gobby: [legacy-block]\nLegacy block",
        }
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["tool_block_pending"] is False
        assert variables["_last_blocked_rule_name"] == ""
        assert variables["_last_blocked_reason"] == ""

    @pytest.mark.asyncio
    async def test_parallel_scenario_edit_fails_read_succeeds(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Parallel calls: Edit pre-tool fires, Edit fails, Read succeeds — edit_write_pending stays True."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}

        # Edit pre-tool fires → sets edit_write_pending
        before_event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(before_event, session_id=SESSION_ID, variables=variables)
        assert variables.get("edit_write_pending") is True

        # Edit fails → sets tool_block_pending
        fail_event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        fail_event.metadata["is_failure"] = True
        await engine.evaluate(fail_event, session_id=SESSION_ID, variables=variables)
        assert variables["tool_block_pending"] is True
        # edit_write_pending should NOT be cleared by a failed edit
        assert variables.get("edit_write_pending") is True

        # Read succeeds (sibling cancelled call) — edit_write_pending still True
        success_event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(success_event, session_id=SESSION_ID, variables=variables)

        # edit_write_pending is the safety net — Read doesn't clear it
        assert variables.get("edit_write_pending") is True


class TestEditWritePending:
    """Tests for edit_write_pending lifecycle tracking."""

    @pytest.mark.asyncio
    async def test_edit_write_pending_set_on_before_tool(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """edit_write_pending should be set True when Edit/Write pre-tool fires."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("edit_write_pending") is True

    @pytest.mark.asyncio
    async def test_edit_write_pending_set_for_write(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """edit_write_pending should be set for Write tool too."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Write"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("edit_write_pending") is True

    @pytest.mark.asyncio
    async def test_edit_write_pending_set_for_apply_patch(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Normalized apply_patch should participate in edit-write recovery."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={
                "tool_name": "apply_patch",
                "tool_input": (
                    "*** Begin Patch\n*** Update File: src/main.py\n@@\n*** End Patch\n"
                ),
            },
        )
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("edit_write_pending") is True

    @pytest.mark.asyncio
    async def test_edit_write_pending_set_for_shell_write(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """High-confidence shell writes should participate in edit recovery."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={"tool_name": "Bash", "tool_input": {"command": "printf hi > src/main.py"}},
        )
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("edit_write_pending") is True

    @pytest.mark.asyncio
    async def test_edit_write_pending_not_set_for_read(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """edit_write_pending should NOT be set for non-edit tools like Read."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("edit_write_pending") is not True

    @pytest.mark.asyncio
    async def test_edit_write_pending_cleared_on_success(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """edit_write_pending should clear on successful Edit/Write post-tool."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["edit_write_pending"] is False

    @pytest.mark.asyncio
    async def test_edit_write_pending_cleared_on_apply_patch_success(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Successful normalized apply_patch should clear edit_write_pending."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True}
        event = _make_event(
            HookEventType.AFTER_TOOL,
            data={
                "tool_name": "apply_patch",
                "tool_input": (
                    "*** Begin Patch\n*** Update File: src/main.py\n@@\n*** End Patch\n"
                ),
            },
        )
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["edit_write_pending"] is False

    @pytest.mark.asyncio
    async def test_edit_write_pending_not_cleared_on_failure(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """edit_write_pending should NOT clear on failed Edit/Write post-tool."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        event.metadata["is_failure"] = True
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["edit_write_pending"] is True

    @pytest.mark.asyncio
    async def test_edit_write_pending_blocks_stop(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Stop should be blocked when edit_write_pending is True."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True}
        event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert response.reason is not None and "edit-write-recovery" in response.reason

    @pytest.mark.asyncio
    async def test_edit_write_pending_stop_allowed_after_success(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Stop should be allowed after edit_write_pending is cleared by success."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True}

        # Successful Edit clears the flag
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Edit"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        assert variables["edit_write_pending"] is False

        # Now stop should be allowed
        stop_event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(stop_event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "allow"

    @pytest.mark.asyncio
    async def test_edit_write_pending_circuit_breaker(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Circuit breaker: after 3 stop blocks, allow stop and clear flag."""

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True, "edit_write_stop_blocks": 0}

        # Blocks 1, 2, 3
        for i in range(3):
            event = _make_event(HookEventType.STOP)
            response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
            assert response.decision == "block", f"Block {i + 1} should block"

        assert variables["edit_write_stop_blocks"] == 3

        # 4th attempt — circuit breaker trips, allow stop
        event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "allow"
        assert variables["edit_write_pending"] is False
        assert variables["edit_write_stop_blocks"] == 0

    @pytest.mark.asyncio
    async def test_edit_write_pending_cleared_when_blocked_by_rule(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Edit blocked by a declarative rule should clear edit_write_pending.

        Regression test: when fixture-definition-55b74807 blocks an Edit,
        edit_write_pending stayed True, causing edit-write-recovery to
        loop on every stop attempt.
        """
        # Install a rule that blocks Edit on before_tool
        _insert_rule(
            manager,
            "block-edit-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                tools=["Edit"],
                effects=[RuleEffect(type="block", reason="No task claimed")],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}

        # Fire before_tool for Edit — rule blocks it
        edit_event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        response = await engine.evaluate(edit_event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "block"

        # edit_write_pending should be cleared since the edit was rule-blocked
        assert variables.get("edit_write_pending") is False

        # Stop should now be allowed — a gate-blocked edit is not a tool execution failure
        stop_event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(stop_event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "allow"

    @pytest.mark.asyncio
    async def test_subagent_edit_blocked_by_rule_clears_only_its_own_pending(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """A rule-blocked subagent Edit clears that subagent's pending state, not the parent's."""
        _insert_rule(
            manager,
            "block-edit-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                tools=["Edit"],
                effects=[RuleEffect(type="block", reason="No task claimed")],
            ),
        )

        engine = RuleEngine(db)
        # The parent's own Edit is still in flight.
        variables: dict[str, Any] = {"edit_write_pending": True}

        edit_event = _make_event(
            HookEventType.BEFORE_TOOL, data={"tool_name": "Edit", "agent_id": "a1"}
        )
        response = await engine.evaluate(edit_event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "block"

        assert variables["_last_blocked_scopes"]["a1"]["edit_write_pending"] is False
        assert variables["edit_write_pending"] is True

        stop_event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(stop_event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "block"
        assert "edit-write-recovery" in (response.reason or "")

    @pytest.mark.asyncio
    async def test_edit_write_pending_cleared_by_non_edit_success(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Any successful non-edit tool should clear a stale edit_write_pending flag.

        Regression test: edit_write_pending could stay True after Edit succeeded
        (e.g. AFTER_TOOL lost or tool_name mismatch), causing false-positive
        edit-write-recovery blocks on stop.
        """
        engine = RuleEngine(db)
        # Simulate stale flag (Edit succeeded but flag wasn't cleared)
        variables: dict[str, Any] = {"edit_write_pending": True}

        # Successful Read should clear the stale flag
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["edit_write_pending"] is False

        # Stop should be allowed
        stop_event = _make_event(HookEventType.STOP)
        response = await engine.evaluate(stop_event, session_id=SESSION_ID, variables=variables)
        assert response.decision == "allow"

    @pytest.mark.asyncio
    async def test_edit_write_pending_not_cleared_by_failed_non_edit(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Failed non-edit tool should NOT clear edit_write_pending."""
        engine = RuleEngine(db)
        variables: dict[str, Any] = {"edit_write_pending": True}

        # Failed Bash should NOT clear the flag
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Bash"})
        event.metadata["is_failure"] = True
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables["edit_write_pending"] is True


class TestInlineMcpCallDispatch:
    """Tests for inline mcp_call dispatch (inject_result atomicity)."""

    @pytest.mark.asyncio
    async def test_inline_dispatch_success_formats_get_skill_as_directive(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Daemon-side get_skill inject_result should format a fetch directive."""
        _insert_rule(
            manager,
            "inject-skill",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                    ),
                    RuleEffect(
                        type="set_variable",
                        variable="injected",
                        value=True,
                    ),
                ],
            ),
        )

        async def mock_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            return {
                "success": True,
                "inject_result": True,
                "result": {"skill": {"name": "python", "content": "# Python skill content"}},
            }

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher)
        variables: dict[str, Any] = {}
        event = _make_event(data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.context == skill_fetch_directive("python")
        assert "# Python skill content" not in (response.context or "")
        # Variable should be set (inline dispatch succeeded)
        assert variables.get("injected") is True
        # Should NOT appear in deferred mcp_calls
        assert len(response.metadata.get("mcp_calls", [])) == 0

    @pytest.mark.asyncio
    async def test_inline_dispatch_failure_without_block_flag_continues(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """An unflagged inline failure has the same allow behavior as deferred dispatch."""
        _insert_rule(
            manager,
            "inject-skill-fail",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                    ),
                    RuleEffect(
                        type="set_variable",
                        variable="injected",
                        value=True,
                    ),
                ],
            ),
        )

        async def mock_dispatcher_fail(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            return {"success": False, "result": {"error": "skill not found"}}

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher_fail)
        variables: dict[str, Any] = {}
        event = _make_event(data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert variables.get("injected") is True
        # No deferred calls either
        assert len(response.metadata.get("mcp_calls", [])) == 0

    @pytest.mark.asyncio
    async def test_inline_dispatch_timeout_cancels_and_continues(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "inject-skill-timeout",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                        timeout_seconds=0.01,
                    ),
                    RuleEffect(type="set_variable", variable="completed", value=True),
                ],
            ),
        )
        cancelled = asyncio.Event()

        async def stalled_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            try:
                await asyncio.Event().wait()
                return {"success": True}
            finally:
                cancelled.set()

        engine = RuleEngine(db, mcp_dispatcher=stalled_dispatcher)
        variables: dict[str, Any] = {}

        response = await engine.evaluate(
            _make_event(data={"tool_name": "Read"}),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert response.decision == "allow"
        assert variables["completed"] is True
        assert cancelled.is_set()

    @pytest.mark.asyncio
    async def test_inline_dispatch_timeout_honors_block_on_failure(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "inject-skill-timeout-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                        block_on_failure=True,
                        timeout_seconds=0.01,
                    )
                ],
            ),
        )

        async def stalled_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            await asyncio.Event().wait()
            return {"success": True}

        engine = RuleEngine(db, mcp_dispatcher=stalled_dispatcher)

        response = await engine.evaluate(
            _make_event(data={"tool_name": "Read"}),
            session_id=SESSION_ID,
            variables={},
        )

        assert response.decision == "block"
        assert "timed out after 0.01s" in (response.reason or "")

    @pytest.mark.asyncio
    async def test_inline_dispatch_exception_without_block_flag_continues(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """An unflagged inline exception has the same allow behavior as deferred dispatch."""
        _insert_rule(
            manager,
            "inject-skill-exc",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                    ),
                    RuleEffect(
                        type="set_variable",
                        variable="injected",
                        value=True,
                    ),
                ],
            ),
        )

        async def mock_dispatcher_raise(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            raise RuntimeError("connection refused")

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher_raise)
        variables: dict[str, Any] = {}
        event = _make_event(data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert variables.get("injected") is True

    @pytest.mark.asyncio
    async def test_inline_dispatch_failure_honors_block_on_failure(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "inject-skill-block-on-failure",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                        block_on_failure=True,
                    ),
                    RuleEffect(type="set_variable", variable="completed", value=True),
                ],
            ),
        )

        async def mock_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            return {"success": False, "result": {"error": "skill not found"}}

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher)
        variables: dict[str, Any] = {}
        response = await engine.evaluate(
            _make_event(data={"tool_name": "Read"}),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert response.decision == "block"
        assert "Auto-heal prerequisite failed: gobby-skills/get_skill: skill not found" in (
            response.reason or ""
        )
        assert variables.get("completed") is True

    @pytest.mark.asyncio
    async def test_inline_dispatch_success_honors_block_on_success(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "inject-skill-block-on-success",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                        block_on_success=True,
                    ),
                    RuleEffect(type="set_variable", variable="completed", value=True),
                ],
            ),
        )

        async def mock_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            return {
                "success": True,
                "result": {"skill": {"name": "python", "content": "# Python"}},
            }

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher)
        variables: dict[str, Any] = {}
        response = await engine.evaluate(
            _make_event(data={"tool_name": "Read"}),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert response.decision == "block"
        assert "Intercepted by gobby-skills/get_skill — see context below." in (
            response.reason or ""
        )
        assert variables.get("completed") is True

    @pytest.mark.asyncio
    async def test_non_inject_mcp_call_still_deferred(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """mcp_call without inject_result should still be deferred."""
        _insert_rule(
            manager,
            "background-call",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-memory",
                        tool="recall",
                        arguments={"limit": 5},
                        timeout_seconds=1.5,
                    ),
                ],
            ),
        )

        call_count = 0

        async def mock_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            nonlocal call_count
            call_count += 1
            return {"success": True, "result": {}}

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher)
        event = _make_event(data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        # Should be deferred, not dispatched inline
        assert call_count == 0
        assert len(response.metadata.get("mcp_calls", [])) == 1
        assert response.metadata["mcp_calls"][0]["timeout_seconds"] == 1.5

    @pytest.mark.asyncio
    async def test_no_dispatcher_falls_back_to_deferred(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """inject_result mcp_call without dispatcher falls back to deferred."""
        _insert_rule(
            manager,
            "inject-no-dispatcher",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                    ),
                ],
            ),
        )

        engine = RuleEngine(db, mcp_dispatcher=None)
        event = _make_event(data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        # Should fall back to deferred
        assert len(response.metadata.get("mcp_calls", [])) == 1
        assert response.metadata["mcp_calls"][0]["inject_result"] is True

    @pytest.mark.asyncio
    async def test_background_inject_result_still_deferred(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Background mcp_call with inject_result should still be deferred."""
        _insert_rule(
            manager,
            "bg-inject",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[
                    RuleEffect(
                        type="mcp_call",
                        server="gobby-skills",
                        tool="get_skill",
                        arguments={"name": "python"},
                        inject_result=True,
                        background=True,
                    ),
                ],
            ),
        )

        call_count = 0

        async def mock_dispatcher(
            server: str, tool: str, args: dict[str, Any], event: Any
        ) -> dict[str, Any]:
            nonlocal call_count
            call_count += 1
            return {"success": True, "result": {}}

        engine = RuleEngine(db, mcp_dispatcher=mock_dispatcher)
        event = _make_event(data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        # Background should NOT dispatch inline
        assert call_count == 0
        assert len(response.metadata.get("mcp_calls", [])) == 1


class TestRuleEngineHelpers:
    """Tests for internal helper methods of RuleEngine."""

    def test_get_tool_identity_regular_tool(self) -> None:
        """Regular tool name is returned as-is."""
        from gobby.workflows.engine.core import _get_tool_identity

        assert _get_tool_identity({"tool_name": "Edit"}) == "Edit"
        assert _get_tool_identity({"tool_name": "Read"}) == "Read"

    def test_get_tool_identity_mcp_call_tool(self) -> None:
        """MCP call_tool returns 'server:tool' identity."""
        from gobby.workflows.engine.core import _get_tool_identity

        result = _get_tool_identity(
            {
                "tool_name": "call_tool",
                "tool_input": {"server_name": "gobby-tasks", "tool_name": "list_tasks"},
            }
        )
        assert result == "gobby-tasks:list_tasks"

    def test_get_tool_identity_mcp_gobby_call_tool(self) -> None:
        """mcp__gobby__call_tool returns 'server:tool' identity."""
        from gobby.workflows.engine.core import _get_tool_identity

        result = _get_tool_identity(
            {
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {"server_name": "gobby-memory", "tool_name": "store"},
            }
        )
        assert result == "gobby-memory:store"

    def test_get_tool_identity_native_mcp_tool(self) -> None:
        """Native mcp__server__tool names return 'server:tool' identity."""
        from gobby.workflows.engine.core import _get_tool_identity

        result = _get_tool_identity({"tool_name": "mcp__gobby-tasks__list_tasks"})

        assert result == "gobby-tasks:list_tasks"

    def test_get_tool_identity_mcp_missing_fields(self) -> None:
        """MCP call_tool without server/tool returns tool_name."""
        from gobby.workflows.engine.core import _get_tool_identity

        result = _get_tool_identity(
            {
                "tool_name": "call_tool",
                "tool_input": {},
            }
        )
        assert result == "call_tool"

    def test_get_tool_identity_mcp_non_dict_input(self) -> None:
        """MCP call_tool with non-dict tool_input returns tool_name."""
        from gobby.workflows.engine.core import _get_tool_identity

        result = _get_tool_identity(
            {
                "tool_name": "call_tool",
                "tool_input": "not a dict",
            }
        )
        assert result == "call_tool"

    def test_mcp_tool_matches_exact(self) -> None:
        """Exact MCP tool key match."""
        assert RuleEngine._mcp_tool_matches("gobby-tasks:list", ["gobby-tasks:list"]) is True

    def test_mcp_tool_matches_wildcard(self) -> None:
        """Wildcard 'server:*' match."""
        assert RuleEngine._mcp_tool_matches("gobby-tasks:list", ["gobby-tasks:*"]) is True

    def test_mcp_tool_no_match(self) -> None:
        """No match returns False."""
        assert RuleEngine._mcp_tool_matches("gobby-tasks:list", ["other:*"]) is False
        assert RuleEngine._mcp_tool_matches("gobby-tasks:list", ["other:list"]) is False

    def test_is_expression_true(self) -> None:
        """Expression-like strings should be detected."""
        engine = RuleEngine.__new__(RuleEngine)
        assert engine.is_expression("variables.get('x')") is True
        assert engine.is_expression("len(items)") is True
        assert engine.is_expression("a + b") is True
        assert engine.is_expression("x and y") is True
        assert engine.is_expression("x not y") is True
        assert engine.is_expression("assistant_response_matches_any(['In summary'])") is True
        assert (
            engine.is_expression(
                """
                assistant_response_matches_any([
                    'In summary',
                ])
                """
            )
            is True
        )

    def test_is_expression_false(self) -> None:
        """Literal strings should not be detected as expressions."""
        engine = RuleEngine.__new__(RuleEngine)
        assert engine.is_expression("hello world") is False
        assert engine.is_expression("42") is False
        assert engine.is_expression("true") is False

    def test_coerce_rendered_value(self) -> None:
        """Test _coerce_rendered_value for bool, int, float, string."""
        assert RuleEngine._coerce_rendered_value("true") is True
        assert RuleEngine._coerce_rendered_value("True") is True
        assert RuleEngine._coerce_rendered_value("false") is False
        assert RuleEngine._coerce_rendered_value("42") == 42
        assert RuleEngine._coerce_rendered_value("3.14") == 3.14
        assert RuleEngine._coerce_rendered_value("hello") == "hello"
        assert RuleEngine._coerce_rendered_value("  True  ") is True

    def test_render_template_no_braces(self, db: HubDatabase) -> None:
        """Template without {{ }} is returned as-is."""
        engine = RuleEngine(db)
        result = engine._render_template("plain text", {}, {})
        assert result == "plain text"

    def test_render_template_raises_on_unsafe_attribute_access(self, db: HubDatabase) -> None:
        engine = RuleEngine(db)

        with pytest.raises(SecurityError):
            engine._render_template("{{ [].__class__.__mro__ }}", {}, {})

    def test_has_pending_messages_empty_session(self, db: HubDatabase) -> None:
        """_has_pending_messages returns False for empty session_id."""
        engine = RuleEngine(db)
        assert engine._has_pending_messages("") is False

    def test_pending_message_count_empty_session(self, db: HubDatabase) -> None:
        """_pending_message_count returns 0 for empty session_id."""
        engine = RuleEngine(db)
        assert engine._pending_message_count("") == 0

    def test_has_pending_messages_no_messages(self, db: HubDatabase) -> None:
        """_has_pending_messages returns False when no messages exist."""
        engine = RuleEngine(db)
        result = engine._has_pending_messages(NONEXISTENT_SESSION_ID)
        assert result is False

    def test_pending_message_count_no_messages(self, db: HubDatabase) -> None:
        """_pending_message_count returns 0 when no messages exist."""
        engine = RuleEngine(db)
        result = engine._pending_message_count(NONEXISTENT_SESSION_ID)
        assert result == 0


class TestCatastrophicFailure:
    """Tests for catastrophic failure detection."""

    @pytest.mark.asyncio
    async def test_catastrophic_failure_sets_force_allow_stop(self, db: HubDatabase) -> None:
        """Catastrophic failure in tool output should set force_allow_stop."""
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(
            HookEventType.AFTER_TOOL,
            data={"tool_name": "Bash", "tool_output": "Error: rate limit exceeded"},
        )
        event.metadata["is_failure"] = True
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("force_allow_stop") is True

    @pytest.mark.asyncio
    async def test_non_catastrophic_failure_no_force_allow(self, db: HubDatabase) -> None:
        """Non-catastrophic failure should NOT set force_allow_stop."""
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(
            HookEventType.AFTER_TOOL,
            data={"tool_name": "Edit", "tool_output": "File not found"},
        )
        event.metadata["is_failure"] = True
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("force_allow_stop") is not True

    @pytest.mark.asyncio
    async def test_catastrophic_patterns(self, db: HubDatabase) -> None:
        """All catastrophic patterns should be detected."""
        engine = RuleEngine(db)
        for pattern in ["out of usage", "quota exceeded", "billing", "account suspended"]:
            variables: dict[str, Any] = {}
            event = _make_event(
                HookEventType.AFTER_TOOL,
                data={"tool_name": "Bash", "tool_output": f"Error: {pattern}"},
            )
            event.metadata["is_failure"] = True
            await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
            assert variables.get("force_allow_stop") is True, f"Pattern '{pattern}' not detected"


class TestStopAttempts:
    """Tests for automatic stop_attempts counter."""

    @pytest.mark.asyncio
    async def test_stop_attempts_increments(self, db: HubDatabase) -> None:
        """stop_attempts should increment on each STOP event."""
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}

        for i in range(3):
            event = _make_event(HookEventType.STOP)
            await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
            assert variables["stop_attempts"] == i + 1

    @pytest.mark.asyncio
    async def test_stop_attempts_resets_on_turn_start_boundary(self, db: HubDatabase) -> None:
        """stop_attempts should reset on the semantic turn_start boundary."""
        engine = RuleEngine(db)
        variables: dict[str, Any] = {"stop_attempts": 5}

        event = _make_event(HookEventType.BEFORE_AGENT)
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        assert variables["stop_attempts"] == 0


class TestEnforcementToggle:
    """Tests for global enforcement toggle."""

    @pytest.mark.asyncio
    async def test_enforcement_disabled_allows_everything(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """When enforcement is globally disabled, all events are allowed."""
        _insert_rule(
            manager,
            "should-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="blocked")],
            ),
        )

        config = DaemonConfig()
        runtime = SimpleNamespace(
            snapshot=ConfigSnapshot(
                revision=1,
                desired=config,
                active=config,
                row_revisions={},
                pending_restart_keys=frozenset(),
                failed_live_keys={},
                desired_values={"rules.enforcement_enabled": False},
                active_values={"rules.enforcement_enabled": False},
            )
        )
        engine = RuleEngine(db, config_runtime=cast(Any, runtime))
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Edit"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})

        assert response.decision == "allow"


class TestUnmappedEventType:
    """Tests for unmapped event types."""

    @pytest.mark.asyncio
    async def test_unmapped_event_type_allows(self, db: HubDatabase) -> None:
        """Event types not in _EVENT_TYPE_MAP should be allowed."""
        engine = RuleEngine(db)
        # Use a custom event type that's not mapped
        event = _make_event(HookEventType.BEFORE_TOOL)
        # Manually set to an unmapped type
        event.event_type = "custom_unmapped_type"  # type: ignore[assignment]
        response = await engine.evaluate(event, session_id=SESSION_ID, variables={})
        assert response.decision == "allow"


class TestTurnEndResolution:
    @pytest.mark.asyncio
    async def test_before_agent_resolves_to_raw_and_semantic_start(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "raw-before-agent",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_AGENT,
                effects=[RuleEffect(type="set_variable", variable="raw_start", value=True)],
            ),
        )
        _insert_rule(
            manager,
            "semantic-turn-start",
            RuleDefinitionBody(
                event=RuleTriggerEvent.TURN_START,
                effects=[RuleEffect(type="set_variable", variable="semantic_start", value=True)],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_AGENT)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables["raw_start"] is True
        assert variables["semantic_start"] is True

    @pytest.mark.asyncio
    async def test_turn_start_rule_fires_for_before_agent(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "turn-start-before-agent",
            RuleDefinitionBody(
                event=RuleTriggerEvent.TURN_START,
                effects=[RuleEffect(type="set_variable", variable="matched_start", value=True)],
            ),
        )

        variables: dict[str, Any] = {"stop_attempts": 5}
        event = _make_event(HookEventType.BEFORE_AGENT)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables["matched_start"] is True
        assert variables["stop_attempts"] == 0

    @pytest.mark.asyncio
    async def test_turn_end_rule_fires_for_stop(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "turn-end-stop",
            RuleDefinitionBody(
                event=RuleTriggerEvent.TURN_END,
                effects=[RuleEffect(type="set_variable", variable="matched", value=True)],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.STOP)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables["matched"] is True
        assert variables["stop_attempts"] == 1

    @pytest.mark.asyncio
    async def test_turn_end_rule_fires_for_after_agent(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "turn-end-after-agent",
            RuleDefinitionBody(
                event=RuleTriggerEvent.TURN_END,
                effects=[RuleEffect(type="set_variable", variable="matched", value=True)],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_AGENT, source=SessionSource.AGY)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables["matched"] is True
        assert variables["stop_attempts"] == 1

    @pytest.mark.asyncio
    async def test_raw_stop_rule_does_not_fire_for_after_agent(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "raw-stop-only",
            RuleDefinitionBody(
                event=RuleTriggerEvent.STOP,
                effects=[RuleEffect(type="set_variable", variable="raw_stop", value=True)],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_AGENT, source=SessionSource.CODEX)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables.get("raw_stop") is not True

    @pytest.mark.asyncio
    async def test_raw_after_agent_rule_does_not_fire_for_stop(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "raw-after-agent-only",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_AGENT,
                effects=[RuleEffect(type="set_variable", variable="raw_after_agent", value=True)],
            ),
        )

        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.STOP)
        await _assert_evaluation(db, event, "allow", variables=variables)

        assert variables.get("raw_after_agent") is not True


class TestGrokPostCompactRuleResolution:
    def test_grok_post_compact_resolves_to_post_compact_and_session_start(self) -> None:
        event = _make_event(HookEventType.POST_COMPACT, source=SessionSource.GROK)
        assert _resolve_rule_events(event.event_type, source=event.source) == [
            RuleTriggerEvent.POST_COMPACT,
            RuleTriggerEvent.SESSION_START,
        ]

    def test_claude_post_compact_resolves_to_post_compact_only(self) -> None:
        event = _make_event(HookEventType.POST_COMPACT, source=SessionSource.CLAUDE)
        assert _resolve_rule_events(event.event_type, source=event.source) == [
            RuleTriggerEvent.POST_COMPACT,
        ]

    @pytest.mark.asyncio
    async def test_grok_post_compact_evaluate_runs_session_start_rules(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "session-start-on-grok-compact",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(type="set_variable", variable="from_session_start", value=True)
                ],
            ),
        )
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.POST_COMPACT, source=SessionSource.GROK)
        await RuleEngine(db).evaluate(event, session_id=SESSION_ID, variables=variables)
        assert variables.get("from_session_start") is True
        assert event.data.get("source") == "compact"

    @pytest.mark.asyncio
    async def test_claude_post_compact_evaluate_skips_session_start_rules(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "session-start-on-claude-compact",
            RuleDefinitionBody(
                event=RuleTriggerEvent.SESSION_START,
                effects=[
                    RuleEffect(type="set_variable", variable="from_session_start", value=True)
                ],
            ),
        )
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.POST_COMPACT, source=SessionSource.CLAUDE)
        await RuleEngine(db).evaluate(event, session_id=SESSION_ID, variables=variables)
        assert variables.get("from_session_start") is not True
        assert event.data.get("source") != "compact"


class TestLiveActiveRuleSelection:
    """Rules should be selected from the current agent definition at evaluation time."""

    @pytest.mark.asyncio
    async def test_definition_enablement_invalidates_privileged_selector_cache(
        self,
        db: HubDatabase,
        manager: RuleDefinitionManager,
        isolated_checkout_factory: IsolatedCheckoutFactory,
    ) -> None:
        project = isolated_checkout_factory(db, "selector-enablement").project
        _insert_agent(manager, "fixture-policy", include=["name:opt-in-rule"])
        definition_id = _insert_agent(
            manager,
            "fixture-policy",
            include=[],
            project_id=project.id,
        )
        for name, tags in (("baseline-rule", ["default"]), ("opt-in-rule", [])):
            _insert_rule(
                manager,
                name,
                RuleDefinitionBody(
                    event=RuleTriggerEvent.BEFORE_TOOL,
                    effects=[RuleEffect(type="set_variable", variable=name, value=True)],
                ),
                tags=tags,
            )
        engine = RuleEngine(db)
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        event.project_id = project.id
        for enabled in (True, False, True):
            AgentDefinitionManager(db).update(definition_id, enabled=enabled)
            variables: dict[str, Any] = {
                "_agent_type": "fixture-policy",
                "_active_rule_names": ["opt-in-rule"],
            }
            response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
            # #25617: a disabled seat fails closed instead of gaining the baseline set.
            assert (response.decision == "block") is (not enabled)
            assert "baseline-rule" not in variables
            assert "opt-in-rule" not in variables

    @pytest.mark.asyncio
    async def test_stale_active_rule_names_do_not_hide_new_default_rule(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Resolve default rules from live selectors even when session names are stale."""
        _insert_agent(manager, "default", include=["tag:default"])
        _insert_rule(
            manager,
            "new-default-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="matched", value=True)],
            ),
            tags=["default"],
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "_agent_type": "default",
            "_active_rule_names": ["old-default-rule"],
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("matched") is True

    @pytest.mark.asyncio
    async def test_non_default_agent_excludes_rules_outside_live_selectors(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Exclude default-only rules when the current live agent selector differs."""
        _insert_agent(manager, "backend-developer", include=["tag:worker-safety"])
        _insert_rule(
            manager,
            "default-only-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="default_matched", value=True)],
            ),
            tags=["default"],
        )
        _insert_rule(
            manager,
            "worker-safety-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="worker_matched", value=True)],
            ),
            tags=["worker-safety"],
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "_agent_type": "backend-developer",
            "_active_rule_names": ["default-only-rule", "worker-safety-rule"],
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("worker_matched") is True
        assert variables.get("default_matched") is None

    @pytest.mark.asyncio
    async def test_project_scoped_agent_definition_wins_for_event_project(
        self,
        isolated_checkout_factory: IsolatedCheckoutFactory,
        db: HubDatabase,
        manager: RuleDefinitionManager,
    ) -> None:
        """Resolve live agent rules from the event's project-scoped agent row first."""
        project = isolated_checkout_factory(db, "project-one").project
        _insert_agent(manager, "default", include=["tag:global"])
        _insert_agent(manager, "default", include=["tag:project"], project_id=project.id)
        _insert_rule(
            manager,
            "global-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="global_matched", value=True)],
            ),
            tags=["global"],
        )
        _insert_rule(
            manager,
            "project-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="project_matched", value=True)],
            ),
            tags=["project"],
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"_agent_type": "default"}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        event.project_id = project.id

        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("project_matched") is True
        assert variables.get("global_matched") is None

    @pytest.mark.asyncio
    async def test_global_agent_definition_is_fallback_for_event_project(
        self,
        isolated_checkout_factory: IsolatedCheckoutFactory,
        db: HubDatabase,
        manager: RuleDefinitionManager,
    ) -> None:
        """Resolve global live agent rules when no project-scoped agent row exists."""
        project = isolated_checkout_factory(db, "project-two").project
        _insert_agent(manager, "default", include=["tag:global"])
        _insert_rule(
            manager,
            "global-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="global_matched", value=True)],
            ),
            tags=["global"],
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {"_agent_type": "default"}
        event = _make_event(
            HookEventType.BEFORE_TOOL,
            data={"tool_name": "Read", "project_id": project.id},
        )

        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert variables.get("global_matched") is True

    @pytest.mark.asyncio
    async def test_agent_definition_cache_refreshes_after_definition_update(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Workflow-definition mutations invalidate per-engine agent selector cache."""
        agent_id = _insert_agent(manager, "default", include=["tag:old"])
        _insert_rule(
            manager,
            "old-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="old_matched", value=True)],
            ),
            tags=["old"],
        )
        _insert_rule(
            manager,
            "new-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="new_matched", value=True)],
            ),
            tags=["new"],
        )
        engine = RuleEngine(db)
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        first_variables: dict[str, Any] = {"_agent_type": "default"}

        await engine.evaluate(event, session_id=SESSION_ID, variables=first_variables)

        assert first_variables.get("old_matched") is True
        assert first_variables.get("new_matched") is None

        updated_agent = make_agent_definition(
            prompts={"persona": "Interactive guidance.", "agent": "Run the assigned task."},
            name="default",
            workflows=make_agent_workflows(
                rules=[],
                rule_selectors=AgentSelector(include=["tag:new"], exclude=[]),
            ),
        )
        AgentDefinitionManager(db).update(agent_id, definition_json=updated_agent.model_dump())
        second_variables: dict[str, Any] = {"_agent_type": "default"}

        await engine.evaluate(event, session_id=SESSION_ID, variables=second_variables)

        assert second_variables.get("new_matched") is True
        assert second_variables.get("old_matched") is None

    def test_project_rule_does_not_cache_missing_global_agent(
        self,
        isolated_checkout_factory: IsolatedCheckoutFactory,
        db: HubDatabase,
        manager: RuleDefinitionManager,
    ) -> None:
        project = isolated_checkout_factory(db, "agent-collision").project
        _insert_agent(manager, "shared-name", include=["tag:shared"])
        manager.create(
            name="shared-name",
            definition_json=RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="matched", value=True)],
            ).model_dump(),
            project_id=project.id,
            source="custom",
        )
        engine = RuleEngine(db)

        first = engine._load_active_agent_definition("shared-name", project_id=project.id)
        second = engine._load_active_agent_definition("shared-name", project_id=project.id)

        assert first is not None
        assert second is first

    @pytest.mark.asyncio
    @pytest.mark.parametrize("agent_name", [None, "default", "missing-agent", "disabled-agent"])
    @pytest.mark.parametrize("snapshot", [None, [], ["opt-in-rule"]])
    async def test_unresolved_named_definition_fails_closed_without_cached_authority(
        self,
        db: HubDatabase,
        manager: RuleDefinitionManager,
        agent_name: str | None,
        snapshot: list[str] | None,
    ) -> None:
        """An unbound session keeps the baseline; a named seat whose definition vanished
        is refused, and cached selections grant nothing either way."""
        if agent_name == "disabled-agent":
            AgentDefinitionManager(db).create(
                name=agent_name,
                definition_json={
                    "name": agent_name,
                    "prompts": {"agent": "Disabled policy."},
                    "workflows": {"rule_selectors": {"include": ["name:opt-in-rule"]}},
                },
                enabled=False,
            )
        _insert_rule(
            manager,
            "baseline-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="baseline", value=True)],
            ),
            tags=["default"],
        )
        _insert_rule(
            manager,
            "opt-in-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="opt_in", value=True)],
            ),
            tags=[],
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "_agent_type": agent_name,
            "_active_rule_names": snapshot,
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        named = agent_name not in (None, "default")
        assert response.decision == ("block" if named else "allow")
        assert (f"'{agent_name}'" in (response.reason or "")) is named
        assert variables.get("baseline") is (None if named else True)
        assert variables.get("opt_in") is None

    @pytest.mark.asyncio
    async def test_unresolved_named_definition_does_not_block_turn_end(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        engine = RuleEngine(db)
        variables: dict[str, Any] = {"_agent_type": "missing-agent"}

        response = await engine.evaluate(
            _make_event(HookEventType.STOP), session_id=SESSION_ID, variables=variables
        )

        assert response.decision == "allow"

    @pytest.mark.asyncio
    async def test_invalid_agent_definition_fails_loudly(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Invalid definitions cannot silently fall back to a stored active-rule set."""
        AgentDefinitionManager(db).create(
            name="default",
            definition_json={"name": "default", "surfaces": ["invalid"]},
            source="custom",
        )
        _insert_rule(
            manager,
            "allowed-by-fallback",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="allowed", value=True)],
            ),
        )
        _insert_rule(
            manager,
            "blocked-by-fallback",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="set_variable", variable="blocked", value=True)],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "_agent_type": "default",
            "_active_rule_names": ["allowed-by-fallback"],
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        with pytest.raises(ValueError, match="Invalid active agent definition"):
            await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        assert "allowed" not in variables
        assert "blocked" not in variables


class TestAgentScope:
    """Tests for agent_scope filtering."""

    @pytest.mark.asyncio
    async def test_agent_scope_wildcard_matches_any(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Rules with agent_scope=['*'] should match any agent type."""
        _insert_rule(
            manager,
            "wildcard-scope",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                agent_scope=["*"],
                effects=[RuleEffect(type="set_variable", variable="matched", value=True)],
            ),
        )

        _insert_agent(manager, "fixture-definition-3588bb72", include=["*"])
        engine = RuleEngine(db)
        variables: dict[str, Any] = {"_agent_type": "fixture-definition-3588bb72"}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        assert variables.get("matched") is True

    @pytest.mark.asyncio
    async def test_agent_scope_no_agent_type_excludes(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Rules with agent_scope should be excluded when no _agent_type is set."""
        _insert_rule(
            manager,
            "scoped-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                agent_scope=["fixture-definition-3588bb72"],
                effects=[RuleEffect(type="set_variable", variable="matched", value=True)],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        assert variables.get("matched") is None


class TestObserveEffectExtended:
    """Tests for observe effect type."""

    @pytest.mark.asyncio
    async def test_observe_effect_records_observation(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """observe effect should record an observation in variables."""
        _insert_rule(
            manager,
            "observer-rule",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[
                    RuleEffect(
                        type="observe",
                        message="Tool completed",
                        category="tool_usage",
                    ),
                ],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Read"})
        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        obs = variables.get("_observations", [])
        assert len(obs) == 1
        assert obs[0]["category"] == "tool_usage"
        assert obs[0]["message"] == "Tool completed"
        assert obs[0]["rule"] == "observer-rule"


class TestConsecutiveBlockDifferentTool:
    """Tests for consecutive block counter reset on different tool."""

    @pytest.mark.asyncio
    async def test_different_tool_resets_counter(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """Using a different tool should reset consecutive_tool_blocks counter."""
        _insert_rule(
            manager,
            "block-all",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason="All blocked")],
            ),
        )

        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "consecutive_tool_blocks": 1,
            "_last_blocked_tool": "Edit",
            "_last_blocked_rule_name": "block-edit",
            "_last_blocked_reason": "Rule enforced by Gobby: [block-edit]\nNo editing",
        }

        # Try a different tool — counter should reset to 0
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        # Counter was reset because the tool changed
        assert variables["consecutive_tool_blocks"] == 0
        # But the tool is still blocked by the rule
        assert response.decision == "block"
        assert variables["_last_blocked_tool"] == "Read"
        assert variables["_last_blocked_rule_name"] == "block-all"
        assert (
            variables["_last_blocked_reason"] == "Rule enforced by Gobby: [block-all]\nAll blocked"
        )


class _FakeSkill:
    """Minimal skill stub for load_skill tests."""

    def __init__(self, name: str, content: str) -> None:
        self.name = name
        self.content = content


class _FakeSkillManager:
    """Minimal skill manager stub for load_skill tests."""

    def __init__(self, skills: dict[str, _FakeSkill] | None = None) -> None:
        self._skills = skills or {}

    def resolve_skill_name(self, name: str) -> _FakeSkill | None:
        return self._skills.get(name)


class TestLoadSkillEffect:
    """Tests for load_skill effect type."""

    @pytest.mark.asyncio
    async def test_load_skill_emits_fetch_directive(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """load_skill should emit a get_skill directive without skill content."""
        _insert_rule(
            manager,
            "load-plan-skill",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="load_skill", skill="plan")],
            ),
        )

        skill_mgr = _FakeSkillManager({"plan": _FakeSkill("plan", "You are now in plan mode.")})
        engine = RuleEngine(db, skill_manager=skill_mgr)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "EnterPlanMode"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert response.context == skill_fetch_directive("plan")
        assert "You are now in plan mode." not in (response.context or "")

    @pytest.mark.asyncio
    async def test_load_skill_missing_skill_still_emits_directive(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """load_skill does not resolve skills daemon-side."""
        _insert_rule(
            manager,
            "load-missing-skill",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="load_skill", skill="nonexistent")],
            ),
        )

        skill_mgr = _FakeSkillManager()
        engine = RuleEngine(db, skill_manager=skill_mgr)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Bash"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert response.context == skill_fetch_directive("nonexistent")

    @pytest.mark.asyncio
    async def test_load_skill_no_skill_manager_still_emits_directive(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """load_skill without skill_manager should still direct the agent."""
        _insert_rule(
            manager,
            "load-no-manager",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[RuleEffect(type="load_skill", skill="plan")],
            ),
        )

        engine = RuleEngine(db)  # No skill_manager
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Bash"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert response.context == skill_fetch_directive("plan")

    @pytest.mark.asyncio
    async def test_load_skill_with_per_effect_when(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """load_skill with per-effect when=false should be skipped."""
        _insert_rule(
            manager,
            "load-conditional",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                effects=[
                    RuleEffect(
                        type="load_skill",
                        skill="plan",
                        when="False",
                    ),
                ],
            ),
        )

        skill_mgr = _FakeSkillManager({"plan": _FakeSkill("plan", "Plan content")})
        engine = RuleEngine(db, skill_manager=skill_mgr)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "Bash"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert not (response.context or "")

    @pytest.mark.asyncio
    async def test_load_skill_with_set_variable(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        """load_skill alongside set_variable in multi-effect rule."""
        _insert_rule(
            manager,
            "plan-mode-entry",
            RuleDefinitionBody(
                event=RuleTriggerEvent.AFTER_TOOL,
                when="event.data.get('tool_name') == 'EnterPlanMode'",
                effects=[
                    RuleEffect(type="set_variable", variable="plan_mode", value=True),
                    RuleEffect(type="load_skill", skill="plan"),
                ],
            ),
        )

        skill_mgr = _FakeSkillManager({"plan": _FakeSkill("plan", "Plan skill content")})
        engine = RuleEngine(db, skill_manager=skill_mgr)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.AFTER_TOOL, data={"tool_name": "EnterPlanMode"})
        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "allow"
        assert variables["plan_mode"] is True
        assert response.context == skill_fetch_directive("plan")
        assert "Plan skill content" not in (response.context or "")


class TestVerboseOnceBlockReason:
    """Repeat identical block reasons within a turn collapse to a one-liner."""

    _TERSE_HINT = "(full reason shown earlier this turn — scroll up)."

    @staticmethod
    def _full_reason() -> str:
        return (
            "Fixture requires a recovery action.\n"
            "Call fixture_repair() before retrying.\n"
            "Keep this second detail in the first response."
        )

    @pytest.mark.asyncio
    async def test_first_block_emits_full_reason(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "synthetic-multiline-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason=self._full_reason())],
            ),
        )
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        response = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert response.decision == "block"
        assert "fixture_repair()" in (response.reason or "")
        assert self._TERSE_HINT not in (response.reason or "")
        shown = variables["_block_reasons_shown"]
        assert len(shown) == 1
        assert shown[0].startswith("synthetic-multiline-block:")

    @pytest.mark.asyncio
    async def test_second_block_same_rule_collapses_to_terse(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "synthetic-multiline-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason=self._full_reason())],
            ),
        )
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        await engine.evaluate(event, session_id=SESSION_ID, variables=variables)
        second = await engine.evaluate(event, session_id=SESSION_ID, variables=variables)

        assert second.decision == "block"
        assert second.reason is not None
        assert second.reason.startswith(
            f"Rule enforced by Gobby: [synthetic-multiline-block] {self._TERSE_HINT}"
        )
        assert "\nRecovery directive: Call fixture_repair() before retrying." in second.reason

    @pytest.mark.asyncio
    async def test_parallel_extra_skill_blocks_share_one_batch_recovery_event(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "synthetic-parallel-recovery",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="variables.get('fixture_skills') != []",
                effects=[
                    RuleEffect(
                        type="block",
                        reason=(
                            "{{ skill_fetch_batch_directive(variables.get('fixture_skills')) }}"
                        ),
                    )
                ],
            ),
        )
        engine = RuleEngine(db)
        variables: dict[str, Any] = {
            "fixture_skills": ["rust", "context7"],
            "loaded_skills": [],
        }
        event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Write"})

        first, second = await asyncio.gather(
            engine.evaluate(event, session_id=SESSION_ID, variables=variables),
            engine.evaluate(event, session_id=SESSION_ID, variables=variables),
        )

        assert {first.decision, second.decision} == {"block"}
        assert first.reason is not None
        assert second.reason is not None
        directive = skill_fetch_batch_directive(["rust", "context7"])
        reasons = [first.reason, second.reason]
        assert sum(reason.endswith(directive) for reason in reasons) == 1
        assert sum(self._TERSE_HINT in reason for reason in reasons) == 1
        assert len(variables["_block_reasons_shown"]) == 1

    @pytest.mark.asyncio
    async def test_different_rule_still_emits_full_reason(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "synthetic-multiline-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="event.data.get('tool_name') == 'Read'",
                effects=[RuleEffect(type="block", reason=self._full_reason())],
            ),
        )
        _insert_rule(
            manager,
            "synthetic-second-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                when="event.data.get('tool_name') == 'Bash'",
                effects=[
                    RuleEffect(
                        type="block",
                        reason=("Call fixture_second_repair() before retrying."),
                    )
                ],
            ),
        )
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}

        first = await engine.evaluate(
            _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"}),
            session_id=SESSION_ID,
            variables=variables,
        )
        second = await engine.evaluate(
            _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Bash"}),
            session_id=SESSION_ID,
            variables=variables,
        )

        assert first.decision == "block"
        assert "fixture_repair()" in (first.reason or "")
        assert self._TERSE_HINT not in (first.reason or "")
        assert second.decision == "block"
        assert "fixture_second_repair()" in (second.reason or "")
        assert self._TERSE_HINT not in (second.reason or "")
        shown_rules = {entry.split(":", 1)[0] for entry in variables["_block_reasons_shown"]}
        assert shown_rules == {"synthetic-multiline-block", "synthetic-second-block"}

    @pytest.mark.asyncio
    async def test_turn_start_clears_shown_set(
        self, db: HubDatabase, manager: RuleDefinitionManager
    ) -> None:
        _insert_rule(
            manager,
            "synthetic-multiline-block",
            RuleDefinitionBody(
                event=RuleTriggerEvent.BEFORE_TOOL,
                effects=[RuleEffect(type="block", reason=self._full_reason())],
            ),
        )
        engine = RuleEngine(db)
        variables: dict[str, Any] = {}
        block_event = _make_event(HookEventType.BEFORE_TOOL, data={"tool_name": "Read"})

        await engine.evaluate(block_event, session_id=SESSION_ID, variables=variables)
        await engine.evaluate(block_event, session_id=SESSION_ID, variables=variables)
        assert any(
            entry.startswith("synthetic-multiline-block:")
            for entry in variables["_block_reasons_shown"]
        )

        # New turn: BEFORE_AGENT is the TURN_START transport event.
        await engine.evaluate(
            _make_event(HookEventType.BEFORE_AGENT),
            session_id=SESSION_ID,
            variables=variables,
        )
        assert variables["_block_reasons_shown"] == []

        # Next block in the new turn re-teaches with the full reason.
        third = await engine.evaluate(block_event, session_id=SESSION_ID, variables=variables)
        assert third.decision == "block"
        assert "fixture_repair()" in (third.reason or "")
        assert self._TERSE_HINT not in (third.reason or "")
