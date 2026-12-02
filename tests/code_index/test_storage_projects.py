"""Hub-row adoption and the purge guard for graph namespaces the hub does not know."""

from __future__ import annotations

import json
import uuid
from pathlib import Path
from typing import TypedDict, cast
from unittest.mock import patch

import pytest

from gobby.code_index.models import IndexedFile, IndexedProject, IndexWriteMode
from gobby.code_index.storage import CodeIndexStorage
from gobby.utils.machine_id import require_machine_id
from tests.fixtures.postgres import TEST_USER_ID

pytestmark = pytest.mark.unit

_REMOTE_MACHINE_ID = "eeeeeeee-eeee-4eee-8eee-000000000026"


def _hub_row_ids(storage: CodeIndexStorage, ids: list[str]) -> set[str]:
    rows = storage.db.fetchall(
        "SELECT id::text AS id FROM code_indexed_projects WHERE id = ANY(%s::uuid[])",
        (ids,),
    )
    return {str(row["id"]) for row in rows}


def _insert_registry_project(storage: CodeIndexStorage, project_id: str, *, deleted: bool) -> None:
    storage.db.execute(
        "INSERT INTO projects (id, name, created_at, deleted_at)"
        " VALUES (%s, %s, NOW(), CASE WHEN %s THEN NOW() END)",
        (project_id, f"registry-{project_id}", deleted),
    )


def _select_on_remote_machine(storage: CodeIndexStorage, project_id: str) -> None:
    storage.db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)"
        " ON CONFLICT (id) DO NOTHING",
        (_REMOTE_MACHINE_ID, "test-0026", TEST_USER_ID),
    )
    with patch("gobby.utils.machine_id.get_machine_id", return_value=_REMOTE_MACHINE_ID):
        storage.upsert_project_stats(
            IndexedProject(id=project_id, root_path="/remote/worktree"),
            mode=IndexWriteMode.OVERLAY,
        )


class OrphanCase(TypedDict):
    name: str
    selected: bool
    registered: bool
    orphaned: bool


_ORPHAN_CASES = cast(
    list[OrphanCase],
    json.loads(
        (
            Path(__file__).resolve().parents[1] / "fixtures" / "code_index_orphan_cases.json"
        ).read_text(encoding="utf-8")
    ),
)


@pytest.mark.parametrize("case", _ORPHAN_CASES, ids=[case["name"] for case in _ORPHAN_CASES])
def test_orphan_listing_and_purge_agree_with_clear_cases(
    code_storage: CodeIndexStorage, case: OrphanCase
) -> None:
    _insert_registry_project(code_storage, str(uuid.uuid4()), deleted=False)
    project_id = str(uuid.uuid4())
    assert code_storage.adopt_unknown_graph_projects([project_id]) == [project_id]
    assert project_id in code_storage.list_orphaned_index_projects()
    if case["selected"]:
        _select_on_remote_machine(code_storage, project_id)
    if case["registered"]:
        _insert_registry_project(code_storage, project_id, deleted=False)

    assert (project_id in code_storage.list_orphaned_index_projects()) is case["orphaned"]
    assert code_storage.purge_index_project(project_id)["projects"] == int(case["orphaned"])
    assert bool(_hub_row_ids(code_storage, [project_id])) is not case["orphaned"]


def test_adopt_needs_a_registry_row_beyond_the_system_projects(
    code_storage: CodeIndexStorage,
) -> None:
    project_id = str(uuid.uuid4())
    assert code_storage.adopt_unknown_graph_projects([project_id]) == []
    _insert_registry_project(code_storage, str(uuid.uuid4()), deleted=True)
    assert code_storage.adopt_unknown_graph_projects([project_id]) == [project_id]


def test_adopt_skips_known_ids(code_storage: CodeIndexStorage) -> None:
    """Only an id no hub, state or registry row knows is adopted; everything else is left."""
    unknown_id = str(uuid.uuid4())
    live_registry_id = str(uuid.uuid4())
    deleted_registry_id = str(uuid.uuid4())
    local_selected_id = str(uuid.uuid4())
    remote_selected_id = str(uuid.uuid4())
    hub_only_id = str(uuid.uuid4())
    _insert_registry_project(code_storage, live_registry_id, deleted=False)
    _insert_registry_project(code_storage, deleted_registry_id, deleted=True)
    code_storage.upsert_project_stats(
        IndexedProject(id=local_selected_id, root_path="/local/worktree"),
        mode=IndexWriteMode.OVERLAY,
    )
    _select_on_remote_machine(code_storage, remote_selected_id)
    code_storage.db.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (hub_only_id,))
    known_ids = [
        live_registry_id,
        deleted_registry_id,
        local_selected_id,
        remote_selected_id,
        hub_only_id,
    ]

    adopted = code_storage.adopt_unknown_graph_projects(
        [unknown_id, *known_ids, "not-a-uuid", unknown_id]
    )

    assert adopted == [unknown_id], "exactly the id the hub does not know is adopted, once"
    assert _hub_row_ids(code_storage, [unknown_id]) == {unknown_id}
    assert set(code_storage.list_orphaned_index_projects()) == {unknown_id, hub_only_id}
    assert _hub_row_ids(code_storage, [live_registry_id, deleted_registry_id]) == set(), (
        "a registry project's graph is left to the registry lifecycle"
    )
    assert code_storage.adopt_unknown_graph_projects([unknown_id]) == [], "adoption is idempotent"


