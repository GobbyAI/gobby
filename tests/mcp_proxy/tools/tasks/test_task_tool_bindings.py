"""Task call-start bindings survive delayed delivery and daemon object lifetimes."""

from dataclasses import replace
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any, cast

import pytest

from gobby.adapters.codex_impl.app_server_adapter import CodexAdapter
from gobby.hooks.event_handlers import EventHandlers
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.hooks.session_types import HookSessionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.session_models import Session
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.workflows import task_tool_bindings
from gobby.workflows.state_manager import SessionVariableManager
from gobby.workflows.task_tool_bindings import TaskToolBindings, pending_fencing_calls

pytestmark = pytest.mark.unit


def _fencing(db: HubDatabase, session_id: str, task_id: str) -> str:
    """The running calls that fence selecting ``task_id``, as the rule reports them."""
    variables = SessionVariableManager(db).get_variables(session_id)
    return ", ".join(pending_fencing_calls(variables, task_id))


@pytest.mark.parametrize(
    "source,name,output,poll_name,poll_input",
    [
        (
            SessionSource.CODEX,
            "exec_command",
            {"session_id": 99},
            "write_stdin",
            {"session_id": 99},
        ),
        (
            SessionSource.CODEX,
            "functions.exec",
            "Script running with cell ID cell-99",
            "functions.wait",
            {"cell_id": "cell-99"},
        ),
        (
            SessionSource.CLAUDE,
            "Bash",
            "Command did not complete within its 10s timeout and was moved to the background (ID: job-99). Output is being written to: /tmp/job-99.output. ",
            "TaskOutput",
            {"task_id": "job-99"},
        ),
    ],
)
def test_background_poll_uses_persisted_original_start_and_releases_fence(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
    source: SessionSource,
    name: str,
    output: object,
    poll_name: str,
    poll_input: dict[str, object],
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Poll retains start."
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Poll releases fence."
    )
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=source,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.fromisoformat(epoch),
        request_id="background-start",
        data={
            "tool_name": name,
            "tool_input": {"command": "uv run pytest tests/unit"},
            "arguments": 'await tools.exec_command({cmd: "uv run pytest tests/unit"})',
        },
    )
    binding = TaskToolBindings(variables, canonical_task_session.id)
    binding.start(before)
    binding.complete(
        replace(
            before, event_type=HookEventType.AFTER_TOOL, data={**before.data, "tool_output": output}
        )
    )
    binding.clear_pending("turn_end")
    assert "background-start" in _fencing(temp_db, canonical_task_session.id, second.id)
    poll = replace(
        before,
        timestamp=before.timestamp + timedelta(seconds=10),
        request_id="poll-result",
        data={"tool_name": poll_name, "tool_input": poll_input, "arguments": poll_input},
    )
    recreated = TaskToolBindings(SessionVariableManager(temp_db), canonical_task_session.id)
    recreated.start(poll)
    recreated.complete(
        replace(
            poll,
            event_type=HookEventType.AFTER_TOOL,
            data={**poll.data, "tool_output": "receipt unavailable"},
        )
    )
    assert "background-start" in _fencing(temp_db, canonical_task_session.id, second.id)
    after = replace(
        poll,
        event_type=HookEventType.AFTER_TOOL,
        data={**poll.data, "tool_output": {"exit_code": 0, "output": "passed"}},
    )
    assert recreated.started_at(after) == before.timestamp.timestamp()
    recreated.complete(after)
    assert _fencing(temp_db, canonical_task_session.id, second.id) == ""
    assert (
        tasks.claim_task_for_agent(second.id, canonical_task_session.id).claimed_by_session_id
        == canonical_task_session.id
    )
    assert recreated.started_at(after) == before.timestamp.timestamp()


