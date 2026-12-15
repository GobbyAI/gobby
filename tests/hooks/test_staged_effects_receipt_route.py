"""Full-route regression for on_receipt staged effects (#21424).

Drives a synthetic receipt-staged gate over the
production path end to end: an HTTP POST to ``/api/hooks/execute``, the real
``ClaudeCodeAdapter`` and ``HookManager``, ``run_adapter_hook`` on the bounded
adapter executor, rule evaluation on the isolated ``WorkflowEvaluationRuntime``
thread, ``prepare_receipt`` writing ``hook_receipt_effects``, and the real
inbox acknowledgment (``consume_pending_delivery_receipts``) committing the
staged variable.

The staged payload has to cross a thread hop the route does not make obvious:
rules evaluate on the runtime thread, but ``take_worker_staging`` runs on the
adapter-executor thread. The channel between them is a ``threading.local``
(hooks/receipt_effects.py), so before the fix the payload was invisible and
``prepare_receipt`` was handed nothing. ``_evaluate_rules`` also excludes
staged keys from the direct session-variable write, so the acknowledge_variable
was lost on both paths at once and no ``delivery: on_receipt`` gate could ever
clear itself. The second POST here is that gate clearing itself.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Iterator
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch
from uuid import uuid4

import pytest
from fastapi.testclient import TestClient

from gobby.app_context import ServiceContainer
from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BootstrapConfig
from gobby.hooks.envelope_dedupe import ENVELOPE_ID_HEADER
from gobby.hooks.hook_manager import HookManager
from gobby.hooks.receipt_redelivery import DELIVERY_RECEIPT_FIELD
from gobby.hooks.runtime_compat import (
    SUPPORTED_HOOK_ENVELOPE_SCHEMA_VERSION,
    SUPPORTED_HOOK_RESPONSE_CAPABILITY,
)
from gobby.servers.http import HTTPServer
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.workflows.session_feedback_survey import GOBBY_PROJECT_NAME
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.agent_definitions import seed_seat
from tests.servers.conftest import authenticate_test_server

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]

RULE_NAME = "synthetic-receipt-acknowledgment"
ACK_VARIABLE = "synthetic_delivery_acknowledged"

# Pre-seeded by the postgres fixture; sessions.machine_id carries an FK.
TEST_MACHINE_ID = "21000000-0000-4000-8000-000000000001"


@pytest.fixture(autouse=True)
def _local_machine_identity() -> Iterator[None]:
    """Pin the machine id so the route resolves the seeded session row."""
    with patch("gobby.utils.machine_id._cached_machine_id", TEST_MACHINE_ID):
        yield


@pytest.fixture
def receipts_db(temp_db: HubDatabase) -> HubDatabase:
    """An independent receipt-producing rule on the real hook route."""
    with temp_db.transaction() as conn:
        table = conn.execute("SELECT to_regclass('hook_receipt_effects') AS oid").fetchone()
    assert table is not None and table["oid"] is not None, (
        "baseline is missing hook_receipt_effects"
    )

    RuleDefinitionManager(temp_db).create(
        RULE_NAME,
        {
            "event": "before_tool",
            "when": f"not variables.get('{ACK_VARIABLE}')",
            "effects": [
                {
                    "type": "block",
                    "reason": "Acknowledge synthetic delivery",
                    "acknowledge_variable": ACK_VARIABLE,
                    "delivery": "on_receipt",
                }
            ],
        },
    )
    seed_seat(temp_db, "default", include=[f"name:{RULE_NAME}"])
    return temp_db


@pytest.fixture
def hook_client(receipts_db: HubDatabase) -> Iterator[TestClient]:
    """The daemon's real hook route over a real HookManager on the test hub."""
    sessions = SessionManager(receipts_db)
    server = authenticate_test_server(
        HTTPServer(
            services=ServiceContainer(
                database=receipts_db,
                session_manager=sessions,
                task_manager=MagicMock(),
            ),
            port=60887,
            test_mode=True,
            bootstrap_config=BootstrapConfig(),
        )
    )
    # Preconfigured managers are reused by the lifespan instead of being rebuilt,
    # which is what keeps this HookManager pointed at the test hub.
    with patch("gobby.hooks.factory.HealthMonitor", autospec=True) as monitor:
        monitor.return_value.get_cached_status.return_value = (True, None, "running", None)
        monitor.return_value.check_now.return_value = True
        manager = HookManager(
            database=receipts_db,
            session_manager=sessions,
            config=DaemonConfig(),
        )
        server.app.state.hook_manager = manager
        try:
            with TestClient(server.app) as client:
                yield client
        finally:
            manager.shutdown()


