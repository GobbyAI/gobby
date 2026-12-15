"""Snapshot persistence, persona transitions, and fail-closed spawn semantics."""

from __future__ import annotations

import asyncio
import json
import os
import signal
import subprocess
import time
from collections.abc import Iterator, Mapping
from contextlib import ExitStack, suppress
from datetime import datetime
from types import SimpleNamespace
from typing import Any, Literal, cast
from unittest.mock import AsyncMock, MagicMock, patch
from uuid import uuid4

import psycopg
import pytest
from psycopg import sql

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils.session_context import session_context_for_test
from gobby.workflows.agent_models import AgentDefinitionBody, AgentStepWorkflowBody
from gobby.workflows.definitions import WorkflowStep
from gobby.workflows.step_instances import AgentStepInstanceManager, build_step_instance
from tests.fixtures.agent_definitions import make_agent_definition

pytestmark = [pytest.mark.integration, pytest.mark.usefixtures("stub_srt_verifier")]

S1 = "11111111-1111-4111-8111-111111111111"
S2 = "22222222-2222-4222-8222-222222222222"
LINEAGE = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
PROJECT = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
LOCAL_MACHINE_ID = "21000000-0000-4000-8000-000000000001"


@pytest.fixture
def snapshot_session_identity() -> Iterator[None]:
    with (
        patch("gobby.skills.manager.SkillManager.list_skills", return_value=[]),
        patch(
            "gobby.storage.sessions.SessionManager.get",
            return_value=SimpleNamespace(
                source="claude",
                project_id=None,
                agent_depth=0,
                agent_run_id=None,
            ),
        ),
        patch(
            "gobby.storage.config_repository.ConfigRepository.read",
            return_value=SimpleNamespace(
                values={"default_agent": "default"},
            ),
        ),
    ):
        yield


def _snapshot_delta(
    body: AgentDefinitionBody, *args: Any, **kwargs: Any
) -> tuple[dict[str, Any], set[str], None]:
    from gobby.mcp_proxy.tools.apply_agent_definition import definition_pin

    return (
        {
            "_agent_type": body.name,
            "_agent_definition_hash": definition_pin(body),
            "_agent_definition_keys": [],
        },
        set(),
        None,
    )


_INSTANCE_SQL = """
CREATE TABLE IF NOT EXISTS agent_step_instances (
    id uuid PRIMARY KEY,
    session_id uuid NOT NULL UNIQUE,
    agent_step_workflow_id uuid,
    agent_name text NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    current_step text,
    step_entered_at timestamptz,
    step_action_count integer DEFAULT 0 NOT NULL,
    total_action_count integer DEFAULT 0 NOT NULL,
    variables jsonb DEFAULT '{}'::jsonb NOT NULL,
    context_injected boolean DEFAULT false NOT NULL,
    snapshot_json jsonb NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE TABLE IF NOT EXISTS session_variables (
    session_id uuid PRIMARY KEY,
    variables jsonb DEFAULT '{}'::jsonb,
    updated_at timestamptz DEFAULT now() NOT NULL
);
"""

_TYPED_SQL = """
CREATE TABLE IF NOT EXISTS sessions (
    id uuid PRIMARY KEY,
    project_id uuid,
    seq_num bigint DEFAULT 1
);
CREATE TABLE IF NOT EXISTS session_variable_defaults (
    id uuid PRIMARY KEY,
    project_id uuid,
    name text NOT NULL,
    description text,
    enabled boolean DEFAULT true NOT NULL,
    enabled_pinned boolean DEFAULT false NOT NULL,
    default_value jsonb,
    source text DEFAULT 'installed'::text NOT NULL,
    tags jsonb,
    deleted_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE TABLE IF NOT EXISTS definition_revisions (
    domain text PRIMARY KEY,
    revision bigint DEFAULT 0 NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE TABLE IF NOT EXISTS agent_definitions (
    id uuid PRIMARY KEY,
    project_id uuid,
    name text NOT NULL,
    description text,
    enabled boolean DEFAULT true NOT NULL,
    enabled_pinned boolean DEFAULT false NOT NULL,
    definition_json jsonb NOT NULL,
    source text DEFAULT 'installed'::text NOT NULL,
    tags jsonb,
    deleted_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_defs_live_name
    ON agent_definitions USING btree (name, project_id) NULLS NOT DISTINCT
    WHERE (deleted_at IS NULL);
CREATE TABLE IF NOT EXISTS agent_step_workflows (
    id uuid PRIMARY KEY,
    agent_definition_id uuid NOT NULL UNIQUE
        REFERENCES agent_definitions(id) ON DELETE CASCADE,
    steps_json jsonb NOT NULL,
    variables_json jsonb DEFAULT '{}'::jsonb NOT NULL,
    exit_condition text,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE TABLE IF NOT EXISTS agent_step_instances (
    id uuid PRIMARY KEY,
    session_id uuid NOT NULL UNIQUE,
    agent_step_workflow_id uuid
        REFERENCES agent_step_workflows(id) ON DELETE SET NULL,
    agent_name text NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    current_step text,
    step_entered_at timestamptz,
    step_action_count integer DEFAULT 0 NOT NULL,
    total_action_count integer DEFAULT 0 NOT NULL,
    variables jsonb DEFAULT '{}'::jsonb NOT NULL,
    context_injected boolean DEFAULT false NOT NULL,
    snapshot_json jsonb NOT NULL,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE TABLE IF NOT EXISTS session_variables (
    session_id uuid PRIMARY KEY,
    variables jsonb DEFAULT '{}'::jsonb,
    updated_at timestamptz DEFAULT now() NOT NULL
);
CREATE TABLE IF NOT EXISTS workflow_definitions (
    id uuid PRIMARY KEY,
    project_id uuid,
    name text NOT NULL,
    description text,
    workflow_type text DEFAULT 'workflow'::text NOT NULL,
    version text DEFAULT '1.0'::text,
    enabled boolean DEFAULT true,
    enabled_user_modified boolean DEFAULT false NOT NULL,
    priority integer DEFAULT 100,
    sources jsonb,
    definition_json jsonb NOT NULL,
    canvas_json jsonb,
    source text DEFAULT 'installed'::text,
    tags jsonb,
    deleted_at timestamptz,
    created_at timestamptz DEFAULT now() NOT NULL,
    updated_at timestamptz DEFAULT now() NOT NULL
);
"""