@pytest.mark.parametrize("wrapped", [False, True])
def test_mcp_session_identity_does_not_create_a_background_command(
    temp_db: HubDatabase, canonical_task_session: Session, wrapped: bool
) -> None:
    variables = SessionVariableManager(temp_db)
    binding = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.now(UTC),
        request_id="read-variable",
        data={
            "tool_name": "functions.exec" if wrapped else "mcp__gobby__get_variable",
            "arguments": (
                'text(await tools.mcp__gobby__get_variable({session_id: "#42"}))'
                if wrapped
                else {"session_id": "#42"}
            ),
        },
    )
    binding.start(before)
    binding.complete(
        replace(
            before,
            event_type=HookEventType.AFTER_TOOL,
            data={
                **before.data,
                "tool_output": {"session_id": canonical_task_session.id, "success": True},
            },
        )
    )

    persisted = variables.get_variables(canonical_task_session.id)["task_tool_bindings"]
    assert persisted["codex:read-variable"]["pending"] is False
    assert persisted["codex:read-variable"]["aliases"] == []


def test_completed_call_replay_retains_its_start_after_focus_changes(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Replay retains original selection."
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Replay retains original selection."
    )
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    start = datetime.fromisoformat(epoch)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=start,
        request_id="edit-A",
        data={"tool_name": "Edit", "canonical_repo_mutation": True},
    )
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    bindings.start(before)
    after = replace(before, event_type=HookEventType.AFTER_TOOL)
    bindings.complete(after)
    tasks.claim_task_for_agent(second.id, canonical_task_session.id)

    # A fresh object stands in for a daemon restart/outage replay.
    replay = TaskToolBindings(SessionVariableManager(temp_db), canonical_task_session.id)
    started_at = replay.started_at(after)
    assert started_at == start.timestamp()
    assert variables.record_edited_files(
        canonical_task_session.id, ["src/a.py"], started_at=started_at
    )
    state = variables.get_variables(canonical_task_session.id)
    assert state["active_task_id"] == second.id
    assert state["task_edited_files"] == {first.id: ["src/a.py"]}


@pytest.mark.parametrize("boundary", ["interrupt", "turn_end", "session_end", "clear"])
def test_boundary_cleanup_retires_replay_and_releases_lost_calls(
    temp_db: HubDatabase,
    canonical_task_session: Session,
    boundary: str,
) -> None:
    variables = SessionVariableManager(temp_db)
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        request_id="sync-call",
        timestamp=datetime(2026, 10, 7, tzinfo=UTC),
        data={"tool_name": "Bash"},
    )
    background = replace(before, request_id="background-call")
    bindings.start(before)
    bindings.start(background)
    bindings.complete(
        replace(
            background,
            event_type=HookEventType.AFTER_TOOL,
            data={"_verification_pending": True},
        )
    )

    bindings.clear_pending(boundary)

    calls = variables.get_variables(canonical_task_session.id)["task_tool_bindings"]
    assert "codex:sync-call" not in calls
    keeps_background = boundary in {"interrupt", "turn_end"}
    assert set(calls) == ({"codex:background-call"} if keeps_background else set())
    assert bindings.started_at(before) is None
    assert bindings.started_at(background) == (
        background.timestamp.timestamp() if keeps_background else None
    )


@pytest.mark.parametrize(
    "event_type", [HookEventType.STOP, HookEventType.INTERRUPT, HookEventType.SESSION_END]
)
def test_pre_rule_cleanup_updates_persisted_and_evaluation_state(
    temp_db: HubDatabase,
    canonical_task_session: Session,
    event_type: HookEventType,
) -> None:
    variables = SessionVariableManager(temp_db)
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        request_id="abandoned-call",
        timestamp=datetime(2026, 10, 7, tzinfo=UTC),
        data={"tool_name": "Bash"},
    )
    bindings.start(before)
    evaluation = variables.get_variables(canonical_task_session.id)
    task_tool_bindings.cleanup_task_tool_bindings(
        replace(before, event_type=event_type),
        variables,
        canonical_task_session.id,
        evaluation,
    )
    assert evaluation["task_tool_bindings"] == {}
    assert (
        variables.get_variables(canonical_task_session.id)["task_tool_bindings"]
        == evaluation["task_tool_bindings"]
    )


