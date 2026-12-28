"""Seeds and snapshots for the recovery crash-point corpus.

``seed`` writes one case's rows (agent runs with their terminals and tasks, sessions with any
staged handoff, inter-session messages, pending interactions, coordination waits, completion
subscribers, feedback review runs, memory dream runs, worktree records and pipeline executions),
inbox envelopes and processing markers into an
isolated run database and temporary home, writes ``<home>/recovery-park.json`` and the fakes every
worker start installs (the probe, the real panes a session or run seeded with ``pane: true``
gets, and the agent CLI they run) to ``<home>/recovery-fakes.json``, and routes the
startup-progress and admin lifecycle rows in ``<home>/bootstrap.yaml``: native for the Rust leg
and proxy for the Python leg.
It prints
``{"tables": [...], "seeded": <snapshot>, "session_ids": {<label>: <id>}, "run_ids": {<label>:
<id>}}``. ``snapshot`` prints the same snapshot of the case's tables and the inbox. Rows are
written through the storage managers; the only agent and pipeline names are synthetic ones. Every
timestamp is relative to the moment of seeding, and the snapshot holds no timestamp or id, so two
recordings of one case compare equal.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import uuid
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

PROJECT_ID = "00000000-0000-0000-0000-000000000e2e"
# Each seeded identity is derived from the case name and its label, so it is fixed per case.
ID_NAMESPACE = uuid.UUID("5f1d2c9e-6a43-4b8e-9c41-0b6a6e7f3d21")
PARK_FILE = "recovery-park.json"
PANES_FILE = "recovery-panes.jsonl"
# The probe and the panes, which every worker start reads: the test removes only the park file
# before it relaunches a killed daemon.
FAKES_FILE = "recovery-fakes.json"
ENVELOPES_FILE = "recovery-envelopes.json"
INBOX = Path("hooks") / "inbox"
PARENT_LABEL = "parent"
LIVE_WAKE_VARIABLE = "live_wake_sent_at"
STAGED_HANDOFF_VARIABLE = "set_handoff_pending"
HANDOFF_GATE_VARIABLE = "context_compact_handoff_result"
# The owner a dead daemon's dispatch claim names: never the live daemon's.
DEAD_DISPATCH_OWNER = "dead-dispatch-owner"
NOTICE_TYPE = "daemon_notice"
# A stop kill parks the stop where the test kills it; before any SIGTERM nothing is parked.
BEFORE_SIGTERM = "before_sigterm"
# A real pane's command: it reads no input and stays running until the host stops it.
PANE_COMMAND = ["/bin/sleep", "86400"]


def _seeded_id(case: dict[str, Any], label: str) -> str:
    return str(uuid.uuid5(ID_NAMESPACE, f"{case['name']}/{label}"))


def _database(url: str) -> Any:
    from gobby.storage.hub.postgres import PostgresHubDatabase

    return PostgresHubDatabase(url)


def _machine_id() -> str:
    from gobby.utils.machine_id import get_machine_id

    machine_id = get_machine_id()
    if not machine_id:
        raise RuntimeError("the temporary home names no machine id")
    return machine_id


def _home_machine_id() -> str | None:
    """The temporary home's machine id, or None when it names none."""
    from gobby.utils.machine_id import get_machine_id

    return get_machine_id() or None


def _external_id(case: dict[str, Any], label: str) -> str:
    return f"r3-{label}-{case['name']}"


def _seed_runs(db: Any, case: dict[str, Any], now: datetime) -> dict[str, str]:
    """Write the runs under one parent session; return ``{"parent": <id>}``, or nothing."""
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.sessions import SessionManager

    runs = case["seed"]["runs"]
    if not runs:
        return {}
    machine_id = _machine_id()
    parent = SessionManager(db).register(
        external_id=_external_id(case, PARENT_LABEL),
        machine_id=machine_id,
        source="claude",
        project_id=PROJECT_ID,
    )
    parent_status = case["seed"].get("parent_status")
    if parent_status is not None:
        # A bystander parent seeded idle stays idle under a complete barrier's session step.
        db.execute("UPDATE sessions SET status = %s WHERE id = %s", (parent_status, parent.id))
    manager = LocalAgentRunManager(db)
    for run in runs:
        run_id = _seeded_id(case, run["label"])
        manager.create(
            parent_session_id=parent.id,
            provider="claude",
            prompt="r3 recovery probe",
            agent_name=run["agent_name"],
            run_id=run_id,
            task_id=_seed_task(db, case, run),
            resume_metadata_json=run["resume_metadata"] or None,
            machine_id=machine_id,
        )
        if run["status"] in {"running", "success"}:
            manager.start(run_id)
        if run["status"] == "success":
            manager.complete(run_id)
        if run["status"] == "queued":
            db.execute("UPDATE agent_runs SET status = 'queued' WHERE id = %s", (run_id,))
        if run["terminal"] is not None and run["terminal"].get("pane") is not True:
            _seed_run_terminal(db, case, run, machine_id)
        aged = now - timedelta(minutes=run["age_minutes"])
        db.execute(
            "UPDATE agent_runs SET created_at = %s, updated_at = %s WHERE id = %s",
            (aged, aged, run_id),
        )
    return {PARENT_LABEL: parent.id}


