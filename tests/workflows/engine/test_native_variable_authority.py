"""Native variable authority at both hook and physical mutation boundaries."""

from __future__ import annotations

from collections.abc import Iterator
from datetime import UTC, datetime
from typing import Any, Literal
from uuid import uuid4

import pytest

from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.mcp_proxy.tools.workflows._variables import set_variable
from gobby.storage.definitions.agents import AgentDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.session_context import SessionContext, reset_session_context, set_session_context
from gobby.workflows.agent_models import AgentStepWorkflowBody
from gobby.workflows.engine.core import RuleEngine
from gobby.workflows.engine.idle_declaration import SET_VARIABLE_TOOL, native_variable_write_error
from gobby.workflows.state_manager import SessionVariableManager
from gobby.workflows.step_instances import AgentStepInstance, AgentStepInstanceManager

pytestmark = pytest.mark.unit
CALLER = "a1111111-1111-4111-8111-111111111111"
OTHER = "a2222222-2222-4222-8222-222222222222"
PROJECT = "a3333333-3333-4333-8333-333333333333"


@pytest.fixture
def sessions(temp_db: HubDatabase) -> Iterator[SessionManager]:
    temp_db.execute(
        "INSERT INTO projects (id, name, created_at) VALUES (%s, %s, CURRENT_TIMESTAMP)",
        (PROJECT, "native-authority"),
    )
    for session_id in (CALLER, OTHER):
        temp_db.execute(
            "INSERT INTO sessions "
            "(id, external_id, machine_id, source, project_id, created_at, updated_at) "
            "VALUES (%s, %s, %s, %s, %s, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            (session_id, session_id, "21000000-0000-4000-8000-000000000001", "codex", PROJECT),
        )
    token = set_session_context(SessionContext(session_id=CALLER))
    try:
        yield SessionManager(temp_db)
    finally:
        reset_session_context(token)


def _instance(db: HubDatabase, role: str, step: str, session_id: str = CALLER) -> None:
    workflow = AgentStepWorkflowBody.model_validate(
        {
            "steps": [
                {
                    "name": step,
                    "idle": step == "idle",
                    "allowed_tools": [] if step == "idle" else "all",
                }
            ]
        }
    )
    AgentStepInstanceManager(db).save(
        AgentStepInstance(
            id=str(uuid4()),
            session_id=session_id,
            agent_name=role,
            snapshot=workflow,
            current_step=step,
            enabled=True,
            step_entered_at=datetime.now(UTC),
            variables={"candidate_sent": True},
        )
    )


def _definition(db: HubDatabase, role: str, *, granted: bool, enabled: bool = True) -> None:
    AgentDefinitionManager(db).create(
        role,
        {
            "name": role,
            "prompts": {"agent": "Maintain assigned session state."},
            "workflows": {"rule_selectors": {"include": []}},
            "capabilities": ["write_session_variables"] if granted else [],
        },
        project_id=PROJECT,
        enabled=enabled,
    )


def test_generic_write_cannot_queue_a_step_notice_for_another_session(
    sessions: SessionManager,
) -> None:
    role = "fixture-variable-writer"
    _definition(sessions.db, role, granted=True)
    variables = SessionVariableManager(sessions.db)
    variables.set_variable(CALLER, "_agent_type", role)
    _instance(sessions.db, role, "serve")

    key = "_pending_step_transition_notice"
    result = set_variable(sessions, sessions.db, key, "fixture text", OTHER)

    assert result["success"] is False
    assert f"reserved variable '{key}'" in result["error"]
    assert key not in variables.get_variable_subset(OTHER, (key,))


@pytest.mark.parametrize("role", ["fixture-helper", "fixture-coordinator", "custom-seat"])
@pytest.mark.parametrize("granted", [False, True])
def test_native_variable_authority_comes_from_definition(
    sessions: SessionManager, role: str, granted: bool
) -> None:
    _definition(sessions.db, role, granted=granted)
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", role)
    result = set_variable(sessions, sessions.db, "sample", "value", CALLER)
    assert result["success"] is granted
    assert manager.get_variables(CALLER).get("sample") == ("value" if granted else None)


def test_disabled_definition_cannot_grant_native_variable_authority(
    sessions: SessionManager,
) -> None:
    _definition(sessions.db, "fixture-helper", granted=True, enabled=False)
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", "fixture-helper")
    result = set_variable(sessions, sessions.db, "sample", "value", CALLER)
    assert result["success"] is False
    assert "sample" not in manager.get_variables(CALLER)