def test_force_steal_during_native_agent_records_unbound_session_edit(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Transferred agent edits cannot drift."
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Transferred agent edits cannot drift."
    )
    tasks.claim_task_for_agent(second.id, canonical_task_session.id)
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.fromisoformat(epoch),
        request_id="native-agent",
        data={"tool_name": "Task"},
    )
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    bindings.start(before)
    receiver = SessionManager(temp_db).register_session(
        external_id="force-steal-receiver",
        machine_id=canonical_task_session.machine_id,
        source="codex",
        project_id=sample_project["id"],
    )
    assert receiver
    tasks.claim_task(first.id, receiver, force=True)
    assert variables.get_variables(canonical_task_session.id)["active_task_id"] is None
    child = replace(
        before,
        timestamp=datetime.now(UTC),
        request_id="unbound-child-edit",
        data={"tool_name": "Edit"},
        metadata={"_native_subagent_binding": True},
    )
    with pytest.raises(ValueError, match="native-agent.*ownership.*claim_task"):
        bindings.start(child)
    assert bindings.started_at(replace(child, event_type=HookEventType.AFTER_TOOL)) is None
    assert variables.get_variables(canonical_task_session.id).get("task_edited_files", {}) == {}
    assert (
        variables.record_edited_files(
            canonical_task_session.id,
            ["stale-child.py"],
            checkout_root="/checkout",
            started_at=before.timestamp.timestamp(),
        )
        is True
    )
    assert variables.get_variables(canonical_task_session.id)["session_edited_files"] == [
        "stale-child.py"
    ]
    assert variables.get_variables(canonical_task_session.id).get("task_edited_files", {}) == {}


def test_failed_yielded_call_releases_pending_binding(
    temp_db: HubDatabase,
    canonical_task_session: Session,
) -> None:
    variables = SessionVariableManager(temp_db)
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        request_id="failed-call",
        timestamp=datetime(2026, 10, 7, tzinfo=UTC),
        data={"tool_name": "Bash"},
    )
    bindings.start(before)
    bindings.complete(
        replace(
            before,
            event_type=HookEventType.AFTER_TOOL,
            data={"_verification_pending": True},
            metadata={"is_failure": True},
        )
    )
    calls = variables.get_variables(canonical_task_session.id)["task_tool_bindings"]
    assert calls["codex:failed-call"]["pending"] is False
    assert bindings.started_at(before) == before.timestamp.timestamp()


def test_running_call_fences_other_tasks_only_through_rules(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Running calls fence own switches."
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Running calls fence own switches."
    )
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        request_id="running-call",
        timestamp=datetime.fromisoformat(epoch),
        data={"tool_name": "Bash"},
    )
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    bindings.start(before)

    # The running call fences the switch for rules; it stays fenced for the call's task.
    assert "running-call" in _fencing(temp_db, canonical_task_session.id, second.id)
    assert _fencing(temp_db, canonical_task_session.id, first.id) == ""
    state = variables.get_variables(canonical_task_session.id)
    assert pending_fencing_calls(state, None) == sorted(state["task_tool_bindings"])

    # Storage never refuses: the fence is rule-owned, so a disabled rule means no fence.
    tasks.claim_task_for_agent(second.id, canonical_task_session.id)
    assert variables.get_variables(canonical_task_session.id)["active_task_id"] == second.id
    created = tasks.create_task_for_agent(
        canonical_task_session.id,
        project_id=sample_project["id"],
        title="Created while a call runs",
        validation_criteria="Create-and-claim is fenced only by rules.",
    )
    assert created.claimed_by_session_id == canonical_task_session.id

    bindings.complete(replace(before, event_type=HookEventType.AFTER_TOOL))
    assert pending_fencing_calls(variables.get_variables(canonical_task_session.id), None) == []


def test_anonymous_completion_requires_unchanged_selection(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Anonymous calls cannot guess selection."
    )
    second = tasks.create_task(
        sample_project["id"],
        "Second",
        validation_criteria="Anonymous calls cannot guess selection.",
    )
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.fromisoformat(epoch),
        data={"tool_name": "Edit"},
    )
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    bindings.start(before)
    after = replace(
        before,
        event_type=HookEventType.AFTER_TOOL,
        timestamp=before.timestamp + timedelta(seconds=1),
    )
    assert bindings.started_at(after) == before.timestamp.timestamp()

    # Canonical transfers can change selection while a call is running.
    tasks.claim_task(second.id, canonical_task_session.id)
    assert bindings.started_at(after) is None
    tasks.claim_task(first.id, canonical_task_session.id)
    assert bindings.started_at(after) is None