@pytest.mark.parametrize("revival", ["state_row", "registry_row"])
def test_purge_refuses_revived_project(code_storage: CodeIndexStorage, revival: str) -> None:
    """An orphan that came back alive keeps its hub row, content and pins."""
    parent_id = str(uuid.uuid4())
    revived_id = str(uuid.uuid4())
    code_storage.upsert_project_stats(
        IndexedProject(id=parent_id, root_path="/tmp/gobby-revived-parent"),
        mode=IndexWriteMode.OVERLAY,
    )
    code_storage.upsert_file(
        IndexedFile(
            id=IndexedFile.make_id(parent_id, "src/pinned.py", "pinned-hash"),
            project_id=parent_id,
            file_path="src/pinned.py",
            language="python",
            content_hash="pinned-hash",
        ),
        root_path="/tmp/gobby-revived-parent",
        mode=IndexWriteMode.OVERLAY,
    )
    code_storage.upsert_project_stats(
        IndexedProject(id=revived_id, root_path="/tmp/gobby-revived-overlay"),
        mode=IndexWriteMode.OVERLAY,
    )
    code_storage.upsert_file(
        IndexedFile(
            id=IndexedFile.make_id(revived_id, "src/own.py", "own-hash"),
            project_id=revived_id,
            file_path="src/own.py",
            language="python",
            content_hash="own-hash",
        ),
        root_path="/tmp/gobby-revived-overlay",
        mode=IndexWriteMode.OVERLAY,
    )
    code_storage.db.execute(
        """INSERT INTO code_overlay_pins
           (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
           VALUES (%s, %s, %s, %s, %s)""",
        (require_machine_id(), revived_id, "src/pinned.py", parent_id, "pinned-hash"),
    )
    _insert_gap(code_storage, require_machine_id(), revived_id, "src/unpinned.py")
    # The local selector goes, so the sweep lists the id as an orphan; then it comes back
    # alive before the purge runs.
    code_storage.delete_project_index(revived_id)
    assert revived_id in code_storage.list_orphaned_index_projects()
    if revival == "registry_row":
        _insert_registry_project(code_storage, revived_id, deleted=False)
    else:
        _select_on_remote_machine(code_storage, revived_id)

    counts = code_storage.purge_index_project(revived_id)

    assert counts["projects"] == 0, "a project that is selected or registered is not purged"
    assert _hub_row_ids(code_storage, [revived_id]) == {revived_id}
    assert _count(code_storage, _FILES_SQL, revived_id) == 1
    assert _count(code_storage, _PINS_SQL, revived_id) == 1, "a revived overlay keeps its pins"
    assert _count(code_storage, _GAPS_SQL, revived_id) == 1, "a revived overlay keeps its gaps"


def test_purge_deletes_the_overlays_gap_rows_on_every_machine(
    code_storage: CodeIndexStorage,
) -> None:
    """A purged overlay's pin gaps go with its hub row, whichever machine recorded them.

    Gap rows have no foreign key to the overlay's hub row, so nothing cascades to them.
    Another overlay's gaps stay.
    """
    purged_id = str(uuid.uuid4())
    other_id = str(uuid.uuid4())
    with code_storage.db.transaction() as conn:
        for overlay_id in (purged_id, other_id):
            conn.execute("INSERT INTO code_indexed_projects (id) VALUES (%s)", (overlay_id,))
    _insert_gap(code_storage, require_machine_id(), purged_id, "src/unpinned.py")
    _insert_gap(code_storage, _REMOTE_MACHINE_ID, purged_id, "src/unpinned.py")
    _insert_gap(code_storage, require_machine_id(), other_id, "src/unpinned.py")

    counts = code_storage.purge_index_project(purged_id)

    assert counts["projects"] == 1, "an orphan nothing selects or registers is purged"
    assert _hub_row_ids(code_storage, [purged_id]) == set()
    assert _count(code_storage, _GAPS_SQL, other_id) == 1, "another overlay's gaps stay"
    assert _count(code_storage, _GAPS_SQL, purged_id) == 0, (
        "the purged overlay's gap rows are deleted on every machine with its hub row"
    )


_FILES_SQL = "SELECT COUNT(*) AS cnt FROM code_indexed_files WHERE project_id = %s"
_PINS_SQL = "SELECT COUNT(*) AS cnt FROM code_overlay_pins WHERE overlay_project_id = %s"
_GAPS_SQL = "SELECT COUNT(*) AS cnt FROM code_overlay_pin_gaps WHERE overlay_project_id = %s"


def _insert_gap(
    storage: CodeIndexStorage, machine_id: str, overlay_project_id: str, file_path: str
) -> None:
    storage.db.execute(
        """INSERT INTO code_overlay_pin_gaps (machine_id, overlay_project_id, file_path)
           VALUES (%s, %s, %s)""",
        (machine_id, overlay_project_id, file_path),
    )


def _count(storage: CodeIndexStorage, sql: str, project_id: str) -> int:
    row = storage.db.fetchone(sql, (project_id,))
    return int(row["cnt"]) if row else -1