def _schema_db(postgres_database_url: str, ddl: str) -> Iterator[PostgresHubDatabase]:
    schema = f"gobby_test_snap_{uuid4().hex[:12]}"
    with psycopg.connect(postgres_database_url, autocommit=True) as conn:
        conn.execute(sql.SQL("CREATE SCHEMA {}").format(sql.Identifier(schema)))
        conn.execute(sql.SQL("SET search_path TO {}").format(sql.Identifier(schema)))
        conn.execute(ddl)
    database = PostgresHubDatabase(f"{postgres_database_url}?options=-csearch_path%3D{schema}")
    try:
        yield database
    finally:
        database.close()
        with psycopg.connect(postgres_database_url, autocommit=True) as conn:
            conn.execute(sql.SQL("DROP SCHEMA IF EXISTS {} CASCADE").format(sql.Identifier(schema)))


@pytest.fixture
def snap_db(
    postgres_database_url: str, snapshot_session_identity: None
) -> Iterator[PostgresHubDatabase]:
    yield from _schema_db(postgres_database_url, _INSTANCE_SQL + _TYPED_SQL)


@pytest.fixture
def typed_snap_db(postgres_database_url: str) -> Iterator[PostgresHubDatabase]:
    yield from _schema_db(postgres_database_url, _TYPED_SQL)


def _agent(
    name: str,
    steps: list[str] | list[WorkflowStep],
    variables: dict[str, Any] | None = None,
    *,
    exit_condition: str | None = None,
) -> AgentDefinitionBody:
    resolved = [
        step if isinstance(step, WorkflowStep) else WorkflowStep(name=step) for step in steps
    ]
    return make_agent_definition(
        prompts={"persona": "Interactive guidance.", "agent": "Run the assigned task."},
        name=name,
        surfaces=["persona", "spawn"],
        step_workflow=AgentStepWorkflowBody(
            variables=dict(variables or {}),
            exit_condition=exit_condition if exit_condition is not None else f"{name}_done",
            steps=resolved,
        ),
    )


def _stepless(name: str) -> AgentDefinitionBody:
    return make_agent_definition(
        prompts={"persona": "Interactive guidance.", "agent": "Run the assigned task."},
        name=name,
        surfaces=["persona"],
    )


def _row_variables(row: Any) -> dict[str, Any]:
    payload: Any = row["variables"] if isinstance(row, Mapping) else row[0]
    if isinstance(payload, str):
        payload = json.loads(payload)
    assert isinstance(payload, dict)
    return cast(dict[str, Any], payload)


def _persona_resolution(agent_body: AgentDefinitionBody, step_workflow_id: str | None) -> ExitStack:
    """Resolve ``agent_body`` for apply_agent_definition_impl without touching agent storage."""
    row = MagicMock()
    row.step_workflow_id = step_workflow_id
    stack = ExitStack()
    stack.enter_context(
        patch(
            "gobby.workflows.agent_resolver.resolve_agent_with_row",
            return_value=(agent_body, row),
        )
    )
    stack.enter_context(
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition.build_definition_changes",
            side_effect=_snapshot_delta,
        )
    )
    stack.enter_context(
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition._resolve_session_identity",
            return_value=(None, "claude"),
        )
    )
    return stack


@pytest.mark.asyncio
@pytest.mark.parametrize("target", ["beta", "comms"])
async def test_definition_switch_refused_leaves_instance_untouched(
    snap_db: PostgresHubDatabase,
    target: str,
) -> None:
    from gobby.mcp_proxy.tools.apply_agent_definition import apply_agent_definition_impl
    from gobby.workflows.state_manager import SessionVariableManager

    manager = AgentStepInstanceManager(snap_db)
    first = build_step_instance(
        _agent("alpha", ["claim", "implement"]), session_id=S1, step_workflow_id=LINEAGE
    )
    first.current_step = "implement"
    manager.save(first)
    SessionVariableManager(snap_db).merge_variables(S1, {"_agent_type": "alpha"})
    forbidden = RuntimeError("refused activation must not mutate step instances")
    with (
        _persona_resolution(_agent(target, ["review"]), LINEAGE),
        patch.object(AgentStepInstanceManager, "save", side_effect=forbidden),
        patch.object(AgentStepInstanceManager, "replace_for_session", side_effect=forbidden),
        patch.object(AgentStepInstanceManager, "delete_for_session", side_effect=forbidden),
        patch.object(AgentStepInstanceManager, "merge_variables", side_effect=forbidden),
    ):
        result = await apply_agent_definition_impl(agent=target, db=snap_db, session_id=S1)
    assert result["error_code"] == "role_change_requires_relaunch"
    kept = manager.get_for_session(S1)
    assert kept is not None
    assert kept.id == first.id
    assert kept.agent_name == "alpha"
    assert kept.current_step == "implement"
    assert _snapshot_step_names(kept) == ["claim", "implement"]
    assert SessionVariableManager(snap_db).get_variables(S1)["_agent_type"] == "alpha"


@pytest.mark.asyncio
async def test_definition_activation_materializes_step_instance(
    snap_db: PostgresHubDatabase,
) -> None:
    from gobby.mcp_proxy.tools.apply_agent_definition import apply_agent_definition_impl

    manager = AgentStepInstanceManager(snap_db)
    assert manager.get_for_session(S1) is None

    with _persona_resolution(_agent("alpha", ["claim", "terminate"]), LINEAGE):
        result = await apply_agent_definition_impl(agent="alpha", db=snap_db, session_id=S1)

    assert result["success"] is True
    instance = manager.get_for_session(S1)
    assert instance is not None
    assert instance.agent_name == "alpha"
    assert instance.current_step == "claim"
    count = snap_db.fetchone("SELECT COUNT(*) AS n FROM agent_step_instances")
    assert count is not None
    assert count["n"] == 1
    stored = snap_db.fetchone(
        "SELECT variables FROM session_variables WHERE session_id = %s", (S1,)
    )
    assert stored is not None
    assert _row_variables(stored)["_agent_type"] == "alpha"