@pytest.mark.parametrize("has_start", [True, False])
def test_tool_hooks_credit_only_edits_with_a_bound_start(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    has_start: bool,
    caplog: pytest.LogCaptureFixture,
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Hooks bind task selection at start."
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Hooks bind task selection at start."
    )
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    handlers = EventHandlers(
        session_manager=cast(HookSessionManager, SessionManager(temp_db)), task_manager=tasks
    )

    def resolve_path(
        file_path: str,
        cwd: str | None,
        *,
        project_id: str | None,
        db: HubDatabase | None,
        variables: dict[str, Any],
    ) -> tuple[str, str]:
        assert file_path == "src/bound.py"
        return str(tmp_path), file_path

    monkeypatch.setattr("gobby.workflows.task_claim_state.resolve_edit_pair", resolve_path)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        project_id=sample_project["id"],
        timestamp=datetime.fromisoformat(epoch),
        request_id="delayed-edit",
        data={"tool_name": "Edit", "tool_input": {"file_path": "src/bound.py"}},
        metadata={"_platform_session_id": canonical_task_session.id},
    )
    if has_start:
        assert handlers.handle_before_tool(before).decision == "allow"
    tasks.claim_task(second.id, canonical_task_session.id)
    after = replace(before, event_type=HookEventType.AFTER_TOOL, timestamp=datetime.now(UTC))
    assert handlers.handle_after_tool(after).decision == "allow"
    state = variables.get_variables(canonical_task_session.id)
    expected = {first.id: ["src/bound.py"]} if has_start else {}
    assert state.get("task_edited_files", {}) == expected
    assert state["active_task_id"] == second.id
    if has_start:
        assert state["task_tool_bindings"]["codex:delayed-edit"]["pending"] is False
        conflict = replace(before, timestamp=datetime.now(UTC), request_id="other-task-edit")
        response = handlers.handle_before_tool(conflict)
        assert response.decision == "block"
        assert response.reason is not None
        assert f"#{first.seq_num}" in response.reason
        assert "src/bound.py" in response.reason
        assert variables.get_variables(canonical_task_session.id)["task_edited_files"] == expected
    else:
        assert "proven tool-start task binding" in caplog.text
        assert "claim_task" in caplog.text


def test_turn_cleanup_prunes_completed_bindings(
    temp_db: HubDatabase, canonical_task_session: Session
) -> None:
    variables = SessionVariableManager(temp_db)
    bindings = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        request_id="background",
        timestamp=datetime.now(UTC),
        data={"tool_name": "Bash"},
    )
    bindings.start(before)
    bindings.complete(replace(before, data={"_verification_pending": True}))
    for index in range(30):
        call = replace(before, request_id=f"completed-{index}")
        bindings.start(call)
        bindings.complete(replace(call, event_type=HookEventType.AFTER_TOOL))
    bindings.clear_pending("turn_end")
    calls = variables.get_variables(canonical_task_session.id)["task_tool_bindings"]
    assert set(calls) == {"codex:background"}
    assert calls["codex:background"]["pending"] is True


def test_cleanup_drops_shared_checkout_maps_with_their_last_reference(
    temp_db: HubDatabase, canonical_task_session: Session
) -> None:
    session_id = canonical_task_session.id
    variables = SessionVariableManager(temp_db)
    bindings = TaskToolBindings(variables, session_id)
    event = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        request_id="background",
        timestamp=datetime.now(UTC),
        data={"tool_name": "Bash", "turn_id": "turn"},
    )
    bindings.begin_turn(event)
    bindings.start(event)
    bindings.complete(replace(event, data={"_verification_pending": True}))
    bindings.start(replace(event, request_id="finished"))
    saved = variables.get_variables(session_id)
    calls, turn = saved["task_tool_bindings"], saved["task_tool_turn"]
    calls["codex:background"]["checkout_tasks"] = "background"
    calls["codex:finished"]["checkout_tasks"] = "finished"
    turn["checkout_tasks"] = "turn"
    maps = {name: {f"/{name}": None} for name in ("background", "finished", "turn")}
    variables.merge_variables(
        session_id,
        {
            "task_tool_bindings": calls,
            "task_tool_turn": turn,
            "task_tool_checkout_maps": maps,
        },
    )

    for boundary, kept in (
        ("prompt", {"background", "turn"}),
        ("turn_end", {"background"}),
        ("session_end", set[str]()),
    ):
        bindings.clear_pending(boundary)
        saved = variables.get_variables(session_id)
        assert saved["task_tool_checkout_maps"] == {name: maps[name] for name in kept}, boundary