def _create_session(
    db: HubDatabase, session_id: str, *, external_id: str | None = None, source: str = "claude"
) -> None:
    """session_variables carries an FK to sessions, which needs a project.

    Every session shares the one project named `gobby`: the gate's survey flag is
    recomputed per event from `session_feedback.survey`, whose default scope arms
    only that exact project name. `projects.name` is unique among active rows.
    """
    with db.transaction() as conn:
        row = conn.execute(
            "SELECT id FROM projects WHERE name = %s AND deleted_at IS NULL",
            (GOBBY_PROJECT_NAME,),
        ).fetchone()
        if row is None:
            project_id = str(uuid4())
            conn.execute(
                "INSERT INTO projects (id, name) VALUES (%s, %s)",
                (project_id, GOBBY_PROJECT_NAME),
            )
        else:
            project_id = str(row["id"])
        conn.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id) "
            "VALUES (%s, %s, %s, %s, %s)",
            (session_id, external_id or session_id, TEST_MACHINE_ID, source, project_id),
        )

    # set_handoff also has discipline and current-epoch survey gates; these tests


# exercise only the memory-review gate, so every session arrives with both
# satisfied.
_OTHER_HANDOFF_GATES_SATISFIED: dict[str, Any] = {
    "loaded_skills": ["gobby"],
    "loaded_skill_references": ["gobby:references/sessions/handoffs.md"],
    "_gobby_feedback_epoch_submitted": True,
}


def _post_set_handoff(
    client: TestClient,
    session_id: str,
    envelope_id: str,
    *,
    machine_id: str | None = TEST_MACHINE_ID,
    expected_status: int = 200,
    direct: bool = False,
    hook_type: str = "PreToolUse",
    cwd: Path = REPO_ROOT,
) -> dict[str, Any]:
    """One real PreToolUse delivery for gobby-sessions:set_handoff."""
    input_data: dict[str, Any] = {
        "hook_event_name": hook_type,
        "session_id": session_id,
        "cwd": str(cwd),
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-sessions",
            "tool_name": "set_handoff",
            "arguments": {"current_state": "x"},
        },
    }
    if machine_id is not None:
        input_data["machine_id"] = machine_id

    response = client.post(
        "/api/hooks/execute",
        headers={"X-Gobby-Live-Decision-Id" if direct else ENVELOPE_ID_HEADER: envelope_id},
        json={
            "schema_version": SUPPORTED_HOOK_ENVELOPE_SCHEMA_VERSION,
            "enqueued_at": "2026-04-16T12:00:00Z",
            "critical": False,
            "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
            "hook_type": hook_type,
            "source": "claude",
            "input_data": input_data,
        },
    )
    assert response.status_code == expected_status, response.text
    if direct and expected_status == 200:
        assert response.headers.get("X-Gobby-Hook-Verdict") == "evaluated"
    body = response.json()
    assert isinstance(body, dict)
    return body