_SYNTHETIC_SEAT_STEPS: dict[str, tuple[str, ...]] = {
    "fixture-worker": ("load_skills", "claim", "implement", "submit"),
    "fixture-definition-e08ba693": ("review", "verdict"),
    "fixture-definition-76c4b50c": ("write",),
}


def _blocked_seat_steps() -> list[tuple[str, str]]:
    cases: list[tuple[str, str]] = []
    for role, steps in _SYNTHETIC_SEAT_STEPS.items():
        cases.extend((role, step) for step in steps)
        cases.append((role, "no-workflow"))
    return cases


@pytest.mark.parametrize(("role", "step"), _blocked_seat_steps())
@pytest.mark.parametrize("scope", ["session", "step"])
def test_every_seat_step_refuses_native_mutation(
    sessions: SessionManager, role: str, step: str, scope: Literal["session", "step"]
) -> None:
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", role)
    manager.set_variable(CALLER, "candidate_sent", True)
    if step != "no-workflow":
        _instance(sessions.db, role, step)
    result = set_variable(sessions, sessions.db, "candidate_sent", False, CALLER, scope=scope)
    assert result["success"] is False
    assert "[native-variable-authority]" in result["error"]
    assert manager.get_variables(CALLER)["candidate_sent"] is True
    instance = AgentStepInstanceManager(sessions.db).get_for_session(CALLER)
    if instance is not None:
        assert instance.variables["candidate_sent"] is True


@pytest.mark.parametrize(
    "role", ["fixture-helper", "fixture-coordinator", "custom-seat", "default"]
)
@pytest.mark.parametrize("scope", ["session", "step"])
def test_granted_definitions_keep_own_session_writes(
    sessions: SessionManager, role: str, scope: Literal["session", "step"]
) -> None:
    _definition(sessions.db, role, granted=True)
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", role)
    _instance(sessions.db, role, "serve")
    result = set_variable(sessions, sessions.db, "sample", "value", CALLER, scope=scope)
    assert result["success"] is True
    if scope == "session":
        assert manager.get_variables(CALLER)["sample"] == "value"
    else:
        instance = AgentStepInstanceManager(sessions.db).get_for_session(CALLER)
        assert instance is not None and instance.variables["sample"] == "value"


@pytest.mark.parametrize(
    ("role", "allowed"),
    [
        ("fixture-helper", True),
        ("fixture-helper", False),
        ("fixture-coordinator", True),
        ("fixture-coordinator", False),
        ("default", True),
        ("custom-seat", True),
        ("custom-seat", False),
        ("fixture-worker", False),
        ("fixture-definition-e08ba693", False),
    ],
)
@pytest.mark.parametrize("scope", ["session", "step"])
@pytest.mark.parametrize("entrypoint", ["mcp", "hook"])
async def test_foreign_non_idle_write_preserves_definition_authority(
    sessions: SessionManager,
    role: str,
    allowed: bool,
    scope: Literal["session", "step"],
    entrypoint: str,
) -> None:
    _definition(sessions.db, role, granted=allowed)
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", role)
    _instance(sessions.db, role, "serve")
    _instance(sessions.db, "default", "serve", OTHER)
    manager.set_variable(OTHER, "sample", "before")
    instances = AgentStepInstanceManager(sessions.db)
    instances.merge_variables(OTHER, {"sample": "before"})
    blocked_reason = None
    if entrypoint == "hook":
        response = await RuleEngine(sessions.db, session_manager=sessions).evaluate(
            HookEvent(
                event_type=HookEventType.BEFORE_TOOL,
                session_id=CALLER,
                source=SessionSource.CLAUDE,
                timestamp=datetime.now(UTC),
                metadata={},
                project_id=PROJECT,
                data={
                    "tool_name": SET_VARIABLE_TOOL,
                    "tool_input": {
                        "name": "sample",
                        "value": "after",
                        "session_id": OTHER,
                        "scope": scope,
                    },
                },
            ),
            session_id=CALLER,
            variables=manager.get_variables(CALLER),
        )
        if response.decision == "block":
            blocked_reason = response.reason
    result = (
        {"success": False, "error": blocked_reason}
        if blocked_reason is not None
        else set_variable(sessions, sessions.db, "sample", "after", OTHER, scope=scope)
    )
    assert result["success"] is allowed
    if not allowed:
        assert "[native-variable-authority]" in str(result["error"])
    target = instances.get_for_session(OTHER)
    assert target is not None
    assert manager.get_variables(OTHER)["sample"] == (
        "after" if allowed and scope == "session" else "before"
    )
    assert target.variables["sample"] == ("after" if allowed and scope == "step" else "before")
    assert "sample" not in manager.get_variables(CALLER)