def test_turn_binding_failure_still_resets_subagent_state(
    temp_db: HubDatabase,
    canonical_task_session: Session,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    variables = SessionVariableManager(temp_db)
    variables.merge_variables(canonical_task_session.id, {"subagent_count": 3, "is_subagent": True})
    handlers = EventHandlers(session_manager=cast(HookSessionManager, SessionManager(temp_db)))
    adapter = CodexAdapter()
    monkeypatch.setattr(adapter, "_get_machine_id", lambda: canonical_task_session.machine_id)
    turn = adapter.translate_to_hook_event(
        {
            "method": "turn/started",
            "params": {
                "threadId": canonical_task_session.external_id,
                "turn": {"id": "turn-binding-failure"},
                "prompt": "continue",
            },
        }
    )
    assert turn is not None
    turn.metadata["_platform_session_id"] = canonical_task_session.id

    def fail_begin_turn(self: TaskToolBindings, event: HookEvent) -> None:
        raise ValueError("turn binding unavailable")

    monkeypatch.setattr(TaskToolBindings, "begin_turn", fail_begin_turn)
    handlers.handle_before_agent(turn)

    state = variables.get_variables(canonical_task_session.id)
    assert state["subagent_count"] == 0
    assert state["is_subagent"] is False


@pytest.mark.parametrize("switch_selection", [False, True])
def test_codex_after_only_file_change_uses_unchanged_turn_selection(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    switch_selection: bool,
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(sample_project["id"], "First", validation_criteria="Edit binding.")
    second = tasks.create_task(sample_project["id"], "Second", validation_criteria="Edit binding.")
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    handlers = EventHandlers(
        session_manager=cast(HookSessionManager, SessionManager(temp_db)), task_manager=tasks
    )
    monkeypatch.setattr(
        "gobby.workflows.task_claim_state.resolve_edit_pair",
        lambda *args, **kw: (str(tmp_path), "p.py"),
    )
    adapter = CodexAdapter()
    monkeypatch.setattr(adapter, "_get_machine_id", lambda: canonical_task_session.machine_id)
    turn = adapter.translate_to_hook_event(
        {
            "method": "turn/started",
            "params": {
                "threadId": canonical_task_session.external_id,
                "turn": {"id": "turn-1"},
                "prompt": "edit p.py",
            },
        }
    )
    assert turn is not None
    turn.project_id = sample_project["id"]
    turn.metadata["_platform_session_id"] = canonical_task_session.id
    handlers.handle_before_agent(turn)
    if switch_selection:
        tasks.claim_task(second.id, canonical_task_session.id)
    after = adapter.translate_to_hook_event(
        {
            "method": "item/completed",
            "params": {
                "threadId": canonical_task_session.external_id,
                "turnId": "turn-1",
                "item": {"type": "fileChange", "id": "item-1", "tool_input": {"file_path": "p.py"}},
            },
        }
    )
    assert after is not None
    after.project_id = sample_project["id"]
    after.metadata["_platform_session_id"] = canonical_task_session.id
    assert handlers.handle_after_tool(after).decision == "allow"
    state = variables.get_variables(canonical_task_session.id)
    assert state.get("task_edited_files", {}) == ({} if switch_selection else {first.id: ["p.py"]})
    assert state["session_dirty_files"] == ["p.py"]


def test_unclaimed_started_edit_keeps_session_dirty_ledger(
    temp_db: HubDatabase, canonical_task_session: Session, tmp_path: Path
) -> None:
    variables = SessionVariableManager(temp_db)
    variables.record_edited_files(
        canonical_task_session.id,
        ["exempt.py"],
        checkout_root=str(tmp_path),
        started_at=datetime.now(UTC).timestamp(),
    )
    state = variables.get_variables(canonical_task_session.id)
    assert state["session_edited_files"] == ["exempt.py"]
    assert state["session_dirty_files"] == ["exempt.py"]
    assert state.get("task_edited_files", {}) == {}


def _claude_prompt_after_selection(
    temp_db: HubDatabase, sample_project: dict[str, Any], canonical_task_session: Session
) -> tuple[LocalTaskManager, SessionVariableManager, TaskToolBindings, HookEvent]:
    """A claimed Claude session whose Bash call is about to start under its selection."""
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(
        sample_project["id"], "First", validation_criteria="Pending calls fence switches."
    )
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    call = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CLAUDE,
        session_id=canonical_task_session.external_id,
        request_id="toolu_call",
        timestamp=datetime.fromisoformat(epoch),
        data={"tool_name": "Bash"},
    )
    return tasks, variables, TaskToolBindings(variables, canonical_task_session.id), call


def _next_claude_prompt(call: HookEvent) -> HookEvent:
    return replace(
        call,
        event_type=HookEventType.BEFORE_AGENT,
        timestamp=call.timestamp + timedelta(minutes=5),
        data={"prompt": "next turn"},
    )


def test_new_claude_prompt_retires_a_rejected_call_fence(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
) -> None:
    """A Bash call rejected at its permission prompt fences no later turn's claim (#25169)."""
    tasks, variables, bindings, call = _claude_prompt_after_selection(
        temp_db, sample_project, canonical_task_session
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Rejected calls fence nothing."
    )
    bindings.start(call)  # Pre-tool only: the rejection fires no post-tool or stop event.

    task_tool_bindings.cleanup_task_tool_bindings(
        _next_claude_prompt(call),
        variables,
        canonical_task_session.id,
        variables.get_variables(canonical_task_session.id),
    )
    tasks.claim_task_for_agent(second.id, canonical_task_session.id)

    assert variables.get_variables(canonical_task_session.id)["active_task_id"] == second.id


def test_new_claude_prompt_keeps_a_running_background_call_fenced(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    canonical_task_session: Session,
) -> None:
    """Background work still running across a new prompt keeps fencing the switch."""
    tasks, variables, bindings, call = _claude_prompt_after_selection(
        temp_db, sample_project, canonical_task_session
    )
    second = tasks.create_task(
        sample_project["id"], "Second", validation_criteria="Running background calls fence."
    )
    background = replace(call, request_id="toolu_background")
    bindings.start(background)
    bindings.complete(
        replace(
            background,
            event_type=HookEventType.AFTER_TOOL,
            data={"_verification_pending": True},
        )
    )

    task_tool_bindings.cleanup_task_tool_bindings(
        _next_claude_prompt(call),
        variables,
        canonical_task_session.id,
        variables.get_variables(canonical_task_session.id),
    )

    assert "toolu_background" in _fencing(temp_db, canonical_task_session.id, second.id)


_FIXTURE_STDOUT = '{"sessionId": "22222222-2222-2222-2222-222222222222", "type": "attachment"}'
_RUNNING_ENVELOPE = (
    "Chunk ID: fixture\nWall time: 0.1 seconds\nProcess running with session ID 7\nOutput:\n"
)


@pytest.mark.parametrize(
    "output",
    [
        _FIXTURE_STDOUT,
        {"output": _FIXTURE_STDOUT},
        _RUNNING_ENVELOPE,
        "Script running with cell ID fixture-cell",
    ],
    ids=["stdout", "wrapped-stdout", "envelope-stdout", "cell-stdout"],
)
def test_command_stdout_naming_a_session_does_not_keep_the_call_running(
    temp_db: HubDatabase, canonical_task_session: Session, output: object
) -> None:
    # #25614: a shell command that prints JSON with a session ID (here, a transcript
    # fixture) has exited; its stdout is never a receipt for a running execution.
    variables = SessionVariableManager(temp_db)
    binding = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.now(UTC),
        request_id="read-fixture",
        data={"tool_name": "Bash", "tool_input": {"command": "cat fixture.jsonl"}},
    )
    binding.start(before)
    # The native completion's own exit status arrives beside the stdout (19308's
    # recovered item: status completed, exit_code 0).
    native_exit = {"exit_code": 0, "outcome_provenance": "codex.event_msg.command_execution"}
    binding.complete(
        replace(
            before,
            event_type=HookEventType.AFTER_TOOL,
            data={**before.data, "tool_output": output, "tool_result": native_exit},
        )
    )

    call = variables.get_variables(canonical_task_session.id)["task_tool_bindings"][
        "codex:read-fixture"
    ]
    assert (call["pending"], call["background"], call["aliases"]) == (False, False, [])
    binding.clear_pending("prompt")
    assert "codex:read-fixture" not in variables.get_variables(canonical_task_session.id).get(
        "task_tool_bindings", {}
    )


