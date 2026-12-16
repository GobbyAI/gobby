"""Only lifecycle closure resolves blockers, regardless of evidence."""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.task_dependencies import TaskDependencyManager
from gobby.storage.tasks import LocalTaskManager, Task
from gobby.storage.tasks._blocking import _fetch_active_blocker_map
from gobby.storage.tasks._queries import projected_task_state_sql
from gobby.tasks.attestations import AttestationSubmission, EvidenceReference, record_attestation
from tests.fixtures.landing_case import LandingCase, make_landing_case
from tests.fixtures.review_approvals import grant_step_writes
from tests.fixtures.seat_case import make_seat_case

pytestmark = pytest.mark.unit

MAKER = "fixture-leaf-maker"
TEST_SHA = "a" * 40
IMPL_SHA = "b" * 40
LATER_SHA = "c" * 40


@pytest.fixture
def world(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> LandingCase:
    return make_seat_case(
        make_landing_case(temp_db, sample_project, tmp_path), tmp_path, monkeypatch
    )


@dataclass(frozen=True)
class Views:
    projected: str
    hydrated: bool


class Epic:
    """An epic with leaves, a maker seat that writes their records, and dependency edges."""

    def __init__(self, world: LandingCase, title: str) -> None:
        self.world = world
        self.db = world.db
        self.tasks = LocalTaskManager(self.db)
        self.task = self.tasks.create_task(
            world.project_id,
            title,
            task_type="epic",
            created_in_session_id=world.creator,
        )
        self.maker = world.session("maker", parent=world.creator)
        grant_step_writes(self.db, self.maker, world.project_id, MAKER, ("test", "implementation"))

    def leaf(self, title: str) -> Task:
        return self.tasks.create_task(
            self.world.project_id,
            title,
            parent_task_id=self.task.id,
            category="code",
            created_in_session_id=self.world.creator,
            validation_criteria=f"{title} lands with an approved implementation record.",
        )

    def blocks(self, blocker: Task, blocked: Task) -> None:
        TaskDependencyManager(self.db).add_dependency(blocked.id, blocker.id, "blocks")

    def link(self, task: Task, *shas: str) -> None:
        self.db.execute(
            "UPDATE tasks SET commits = %s WHERE id = %s", (json.dumps(list(shas)), task.id)
        )

    def record(
        self,
        task: Task,
        step: str,
        status: str,
        *,
        sha: str | None = None,
        disposition: str | None = None,
        round_number: int = 1,
    ) -> None:
        record_attestation(
            self.db,
            task_id=task.id,
            session_id=self.maker,
            submission=AttestationSubmission(
                kind=step,
                result=status,
                summary=f"{step} {status}",
                reference=EvidenceReference(scheme="git", value=sha) if sha else None,
                evidence={"reason": disposition, "iteration": round_number},
            ),
        )

    def views(self, blocker: Task, blocked: Task) -> Views:
        row = self.db.fetchone(
            f"SELECT ({projected_task_state_sql('t')}) AS state FROM tasks t WHERE t.id = %s",  # nosec B608
            (blocked.id,),
        )
        assert row is not None
        hydrated = blocker.id in _fetch_active_blocker_map(self.db, [blocked.id]).get(
            blocked.id, set()
        )
        return Views(str(row["state"]), hydrated)


BLOCKED = Views("blocked", True)


async def test_implementation_evidence_does_not_resolve_open_dependencies(
    world: LandingCase,
) -> None:
    epic = Epic(world, "Parallel leaves feed one dependent")
    first, second, dependent = epic.leaf("First"), epic.leaf("Second"), epic.leaf("Dependent")
    epic.blocks(first, dependent)
    epic.blocks(second, dependent)

    # Test commits are registered commits too, but they never finish a leaf.
    epic.link(first, TEST_SHA)
    epic.record(first, "test", "approved", sha=TEST_SHA)
    assert epic.views(first, dependent) == BLOCKED

    epic.link(first, TEST_SHA, IMPL_SHA)
    epic.record(first, "implementation", "approved", sha=IMPL_SHA)
    # Evidence does not close a dependency; only the task lifecycle resolves it.
    assert epic.views(first, dependent) == Views("blocked", True)
    assert epic.views(second, dependent) == BLOCKED

    epic.link(second, IMPL_SHA)
    epic.record(second, "implementation", "approved", sha=IMPL_SHA)
    assert epic.views(second, dependent) == Views("blocked", True)

    # New candidate evidence also leaves the dependency unresolved.
    epic.link(first, TEST_SHA, IMPL_SHA, LATER_SHA)
    assert epic.views(first, dependent) == BLOCKED

    # A lifecycle-closed dependency resolves in both projections, regardless of records.
    epic.db.execute(
        "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = %s", (first.id,)
    )
    assert epic.views(first, dependent) == Views("blocked", False)
    epic.db.execute(
        "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = %s", (second.id,)
    )
    assert epic.views(second, dependent) == Views("open", False)


async def test_predicate_parity_across_epics(world: LandingCase) -> None:
    first = Epic(world, "First epic")
    blocker, blocked = first.leaf("Blocker"), first.leaf("Blocked")
    first.blocks(blocker, blocked)
    first.link(blocker, IMPL_SHA)
    first.record(blocker, "implementation", "approved", sha=IMPL_SHA)
    # Evidence does not close the blocker.
    assert first.views(blocker, blocked) == Views("blocked", True)

    second = Epic(world, "Second epic")
    inside = second.leaf("Inside")
    second.link(inside, IMPL_SHA)
    second.record(inside, "implementation", "approved", sha=IMPL_SHA)
    # Blocking across epics follows the same predicate.
    second.blocks(inside, blocked)
    assert second.views(inside, blocked) == Views("blocked", True)
    across = second.leaf("Depends on another epic")
    second.blocks(blocker, across)
    assert second.views(blocker, across) == Views("blocked", True)

    dependent = second.leaf("Dependent inside")
    second.blocks(inside, dependent)
    assert second.views(inside, dependent) == Views("blocked", True)


async def test_no_work_and_superseded_blockers(world: LandingCase) -> None:
    epic = Epic(world, "No-work and superseded leaves")
    moot, docs = epic.leaf("Found moot"), epic.leaf("Docs after moot")
    superseded, dependent = epic.leaf("Approved then rejected"), epic.leaf("Waits on it")
    epic.blocks(moot, docs)
    epic.blocks(superseded, dependent)

    epic.record(moot, "implementation", "approved", disposition="moot")
    assert epic.views(moot, docs) == Views("blocked", True)

    epic.link(superseded, IMPL_SHA)
    epic.record(superseded, "implementation", "approved", sha=IMPL_SHA)
    assert epic.views(superseded, dependent) == Views("blocked", True)
    # Conflicting results at the same candidate also leave the dependency unresolved.
    epic.record(superseded, "implementation", "rejected", sha=IMPL_SHA, round_number=2)
    assert epic.views(superseded, dependent) == BLOCKED


@pytest.mark.parametrize("field", ["created_at", "sequence"])
async def test_malformed_implementation_row_never_finishes_a_blocker(
    world: LandingCase, field: str
) -> None:
    """Dependency projections do not interpret even a malformed evidence row."""
    epic = Epic(world, "Malformed implementation row")
    blocker, dependent = epic.leaf("Blocker"), epic.leaf("Waits on it")
    epic.blocks(blocker, dependent)
    epic.link(blocker, IMPL_SHA)
    body: dict[str, Any] = {
        "kind": "implementation",
        "result": "approved",
        "reference": {"scheme": "git", "value": IMPL_SHA},
        "sequence": 1,
        "agent_definition": MAKER,
        "session_id": epic.maker,
    }
    body[field] = "not-an-integer"
    epic.db.execute(
        "INSERT INTO task_comments (id, task_id, author, author_type, body) "
        "VALUES (%s, %s, %s, 'task_attestation', %s)",
        (str(uuid4()), blocker.id, epic.maker, json.dumps(body)),
    )

    active = _fetch_active_blocker_map(epic.db, [dependent.id])
    assert blocker.id in active.get(dependent.id, set())
