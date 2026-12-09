"""Observe the Python session expiry and processing jobs on synthetic state."""

from __future__ import annotations

import asyncio
from collections.abc import Mapping
from dataclasses import replace
from datetime import UTC, datetime, timedelta
from decimal import Decimal
from typing import Any
from uuid import uuid4

from psycopg import sql
from psycopg.errors import NotNullViolation

from gobby.sessions.reported_usage import ReportedRun
from gobby.storage.reported_usage import ReportedUsageStore
from gobby.storage.token_events import TokenEvent, TokenEventStore
from gobby.worker.periodic import sessions as periodic
from gobby.worker.periodic.runtime import AttemptRunner
from tests.contracts import sessions_lifecycle_corpus as corpus
from tests.contracts import sessions_lifecycle_recorder as recorder
from tests.contracts.sessions_lifecycle_replay_expiry import STORE_STEPS
from tests.contracts.sessions_lifecycle_seed import LOCAL_MACHINE_ID, world_state
from tests.contracts.sessions_lifecycle_support import (
    daemon_config,
    describe,
    lifecycle_manager,
    seeded_world,
)


def _entry(
    request: Mapping[str, Any], body: Mapping[str, Any], effects: list[Any]
) -> dict[str, Any]:
    return {
        "provenance": "synthetic",
        "request": request,
        "response": {"status": 200, "body": body},
        "effects": effects,
    }


def _replay(case: Mapping[str, Any], effect_key: str) -> dict[str, Any]:
    answer = recorder.replay_case(case)
    effects = answer[effect_key]
    if isinstance(effects, dict):
        effects = [{"state": effects}]
    return _entry({key: value for key, value in case.items() if key != "expect"}, answer, effects)


def _boundary(case: Mapping[str, Any], age_column: str, cutoff: int, sample: str) -> dict[str, Any]:
    row = next(row for row in case["sessions"] if row["name"] == sample)
    rows = [
        {**row, "name": f"{sample}-{delta:+d}", age_column: cutoff + delta} for delta in (-1, 0, 1)
    ]
    expanded = {
        "id": case["id"],
        "kind": case["kind"],
        "operation": case["operation"],
        "arguments": case["arguments"],
        "sessions": rows,
    }
    timestamp_column = {
        "last_activity_minutes_ago": "last_activity",
        "updated_minutes_ago": "updated_at",
    }[age_column]
    with recorder.case_context() as context, seeded_world(expanded, context) as seeded:
        world = seeded.world
        with world.db.transaction() as connection:
            for row in rows:
                statement = sql.SQL(
                    "UPDATE sessions SET {} = now() - make_interval(mins => %s) WHERE id = %s"
                ).format(sql.Identifier(timestamp_column))
                connection.execute(
                    statement.as_string(), (row[age_column], world.sessions[row["name"]])
                )
            action = getattr(seeded.manager, STORE_STEPS[str(case["operation"])])
            returned = describe(action(**case["arguments"]))
        state = world.normalizer.normalize(world_state(world))
        return _entry(
            expanded,
            {"returned": returned, "state": state},
            [{"transitions": seeded.sorted_transitions(), "state": state}],
        )


_OWNED_STEPS = (
    ("idle", "idle-inactive-sessions"),
    ("orphan_handoff", "expire-orphaned-handoffs"),
    ("guarded_variable_deletion", "expired-session-state"),
    ("stale", "expire-stale-sessions"),
    ("empty_expiry", "expire-empty-sessions"),
    ("empty_prune", "prune-empty-sessions"),
)


async def _expiry_attempt(failure: str | None) -> dict[str, Any]:
    effects: list[dict[str, Any]] = []
    config = daemon_config({})
    manager = lifecycle_manager(object(), config)

    def boundary(name: str) -> Any:
        async def observe(_manager: Any, _config: Any) -> None:
            effects.append({"step": name, "failed": name == failure})
            if name == failure:
                raise RuntimeError(f"synthetic failure in {name}")

        return observe

    steps = tuple(replace(step, callee=boundary(step.name)) for step in periodic.EXPIRE_STEPS)
    group = periodic._group("session-expire", steps, manager, lambda _: 1, node=False)
    runner = AttemptRunner(1, (group,))
    try:
        runner.schedule(())
        attempt = "1:session-expire:1"
        started = await runner.start(group.name, attempt, 0, 5_000, ())
        while started.get("status") == "running":
            await asyncio.sleep(0)
            started = runner.poll(group.name, attempt, 0)
    finally:
        await runner.close()
    return _entry(
        {"group": group.name, "failure": failure},
        {"result": started, "effects_observed": len(effects)},
        effects,
    )