def _seed_task(db: Any, case: dict[str, Any], run: dict[str, Any]) -> str | None:
    """Write the run's bound task in its stated status; return its id, or None."""
    from gobby.storage.tasks import LocalTaskManager

    spec = run.get("task")
    if spec is None:
        return None
    if spec["status"] != "open":
        raise RuntimeError(f"the recovery seed writes only open tasks, not {spec['status']!r}")
    # A new task carries no close metadata, so it reads as open.
    task = LocalTaskManager(db).create_task(PROJECT_ID, title=f"r3 recovery probe {run['label']}")
    return str(task.id)


def _seed_run_terminal(db: Any, case: dict[str, Any], run: dict[str, Any], machine_id: str) -> None:
    """Write the run's terminal row in its stated state and point the run at it."""
    from gobby.storage.terminals import TerminalManager

    run_id = _seeded_id(case, run["label"])
    terminal_id = _seeded_id(case, f"{run['label']}/terminal")
    TerminalManager(db).create_pending(
        terminal_id,
        PROJECT_ID,
        "native",
        "gobby",
        terminal_id,
        machine_id=machine_id,
        agent_run_id=run_id,
    )
    db.execute(
        "UPDATE terminals SET state = %s WHERE id = %s", (run["terminal"]["state"], terminal_id)
    )
    db.execute("UPDATE agent_runs SET terminal_id = %s WHERE id = %s", (terminal_id, run_id))


def _run_ids(case: dict[str, Any]) -> dict[str, str]:
    return {run["label"]: _seeded_id(case, run["label"]) for run in case["seed"]["runs"]}


def _seed_subscribers(db: Any, case: dict[str, Any], session_ids: dict[str, str]) -> None:
    """Subscribe each listed session to its run's completion."""
    from gobby.storage.pipeline_subscribers import CompletionSubscriberManager

    manager = CompletionSubscriberManager(db)
    for spec in case["seed"].get("subscribers", []):
        completion_id = _seeded_id(case, spec["run"])
        session_id = session_ids[spec["session"]]
        manager.add_completion_subscriber(completion_id, session_id)
        assert session_id in manager.get_completion_subscribers(completion_id)


def _completion_ids(case: dict[str, Any]) -> dict[str, str]:
    return {
        **_run_ids(case),
        **{
            spec["label"]: _seeded_id(case, spec["label"])
            for spec in case["seed"].get("pipelines", [])
        },
    }


def _seed_feedback_runs(db: Any, case: dict[str, Any]) -> None:
    from gobby.feedback.storage import FeedbackReviewStore

    for spec in case["seed"].get("feedback_runs", []):
        run_id = FeedbackReviewStore(db).create_run(
            dry_run=True, window_start=None, window_end=None, rows_considered=0
        )
        db.execute(
            "UPDATE feedback_review_runs SET id = %s, status = %s WHERE id = %s",
            (_seeded_id(case, spec["label"]), spec["status"], run_id),
        )


def _seed_dream_runs(db: Any, case: dict[str, Any]) -> None:
    from gobby.memory.dream.storage import MemoryDreamStore

    for spec in case["seed"].get("dream_runs", []):
        run_id = MemoryDreamStore(db).create_run(
            project_id=PROJECT_ID, dry_run=True, options={}, status=spec["status"]
        )
        db.execute(
            "UPDATE memory_dream_runs SET id = %s WHERE id = %s",
            (_seeded_id(case, spec["label"]), run_id),
        )


def _seed_worktrees(db: Any, home: Path, case: dict[str, Any]) -> None:
    """Write each worktree record in its stated status, at a path and branch that do not exist."""
    from gobby.storage.worktrees import LocalWorktreeManager

    for spec in case["seed"].get("worktrees", []):
        worktree = LocalWorktreeManager(db).create(
            PROJECT_ID, spec["branch"], str(home / f"r3-worktree-{spec['label']}")
        )
        db.execute(
            "UPDATE worktrees SET id = %s, status = %s WHERE id = %s",
            (_seeded_id(case, spec["label"]), spec["status"], worktree.id),
        )