@pytest.mark.asyncio
async def test_persona_switch_is_atomic_across_rows(snap_db: PostgresHubDatabase) -> None:
    from gobby.mcp_proxy.tools.apply_agent_definition import apply_agent_definition_impl
    from gobby.workflows.state_manager import SessionVariableManager

    manager = AgentStepInstanceManager(snap_db)
    manager.save(
        build_step_instance(_agent("alpha", ["claim"]), session_id=S1, step_workflow_id=LINEAGE)
    )
    SessionVariableManager(snap_db).merge_variables(S1, {"_agent_type": "default"})

    beta = _agent("beta", ["review"])
    row = MagicMock()
    row.step_workflow_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
    with (
        patch(
            "gobby.workflows.agent_resolver.resolve_agent_with_row",
            return_value=(beta, row),
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition.build_definition_changes",
            side_effect=_snapshot_delta,
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition._resolve_session_identity",
            return_value=(None, "claude"),
        ),
        patch.object(
            SessionVariableManager,
            "merge_variables",
            side_effect=RuntimeError("variable merge failed"),
        ),
    ):
        with pytest.raises(RuntimeError, match="variable merge failed"):
            await apply_agent_definition_impl(agent="beta", db=snap_db, session_id=S1)
    remaining = manager.get_for_session(S1)
    assert remaining is not None
    assert remaining.agent_name == "alpha"
    stored = snap_db.fetchone(
        "SELECT variables FROM session_variables WHERE session_id = %s", (S1,)
    )
    assert stored is not None
    assert _row_variables(stored)["_agent_type"] == "default"


@pytest.mark.asyncio
async def test_apply_agent_definition_rejects_reserved_caller_variables(
    snap_db: PostgresHubDatabase,
) -> None:
    from gobby.mcp_proxy.tools.apply_agent_definition import apply_agent_definition_impl
    from gobby.workflows.state_manager import SessionVariableManager

    manager = AgentStepInstanceManager(snap_db)
    manager.save(
        build_step_instance(_agent("alpha", ["claim"]), session_id=S1, step_workflow_id=LINEAGE)
    )
    SessionVariableManager(snap_db).merge_variables(S1, {"_agent_type": "default", "ok": 1})
    before = manager.get_for_session(S1)
    assert before is not None

    beta = _agent("beta", ["review"])
    row = MagicMock()
    row.step_workflow_id = LINEAGE
    with (
        patch(
            "gobby.workflows.agent_resolver.resolve_agent_with_row",
            return_value=(beta, row),
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition.build_definition_changes",
            side_effect=_snapshot_delta,
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition._resolve_session_identity",
            return_value=(None, "claude"),
        ),
    ):
        payload: dict[str, Any]
        for payload in (
            {"_agent_type": "smuggled"},
            {"step_workflow_complete": True},
            {"_memory_task_review_records": [{"closure_id": "forged"}]},
            {"_memory_pending_task_reviews": []},
            {"_memory_review_stop_delivered": True},
            {"git_operation_ownership": {"/checkout": {"started_at": 0}}},
            {"_pending_step_transition_notice": "fixture text"},
        ):
            with session_context_for_test(S2):
                result = await apply_agent_definition_impl(
                    agent="beta",
                    db=snap_db,
                    session_id=S1,
                    variables=payload,
                )
            assert result["success"] is False
            assert result["error_code"] == "variable_collision"
            current = manager.get_for_session(S1)
            assert current is not None
            assert current.agent_name == "alpha"
            stored = snap_db.fetchone(
                "SELECT variables FROM session_variables WHERE session_id = %s",
                (S1,),
            )
            assert stored is not None
            assert _row_variables(stored)["_agent_type"] == "default"
            assert "_pending_step_transition_notice" not in _row_variables(stored)

        # The snapshot fixture has no terminal tables. Stub only the success-path UI cleanup.
        with patch("gobby.storage.workspace_pane_labels.clear_session_pane_label", autospec=True):
            result = await apply_agent_definition_impl(
                agent="beta",
                db=snap_db,
                session_id=S1,
                variables={"note": "keep"},
            )
    assert result["success"] is True
    after = manager.get_for_session(S1)
    assert after is not None
    assert after.agent_name == "beta"
    assert after.current_step == "review"
    stored = snap_db.fetchone(
        "SELECT variables FROM session_variables WHERE session_id = %s", (S1,)
    )
    assert stored is not None
    assert _row_variables(stored)["note"] == "keep"


def test_failed_instance_save_aborts_before_launch() -> None:
    from gobby.mcp_proxy.tools.spawn_agent._step_state import persist_initial_step_instance

    db = MagicMock()
    manager = MagicMock()
    manager.save.side_effect = RuntimeError("save failed")
    with (
        patch(
            "gobby.mcp_proxy.tools.spawn_agent._step_state.AgentStepInstanceManager",
            return_value=manager,
        ),
        pytest.raises(RuntimeError, match="save failed"),
    ):
        persist_initial_step_instance(
            db,
            _agent("alpha", ["claim"]),
            session_id=S1,
            step_workflow_id=LINEAGE,
        )


@pytest.mark.asyncio
async def test_prelaunch_faults_leave_no_rows() -> None:
    from gobby.agents.spawn import cleanup_unlaunched_spawn

    session_manager = MagicMock()
    session_manager._storage.db.execute.side_effect = [None, None]
    session_manager._storage.delete.return_value = True
    cleanup_unlaunched_spawn(
        session_manager,
        session_id=S1,
        agent_run_id="22222222-2222-4222-8222-222222222222",
        prompt_file=None,
        managed_credential=None,
    )
    cleanup_unlaunched_spawn(
        session_manager,
        session_id=S1,
        agent_run_id="22222222-2222-4222-8222-222222222222",
        prompt_file=None,
        managed_credential=None,
    )
    assert session_manager._storage.delete.call_count == 2