_REFERENCES = {
    "sessions_parent": ("sessions", "parent_session_id"),
    "tasks_created_in": ("tasks", "created_in_session_id"),
    "tasks_closed_in": ("tasks", "closed_in_session_id"),
    "tasks_claimed_by": ("tasks", "claimed_by_session_id"),
    "memories_source": ("memories", "source_session_id"),
    "agent_runs_parent": ("agent_runs", "parent_session_id"),
    "agent_runs_child": ("agent_runs", "child_session_id"),
    "agent_runs_claimed": ("agent_runs", "claimed_session_id"),
    "workflow_audit_log": ("workflow_audit_log", "session_id"),
    "pending_approvals_when_present": ("pending_approvals", "session_id"),
}


def _insert_reference(
    world: Any, table: str, column: str, target: str
) -> tuple[dict[str, Any], str]:
    db = world.db
    identifier = str(uuid4())
    if table == "sessions":
        db.execute(
            "UPDATE sessions SET parent_session_id = %s WHERE id = %s",
            (target, world.sessions["synthetic-child"]),
        )
        return {"parent_session_id": target}, world.sessions["synthetic-child"]
    if table == "tasks":
        values = {"id": identifier, "project_id": world.project_id, "title": "Synthetic history"}
    elif table == "memories":
        values = {
            "id": identifier,
            "project_id": world.project_id,
            "memory_type": "context",
            "content": "Synthetic retained memory",
        }
    elif table == "agent_runs":
        values = {
            "id": identifier,
            "machine_id": LOCAL_MACHINE_ID,
            "provider": "claude",
            "prompt": "Synthetic prompt",
            "status": "success",
            "parent_session_id": world.sessions["synthetic-child"],
        }
    elif table == "workflow_audit_log":
        row = db.fetchone(
            """
            INSERT INTO workflow_audit_log (session_id, event_type, step, result)
            VALUES (%s, 'synthetic-event', 'synthetic-step', 'completed')
            RETURNING id
            """,
            (target,),
        )
        if row is None:
            raise RuntimeError("synthetic audit row was not inserted")
        return {"session_id": target}, str(row["id"])
    else:
        values = {
            "id": identifier,
            "project_id": world.project_id,
            "event_type": "synthetic-event",
        }
    values[column] = target
    statement = sql.SQL("INSERT INTO {} ({}) VALUES ({})").format(
        sql.Identifier(table),
        sql.SQL(", ").join(map(sql.Identifier, values)),
        sql.SQL(", ").join(sql.Placeholder() for _ in values),
    )
    db.execute(statement.as_string(), tuple(values.values()))
    return values, identifier


def _retained_reference(table: str, column: str) -> dict[str, Any]:
    sessions = [
        {"name": "synthetic-reference-target", "status": "expired", "updated_minutes_ago": 120},
        {"name": "synthetic-control", "status": "expired", "updated_minutes_ago": 120},
        {"name": "synthetic-child", "status": "active"},
    ]
    request = {"table": table, "column": column, "min_age_hours": 1, "sessions": sessions}
    with (
        recorder.case_context() as context,
        seeded_world({"sessions": sessions}, context) as seeded,
    ):
        world = seeded.world
        target = world.sessions["synthetic-reference-target"]
        control = world.sessions["synthetic-control"]
        exists = world.db.fetchone(
            """
            SELECT EXISTS (
                SELECT 1 FROM information_schema.columns
                WHERE table_schema = current_schema() AND table_name = %s AND column_name = %s
            ) AS present
            """,
            (table, column),
        )
        present = bool(exists and exists["present"])
        before: Mapping[str, Any] | None = None
        after: Mapping[str, Any] | None = None
        if present:
            before, identifier = _insert_reference(world, table, column, target)
        count = seeded.manager.prune_empty_sessions(min_age_hours=1)
        if before is not None:
            query = sql.SQL("SELECT {} FROM {} WHERE id = %s").format(
                sql.SQL(", ").join(map(sql.Identifier, before)), sql.Identifier(table)
            )
            after = world.db.fetchone(query.as_string(), (identifier,))
        effect = {
            "column_present": present,
            "target_kept": seeded.manager.get(target) is not None,
            "control_kept": seeded.manager.get(control) is not None,
            "reference_preserved": before is not None and before == after,
            "reference_source": "synthetic-reference-target" if after and after[column] else None,
        }
        return _entry(request, {"deleted_count": count}, [effect])