def _seed_pipelines(db: Any, case: dict[str, Any], now: datetime) -> None:
    from gobby.storage.pipelines import LocalPipelineExecutionManager
    from gobby.workflows.pipeline_state import ExecutionStatus

    manager = LocalPipelineExecutionManager(db, project_id=PROJECT_ID)
    for spec in case["seed"].get("pipelines", []):
        execution = manager.create_execution(spec["pipeline_name"])
        manager.update_execution_status(execution.id, ExecutionStatus(spec["status"]))
        aged = now - timedelta(minutes=spec["age_minutes"])
        db.execute(
            """
            UPDATE pipeline_executions SET id = %s, created_at = %s, updated_at = %s
            WHERE id = %s
            """,
            (_seeded_id(case, spec["label"]), aged, aged, execution.id),
        )
        seeded = manager.get_execution(_seeded_id(case, spec["label"]))
        assert seeded is not None and seeded.status == ExecutionStatus(spec["status"])
        assert seeded.created_at == aged and seeded.updated_at == aged


def _seed_sessions(db: Any, case: dict[str, Any], now: datetime) -> dict[str, str]:
    """Write the case's sessions, each linked to its run as that run's child; return their ids."""
    from gobby.storage.sessions import SessionManager

    manager = SessionManager(db)
    ids: dict[str, str] = {}
    for spec in case["seed"].get("sessions", []):
        session = manager.register(
            external_id=_external_id(case, spec["label"]),
            machine_id=_machine_id(),
            source=spec["source"],
            project_id=PROJECT_ID,
            session_type=spec["session_type"],
        )
        aged = now - timedelta(minutes=spec["age_minutes"])
        db.execute(
            "UPDATE sessions SET status = %s, updated_at = %s, last_activity = %s WHERE id = %s",
            (spec["status"], aged, aged, session.id),
        )
        if spec.get("handoff") is not None:
            _seed_staged_handoff(db, case, spec, session.id, now)
        if spec["run"] is not None:
            run_id = _seeded_id(case, spec["run"])
            db.execute("UPDATE sessions SET agent_run_id = %s WHERE id = %s", (run_id, session.id))
            db.execute(
                "UPDATE agent_runs SET child_session_id = %s WHERE id = %s",
                (session.id, run_id),
            )
        ids[spec["label"]] = session.id
    return ids


def _seed_staged_handoff(
    db: Any, case: dict[str, Any], spec: dict[str, Any], session_id: str, now: datetime
) -> None:
    """Stage a compact handoff whose dispatch a dead daemon claimed: the marker names another
    owner and the claim time, and the dispatch gate is armed for delivery."""
    from gobby.workflows.state_manager import SessionVariableManager

    attempt_id = _seeded_id(case, f"{spec['label']}/attempt")
    started = now - timedelta(minutes=spec["handoff"]["claimed_minutes_ago"])
    variables = SessionVariableManager(db)
    variables.set_variable(
        session_id,
        STAGED_HANDOFF_VARIABLE,
        {
            "attempt_id": attempt_id,
            "handoff_record_id": _seeded_id(case, f"{spec['label']}/handoff"),
            "clear_session": False,
            "dispatch_started_at": started.isoformat(),
            "dispatch_owner": DEAD_DISPATCH_OWNER,
        },
    )
    variables.set_variable(
        session_id,
        HANDOFF_GATE_VARIABLE,
        {
            "handoff_staged": True,
            "delivery_pending": True,
            "attempt_id": attempt_id,
            "clear_session": False,
        },
    )


def _seed_messages(db: Any, case: dict[str, Any], session_ids: dict[str, str]) -> None:
    """Write each message to its session from itself, marked for a live wake when asked."""
    from gobby.storage.inter_session_messages import InterSessionMessageManager

    manager = InterSessionMessageManager(db)
    for spec in case["seed"].get("messages", []):
        recipient = session_ids[spec["to"]]
        metadata = json.dumps({"wake_requested": True}) if spec["wake_requested"] else None
        message_id = _seeded_id(case, spec["label"])
        manager.create_message(
            from_session=recipient,
            to_session=recipient,
            content="r3 recovery probe",
            metadata_json=metadata,
            message_id=message_id,
        )
        if spec["delivered"]:
            db.execute(
                "UPDATE inter_session_messages SET delivered_at = sent_at WHERE id = %s",
                (message_id,),
            )