@pytest.mark.asyncio
async def test_post_launch_faults_leave_no_live_process() -> None:
    from gobby.mcp_proxy.tools.spawn_agent._failure_cleanup import cleanup_failed_spawn

    runner = MagicMock()
    runner.run_storage.get.return_value = None
    runner.child_session_manager._storage.delete.return_value = True
    terminal = SimpleNamespace(
        id="terminal-1",
        backend="native",
        state="pending",
        spawn_key="gobby-run",
        attempt_generation=0,
        attempt_started_at=datetime(2026, 9, 29),
    )
    runner.terminal_manager.get.return_value = terminal
    runtime = MagicMock()
    runtime.terminate = AsyncMock()
    runtime.session_present = AsyncMock(return_value=False)
    runner.terminal_runtime_registry.resolve.return_value = runtime
    with (
        patch("os.kill") as kill,
        patch(
            "gobby.mcp_proxy.tools.agent_cancellation.terminalize_cancelled_agent_run",
            new_callable=AsyncMock,
        ),
    ):
        await cleanup_failed_spawn(
            runner,
            "run-1",
            "lease attach failed",
            handler=MagicMock(),
            spawn_config=MagicMock(),
            completion_registry=None,
            cleanup_isolation=False,
            task_manager=None,
            child_session_id=S1,
            pid=4242,
            terminal_id=terminal.id,
        )
    runtime.terminate.assert_awaited_once_with(terminal, 0.2)
    runner.terminal_manager.fail_pending_attempt.assert_called_once_with(
        terminal.id,
        attempt_generation=terminal.attempt_generation,
        attempt_started_at=terminal.attempt_started_at,
    )
    assert kill.call_count == 0
    assert runner.child_session_manager._storage.delete.call_count >= 1


def test_auto_claimed_spawn_initial_step_preserved(snap_db: PostgresHubDatabase) -> None:
    from gobby.mcp_proxy.tools.spawn_agent._step_state import (
        apply_claimed_step_update,
        persist_initial_step_instance,
    )

    agent = _agent("coder", ["claim", "implement"], {"goal": "ship"})
    persist_initial_step_instance(
        snap_db,
        agent,
        session_id=S1,
        step_workflow_id=LINEAGE,
        task_owned_by_child=False,
    )
    before = AgentStepInstanceManager(snap_db).get_for_session(S1)
    assert before is not None
    assert before.current_step == "claim"
    assert before.variables.get("task_claimed") is not True

    apply_claimed_step_update(snap_db, agent, session_id=S1)
    after = AgentStepInstanceManager(snap_db).get_for_session(S1)
    assert after is not None
    assert after.variables.get("task_claimed") is True
    assert after.current_step in {"claim", "implement"}
    assert after.snapshot.model_dump() == before.snapshot.model_dump()


def test_fresh_snapshot_recovery_emits_structured_warning(
    snap_db: PostgresHubDatabase, caplog: pytest.LogCaptureFixture
) -> None:
    import logging
    from types import SimpleNamespace

    from gobby.hooks.session_activation import (
        FRESH_SNAPSHOT_RECOVERY_MARKER,
        _ensure_step_instance,
    )

    agent = _agent("alpha", ["claim", "implement"], {"goal": "ship"})
    row = MagicMock()
    row.id = "dddddddd-dddd-4ddd-8ddd-dddddddddddd"
    row.step_workflow_id = LINEAGE
    session = SimpleNamespace(
        project_id=None,
        parent_session_id=S2,
        agent_run_id="cccccccc-cccc-4ccc-8ccc-cccccccccccc",
        agent_depth=1,
    )
    variables = {"_agent_type": "alpha", "assigned_task_id": "#1"}
    from gobby.workflows.state_manager import SessionVariableManager

    SessionVariableManager(snap_db).merge_variables(S1, variables)
    with (
        patch(
            "gobby.workflows.agent_resolver.resolve_agent_with_row",
            return_value=(agent, row),
        ),
        caplog.at_level(logging.WARNING, logger="gobby.hooks.session_activation"),
    ):
        created = _ensure_step_instance(snap_db, S1, variables, session)
    assert created is True
    recovered = AgentStepInstanceManager(snap_db).get_for_session(S1)
    assert recovered is not None
    assert recovered.agent_name == "alpha"
    assert recovered.current_step == "claim"
    assert recovered.variables["goal"] == "ship"
    assert recovered.agent_step_workflow_id == LINEAGE
    assert caplog.text.count(FRESH_SNAPSHOT_RECOVERY_MARKER) == 1
    assert S1 in caplog.text
    assert "alpha" in caplog.text
    assert row.id in caplog.text
    assert LINEAGE in caplog.text

    with patch(
        "gobby.workflows.agent_resolver.resolve_agent_with_row",
        return_value=(agent, row),
    ):
        assert _ensure_step_instance(snap_db, S1, variables, session) is False
    assert caplog.text.count(FRESH_SNAPSHOT_RECOVERY_MARKER) == 1


def test_existing_step_instance_skips_the_variables_read(snap_db: PostgresHubDatabase) -> None:
    """Every hook reconciles activation; with an instance present it must not decode the blob.

    #23359: the re-read inside the immediate transaction ran before the existence
    check, so each hook paid a full session-variables decode for a no-op.
    """
    from gobby.hooks.session_activation import _ensure_step_instance
    from gobby.workflows.state_manager import SessionVariableManager

    agent = _agent("alpha", ["claim", "implement"], {"goal": "ship"})
    AgentStepInstanceManager(snap_db).save(
        build_step_instance(agent, session_id=S1, step_workflow_id=LINEAGE)
    )
    variables = {"_agent_type": "alpha"}
    SessionVariableManager(snap_db).merge_variables(S1, variables)
    session = SimpleNamespace(project_id=None)

    with (
        patch.object(
            SessionVariableManager,
            "get_variable_subset",
            side_effect=AssertionError("variables decoded for an existing instance"),
        ),
        patch("gobby.workflows.agent_resolver.resolve_agent_with_row") as resolve,
    ):
        assert _ensure_step_instance(snap_db, S1, variables, session) is False
    resolve.assert_not_called()
    instance = AgentStepInstanceManager(snap_db).get_for_session(S1)
    assert instance is not None
    assert instance.current_step == "claim"


def test_compacted_mid_workflow_resume_keeps_step_and_variables(
    snap_db: PostgresHubDatabase,
) -> None:
    manager = AgentStepInstanceManager(snap_db)
    instance = build_step_instance(
        _agent("alpha", ["claim", "implement"], {"goal": "ship"}),
        session_id=S1,
        step_workflow_id=LINEAGE,
        current_step="implement",
        variables={"goal": "ship", "progress": 2},
    )
    manager.save(instance)

    resumed = manager.get_for_session(S1)
    assert resumed is not None
    assert resumed.session_id == S1
    assert resumed.current_step == "implement"
    assert resumed.variables == {"goal": "ship", "progress": 2}


def test_workflow_instance_types_are_gone() -> None:
    import gobby.workflows.definitions as definitions
    import gobby.workflows.state_manager as state_manager

    assert not hasattr(state_manager, "WorkflowInstanceManager")
    assert not hasattr(definitions, "WorkflowInstance")


