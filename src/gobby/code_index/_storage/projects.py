"""Project stats and project-wide delete helpers."""

from __future__ import annotations

import logging
import uuid
from collections.abc import Sequence
from typing import cast

from gobby.code_index.models import IndexedProject, IndexWriteMode
from gobby.storage.hub.protocol import HubDatabase, Transaction
from gobby.storage.projects import CHECKOUT_FREE_PROJECT_IDS
from gobby.utils.machine_id import require_machine_id

logger = logging.getLogger(__name__)

_ORPHAN_PROJECT_PREDICATE = """NOT EXISTS (
    SELECT 1 FROM code_indexed_project_states s WHERE s.project_id = p.id
)
AND NOT EXISTS (SELECT 1 FROM projects r WHERE r.id = p.id)"""


class CodeIndexProjectStorageMixin:
    """Storage methods for project-level index state."""

    db: HubDatabase

    def upsert_project_stats(
        self,
        project: IndexedProject,
        *,
        mode: IndexWriteMode,
    ) -> None:
        """Insert shared project identity and this machine's local state."""
        machine_id = require_machine_id()
        with self.db.transaction() as conn:
            if mode is IndexWriteMode.PRIMARY:
                checkout = conn.execute(
                    """SELECT 1 FROM project_checkouts
                       WHERE machine_id = %s AND project_id = %s AND root_path = %s
                       FOR SHARE""",
                    (machine_id, project.id, project.root_path),
                ).fetchone()
                if checkout is None:
                    raise ValueError(f"primary index checkout mismatch for project {project.id}")
            conn.execute(
                """INSERT INTO code_indexed_projects (id) VALUES (%s)
                ON CONFLICT(id) DO UPDATE SET updated_at=CURRENT_TIMESTAMP
                """,
                (project.id,),
            )
            conn.execute(
                """INSERT INTO code_indexed_project_states (
                    machine_id, project_id, root_path, total_files, total_symbols,
                    last_indexed_at, index_duration_ms
                ) VALUES (%s, %s, %s, %s, %s, %s, %s)
                ON CONFLICT(machine_id, project_id) DO UPDATE SET
                    root_path=excluded.root_path,
                    total_files=excluded.total_files,
                    total_symbols=excluded.total_symbols,
                    last_indexed_at=excluded.last_indexed_at,
                    index_duration_ms=excluded.index_duration_ms,
                    updated_at=CURRENT_TIMESTAMP
                """,
                (
                    machine_id,
                    project.id,
                    project.root_path,
                    project.total_files,
                    project.total_symbols,
                    project.last_indexed_at or None,
                    project.index_duration_ms,
                ),
            )

    def get_project_stats(self, project_id: str) -> IndexedProject | None:
        """Get this machine's project statistics."""
        row = self.db.fetchone(
            """SELECT project_id AS id, root_path, total_files, total_symbols,
                      last_indexed_at, index_duration_ms
               FROM code_indexed_project_states
               WHERE machine_id = %s AND project_id = %s""",
            (require_machine_id(), project_id),
        )
        return IndexedProject.from_row(row) if row else None

    def list_indexed_projects(self) -> list[IndexedProject]:
        """List projects indexed on this machine."""
        rows = self.db.fetchall(
            """SELECT project_id AS id, root_path, total_files, total_symbols,
                      last_indexed_at, index_duration_ms
               FROM code_indexed_project_states
               WHERE machine_id = %s
               ORDER BY last_indexed_at DESC""",
            (require_machine_id(),),
        )
        return [IndexedProject.from_row(r) for r in rows]

    def graph_listing_maintenance_targets(self, active_local_ids: Sequence[str]) -> list[str]:
        """List possible rootless launch targets outside the active local project loop."""
        rows = self.db.fetchall(
            """SELECT id::text AS id FROM (
                   SELECT id FROM code_indexed_projects
                   UNION
                   SELECT id FROM projects WHERE deleted_at IS NOT NULL
               ) AS targets
               WHERE id <> ALL(%s::uuid[])
               ORDER BY id""",
            (list(active_local_ids),),
        )
        return [str(row["id"]) for row in rows]

    def get_registry_project(self, project_id: str) -> tuple[bool, bool]:
        """Return (exists, deleted) for the hub projects row."""
        row = self.db.fetchone(
            "SELECT deleted_at FROM projects WHERE id = %s",
            (project_id,),
        )
        if row is None:
            return False, False
        return True, row["deleted_at"] is not None

    def delete_project_index(self, project_id: str) -> dict[str, int]:
        """Delete this machine's project selector while retaining shared content."""
        counts = {
            "symbols": 0,
            "files": 0,
            "imports": 0,
            "calls": 0,
            "content_chunks": 0,
            "projects": 0,
        }

        def _write(conn: Transaction) -> None:
            cursor = conn.execute(
                """DELETE FROM code_indexed_project_states
                   WHERE machine_id = %s AND project_id = %s""",
                (require_machine_id(), project_id),
            )
            counts["projects"] = cursor.rowcount

        with self.db.transaction() as conn:
            _write(conn)
        return counts

    def list_orphaned_index_projects(self) -> list[str]:
        """Indexed project ids with no machine selector anywhere and no registry row.

        Path-derived overlay and clone identities never get a ``projects`` row, so
        once their last selector is gone nothing references the shared content; the
        maintenance sweep purges them. Registry-backed projects stay with the
        registry lifecycle even when unselected.
        """
        rows = self.db.fetchall(
            f"""SELECT p.id::text AS id
               FROM code_indexed_projects p
               WHERE {_ORPHAN_PROJECT_PREDICATE}
               ORDER BY p.updated_at, p.id""",
        )
        return [str(row["id"]) for row in rows]

    def adopt_unknown_graph_projects(self, project_ids: Sequence[str]) -> list[str]:
        """Give graph project ids no hub, state or registry row knows a hub row of their own.

        An adopted row is an orphan, so the maintenance sweep can clear its graph namespace
        under a maintenance grant and then purge it. Returns the ids adopted.

        One graph store serves one hub; two hubs sharing one graph store is not a supported
        topology, so every namespace in the graph belongs to this hub. A registry holding no
        project row beyond the seeded system projects still adopts nothing: that is a hub whose
        database was just recreated, and its graph namespaces are not yet known to be orphans.
        """
        candidates: list[str] = []
        for project_id in project_ids:
            try:
                canonical = str(uuid.UUID(project_id))
            except ValueError:
                canonical = None
            # A non-canonical spelling would be cleared under its canonical id, miss the
            # graph's own nodes, and come back on the next listing.
            if canonical != project_id:
                logger.warning(
                    "Skipping graph project id that is not a canonical UUID: %r", project_id
                )
                continue
            if project_id not in candidates:
                candidates.append(project_id)
        if not candidates:
            return []
        with self.db.transaction() as conn:
            rows = conn.execute(
                """INSERT INTO code_indexed_projects (id)
                   SELECT x FROM unnest(%s::uuid[]) AS x
                   WHERE EXISTS (SELECT 1 FROM projects p WHERE p.id <> ALL(%s::uuid[]))
                     AND NOT EXISTS (SELECT 1 FROM projects r WHERE r.id = x)
                     AND NOT EXISTS (
                         SELECT 1 FROM code_indexed_project_states s WHERE s.project_id = x
                     )
                   ON CONFLICT (id) DO NOTHING
                   RETURNING id::text AS id""",
                (candidates, list(CHECKOUT_FREE_PROJECT_IDS)),
            ).fetchall()
        return [str(row["id"]) for row in rows]

    def purge_index_project(self, project_id: str) -> dict[str, int]:
        """Delete a shared indexed project row; the FK chain cascades its content.

        Refuses (``projects == 0``, nothing deleted) when the id has come back alive: a
        machine selects it again, or a registry row now owns it. Its overlay pins and pin
        gaps go in the same transaction as the row, on every machine and only when the row
        was deleted: neither table has a foreign key to it, and pins left behind keep the
        parent's pinned versions referenced.
        """
        counted = {
            "files": "SELECT COUNT(*) AS cnt FROM code_indexed_files WHERE project_id = %s",
            "symbols": "SELECT COUNT(*) AS cnt FROM code_symbols WHERE project_id = %s",
            "calls": "SELECT COUNT(*) AS cnt FROM code_calls WHERE project_id = %s",
            "content_chunks": (
                "SELECT COUNT(*) AS cnt FROM code_content_chunks WHERE project_id = %s"
            ),
            "imports": "SELECT COUNT(*) AS cnt FROM code_imports WHERE project_id = %s",
        }
        counts = dict.fromkeys(counted, 0)
        counts["pins"] = 0
        counts["pin_gaps"] = 0
        counts["projects"] = 0

        def _write(conn: Transaction) -> None:
            for key, sql in counted.items():
                row = conn.execute(sql, (project_id,)).fetchone()
                counts[key] = int(row["cnt"]) if row else 0
            cursor = conn.execute(
                f"""DELETE FROM code_indexed_projects p
                   WHERE p.id = %s
                     AND {_ORPHAN_PROJECT_PREDICATE}""",
                (project_id,),
            )
            counts["projects"] = cursor.rowcount
            if counts["projects"] == 0:
                for key in counted:
                    counts[key] = 0
                return
            pins = conn.execute(
                "DELETE FROM code_overlay_pins WHERE overlay_project_id = %s",
                (project_id,),
            )
            counts["pins"] = pins.rowcount
            gaps = conn.execute(
                "DELETE FROM code_overlay_pin_gaps WHERE overlay_project_id = %s",
                (project_id,),
            )
            counts["pin_gaps"] = gaps.rowcount

        with self.db.transaction() as conn:
            _write(conn)
        return counts

    def count_symbols(self, project_id: str) -> int:
        """Count total symbols for a project."""
        row = self.db.fetchone(
            """SELECT COUNT(*) AS cnt
               FROM code_symbols s
               JOIN code_indexed_file_states fs
                 ON fs.project_id = s.project_id
                AND fs.file_path = s.file_path
                AND fs.content_hash = s.file_content_hash
               WHERE fs.machine_id = %s AND fs.project_id = %s""",
            (require_machine_id(), project_id),
        )
        return cast(int, row["cnt"]) if row else 0

    def count_files(self, project_id: str) -> int:
        """Count total indexed files for a project."""
        row = self.db.fetchone(
            """SELECT COUNT(*) AS cnt FROM code_indexed_file_states
               WHERE machine_id = %s AND project_id = %s""",
            (require_machine_id(), project_id),
        )
        return cast(int, row["cnt"]) if row else 0
