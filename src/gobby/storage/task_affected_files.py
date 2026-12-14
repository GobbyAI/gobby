"""Task affected files storage manager.

Tracks which files each task is expected to touch, enabling file-based
dependency analysis and contention detection between concurrent tasks.
"""

import logging
from collections import defaultdict
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from typing import Any, Literal

import psycopg

from gobby.storage.hub.protocol import HubDatabase
from gobby.utils.datetime import normalize_datetime_model

logger = logging.getLogger(__name__)

AnnotationSource = Literal["expansion", "hypothesis", "manual", "observed"]


@normalize_datetime_model(required=("created_at",))
@dataclass
class TaskAffectedFile:
    id: int
    task_id: str
    file_path: str
    annotation_source: AnnotationSource
    created_at: datetime

    @classmethod
    def from_row(cls, row: Mapping[str, Any]) -> "TaskAffectedFile":
        return cls(
            id=row["id"],
            task_id=row["task_id"],
            file_path=row["file_path"],
            annotation_source=row["annotation_source"],
            created_at=row["created_at"],
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "task_id": self.task_id,
            "file_path": self.file_path,
            "annotation_source": self.annotation_source,
            "created_at": self.created_at,
        }


class TaskAffectedFileManager:
    def __init__(self, db: HubDatabase):
        self.db = db

    def set_files(
        self,
        task_id: str,
        files: list[str],
        source: AnnotationSource = "expansion",
    ) -> list[TaskAffectedFile]:
        """Bulk set affected files for a task.

        Replaces all existing files for the given source with the new list.
        Files from other sources are preserved.
        """
        with self.db.transaction() as conn:
            conn.execute(
                "DELETE FROM task_affected_files WHERE task_id = %s AND annotation_source = %s",
                (task_id, source),
            )
            results = []
            for file_path in files:
                row = conn.execute(
                    """
                    INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                    VALUES (%s, %s, %s)
                    ON CONFLICT (task_id, file_path) DO NOTHING
                    RETURNING id, task_id, file_path, annotation_source, created_at
                    """,
                    (task_id, file_path, source),
                ).fetchone()
                if row is not None:
                    results.append(TaskAffectedFile.from_row(row))
                else:
                    logger.debug("File %s already tracked for task %s", file_path, task_id)
            return results

    def replace_declared_files(
        self,
        task_id: str,
        files: list[str],
    ) -> list[TaskAffectedFile]:
        """Replace prospective scope with manual declarations, preserving observed evidence."""
        with self.db.transaction() as conn:
            # Serialize concurrent replacements on the task row so one batch's delete
            # cannot interleave with another's inserts.
            conn.execute("SELECT id FROM tasks WHERE id = %s FOR UPDATE", (task_id,))
            conn.execute(
                """
                DELETE FROM task_affected_files
                WHERE task_id = %s AND annotation_source IN (%s, %s, %s)
                """,
                (task_id, "manual", "expansion", "hypothesis"),
            )
            results = []
            for file_path in dict.fromkeys(files):
                row = conn.execute(
                    """
                    INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                    VALUES (%s, %s, %s)
                    ON CONFLICT (task_id, file_path) DO UPDATE
                    SET annotation_source = EXCLUDED.annotation_source
                    RETURNING id, task_id, file_path, annotation_source, created_at
                    """,
                    (task_id, file_path, "manual"),
                ).fetchone()
                if row is not None:
                    results.append(TaskAffectedFile.from_row(row))
            return results

    def get_files(self, task_id: str) -> list[TaskAffectedFile]:
        """Get all affected files for a task."""
        rows = self.db.fetchall(
            "SELECT * FROM task_affected_files WHERE task_id = %s ORDER BY file_path",
            (task_id,),
        )
        return [TaskAffectedFile.from_row(row) for row in rows]

    def add_file(
        self,
        task_id: str,
        file_path: str,
        source: AnnotationSource = "manual",
    ) -> TaskAffectedFile | None:
        """Add a single affected file to a task.

        Returns None if the file is already tracked.
        """
        try:
            with self.db.transaction() as conn:
                row = conn.execute(
                    """
                    INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                    VALUES (%s, %s, %s)
                    RETURNING id, task_id, file_path, annotation_source, created_at
                    """,
                    (task_id, file_path, source),
                ).fetchone()
                return TaskAffectedFile.from_row(row) if row is not None else None
        except psycopg.IntegrityError:
            logger.debug("File %s already tracked for task %s", file_path, task_id)
            return None

    def remove_file(self, task_id: str, file_path: str) -> bool:
        """Remove a single affected file from a task."""
        with self.db.transaction() as conn:
            cursor = conn.execute(
                "DELETE FROM task_affected_files WHERE task_id = %s AND file_path = %s",
                (task_id, file_path),
            )
            deleted: bool = cursor.rowcount > 0
            return deleted

    def find_overlapping_tasks(self, task_ids: list[str]) -> dict[tuple[str, str], list[str]]:
        """Find tasks that share affected files.

        Args:
            task_ids: List of task IDs to check for overlaps.

        Returns:
            Dict mapping (task_a, task_b) pairs to lists of shared file paths.
            Only pairs with at least one shared file are included.
            Pairs are ordered so task_a < task_b lexicographically.
        """
        if len(task_ids) < 2:
            return {}

        placeholders = ",".join("%s" for _ in task_ids)
        rows = self.db.fetchall(
            f"SELECT task_id, file_path FROM task_affected_files "
            f"WHERE task_id IN ({placeholders}) ORDER BY file_path",
            tuple(task_ids),
        )

        # Build file -> tasks index
        file_tasks: dict[str, list[str]] = defaultdict(list)
        for row in rows:
            file_tasks[row["file_path"]].append(row["task_id"])

        # Find overlapping pairs
        overlaps: dict[tuple[str, str], list[str]] = defaultdict(list)
        for file_path, tasks in file_tasks.items():
            if len(tasks) < 2:
                continue
            unique_tasks = sorted(set(tasks))
            for i in range(len(unique_tasks)):
                for j in range(i + 1, len(unique_tasks)):
                    pair = (unique_tasks[i], unique_tasks[j])
                    overlaps[pair].append(file_path)

        return dict(overlaps)

    def get_tasks_for_file(self, file_path: str) -> list[TaskAffectedFile]:
        """Reverse lookup: get all tasks that affect a given file."""
        rows = self.db.fetchall(
            "SELECT * FROM task_affected_files WHERE file_path = %s ORDER BY task_id",
            (file_path,),
        )
        return [TaskAffectedFile.from_row(row) for row in rows]