def test_reserved_variables_omit_step_workflow_name() -> None:
    from gobby.workflows.reserved_variables import (
        RESERVED_WORKFLOW_VARIABLES,
        is_reserved_workflow_variable,
    )

    assert "_step_workflow_name" not in RESERVED_WORKFLOW_VARIABLES
    assert is_reserved_workflow_variable("step_workflow_complete")
    assert not is_reserved_workflow_variable("_step_workflow_name")


def test_enforcement_write_paths_hold_one_critical_section() -> None:
    from gobby.storage.hub.protocol import AgentStepInstanceMutation
    from gobby.workflows.engine.enforcement_checks import EnforcementCheckMixin

    class _Engine(EnforcementCheckMixin):
        def __init__(self) -> None:
            self.db = MagicMock()
            self.instance_manager = MagicMock()
            self.instance_manager.get_active_for_session.return_value = None

    engine = _Engine()
    event = MagicMock()
    event.data = {"tool_name": "Read", "tool_input": {}}
    engine._check_step_tool_enforcement(event, S1, {})
    engine.db.transaction_immediate.assert_called_once()
    lock = engine.db.transaction_immediate.call_args[0][0]
    assert isinstance(lock, AgentStepInstanceMutation)
    assert lock.session_id == S1


def _snapshot_step_names(instance: Any) -> list[str]:
    return [step.name for step in instance.snapshot.steps]


def _enforcement_engine(db: PostgresHubDatabase) -> Any:
    from gobby.workflows.engine.enforcement_checks import EnforcementCheckMixin

    class _Engine(EnforcementCheckMixin):
        def __init__(self) -> None:
            self.db = db
            self.instance_manager = AgentStepInstanceManager(db)
            self._runner = None

        def _audit_step_tool_call(self, *args: object, **kwargs: object) -> None:
            return None

    return _Engine()


def test_definition_edit_does_not_mutate_running_snapshot(
    snap_db: PostgresHubDatabase,
) -> None:
    from gobby.mcp_proxy.tools.spawn_agent._step_state import persist_initial_step_instance

    original = _agent("coder", ["claim", "implement"], {"goal": "v1"})
    persist_initial_step_instance(snap_db, original, session_id=S1, step_workflow_id=LINEAGE)
    edited = _agent("coder", ["claim", "implement", "review"], {"goal": "v2"})
    persist_initial_step_instance(snap_db, edited, session_id=S2, step_workflow_id=LINEAGE)

    running = AgentStepInstanceManager(snap_db).get_for_session(S1)
    nxt = AgentStepInstanceManager(snap_db).get_for_session(S2)
    assert running is not None
    assert nxt is not None
    assert _snapshot_step_names(running) == ["claim", "implement"]
    assert running.variables["goal"] == "v1"
    assert _snapshot_step_names(nxt) == ["claim", "implement", "review"]
    assert nxt.variables["goal"] == "v2"


def test_definition_delete_set_null_keeps_snapshot_enforcement(
    typed_snap_db: PostgresHubDatabase,
) -> None:
    from gobby.mcp_proxy.tools.spawn_agent._step_state import persist_initial_step_instance
    from gobby.storage.definitions.agents import AgentDefinitionManager
    from gobby.workflows.agent_resolver import resolve_agent_with_row
    from gobby.workflows.step_context import first_incomplete_step_workflow

    manager = AgentDefinitionManager(typed_snap_db)
    created = manager.upsert_with_steps(
        "coder",
        {
            "name": "coder",
            "surfaces": ["spawn"],
            "workflows": {"rule_selectors": {"include": []}},
            "prompts": {"agent": "Run the assigned task."},
        },
        {
            "variables": {"goal": "ship"},
            "exit_condition": "done",
            "steps": [{"name": "claim", "allowed_tools": ["Read"]}],
        },
    )
    resolved = resolve_agent_with_row("coder", typed_snap_db)
    assert resolved is not None
    body, row = resolved
    persist_initial_step_instance(
        typed_snap_db,
        body,
        session_id=S1,
        step_workflow_id=row.step_workflow_id,
    )
    assert manager.hard_delete(created.id) is True

    remaining = AgentStepInstanceManager(typed_snap_db).get_for_session(S1)
    assert remaining is not None
    assert remaining.agent_step_workflow_id is None
    assert remaining.snapshot.exit_condition == "done"
    assert remaining.snapshot.steps[0].allowed_tools == ["Read"]

    before = remaining.updated_at
    cas_token = (str(remaining.id), before)
    remaining.variables = {**remaining.variables, "progress": 1}
    AgentStepInstanceManager(typed_snap_db).save(remaining, if_match=cas_token)
    after_cas = AgentStepInstanceManager(typed_snap_db).get_for_session(S1)
    assert after_cas is not None
    assert after_cas.agent_step_workflow_id is None
    assert after_cas.variables["progress"] == 1
    assert after_cas.updated_at != before

    incomplete = first_incomplete_step_workflow(typed_snap_db, S1)
    assert incomplete is not None
    assert incomplete.exit_condition == "done"

    event = MagicMock()
    event.data = {"tool_name": "Bash", "tool_input": {}}
    blocked = _enforcement_engine(typed_snap_db)._check_step_tool_enforcement(event, S1, {})
    assert blocked is not None
    assert blocked.decision == "block"
    assert "Read" in (blocked.reason or "")


def test_concurrent_spawns_keep_independent_snapshots(
    snap_db: PostgresHubDatabase,
) -> None:
    from gobby.mcp_proxy.tools.spawn_agent._step_state import persist_initial_step_instance

    first = _agent("coder", ["claim", "implement"])
    persist_initial_step_instance(snap_db, first, session_id=S1, step_workflow_id=LINEAGE)
    persist_initial_step_instance(snap_db, first, session_id=S2, step_workflow_id=LINEAGE)
    renamed = _agent("coder", ["intake", "ship"])
    persist_initial_step_instance(
        snap_db,
        renamed,
        session_id="33333333-3333-4333-8333-333333333333",
        step_workflow_id=LINEAGE,
    )

    one = AgentStepInstanceManager(snap_db).get_for_session(S1)
    two = AgentStepInstanceManager(snap_db).get_for_session(S2)
    assert one is not None
    assert two is not None
    assert _snapshot_step_names(one) == ["claim", "implement"]
    assert _snapshot_step_names(two) == ["claim", "implement"]
    assert one.id != two.id