@pytest.mark.parametrize(
    "role", ["fixture-helper", "fixture-coordinator", "custom-seat", "default"]
)
@pytest.mark.parametrize("target", [CALLER, OTHER])
async def test_privileged_idle_declaration_keeps_own_session_gate(
    sessions: SessionManager, role: str, target: str
) -> None:
    _definition(sessions.db, role, granted=True)
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", role)
    _instance(sessions.db, role, "idle")
    response = await RuleEngine(sessions.db, session_manager=sessions).evaluate(
        HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            session_id=CALLER,
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(UTC),
            metadata={},
            project_id=PROJECT,
            data={
                "tool_name": SET_VARIABLE_TOOL,
                "tool_input": {
                    "name": "seat_idle",
                    "value": True,
                    "session_id": target,
                    "scope": "session",
                },
            },
        ),
        session_id=CALLER,
        variables=manager.get_variables(CALLER),
    )
    assert (response.decision == "block") is (target == OTHER)
    if target == CALLER:
        result = set_variable(sessions, sessions.db, "seat_idle", True, target)
        assert result["success"] is True
        assert manager.get_variables(CALLER)["seat_idle"] is True
    else:
        assert "[step-enforcement:" in (response.reason or "")
    assert "seat_idle" not in manager.get_variables(OTHER)


@pytest.mark.parametrize("scope", ["session", "step"])
def test_standing_seat_refuses_native_idle_declaration(
    sessions: SessionManager, scope: Literal["session", "step"]
) -> None:
    """A standing seat's idle step never accepts a native seat_idle write, in any scope."""
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", "synthetic-standing")
    _instance(sessions.db, "synthetic-standing", "idle")

    result = set_variable(sessions, sessions.db, "seat_idle", True, CALLER, scope=scope)

    assert result["success"] is False
    assert "[native-variable-authority]" in result["error"]
    assert "seat_idle" not in manager.get_variables(CALLER)


def test_absent_role_is_default_only_without_a_bound_seat(sessions: SessionManager) -> None:
    result = set_variable(sessions, sessions.db, "sample", 1, CALLER)
    assert result["success"] is True
    _instance(sessions.db, "fixture-worker", "submit")
    result = set_variable(sessions, sessions.db, "sample", 2, CALLER)
    assert result["success"] is False
    assert SessionVariableManager(sessions.db).get_variables(CALLER)["sample"] == 1


@pytest.mark.parametrize("role", [None, "", "unknown", ["default"]])
def test_malformed_present_role_never_becomes_default(
    sessions: SessionManager, role: object
) -> None:
    SessionVariableManager(sessions.db).set_variable(CALLER, "_agent_type", role)
    error = native_variable_write_error(
        SET_VARIABLE_TOOL, {"session_id": CALLER}, CALLER, {"_agent_type": role}, sessions
    )
    assert error is not None and "[native-variable-authority]" in error


@pytest.mark.parametrize("tool_input", [None, [], {}, {"session_id": OTHER}])
def test_seat_missing_or_foreign_target_is_refused(
    sessions: SessionManager, tool_input: object
) -> None:
    SessionVariableManager(sessions.db).set_variable(CALLER, "_agent_type", "fixture-worker")
    error = native_variable_write_error(
        SET_VARIABLE_TOOL, tool_input, CALLER, {"_agent_type": "fixture-worker"}, sessions
    )
    assert error is not None and "[native-variable-authority]" in error


def test_missing_caller_does_not_borrow_target_identity(sessions: SessionManager) -> None:
    error = native_variable_write_error(
        SET_VARIABLE_TOOL, {"session_id": CALLER}, None, {}, sessions
    )
    assert error is not None and "resolved calling session" in error


def test_allowed_role_still_cannot_write_reserved_authority(sessions: SessionManager) -> None:
    manager = SessionVariableManager(sessions.db)
    manager.set_variable(CALLER, "_agent_type", "default")
    result = set_variable(sessions, sessions.db, "_agent_type", "fixture-worker", CALLER)
    assert result["success"] is False
    assert manager.get_variables(CALLER)["_agent_type"] == "default"