def _processing_storage() -> dict[str, Any]:
    rows: list[dict[str, Any]] = [
        {
            "name": "synthetic-local",
            "status": "expired",
            "transcript_path": "original.jsonl",
            "created_minutes_ago": 60,
        },
        {"name": "synthetic-remote", "status": "expired", "machine": "remote"},
        {"name": "synthetic-unassigned", "status": "active"},
        {"name": "synthetic-retry", "status": "expired", "created_minutes_ago": 10},
    ]
    with recorder.case_context() as context, seeded_world({"sessions": rows}, context) as seeded:
        world = seeded.world
        db = world.db
        manager = seeded.manager
        local, remote, unassigned, retrying = (world.sessions[row["name"]] for row in rows)
        remote_before = manager.get(remote)
        unassigned_before = manager.get(unassigned)
        try:
            db.execute("UPDATE sessions SET machine_id = NULL WHERE id = %s", (unassigned,))
        except NotNullViolation as error:
            rejection = error.sqlstate
        else:
            raise RuntimeError("pinned session catalog accepted an unassigned machine")
        selected = [
            world.session_name(session.id) for session in manager.get_pending_transcript_sessions()
        ]
        output = {
            "processing.remote_unchanged": _entry(
                {"ownership": "remote"},
                {"selected": selected},
                [{"unchanged": manager.get(remote) == remote_before}],
            ),
            "processing.unassigned_unchanged": _entry(
                {"attempted_machine_id": None},
                {"sqlstate": rejection},
                [{"unchanged": manager.get(unassigned) == unassigned_before}],
            ),
        }

        stale = manager.get(local)
        db.execute(
            "UPDATE sessions SET transcript_path = %s WHERE id = %s",
            (str(context.home / "replacement.jsonl"), local),
        )
        current = manager.get(local)
        if stale is None or current is None:
            raise RuntimeError("missing synthetic processing row")
        refused = manager.mark_transcript_processed(local, expected_session=stale)
        output["processing.stale_source_refusal"] = _entry(
            {"expected_source": "original.jsonl", "current_source": "replacement.jsonl"},
            {"marked": refused is not None},
            [{"row_unchanged": current == manager.get(local)}],
        )

        failures = []
        for _ in range(3):
            manager.record_transcript_processing_failure(
                local,
                error_code="invalid_summary",
                error="Synthetic invalid summary",
                expected_session=current,
            )
            row = db.fetchone(
                "SELECT transcript_processing_failure_count FROM sessions WHERE id = %s", (local,)
            )
            if row is None:
                raise RuntimeError("synthetic processing row vanished")
            eligible = any(row.id == local for row in manager.get_pending_transcript_sessions())
            failures.append(
                {"failure_count": row["transcript_processing_failure_count"], "eligible": eligible}
            )
        output["processing.failure_limit_three"] = _entry(
            {"error_code": "invalid_summary", "attempts": 3}, failures[-1], failures
        )
        retry_session = manager.get(retrying)
        if retry_session is None:
            raise RuntimeError("missing synthetic retry row")
        manager.record_transcript_processing_failure(
            retrying,
            error_code="invalid_summary",
            error="Synthetic first attempt failure",
            expected_session=retry_session,
        )
        retry_eligible = any(
            row.id == retrying for row in manager.get_pending_transcript_sessions()
        )
        at = datetime(2026, 1, 1, tzinfo=UTC)
        event = TokenEvent(
            session_id=retrying,
            project_id=world.project_id,
            message_id="synthetic-event",
            source="claude",
            origin="transcript",
            model="synthetic-model",
            input_tokens=10,
            output_tokens=2,
            cache_creation_tokens=0,
            cache_read_tokens=0,
            event_at=at,
        )
        events = TokenEventStore(db)
        first = events.record(event)
        retry = events.record(event)
        count = events.count_session_events(retrying)
        marked = manager.mark_transcript_processed(retrying, expected_session=retry_session)
        processed = db.fetchone(
            "SELECT transcript_processed, transcript_processing_failure_count FROM sessions WHERE id = %s",
            (retrying,),
        )
        if processed is None:
            raise RuntimeError("synthetic processing row vanished")
        ledger = [{"first_insert": first}, {"duplicate_insert": retry}, {"rows": count}]
        output["processing.usage_ledger_dedupe"] = _entry(
            {"message_id": event.message_id, "origin": event.origin}, {"rows": count}, ledger
        )
        output["processing.retry_without_duplicate_events"] = _entry(
            {"message_id": event.message_id, "prior_failures": 1},
            {
                "marked": marked is not None,
                "transcript_processed": processed["transcript_processed"],
            },
            [
                {"retry_eligible": retry_eligible},
                *ledger,
                {"failure_count": processed["transcript_processing_failure_count"]},
            ],
        )

        store = ReportedUsageStore(db)
        run = ReportedRun(
            run_key="synthetic-run",
            source="claude",
            cost_unit="usd",
            cost_amount=Decimal("2"),
            cost_complete=True,
            started_at=at,
            observed_at=at + timedelta(seconds=1),
            api_duration_ms=100,
            wall_duration_ms=200,
        )
        snapshots = []
        for candidate in (
            run,
            replace(run, cost_amount=Decimal("1"), observed_at=at),
            replace(run, cost_amount=Decimal("3")),
            replace(run, cost_amount=Decimal("4"), observed_at=at + timedelta(seconds=2)),
        ):
            store.upsert_runs(local, [candidate])
            stored = store.list_runs(local)[0]
            snapshots.append(
                {
                    "incoming_at": candidate.observed_at.isoformat(),
                    "incoming_cost": str(candidate.cost_amount),
                    "stored_at": stored.observed_at.isoformat(),
                    "stored_cost": str(stored.cost_amount),
                }
            )
        output["processing.reported_run_timestamp_gate"] = _entry(
            {"run_key": run.run_key}, snapshots[-1], snapshots
        )
    return output