def test_project_scoped_override_is_snapshotted(typed_snap_db: PostgresHubDatabase) -> None:
    from gobby.mcp_proxy.tools.spawn_agent._factory import _load_agent_body
    from gobby.mcp_proxy.tools.spawn_agent._step_state import persist_initial_step_instance
    from gobby.storage.definitions.agents import AgentDefinitionManager

    manager = AgentDefinitionManager(typed_snap_db)
    manager.upsert_with_steps(
        "coder",
        {
            "name": "coder",
            "surfaces": ["spawn"],
            "workflows": {"rule_selectors": {"include": []}},
            "prompts": {"agent": "Run the assigned task."},
        },
        {
            "variables": {"scope": "global"},
            "exit_condition": "global_done",
            "steps": [{"name": "global_claim"}],
        },
    )
    project_row = manager.upsert_with_steps(
        "coder",
        {
            "name": "coder",
            "surfaces": ["spawn"],
            "workflows": {"rule_selectors": {"include": []}},
            "prompts": {"agent": "Project-scoped task guidance."},
        },
        {
            "variables": {"scope": "project"},
            "exit_condition": "project_done",
            "steps": [{"name": "project_claim"}],
        },
        project_id=PROJECT,
    )
    loaded = _load_agent_body("coder", typed_snap_db, project_id=PROJECT)
    assert loaded is not None
    assert loaded.step_workflow is not None
    assert [step.name for step in loaded.step_workflow.steps] == ["project_claim"]
    persist_initial_step_instance(
        typed_snap_db,
        loaded,
        session_id=S1,
        step_workflow_id=project_row.step_workflow_id,
    )
    snap = AgentStepInstanceManager(typed_snap_db).get_for_session(S1)
    assert snap is not None
    assert _snapshot_step_names(snap) == ["project_claim"]
    assert snap.variables["scope"] == "project"
    assert snap.snapshot.exit_condition == "project_done"


@pytest.mark.asyncio
async def test_persona_same_agent_preserves_step_position(snap_db: PostgresHubDatabase) -> None:
    from gobby.mcp_proxy.tools.apply_agent_definition import (
        apply_agent_definition_impl,
        definition_pin,
    )
    from gobby.workflows.state_manager import SessionVariableManager

    manager = AgentStepInstanceManager(snap_db)
    body = _agent("alpha", ["claim", "implement"], {"goal": "ship"})
    instance = build_step_instance(
        body,
        session_id=S1,
        step_workflow_id=LINEAGE,
        current_step="implement",
        variables={"goal": "ship", "progress": 2},
    )
    manager.save(instance)
    SessionVariableManager(snap_db).merge_variables(
        S1,
        {
            "_agent_type": "alpha",
            "_agent_definition_hash": definition_pin(body),
        },
    )
    with _persona_resolution(body, LINEAGE):
        result = await apply_agent_definition_impl(agent="alpha", db=snap_db, session_id=S1)
    assert result["status"] == "unchanged"
    kept = manager.get_for_session(S1)
    assert kept is not None
    assert kept.current_step == "implement"
    assert kept.variables["progress"] == 2
    assert _snapshot_step_names(kept) == ["claim", "implement"]


@pytest.mark.asyncio
async def test_persona_stepless_switch_is_atomic_across_rows(
    snap_db: PostgresHubDatabase,
) -> None:
    from gobby.mcp_proxy.tools.apply_agent_definition import apply_agent_definition_impl
    from gobby.workflows.state_manager import SessionVariableManager

    manager = AgentStepInstanceManager(snap_db)
    manager.save(
        build_step_instance(_agent("alpha", ["claim"]), session_id=S1, step_workflow_id=LINEAGE)
    )
    SessionVariableManager(snap_db).merge_variables(S1, {"_agent_type": "default"})
    row = MagicMock()
    row.step_workflow_id = None
    with (
        patch(
            "gobby.workflows.agent_resolver.resolve_agent_with_row",
            return_value=(_stepless("comms"), row),
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition.build_definition_changes",
            side_effect=_snapshot_delta,
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition._resolve_session_identity",
            return_value=(None, "claude"),
        ),
        patch.object(
            SessionVariableManager,
            "merge_variables",
            side_effect=RuntimeError("variable merge failed"),
        ),
    ):
        with pytest.raises(RuntimeError, match="variable merge failed"):
            await apply_agent_definition_impl(agent="comms", db=snap_db, session_id=S1)
    remaining = manager.get_for_session(S1)
    assert remaining is not None
    assert remaining.agent_name == "alpha"


@pytest.mark.asyncio
async def test_webchat_persona_failure_stops_runtime_and_skips_register() -> None:
    from tests.servers.websocket.chat.test_servers_websocket_chat_session import DummyMixin

    mixin = DummyMixin()
    mixin._pending_agents["conv-fail"] = "planner"
    mixin.web_chat_session_registry = MagicMock()
    mock_session = AsyncMock()
    mock_session.provider = "claude"
    mock_session.chat_mode = "plan"
    mock_session.db_session_id = None
    mock_session.resume_session_id = None
    mock_session.project_path = None
    mock_session.project_id = None
    mock_session.system_prompt_override = None
    mock_session.model = None
    mixin.web_chat_runtime_manager = MagicMock()
    mixin.web_chat_runtime_manager.create_session.return_value = mock_session
    mixin.web_chat_runtime_manager.policy_mismatch_reason.return_value = None
    mock_db_sess = MagicMock()
    mock_db_sess.id = "db-id-fail"
    mock_db_sess.seq_num = 7
    mock_db_sess.usage_output_tokens = 0
    mock_db_sess.chat_mode = "plan"
    mock_db_sess.approved_tools_json = None
    mock_db_sess.external_id = None
    mixin.session_manager = MagicMock()
    mixin.session_manager.db = MagicMock()
    mixin.session_manager.register.return_value = mock_db_sess
    mixin.session_manager.get.return_value = None
    agent_body = MagicMock()
    agent_body.name = "planner"
    agent_body.supports_surface.return_value = True
    with (
        patch("gobby.servers.websocket.chat._session.get_machine_id", return_value="mach1"),
        patch(
            "gobby.workflows.agent_resolver.resolve_agent",
            return_value=agent_body,
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition.build_persona_prompt_context",
            return_value=("## Role\nPlanner", None),
        ),
        patch(
            "gobby.mcp_proxy.tools.apply_agent_definition.apply_agent_definition_impl",
            new=AsyncMock(return_value={"success": False, "error": "snapshot failed"}),
        ),
    ):
        with pytest.raises(RuntimeError, match="snapshot failed"):
            await mixin._create_chat_session_inner("conv-fail")
    mock_session.stop.assert_awaited()
    mixin.web_chat_session_registry.register.assert_not_called()
    assert "conv-fail" not in mixin._chat_sessions