def test_functions_exec_printed_running_result_keeps_its_session_alias(
    temp_db: HubDatabase, canonical_task_session: Session
) -> None:
    variables = SessionVariableManager(temp_db)
    binding = TaskToolBindings(variables, canonical_task_session.id)
    arguments = 'text(await tools.exec_command({cmd: "uv run pytest tests/unit"}))'
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.now(UTC),
        request_id="printed-exec",
        data={"tool_name": "functions.exec", "arguments": arguments},
    )
    binding.start(before)
    binding.complete(
        replace(
            before,
            event_type=HookEventType.AFTER_TOOL,
            data={**before.data, "tool_output": [{"type": "text", "text": '{"session_id": 7}'}]},
        )
    )

    call = variables.get_variables(canonical_task_session.id)["task_tool_bindings"][
        "codex:printed-exec"
    ]
    assert (call["pending"], call["aliases"]) == (True, ["codex:session:7"])


def test_running_envelope_without_a_native_exit_keeps_its_session_alias(
    temp_db: HubDatabase, canonical_task_session: Session
) -> None:
    variables = SessionVariableManager(temp_db)
    binding = TaskToolBindings(variables, canonical_task_session.id)
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.now(UTC),
        request_id="yielded-exec",
        data={"tool_name": "Bash", "tool_input": {"command": "uv run pytest tests/unit"}},
    )
    binding.start(before)
    binding.complete(
        replace(
            before,
            event_type=HookEventType.AFTER_TOOL,
            data={**before.data, "tool_output": _RUNNING_ENVELOPE},
        )
    )

    call = variables.get_variables(canonical_task_session.id)["task_tool_bindings"][
        "codex:yielded-exec"
    ]
    assert (call["pending"], call["aliases"]) == (True, ["codex:session:7"])