@pytest.mark.parametrize(
    ("source", "hook", "session_key"),
    [
        ("codex", "PreToolUse", "session_id"),
        ("droid", "PreToolUse", "session_id"),
        ("grok", "pre_tool_use", "sessionId"),
        ("agy", "PreToolUse", "conversationId"),
    ],
)
def test_live_provider_refuses_tool_and_confirms_neutral_response(
    receipts_db: HubDatabase, hook_client: TestClient, source: str, hook: str, session_key: str
) -> None:
    session_id = str(uuid4())
    external_id = str(uuid4())
    _create_session(receipts_db, session_id, external_id=external_id, source=source)
    payload = {
        "schema_version": SUPPORTED_HOOK_ENVELOPE_SCHEMA_VERSION,
        "response_capability": SUPPORTED_HOOK_RESPONSE_CAPABILITY,
        "source": source,
        "hook_type": hook,
        "input_data": {
            session_key: external_id,
            "machine_id": TEST_MACHINE_ID,
            "cwd": str(REPO_ROOT),
            "hook_event_name": hook,
            "tool_name": "Read",
            "tool_input": {"file_path": "example"},
            "toolCall": {"name": "Read", "args": {"file_path": "example"}},
        },
    }
    for blocked in (True, False):
        if not blocked:
            SessionVariableManager(receipts_db).merge_variables(session_id, {ACK_VARIABLE: True})
        response = hook_client.post(
            "/api/hooks/execute", json=payload, headers={"X-Gobby-Live-Decision-Id": str(uuid4())}
        )
        assert response.status_code == 200, response.text
        assert response.headers.get("X-Gobby-Hook-Verdict") == "evaluated", response.text
        body = response.json()
        verdict = (
            body.get("decision")
            if source in {"grok", "agy"}
            else body.get("hookSpecificOutput", {}).get("permissionDecision")
        )
        assert (verdict == "deny") == blocked, body


@pytest.mark.parametrize("invalid_id", ["", "invalid"])
def test_live_id_requires_a_canonical_uuid(hook_client: TestClient, invalid_id: str) -> None:
    body = _post_set_handoff(
        hook_client, str(uuid4()), invalid_id, direct=True, expected_status=400
    )
    assert body["detail"] == "Invalid live decision request"


def test_unhandled_live_decision_does_not_confirm_a_verdict(
    receipts_db: HubDatabase, hook_client: TestClient
) -> None:
    session_id = str(uuid4())
    _create_session(receipts_db, session_id)
    with patch("gobby.hooks.hook_manager.HookManager._get_event_handler", return_value=None):
        body = _post_set_handoff(
            hook_client, session_id, str(uuid4()), direct=True, expected_status=503
        )
    assert body["status"] == "retry"
    assert DELIVERY_RECEIPT_FIELD not in body


def test_failed_permission_evaluation_refuses_the_request(
    receipts_db: HubDatabase, hook_client: TestClient
) -> None:
    session_id = str(uuid4())
    _create_session(receipts_db, session_id)
    with patch(
        "gobby.workflows.hooks.WorkflowHookHandler.handle", side_effect=RuntimeError("offline")
    ):
        body = _post_set_handoff(
            hook_client, session_id, str(uuid4()), direct=True, hook_type="PermissionRequest"
        )
    assert body.get("hookSpecificOutput", {}).get("decision", {}).get("behavior") == "deny", body


def test_first_live_tool_settles_receipts_for_the_materialized_session(
    receipts_db: HubDatabase, hook_client: TestClient, tmp_path: Path
) -> None:
    project_id = str(uuid4())
    config = tmp_path / ".gobby"
    config.mkdir()
    (config / "project.json").write_text(json.dumps({"id": project_id, "name": "synthetic"}))
    with receipts_db.transaction() as conn:
        conn.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (project_id, "synthetic"))
    external_id = str(uuid4())
    with patch("gobby.servers.routes.mcp.hooks.consume_session_delivery_receipts") as settle:
        _post_set_handoff(hook_client, external_id, str(uuid4()), direct=True, cwd=tmp_path)
    session = receipts_db.fetchone("SELECT id FROM sessions WHERE external_id = %s", (external_id,))
    assert session is not None
    settle.assert_called_once()
    assert settle.call_args.args[1] == str(session["id"])


@pytest.mark.parametrize(("answer", "native"), [("approve", "allow"), ("deny", "deny")])
def test_live_tool_applies_human_answer_for_resolved_session(
    receipts_db: HubDatabase, hook_client: TestClient, answer: str, native: str
) -> None:
    session_id = str(uuid4())
    external_id = str(uuid4())
    _create_session(receipts_db, session_id, external_id=external_id)
    SessionVariableManager(receipts_db).merge_variables(session_id, {ACK_VARIABLE: True})
    with patch(
        "gobby.servers.routes.mcp.hook_hold_open._maybe_hold_open",
        return_value={"decision": answer, "reason": "human answer"},
    ) as interaction:
        body = _post_set_handoff(hook_client, external_id, str(uuid4()), direct=True)
    assert body.get("hookSpecificOutput", {}).get("permissionDecision") == native, body
    assert interaction.await_args is not None
    assert interaction.await_args.args[1] == session_id