def test_compact_end_retains_instance_expired_end_deletes(
    snap_db: PostgresHubDatabase,
) -> None:
    from gobby.hooks.event_handlers._session_end import SessionEndMixin
    from gobby.hooks.events import HookEvent, HookEventType, SessionSource
    from gobby.hooks.hook_types import SessionEndReason
    from gobby.workflows.engine.core import RuleEngine

    manager = AgentStepInstanceManager(snap_db)
    manager.save(
        build_step_instance(
            _agent("alpha", ["claim", "implement"], {"goal": "ship"}),
            session_id=S1,
            step_workflow_id=LINEAGE,
            current_step="implement",
            variables={"goal": "ship", "progress": 2},
        )
    )

    class _Handler(SessionEndMixin):
        def __init__(self) -> None:
            self.logger = MagicMock()
            self._session_manager = None
            self._workflow_handler = cast(Any, SimpleNamespace(rule_engine=RuleEngine(db=snap_db)))
            self._session_storage = MagicMock()
            self._session_coordinator = None
            self._session_end_auto_link_worker = None
            self._session_message_processors: dict[str, Any] = {}
            self._task_manager = None
            self._worktree_manager = None
            self._skill_manager = None
            self._skills_config = None
            self._session_task_manager = None
            self._dispatch_session_summaries_fn = None
            self._call_tool = None
            self._get_machine_id = MagicMock(return_value=LOCAL_MACHINE_ID)
            self._resolve_project_id = MagicMock(return_value=None)
            self._event_loop = None
            self._handler_map = cast(Any, {})

    def _event(reason: SessionEndReason) -> HookEvent:
        return HookEvent(
            event_type=HookEventType.SESSION_END,
            session_id=f"ext-{S1}",
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(),
            data={"reason": reason.value},
            metadata={"_platform_session_id": S1},
        )

    handler = _Handler()
    compact = handler.handle_session_end(_event(SessionEndReason.COMPACT))
    assert compact.decision == "allow"
    retained = manager.get_for_session(S1)
    assert retained is not None
    assert retained.session_id == S1
    assert retained.current_step == "implement"
    assert retained.variables == {"goal": "ship", "progress": 2}

    expired = handler.handle_session_end(_event(SessionEndReason.CLEAR))
    assert expired.decision == "allow"
    assert manager.get_for_session(S1) is None


def test_daemon_stop_resume_keeps_step_and_variables(snap_db: PostgresHubDatabase) -> None:
    from gobby.agents.runtime_cleanup import cleanup_agent_runtime_state

    manager = AgentStepInstanceManager(snap_db)
    manager.save(
        build_step_instance(
            _agent("alpha", ["claim", "implement"], {"goal": "ship"}),
            session_id=S1,
            step_workflow_id=LINEAGE,
            current_step="implement",
            variables={"goal": "ship", "progress": 3},
        )
    )
    retained = cleanup_agent_runtime_state(
        snap_db, run_id=None, child_session_id=S1, terminal_reason="daemon_stop"
    )
    assert retained.workflow_instance_rows == 0
    resumed = manager.get_for_session(S1)
    assert resumed is not None
    assert resumed.current_step == "implement"
    assert resumed.variables == {"goal": "ship", "progress": 3}

    deleted = cleanup_agent_runtime_state(
        snap_db, run_id=None, child_session_id=S1, terminal_reason="cancelled"
    )
    assert deleted.workflow_instance_rows == 1
    assert manager.get_for_session(S1) is None


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _start_live_sleep() -> tuple[int, int]:
    """Start a detached sleep in its own process group; return its pid and pgid.

    The launching shell exits at once, so init reaps the sleep once it is killed
    and its pid stops answering instead of lingering as this process's zombie.
    """
    pid = subprocess.check_output(
        ["/bin/sh", "-c", "/bin/sleep 60 >/dev/null 2>&1 & echo $!"],
        text=True,
        start_new_session=True,
    ).strip()
    live_pid = int(pid)
    return live_pid, os.getpgid(live_pid)