def record_jobs() -> dict[str, Any]:
    _, fixtures = corpus.load_corpus(corpus.CORPUS_DIR)
    cases = {case["id"]: case for case in fixtures}
    orphan = cases["expiry_orphaned_handoff_released_terminals"]
    retained = cases["expiry_prune_empty_keeps_retained"]
    cleanup = cases["expiry_cleanup_keeps_live_operator_hold"]
    output = {
        "expiry.owned_step_order": asyncio.run(_expiry_attempt(None)),
        "expiry.released_handoff_only": _replay(orphan, "state"),
        "expiry.guarded_variable_deletion": _replay(cleanup, "state"),
        "expiry.prune_unreferenced_control": _replay(retained, "state"),
        "expiry.retire_hook_effects_continues": asyncio.run(_expiry_attempt("retire-hook-effects")),
        "processing.ascending_page_order": _replay(cases["processing_pending_page_order"], "pages"),
    }
    processing = cases["processing_cycle_outcomes"]
    for identifier, selected in (
        ("low_turn_fallback", "synthetic-proc-missing"),
        ("nonhuman_fallback", "synthetic-proc-deferred"),
    ):
        output[f"processing.{identifier}"] = _replay({**processing, "pages": [[selected]]}, "calls")
    output.update(_processing_storage())
    for identifier, failure in _OWNED_STEPS:
        output[f"expiry.{identifier}_failure"] = asyncio.run(_expiry_attempt(failure))
    for identifier, (table, column) in _REFERENCES.items():
        output[f"expiry.keep_{identifier}"] = _retained_reference(table, column)
    for identifier, original, column, cutoff, sample in (
        (
            "idle",
            "expiry_idle_inactive_active",
            "last_activity_minutes_ago",
            30,
            "synthetic-idle-stale",
        ),
        ("orphan_handoff", orphan["id"], "updated_minutes_ago", 30, "synthetic-handoff-untracked"),
        (
            "stale",
            "expiry_stale_sessions_thresholds",
            "last_activity_minutes_ago",
            1440,
            "synthetic-stale-paused",
        ),
        (
            "empty_expiry",
            "expiry_empty_sessions",
            "last_activity_minutes_ago",
            120,
            "synthetic-empty-old",
        ),
        ("empty_prune", retained["id"], "updated_minutes_ago", 60, "synthetic-ghost"),
    ):
        output[f"expiry.{identifier}_threshold_equality"] = _boundary(
            cases[original], column, cutoff, sample
        )
    return output