def test_route_rejects_missing_envelope_machine_id(
    hook_client: TestClient,
) -> None:
    body = _post_set_handoff(
        hook_client,
        "missing-machine-id",
        f"n-{uuid4()}",
        machine_id=None,
        expected_status=403,
    )

    assert body == {"code": "hook_machine_mismatch"}


def _blocked(body: dict[str, Any]) -> bool:
    """Whether Claude was told to deny the tool call."""
    decision = body.get("hookSpecificOutput")
    if isinstance(decision, dict) and decision.get("permissionDecision") == "deny":
        return True
    return body.get("decision") == "block"


def _staged_variables(db: HubDatabase, receipt_id: str) -> dict[str, Any]:
    with db.transaction() as conn:
        row = conn.execute(
            "SELECT staged_payload FROM hook_receipt_effects WHERE receipt_id = %s",
            (receipt_id,),
        ).fetchone()
    assert row is not None, "prepare_receipt wrote no receipt row"
    payload = row["staged_payload"]
    if isinstance(payload, str):
        payload = json.loads(payload)
    assert isinstance(payload, dict)
    variables = payload.get("session_variables")
    return variables if isinstance(variables, dict) else {}


def _write_ack(inbox_dir: Path, envelope_id: str, receipt: dict[str, Any]) -> None:
    """Write the ack file ghook drops for a delivered receipt."""
    inbox_dir.mkdir(parents=True, exist_ok=True)
    (inbox_dir / f"{envelope_id}.json").write_text(
        json.dumps(
            {
                "kind": "delivery-receipt",
                "receipt_id": receipt["receipt_id"],
                "delivery_generation": receipt["delivery_generation"],
            }
        ),
        encoding="utf-8",
    )


@pytest.mark.parametrize("direct", [False, True])
def test_delivered_gate_clears_itself_once_its_receipt_is_acknowledged(
    receipts_db: HubDatabase,
    hook_client: TestClient,
    tmp_path: Path,
    direct: bool,
) -> None:
    session_id = str(uuid4())
    external_id = str(uuid4())
    _create_session(receipts_db, session_id, external_id=external_id)
    variables = SessionVariableManager(receipts_db)
    variables.merge_variables(
        session_id,
        {**_OTHER_HANDOFF_GATES_SATISFIED, "_memory_pending_task_reviews": [{"task_ref": "#42"}]},
    )

    envelope_id = str(uuid4()) if direct else f"n-{uuid4()}"
    body = _post_set_handoff(hook_client, external_id, envelope_id, direct=direct)

    assert _blocked(body), body
    receipt = body.get(DELIVERY_RECEIPT_FIELD)
    assert isinstance(receipt, dict), f"route attached no delivery receipt: {body}"

    # The acknowledge_variable crossed the adapter-executor boundary and reached
    # prepare_receipt. Before the fix this row's staged_payload was empty.
    assert _staged_variables(receipts_db, receipt["receipt_id"]) == {ACK_VARIABLE: True}

    # delivery: on_receipt defers the write, so nothing has touched
    # session_variables yet - whatever the second delivery sees came from the ack.
    assert variables.get_variables(session_id).get(ACK_VARIABLE) is None

    inbox = tmp_path / "inbox"
    carrier = f"live-{envelope_id}" if direct else envelope_id
    assert receipt["original_envelope_id"] == carrier
    _write_ack(inbox, carrier, receipt)
    assert hook_client.portal is not None
    http_thread = hook_client.portal.call(threading.get_ident)

    def inbox_dir() -> Path:
        # Receipt I/O must finish before evaluation, off the HTTP event loop.
        assert threading.get_ident() != http_thread
        return inbox

    # A second real delivery of the same hook: the gate is satisfied and no
    # longer fires. This is the behavior the fix restores.
    with (
        patch("gobby.hooks.inbox_envelopes.get_hook_inbox_dir", side_effect=inbox_dir),
        patch("gobby.hooks.inbox._iter_inbox_files", return_value=[]) as list_inbox,
        patch("gobby.hooks.inbox._restore_orphaned_receipt_claims") as scan_claims,
    ):
        second = _post_set_handoff(hook_client, external_id, str(uuid4()), direct=direct)
    list_inbox.assert_not_called()
    scan_claims.assert_not_called()
    assert variables.get_variables(session_id).get(ACK_VARIABLE) is True
    assert not _blocked(second), second

    # The satisfied gate stages nothing and needs no new receipt. The first
    # delivery's staging used to survive on the shared runtime thread here.
    assert DELIVERY_RECEIPT_FIELD not in second
    row = receipts_db.fetchone(
        "SELECT count(*) AS n FROM hook_receipt_effects WHERE session_id = %s",
        (session_id,),
    )
    assert row is not None and int(row["n"]) == 1