def _seed_pending_interactions(db: Any, case: dict[str, Any], session_ids: dict[str, str]) -> None:
    """Write each pending interaction for its session, still awaiting an answer."""
    from gobby.servers.pending_interactions import PendingInteractionManager

    manager = PendingInteractionManager(db)
    for spec in case["seed"].get("pending_interactions", []):
        manager._insert_pending(
            _seeded_id(case, spec["label"]),
            session_ids[spec["session"]],
            spec["kind"],
            "claude",
            None,
            json.dumps({"question": "r3 recovery probe"}),
            300,
        )


def _seed_coordination_waits(db: Any, case: dict[str, Any], session_ids: dict[str, str]) -> None:
    """Register each waiter's reply wait on its owner, then give it the seeded id."""
    from gobby.storage.coordination_waits import CoordinationWaitManager

    manager = CoordinationWaitManager(db)
    for spec in case["seed"].get("coordination_waits", []):
        row = manager.register(session_ids[spec["waiter"]], session_ids[spec["owner"]], reply=True)
        db.execute(
            "UPDATE coordination_waits SET id = %s WHERE id = %s",
            (_seeded_id(case, spec["label"]), row["id"]),
        )


def _seed_envelopes(
    home: Path, case: dict[str, Any], now: datetime, session_ids: dict[str, str]
) -> None:
    inbox = home / INBOX
    processed = inbox / "processed"
    processed.mkdir(parents=True, exist_ok=True)
    now_ms = int(now.timestamp() * 1000)
    labels: dict[str, str] = {}
    for spec in case["seed"]["envelopes"]:
        envelope_id = f"n-{now_ms + spec['offset_ms']}-{_seeded_id(case, spec['label'])}"
        input_data: dict[str, Any] = {"machine_id": _machine_id(), "message": "r3 recovery probe"}
        context: dict[str, str] = {}
        if spec["run"] is not None:
            context["gobby_agent_run_id"] = _seeded_id(case, spec["run"])
        if spec.get("session") is not None:
            context["gobby_session_id"] = session_ids[spec["session"]]
        if context:
            input_data["terminal_context"] = context
        body = {
            "schema_version": 1,
            "hook_type": spec["hook_type"],
            "input_data": input_data,
            "source": "claude",
            "critical": False,
            "enqueued_at": now.isoformat(),
            "response_capability": spec["response_capability"],
            "headers": {},
        }
        (inbox / f"{envelope_id}.json").write_text(json.dumps(body), encoding="utf-8")
        marker = spec["marker"]
        if marker is not None:
            digest = hashlib.sha256(envelope_id.encode("utf-8")).hexdigest()
            expires = now + timedelta(seconds=marker["lease_seconds"])
            record = {
                "envelope_id": envelope_id,
                "status": marker["status"],
                "lease_expires_at": expires.isoformat(),
            }
            (processed / f"{digest}.json").write_text(json.dumps(record), encoding="utf-8")
        labels[spec["label"]] = envelope_id
    (home / ENVELOPES_FILE).write_text(json.dumps(labels), encoding="utf-8")


def _route_rows(home: Path, leg: str) -> None:
    from gobby.config.bootstrap_io import update_bootstrap_yaml

    backend = "native" if leg == "rust" else "proxy"

    def route(data: dict[str, Any]) -> None:
        routes = data.setdefault("front_door", {}).setdefault("routes", {})
        routes["startup_progress"] = backend
        routes["admin_lifecycle"] = backend

    update_bootstrap_yaml(home / "bootstrap.yaml", route)


def _run_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    rows = []
    for run in sorted(case["seed"]["runs"], key=lambda run: run["label"]):
        row = db.fetchone(
            """
            SELECT status, terminal_reason, error, pending_terminal_action, terminal_id,
                   resume_metadata_json
            FROM agent_runs WHERE id = %s
            """,
            (_seeded_id(case, run["label"]),),
        )
        if row is None:
            rows.append({"label": run["label"], "present": False})
            continue
        metadata = row["resume_metadata_json"] or {}
        if isinstance(metadata, str):
            metadata = json.loads(metadata)
        # A fixture may leave an array here, which holds no fence.
        fenced = isinstance(metadata, dict) and metadata.get("reconciliation_pending") is True
        rows.append(
            {
                "label": run["label"],
                "present": True,
                "status": row["status"],
                "terminal_reason": row["terminal_reason"],
                "error": row["error"],
                "pending_terminal_action": row["pending_terminal_action"],
                "has_terminal": row["terminal_id"] is not None,
                "reconciliation_pending": fenced,
            }
        )
    return rows


