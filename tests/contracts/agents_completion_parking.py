"""Daemon-stop parked runs for the agents completion vector family's recovery cases.

``input.parked`` lists the runs a daemon stop parked, each a mapping:

- ``run``: ``original`` (the case's run, ``@run@``) or ``other`` (a second run, ``@other-run@``).
- ``child``: the seeded session the run owns, bound to the run; ``status`` sets its status.
- ``metadata``: keys merged over the run's resume snapshot (provider ``claude``, a native
  session id, the case checkout as its working directory, the project, the parent session,
  the local machine and an enabled SRT sandbox).
- ``age_minutes``: how long ago, by the database clock, the run was created, last updated
  and stopped; a later entry should be younger, so rows keep their order. ``null`` dates the
  run and its child's last activity at the frozen clock's instant instead.
- ``status``, ``terminal_reason``: the run's state, a daemon-stop cancel by default; ``phase``
  and ``resumed_from`` mark a successor's resume phase and the original it names;
  ``consumed_by`` marks an original consumed by the successor it names.

Each run is created through storage and its state, ages and session binding are then set by
SQL, so seeding passes no lifecycle or resume seam a case breaks.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from gobby.storage.agents import AgentRun, LocalAgentRunManager
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID
from tests.contracts.agents_launch_terminate import RUN_ID
from tests.contracts.vector_clock import FIXED_INSTANT

OTHER_RUN_ID = "a1a00000-0000-4000-8003-000000000003"
RUN_IDS = {"original": RUN_ID, "other": OTHER_RUN_ID}
RUN_ALIASES = {"original": "run", "other": "other-run"}
NATIVE_SESSION_ID = "synthetic-native-session"
CONSUMED_AT = "2026-11-23T11:00:00+00:00"


def resume_snapshot(world: World, extra: Mapping[str, Any]) -> dict[str, Any]:
    """A daemon-stop launch snapshot for the case's checkout, with ``extra`` merged over it."""
    seeded = world.context.seeded
    snapshot: dict[str, Any] = {
        "provider": "claude",
        "provider_native_session_id": NATIVE_SESSION_ID,
        "cwd": seeded.checkout,
        "project_id": seeded.project_id,
        "parent_session_id": seeded.parent_session_id,
        "machine_id": LOCAL_MACHINE_ID,
        "sandbox_config": {"enabled": True, "backend": "srt"},
    }
    snapshot.update(extra)
    return snapshot


def _seed_one(world: World, spec: Mapping[str, Any]) -> str:
    db = world.db
    role = str(spec.get("run", "original"))
    run_id = world.context.seeded.alias(RUN_IDS[role], RUN_ALIASES[role])
    child = world.session(str(spec["child"]))
    metadata = resume_snapshot(world, dict(spec.get("metadata", {})))
    if spec.get("phase"):
        metadata["daemon_stop_resume_phase"] = spec["phase"]
    if spec.get("resumed_from"):
        metadata["resumed_from_run_id"] = RUN_IDS[str(spec["resumed_from"])]
    if spec.get("consumed_by"):
        metadata["daemon_stop_resume_consumed_at"] = CONSUMED_AT
        metadata["daemon_stop_resume_consumed_by_run_id"] = RUN_IDS[str(spec["consumed_by"])]
    LocalAgentRunManager(db).create(
        parent_session_id=world.context.seeded.parent_session_id,
        provider="claude",
        prompt="Run the synthetic recovery",
        run_id=run_id,
        machine_id=LOCAL_MACHINE_ID,
        child_session_id=child,
        resume_metadata_json=metadata,
    )
    status = str(spec.get("status", "cancelled"))
    reason = spec.get("terminal_reason", "daemon_stop" if status == "cancelled" else None)
    if "age_minutes" in spec and spec["age_minutes"] is None:
        # The run and its child's last activity are dated at the frozen clock's instant.
        db.execute(
            """
            UPDATE agent_runs
            SET status = %s, terminal_reason = %s, created_at = %s, started_at = %s,
                updated_at = %s, completed_at = CASE WHEN %s IN ('pending', 'running')
                    THEN NULL ELSE %s END
            WHERE id = %s
            """,
            (status, reason, *(FIXED_INSTANT,) * 3, status, FIXED_INSTANT, run_id),
        )
        db.execute("UPDATE sessions SET last_activity = %s WHERE id = %s", (FIXED_INSTANT, child))
    else:
        _age(db, run_id, status, reason, int(spec.get("age_minutes", 60)))
    if spec.get("bind", True):
        db.execute(
            "UPDATE sessions SET agent_run_id = %s, parent_session_id = %s WHERE id = %s",
            (run_id, world.context.seeded.parent_session_id, child),
        )
    return run_id


def _age(db: Any, run_id: str, status: str, reason: object, age: int) -> None:
    """Set the run's state and date its timestamps ``age`` minutes before the database clock."""
    db.execute(
        """
        UPDATE agent_runs
        SET status = %s,
            terminal_reason = %s,
            created_at = NOW() - (%s * INTERVAL '1 minute'),
            started_at = NOW() - (%s * INTERVAL '1 minute'),
            updated_at = NOW() - (%s * INTERVAL '1 minute'),
            completed_at = CASE WHEN %s IN ('pending', 'running') THEN NULL
                ELSE NOW() - (%s * INTERVAL '1 minute') END
        WHERE id = %s
        """,
        (status, reason, age, age, age, status, age, run_id),
    )


def seed_parked(world: World, specs: list[Mapping[str, Any]]) -> list[str]:
    """Seed each parked or successor run ``specs`` names, in order; answer their ids."""
    return [_seed_one(world, spec) for spec in specs]


def stored_run(world: World, run_id: str) -> AgentRun:
    run = LocalAgentRunManager(world.db).get(run_id)
    if run is None:
        raise AssertionError(f"the case seeded no run {run_id}")
    return run