def test_functions_wait_printed_exit_retires_the_background_cell(
    temp_db: HubDatabase, sample_project: dict[str, Any], canonical_task_session: Session
) -> None:
    tasks = LocalTaskManager(temp_db)
    first = tasks.create_task(sample_project["id"], "First", validation_criteria="Cell runs.")
    second = tasks.create_task(sample_project["id"], "Second", validation_criteria="Wait ends.")
    tasks.claim_task_for_agent(first.id, canonical_task_session.id)
    variables = SessionVariableManager(temp_db)
    epoch = variables.get_variables(canonical_task_session.id)["task_selection_history"][-1][
        "epoch"
    ]
    before = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        source=SessionSource.CODEX,
        session_id=canonical_task_session.external_id,
        timestamp=datetime.fromisoformat(epoch),
        request_id="cell-start",
        data={
            "tool_name": "functions.exec",
            "arguments": 'text(await tools.exec_command({cmd: "uv run pytest tests/unit"}))',
        },
    )
    binding = TaskToolBindings(variables, canonical_task_session.id)
    binding.start(before)
    binding.complete(
        replace(
            before,
            event_type=HookEventType.AFTER_TOOL,
            data={**before.data, "tool_output": "Script running with cell ID cell-5"},
        )
    )
    binding.clear_pending("turn_end")
    assert "cell-start" in _fencing(temp_db, canonical_task_session.id, second.id)
    poll = replace(
        before,
        request_id="cell-wait",
        data={"tool_name": "functions.wait", "arguments": {"cell_id": "cell-5"}},
    )
    binding.start(poll)
    # The cell prints its exec's result; code-mode output is the only text decoded.
    printed = [{"type": "text", "text": '{"exit_code": 0, "output": "passed"}'}]
    binding.complete(
        replace(
            poll, event_type=HookEventType.AFTER_TOOL, data={**poll.data, "tool_output": printed}
        )
    )

    assert _fencing(temp_db, canonical_task_session.id, second.id) == ""
    assert (
        tasks.claim_task_for_agent(second.id, canonical_task_session.id).claimed_by_session_id
        == canonical_task_session.id
    )