def _inbox(home: Path) -> dict[str, Any]:
    """The inbox by seeded label: pending files, processed markers and quarantined files."""
    inbox = home / INBOX
    try:
        labels: dict[str, str] = json.loads((home / ENVELOPES_FILE).read_text(encoding="utf-8"))
    except FileNotFoundError:
        labels = {}
    by_id = {envelope_id: label for label, envelope_id in labels.items()}
    by_digest = {
        hashlib.sha256(envelope_id.encode("utf-8")).hexdigest(): label
        for envelope_id, label in by_id.items()
    }

    def files(directory: Path) -> list[Path]:
        if not directory.is_dir():
            return []
        return [path for path in directory.iterdir() if path.is_file()]

    # Both drains enumerate regular JSON envelopes. The lock and the fixture's
    # obstruction at the processed ledger path are not envelopes.
    pending = sorted(
        by_id.get(path.stem, "unseeded") for path in files(inbox) if path.suffix == ".json"
    )
    processed: dict[str, str] = {}
    for path in files(inbox / "processed"):
        try:
            record = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            record = {}
        status = record.get("status") if isinstance(record, dict) else None
        processed[by_digest.get(path.stem, "unseeded")] = str(status)
    quarantined: dict[str, str] = {}
    for path in files(inbox / "quarantine"):
        if path.name.endswith(".meta.json"):
            continue
        try:
            meta = json.loads(path.with_name(f"{path.name}.meta.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            meta = {}
        reason = meta.get("reason") if isinstance(meta, dict) else None
        quarantined[by_id.get(path.stem, "unseeded")] = str(reason)
    return {"pending": pending, "processed": processed, "quarantined": quarantined}


def _session_labels(case: dict[str, Any]) -> list[str]:
    """Each seeded session's label: the runs' parent session when runs are seeded, then the rest."""
    labels = [PARENT_LABEL] if case["seed"]["runs"] else []
    return labels + [spec["label"] for spec in case["seed"].get("sessions", [])]


def _session_row(db: Any, case: dict[str, Any], label: str) -> dict[str, Any] | None:
    row: dict[str, Any] | None = db.fetchone(
        """
        SELECT s.status, v.variables
        FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
        WHERE s.external_id = %s
        """,
        (_external_id(case, label),),
    )
    if row is not None and isinstance(row["variables"], str):
        # The hub returns this jsonb column as text.
        row = {**row, "variables": json.loads(row["variables"])}
    return row


def _session_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    staged = {
        spec["label"]
        for spec in case["seed"].get("sessions", [])
        if spec.get("handoff") is not None
    }
    rows: list[dict[str, Any]] = []
    for label in sorted(_session_labels(case)):
        row = _session_row(db, case, label)
        if row is None:
            rows.append({"label": label, "present": False})
            continue
        variables = row["variables"] or {}
        marker = variables.get(STAGED_HANDOFF_VARIABLE)
        entry = {
            "label": label,
            "present": True,
            "status": row["status"],
            "handoff_staged": isinstance(marker, dict),
        }
        if label in staged:
            # Whose dispatch claim the staged marker holds: the dead daemon's seeded one, or a
            # later claim.
            owner = marker.get("dispatch_owner") if isinstance(marker, dict) else None
            entry["handoff_claim"] = None if not isinstance(marker, dict) else _claim_kind(owner)
        rows.append(entry)
    return rows


def _claim_kind(owner: object) -> str:
    return "dead" if owner == DEAD_DISPATCH_OWNER else "other"


def _message_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for spec in sorted(case["seed"].get("messages", []), key=lambda spec: spec["label"]):
        row = db.fetchone(
            "SELECT delivered_at FROM inter_session_messages WHERE id = %s",
            (_seeded_id(case, spec["label"]),),
        )
        rows.append(
            {
                "label": spec["label"],
                "present": row is not None,
                "delivered": row is not None and row["delivered_at"] is not None,
            }
        )
    return rows


def _live_wake_labels(db: Any, case: dict[str, Any]) -> list[str]:
    """The seeded sessions whose variables hold a live-wake send."""
    labels: list[str] = []
    for label in sorted(_session_labels(case)):
        row = _session_row(db, case, label)
        variables = (row["variables"] if row is not None else None) or {}
        if LIVE_WAKE_VARIABLE in variables:
            labels.append(label)
    return labels


def _notification_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    """The completion notifications persisted to the seeded sessions, by session and run label,
    and whether each payload asks for a live wake."""
    by_run = {run_id: label for label, run_id in _completion_ids(case).items()}
    rows: list[dict[str, Any]] = []
    for label in sorted(_session_labels(case)):
        found = db.fetchall(
            """
            SELECT m.metadata_json FROM inter_session_messages m
            JOIN sessions s ON s.id = m.to_session
            WHERE s.external_id = %s AND m.message_type = 'completion_notification'
            """,
            (_external_id(case, label),),
        )
        for row in found:
            metadata = row["metadata_json"] or {}
            if isinstance(metadata, str):
                metadata = json.loads(metadata)
            rows.append(
                {
                    "session": label,
                    "completion": by_run.get(
                        str(metadata.get("completion_id") or metadata.get("run_id")), "unseeded"
                    ),
                    "wake_requested": metadata.get("wake_requested") is True,
                }
            )
    return sorted(rows, key=lambda row: (row["session"], row["completion"]))


def _status_rows(db: Any, case: dict[str, Any], table: str, seed_key: str) -> list[dict[str, Any]]:
    """Each seeded row of ``table`` by label: present, its status, and whether it holds an error."""
    columns = "status, error" if table == "memory_dream_runs" else "status"
    rows: list[dict[str, Any]] = []
    for spec in sorted(case["seed"].get(seed_key, []), key=lambda spec: spec["label"]):
        # The table name is one of the fixed names `snapshot` passes.
        row = db.fetchone(
            f"SELECT {columns} FROM {table} WHERE id = %s", (_seeded_id(case, spec["label"]),)
        )
        entry: dict[str, Any] = {"label": spec["label"], "present": row is not None}
        if row is not None:
            entry["status"] = row["status"]
            if table == "memory_dream_runs":
                entry["has_error"] = row["error"] is not None
        rows.append(entry)
    return rows


def _feedback_cron_rows(db: Any) -> list[dict[str, Any]]:
    """The feedback review system cron job as construction registers it."""
    from gobby.feedback.cron import FEEDBACK_REVIEW_CRON_JOB_NAME

    row = db.fetchone(
        "SELECT enabled FROM cron_jobs WHERE name = %s", (FEEDBACK_REVIEW_CRON_JOB_NAME,)
    )
    if row is None:
        return [{"job": "feedback_review", "present": False}]
    return [{"job": "feedback_review", "present": True, "enabled": bool(row["enabled"])}]


def _subscriber_labels(db: Any, case: dict[str, Any]) -> list[dict[str, str]]:
    """The completion subscriber rows of the seeded runs, by run and session label."""
    by_session = {_external_id(case, label): label for label in _session_labels(case)}
    rows: list[dict[str, str]] = []
    for label, run_id in sorted(_completion_ids(case).items()):
        found = db.fetchall(
            """
            SELECT s.external_id FROM completion_subscribers c
            JOIN sessions s ON s.id = c.session_id
            WHERE c.completion_id = %s
            """,
            (run_id,),
        )
        for row in found:
            session = by_session.get(row["external_id"], "unseeded")
            rows.append({"completion": label, "session": session})
    return sorted(rows, key=lambda row: (row["completion"], row["session"]))


def _pending_interaction_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for spec in sorted(case["seed"].get("pending_interactions", []), key=lambda s: s["label"]):
        row = db.fetchone(
            "SELECT status, decision FROM pending_interactions WHERE id = %s",
            (_seeded_id(case, spec["label"]),),
        )
        entry: dict[str, Any] = {"label": spec["label"], "present": row is not None}
        if row is not None:
            entry["status"] = row["status"]
            entry["decision"] = row["decision"]
        rows.append(entry)
    return rows


def _coordination_wait_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for spec in sorted(case["seed"].get("coordination_waits", []), key=lambda s: s["label"]):
        row = db.fetchone(
            "SELECT outcome FROM coordination_waits WHERE id = %s",
            (_seeded_id(case, spec["label"]),),
        )
        entry: dict[str, Any] = {"label": spec["label"], "present": row is not None}
        if row is not None:
            entry["outcome"] = row["outcome"]
        rows.append(entry)
    return rows


def _terminal_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    """Each seeded run terminal's state, by run label, then each session pane's states."""
    rows: list[dict[str, Any]] = []
    for run in sorted(case["seed"]["runs"], key=lambda run: run["label"]):
        if run["terminal"] is None:
            continue
        if run["terminal"].get("pane") is True:
            # A pane's id is minted when the worker opens it; the run points at it.
            row = db.fetchone(
                """
                SELECT t.state FROM terminals t JOIN agent_runs r ON r.terminal_id = t.id
                WHERE r.id = %s
                """,
                (_seeded_id(case, run["label"]),),
            )
        else:
            row = db.fetchone(
                "SELECT state FROM terminals WHERE id = %s",
                (_seeded_id(case, f"{run['label']}/terminal"),),
            )
        entry: dict[str, Any] = {"run": run["label"], "present": row is not None}
        if row is not None:
            entry["state"] = row["state"]
        rows.append(entry)
    for spec in sorted(case["seed"].get("sessions", []), key=lambda spec: spec["label"]):
        if spec.get("pane") is not True:
            continue
        found = db.fetchall(
            """
            SELECT t.state FROM terminals t JOIN sessions s ON s.id = t.session_id
            WHERE s.external_id = %s
            """,
            (_external_id(case, spec["label"]),),
        )
        rows.append({"session": spec["label"], "states": sorted(row["state"] for row in found)})
    return rows


def _session_inbox_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    """Per seeded session: its daemon hold and back notices, and its other messages."""
    rows: list[dict[str, Any]] = []
    for label in sorted(_session_labels(case)):
        found = db.fetchall(
            """
            SELECT m.message_type, m.content FROM inter_session_messages m
            JOIN sessions s ON s.id = m.to_session
            WHERE s.external_id = %s
            """,
            (_external_id(case, label),),
        )
        notices = [str(row["content"]) for row in found if row["message_type"] == NOTICE_TYPE]
        rows.append(
            {
                "label": label,
                "daemon_hold": sum(text.startswith("DAEMON HOLD") for text in notices),
                "daemon_back": sum(text.startswith("DAEMON BACK") for text in notices),
                "message": len(found) - len(notices),
            }
        )
    return rows


def _has_panes(case: dict[str, Any]) -> bool:
    sessions = case["seed"].get("sessions", [])
    runs = case["seed"]["runs"]
    return any(spec.get("pane") is True for spec in sessions) or any(
        (run["terminal"] or {}).get("pane") is True for run in runs
    )


def _pane_log(home: Path) -> list[dict[str, Any]]:
    """Each worker start's pane record, in order: what it found of the pane's session or run
    before the recovery order ran, whether it opened the pane or found its row, the row's state
    then, and any spawn error."""
    try:
        lines = (home / PANES_FILE).read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return []
    entries = [json.loads(line) for line in lines if line.strip()]
    return [
        {
            "subject": entry["subject"],
            "opened": entry["opened"],
            "state": entry["state"],
            "error": entry.get("error"),
        }
        for entry in entries
    ]


def snapshot(db: Any, home: Path, case: dict[str, Any]) -> dict[str, Any]:
    tables: dict[str, Any] = {}
    if "agent_runs" in case["tables"]:
        tables["agent_runs"] = _run_rows(db, case)
    if "sessions" in case["tables"]:
        tables["sessions"] = _session_rows(db, case)
    if "inter_session_messages" in case["tables"]:
        tables["inter_session_messages"] = _message_rows(db, case)
    if "completion_subscribers" in case["tables"]:
        tables["completion_subscribers"] = _subscriber_labels(db, case)
    if "completion_notifications" in case["tables"]:
        tables["completion_notifications"] = _notification_rows(db, case)
    if "feedback_review_runs" in case["tables"]:
        tables["feedback_review_runs"] = _status_rows(
            db, case, "feedback_review_runs", "feedback_runs"
        )
    if "cron_jobs" in case["tables"]:
        tables["cron_jobs"] = _feedback_cron_rows(db)
    if "memory_dream_runs" in case["tables"]:
        tables["memory_dream_runs"] = _status_rows(db, case, "memory_dream_runs", "dream_runs")
    if "worktrees" in case["tables"]:
        tables["worktrees"] = _status_rows(db, case, "worktrees", "worktrees")
    if "pipeline_executions" in case["tables"]:
        tables["pipeline_executions"] = _status_rows(db, case, "pipeline_executions", "pipelines")
    if "pending_interactions" in case["tables"]:
        tables["pending_interactions"] = _pending_interaction_rows(db, case)
    if "coordination_waits" in case["tables"]:
        tables["coordination_waits"] = _coordination_wait_rows(db, case)
    if "terminals" in case["tables"]:
        tables["terminals"] = _terminal_rows(db, case)
    if "session_inbox" in case["tables"]:
        tables["session_inbox"] = _session_inbox_rows(db, case)
    if "live_wake" in case["tables"]:
        tables["live_wake"] = _live_wake_labels(db, case)
    taken: dict[str, Any] = {"tables": tables, "inbox": _inbox(home)}
    if _has_panes(case):
        taken["panes"] = _pane_log(home)
    if case.get("transport") == "record":
        taken["live_wake"] = _live_wake_labels(db, case)
        taken["subscribers"] = _subscriber_labels(db, case)
    return taken


def _panes(case: dict[str, Any], session_ids: dict[str, str]) -> list[dict[str, Any]]:
    """The real panes the worker opens on its started host: one per session or run seeded with
    ``pane: true``, each running a long-lived command."""
    subscribers = {sub["session"] for sub in case["seed"].get("subscribers", [])}
    panes: list[dict[str, Any]] = [
        {
            "session_id": session_ids[spec["label"]],
            "run_id": None,
            "subscriber": spec["label"] in subscribers,
        }
        for spec in case["seed"].get("sessions", [])
        if spec.get("pane") is True
    ]
    panes += [
        {"session_id": None, "run_id": _seeded_id(case, run["label"])}
        for run in case["seed"]["runs"]
        if (run["terminal"] or {}).get("pane") is True
    ]
    return [
        {
            **pane,
            "project_id": PROJECT_ID,
            "command": PANE_COMMAND,
            "dead_dispatch_owner": DEAD_DISPATCH_OWNER,
        }
        for pane in panes
    ]


def _park_directive(case: dict[str, Any]) -> dict[str, Any]:
    point = case["point"]
    # A kill case parks at its point, and the test kills the parked worker.
    actions = {"kill": "park", "raise": "raise", "fail_run_lookup": "fail_run_lookup"}
    park: dict[str, Any] = {}
    if point["kind"] == "stop_kill":
        # The order runs unparked; the stop parks at the step the test kills it at.
        if point["step"] != BEFORE_SIGTERM:
            park["drain"] = {"park": {"step": point["step"], "mode": "block"}}
    elif point["kind"] != "none":
        park = {"step": point["step"], "action": actions[point["kind"]]}
    if point["kind"] == "fail_run_lookup":
        park["run_id"] = _seeded_id(case, point["run"])
    if point["kind"] in {"raise", "fail_run_lookup"}:
        park["once"] = point.get("once") is True
    for key in ("transport", "drain"):
        if case.get(key) is not None:
            park[key] = case[key]
    return park


def _fakes(case: dict[str, Any], session_ids: dict[str, str]) -> dict[str, Any]:
    """The fakes every worker start installs, the relaunch after a kill included."""
    fakes: dict[str, Any] = {}
    if case.get("probe") is not None:
        fakes["probe"] = case["probe"]
    panes = _panes(case, session_ids)
    if panes:
        fakes["panes"] = panes
        if case.get("agent_cli") is not None:
            fakes["agent_cli"] = case["agent_cli"]
    return fakes


def _seed_transcripts(home: Path, case: dict[str, Any]) -> None:
    """Archive a transcript for each named session, in the archive directory the daemon's home
    resolves to: ``mebibytes`` of random content, so the archive does not compress and its
    download streams for as long as its reader holds it back."""
    import gzip

    archive_dir = home / "session_transcripts"
    archive_dir.mkdir(parents=True, exist_ok=True)
    for spec in case["seed"].get("transcripts", []):
        path = archive_dir / f"{_external_id(case, spec['session'])}.jsonl.gz"
        with gzip.open(path, "wb", compresslevel=1) as archive:
            for _ in range(int(spec["mebibytes"])):
                archive.write(os.urandom(1 << 20))


def seed(db: Any, home: Path, case: dict[str, Any], leg: str) -> dict[str, Any]:
    now = datetime.now(UTC)
    _seed_transcripts(home, case)
    session_ids = _seed_runs(db, case, now)
    session_ids.update(_seed_sessions(db, case, now))
    _seed_messages(db, case, session_ids)
    _seed_pending_interactions(db, case, session_ids)
    _seed_coordination_waits(db, case, session_ids)
    _seed_pipelines(db, case, now)
    _seed_subscribers(db, case, session_ids)
    _seed_feedback_runs(db, case)
    _seed_dream_runs(db, case)
    _seed_worktrees(db, home, case)
    _seed_envelopes(home, case, now, session_ids)
    (home / PARK_FILE).write_text(json.dumps(_park_directive(case)), encoding="utf-8")
    (home / FAKES_FILE).write_text(json.dumps(_fakes(case, session_ids)), encoding="utf-8")
    _route_rows(home, leg)
    return {
        "tables": case["tables"],
        "seeded": snapshot(db, home, case),
        "session_ids": session_ids,
        "external_ids": {label: _external_id(case, label) for label in _session_labels(case)},
        "machine_id": _home_machine_id(),
        "run_ids": _run_ids(case),
    }


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The recovery seed requires an isolated test process")
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=("seed", "snapshot"))
    parser.add_argument("--database-url", required=True)
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--case", type=Path, required=True)
    parser.add_argument("--leg", choices=("python", "rust"), default="python")
    args = parser.parse_args()
    case = json.loads(args.case.read_text(encoding="utf-8"))
    db = _database(args.database_url)
    if args.command == "seed":
        result = seed(db, args.home, case, args.leg)
    else:
        result = snapshot(db, args.home, case)
    sys.stdout.write(json.dumps(result) + "\n")


if __name__ == "__main__":
    main()