def _wait_until_dead(pid: int, *, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _pid_alive(pid):
            return
        time.sleep(0.05)
    raise AssertionError(f"pid {pid} still alive after {timeout}s")


@pytest.mark.asyncio
@pytest.mark.slow
@pytest.mark.parametrize(
    "fault",
    ("terminal_health", "start_run", "post_claim"),
)
async def test_post_launch_failure_terminates_process(
    fault: Literal["terminal_health", "start_run", "post_claim"],
    temp_db: Any,
    sample_git_project: dict[str, object],
) -> None:
    sample_project = sample_git_project
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        outcome = await _run_post_launch_failure_case(
            fault,
            temp_db,
            sample_project,
        )
    assert outcome["accepted"] is True
    assert outcome["run_status"] == "cancelled"
    assert outcome["pid_alive"] is False
    assert outcome["group_alive"] is False
    assert outcome["mutex"] is None
    assert outcome["mutex_by_run"] is None


async def _run_post_launch_failure_case(
    fault: Literal["terminal_health", "start_run", "post_claim"],
    temp_db: Any,
    sample_project: dict[str, object],
) -> dict[str, Any]:
    from gobby.agents.isolation import IsolationContext
    from gobby.agents.session import ChildSessionManager
    from gobby.mcp_proxy.tools.spawn_agent._implementation import (
        _spawn_background_tasks,
        spawn_agent_impl,
    )
    from gobby.storage.agents import AgentRunTerminalReason, LocalAgentRunManager
    from gobby.storage.sessions import SessionManager
    from gobby.storage.tasks import LocalTaskManager, TaskDispatchMutexManager

    task_manager = LocalTaskManager(temp_db)
    task = task_manager.create_task(
        project_id=str(sample_project["id"]),
        title="Post-launch fault task",
        validation_criteria="Observable spawn rollback after a live process starts.",
    )
    session_manager = SessionManager(temp_db)
    parent_session_id = session_manager.register_session(
        external_id=f"parent-{fault}",
        machine_id=LOCAL_MACHINE_ID,
        source="test",
        project_id=str(sample_project["id"]),
    )
    child_manager = ChildSessionManager(session_manager)
    run_storage = LocalAgentRunManager(temp_db)
    runner = MagicMock()
    runner.can_spawn.return_value = (True, "Can spawn", 0)
    runner.child_session_manager = child_manager
    runner._child_session_manager = child_manager
    runner.run_storage = run_storage
    runner.agent_lifecycle_monitor = None
    runner.task_manager = task_manager

    def cancel_run(run_id: str, *, terminal_reason: AgentRunTerminalReason | None = None) -> bool:
        return run_storage.cancel(run_id, terminal_reason=terminal_reason) is not None

    runner.cancel_run.side_effect = cancel_run
    live: dict[str, Any] = {}

    async def execute_spawn(request: Any) -> SimpleNamespace:
        pid, pgid = _start_live_sleep()
        live["pid"] = pid
        live["pgid"] = pgid
        live["child_session_id"] = request.prepared_spawn.session_id
        live["run_id"] = request.prepared_spawn.agent_run_id
        assert _pid_alive(pid)
        assert _group_alive(pgid)
        terminal = SimpleNamespace(
            id=request.prepared_spawn.agent_run_id,
            backend="native",
            state="pending",
            spawn_key=f"gobby-snap-{uuid4().hex[:10]}",
            locator=None,
            process={"pgid": pgid},
        )
        runner.terminal_manager.get.return_value = terminal
        runtime = MagicMock()
        runtime.is_live = AsyncMock(return_value=True)
        runtime.snapshot_full = AsyncMock(return_value=SimpleNamespace(text=""))

        async def terminate(row: SimpleNamespace, _grace_seconds: float) -> None:
            with suppress(ProcessLookupError):
                os.killpg(int(row.process["pgid"]), signal.SIGTERM)
            await asyncio.to_thread(_wait_until_dead, int(live["pid"]))

        async def session_present(row: SimpleNamespace) -> bool:
            return _group_alive(int(row.process["pgid"]))

        runtime.terminate = AsyncMock(side_effect=terminate)
        runtime.session_present = session_present
        runner.terminal_runtime_registry.resolve.return_value = runtime
        return SimpleNamespace(
            success=True,
            child_session_id=request.prepared_spawn.session_id,
            status="pending",
            pid=pid,
            backend="native",
            terminal_id=terminal.id,
            message="dummy live spawn",
            error=None,
        )

    extra_patches: list[Any] = []
    if fault == "start_run":
        extra_patches.append(
            patch.object(LocalAgentRunManager, "start", side_effect=RuntimeError("start failed"))
        )
    if fault == "post_claim":
        extra_patches.append(
            patch.object(LocalTaskManager, "claim_task", side_effect=RuntimeError("claim failed"))
        )
    health_result = (False, "fatal terminal output") if fault == "terminal_health" else (True, None)
    mock_handler = MagicMock()
    mock_handler.prepare_environment = AsyncMock(
        return_value=IsolationContext(cwd=str(sample_project["repo_path"]))
    )
    mock_handler.cleanup_environment = AsyncMock()
    mock_handler.build_context_prompt.return_value = "Test prompt"

    try:
        with ExitStack() as stack:
            mock_ctx = stack.enter_context(
                patch("gobby.mcp_proxy.tools.spawn_agent._implementation.get_project_context")
            )
            stack.enter_context(
                patch(
                    "gobby.mcp_proxy.tools.spawn_agent._implementation.get_isolation_handler",
                    return_value=mock_handler,
                )
            )
            stack.enter_context(
                patch(
                    "gobby.mcp_proxy.tools.spawn_agent._implementation.execute_spawn",
                    new=AsyncMock(side_effect=execute_spawn),
                )
            )
            stack.enter_context(
                patch(
                    "gobby.mcp_proxy.tools.spawn_agent._execution._terminal_is_live",
                    new_callable=AsyncMock,
                    return_value=health_result,
                )
            )
            stack.enter_context(
                patch(
                    "gobby.mcp_proxy.tools.spawn_agent._implementation.get_machine_id",
                    return_value=LOCAL_MACHINE_ID,
                )
            )
            stack.enter_context(
                patch("gobby.mcp_proxy.tools.spawn_agent._execution.schedule_spawn_health_check")
            )
            for extra in extra_patches:
                stack.enter_context(extra)
            mock_ctx.return_value = {
                "id": str(sample_project["id"]),
                "project_path": str(sample_project["repo_path"]),
            }
            result = await spawn_agent_impl(
                prompt="Test prompt",
                provider="claude",
                model="claude-sonnet-5",
                runner=runner,
                agent_body=make_agent_definition(
                    prompts={"persona": "Interactive guidance.", "agent": "Run the assigned task."},
                    name="default",
                    provider="claude",
                ),
                task_id=task.id,
                task_manager=task_manager,
                checkout_mode="none",
                parent_session_id=parent_session_id,
                project_path=str(sample_project["repo_path"]),
                session_manager=session_manager,
                db=temp_db,
            )
            background_tasks = tuple(_spawn_background_tasks.values())
            if background_tasks:
                await asyncio.gather(*background_tasks)
        assert "pid" in live, (
            result.get("success"),
            result.get("status"),
            result.get("error"),
            result.get("error_detail"),
            result.get("message"),
            result.get("run_id"),
            result.get("child_session_id"),
        )
        _wait_until_dead(int(live["pid"]))
        mutex = TaskDispatchMutexManager(temp_db)
        run = run_storage.get(str(live["run_id"]))
        assert run is not None
        return {
            "accepted": result["success"],
            "run_status": run.status,
            "pid_alive": _pid_alive(int(live["pid"])),
            "group_alive": _group_alive(int(live["pgid"])),
            "mutex": mutex.get_mutex(task.id),
            "mutex_by_run": mutex.get_mutex_by_run_id(str(live["run_id"])),
        }
    finally:
        pgid = live.get("pgid")
        if isinstance(pgid, int):
            with suppress(ProcessLookupError):
                os.killpg(pgid, signal.SIGKILL)
        pid = live.get("pid")
        if isinstance(pid, int) and _pid_alive(pid):
            os.kill(pid, signal.SIGKILL)