def test_one_sessions_staged_gate_never_reaches_another_session(
    receipts_db: HubDatabase,
    hook_client: TestClient,
) -> None:
    """Staged effects stay inside the delivery that produced them (#21427).

    Both deliveries run through one HookManager, so they share the workflow
    runtime thread and its rule-engine executor. While staging lived in a
    thread-local those shared threads accumulated it, and the next delivery to
    land there copied the previous session's variables onto its own response
    under its own session id — committing them on acknowledgment.
    """
    variables = SessionVariableManager(receipts_db)

    blocked_session = str(uuid4())
    _create_session(receipts_db, blocked_session)
    variables.merge_variables(
        blocked_session,
        {**_OTHER_HANDOFF_GATES_SATISFIED, "_memory_pending_task_reviews": [{"task_ref": "#42"}]},
    )

    # This one already acknowledged the survey, so the gate cannot fire for it
    # and it must stage nothing of its own. (The survey-active flag itself is
    # re-injected per event from daemon config, so a session variable cannot
    # switch the gate off — see engine.core.inject_survey_active.)
    quiet_session = str(uuid4())
    _create_session(receipts_db, quiet_session)
    variables.merge_variables(
        quiet_session,
        {**_OTHER_HANDOFF_GATES_SATISFIED, "task_claimed": True, ACK_VARIABLE: True},
    )

    first = _post_set_handoff(hook_client, blocked_session, f"n-{uuid4()}")
    assert _blocked(first), first
    first_receipt = first.get(DELIVERY_RECEIPT_FIELD)
    assert isinstance(first_receipt, dict)
    assert _staged_variables(receipts_db, first_receipt["receipt_id"]) == {ACK_VARIABLE: True}

    second = _post_set_handoff(hook_client, quiet_session, f"n-{uuid4()}")
    assert not _blocked(second), second
    assert DELIVERY_RECEIPT_FIELD not in second
    row = receipts_db.fetchone(
        "SELECT count(*) AS n FROM hook_receipt_effects WHERE session_id = %s",
        (quiet_session,),
    )
    assert row is not None and int(row["n"]) == 0


def test_route_stages_nothing_when_the_gate_does_not_fire(
    receipts_db: HubDatabase,
    hook_client: TestClient,
) -> None:
    """A pass-through delivery must not invent staged variables."""
    session_id = str(uuid4())
    _create_session(receipts_db, session_id)
    SessionVariableManager(receipts_db).merge_variables(
        session_id,
        {
            **_OTHER_HANDOFF_GATES_SATISFIED,
            "_memory_pending_task_reviews": [{"task_ref": "#42"}],
            ACK_VARIABLE: True,
        },
    )

    body = _post_set_handoff(hook_client, session_id, f"n-{uuid4()}")

    assert not _blocked(body), body
    assert DELIVERY_RECEIPT_FIELD not in body
    row = receipts_db.fetchone(
        "SELECT count(*) AS n FROM hook_receipt_effects WHERE session_id = %s",
        (session_id,),
    )
    assert row is not None and int(row["n"]) == 0