@pytest.mark.parametrize(
    ("role", "granted"),
    [
        ("fixture-worker", False),
        ("fixture-definition-e08ba693", False),
        ("fixture-helper", True),
        ("custom-seat", True),
    ],
)
async def test_hook_checks_native_authority_before_infrastructure_exemption(
    sessions: SessionManager, role: str, granted: bool
) -> None:
    _definition(sessions.db, role, granted=granted)
    SessionVariableManager(sessions.db).set_variable(CALLER, "_agent_type", role)
    engine = RuleEngine(sessions.db, session_manager=sessions)
    event = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        session_id=CALLER,
        source=SessionSource.CLAUDE,
        timestamp=datetime.now(UTC),
        metadata={},
        project_id=PROJECT,
        data={
            "tool_name": SET_VARIABLE_TOOL,
            "tool_input": {
                "name": "candidate_sent",
                "value": False,
                "session_id": CALLER,
            },
        },
    )
    variables = {"_agent_type": role, "candidate_sent": True}
    response = await engine.evaluate(event, session_id=CALLER, variables=variables)
    assert (response.decision == "block") is not granted
    assert variables["candidate_sent"] is True
    if response.decision == "block":
        assert "[native-variable-authority]" in (response.reason or "")


def test_hook_variables_cannot_borrow_another_definition_grant(sessions: SessionManager) -> None:
    _definition(sessions.db, "custom-seat", granted=True)
    _definition(sessions.db, "worker", granted=False)
    SessionVariableManager(sessions.db).set_variable(CALLER, "_agent_type", "worker")
    error = native_variable_write_error(
        SET_VARIABLE_TOOL,
        {"name": "sample", "value": "after", "session_id": CALLER},
        CALLER,
        {"_agent_type": "custom-seat"},
        sessions,
    )
    assert error is not None and "[native-variable-authority]" in error


@pytest.mark.parametrize(
    "name",
    [
        "_agent_workspace_dir",
        "_agent_workspace_epic_dir",
        "_agent_workspace_persistent",
        "_enforcement_denial_counts",
    ],
)
@pytest.mark.parametrize("scope", ["session", "step"])
def test_native_mutation_cannot_change_a_runtime_variable(
    sessions: SessionManager, name: str, scope: Literal["session", "step"]
) -> None:
    _definition(sessions.db, "custom-seat", granted=True)
    manager = SessionVariableManager(sessions.db)
    manager.merge_variables(CALLER, {"_agent_type": "custom-seat", name: "before"})
    _instance(sessions.db, "custom-seat", "serve")
    instances = AgentStepInstanceManager(sessions.db)
    instances.merge_variables(CALLER, {name: "before"})
    result = set_variable(sessions, sessions.db, name, "after", CALLER, scope=scope)
    assert result["success"] is False
    assert name in str(result["error"])
    assert manager.get_variables(CALLER)[name] == "before"
    instance = instances.get_for_session(CALLER)
    assert instance is not None and instance.variables[name] == "before"


@pytest.mark.parametrize("caller", ["granted-seat", "operator"])
@pytest.mark.parametrize(
    ("name", "before", "after"),
    [
        ("_agent_blocked_tools", ["Edit"], []),
        ("_agent_blocked_mcp_tools", ["notes:*"], []),
        ("is_subagent", True, False),
        ("subagent_count", 1, 0),
        ("is_spawned_agent", False, "x"),
    ],
)
def test_set_variable_cannot_change_what_tool_checks_trust(
    sessions: SessionManager, caller: str, name: str, before: Any, after: Any
) -> None:
    """Only the daemon writes the values that tool checks and safety rules read."""
    manager = SessionVariableManager(sessions.db)
    if caller == "granted-seat":
        _definition(sessions.db, "custom-seat", granted=True)
        manager.set_variable(CALLER, "_agent_type", "custom-seat")
    manager.set_variable(CALLER, name, before)
    # The caller may write variables, so a refusal below comes from the name.
    assert set_variable(sessions, sessions.db, "sample", 1, CALLER)["success"] is True

    result = set_variable(sessions, sessions.db, name, after, CALLER)

    assert result["success"] is False
    assert name in str(result["error"])
    assert manager.get_variables(CALLER)[name] == before
