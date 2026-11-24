"""In-process vectors of Python's communications message and attachment retention.

The retention job is driven by a 24-hour maintenance clock, so no daemon recording reaches it
deterministically. Each vector runs one retention step in-process and holds Python's calls and
result, so a native replay can feed the same inputs to its own job and require the same output.

File shape (``retention_vectors.json``): ``{"vectors": [vector, ...]}`` in ``VECTOR_NAMES`` order.
Each vector has ``name`` (one of ``VECTOR_NAMES``), ``kind`` (``KINDS[name]``), ``source`` (the
existing test it mirrors, ``SOURCES[name]``), ``input`` and ``observed``:

- ``loop``: ``gobby.runner_maintenance.cleanup_comms_messages_loop`` runs against the scripted
  boundaries of ``tests/communications/test_communications_maintenance.py``: a ``run_db`` that
  answers for the message store and the mailbox store, a scripted attachment manager and a
  recording sleep, with no startup delay.
  - ``input``: ``retention_days``, ``interval_seconds`` and ``cycles``. Each cycle scripts
    ``messages`` (``{"deleted", "local_paths"}``, or ``{"error"}`` for a raised store error),
    ``mailbox_deleted``, ``paths_deleted`` and ``old_files_deleted``.
  - ``observed``: ``calls``, the ordered boundary calls (``delete_messages_before`` and
    ``delete_delivered_before`` with ``cutoff`` and ``limit``, ``delete_paths`` with ``paths``,
    ``cleanup_old`` with ``days`` and ``limit``, ``sleep`` with ``seconds``); ``logs``, the
    ``gobby.runner_maintenance`` records as ``{"level", "message"}``; and ``cutoff_age_days``,
    the age of each distinct cutoff in whole days. Each distinct cutoff is written as
    ``CUTOFF_TOKEN`` with its ordinal, so no wall clock enters a vector.
- ``store``: ``LocalCommunicationsStore.delete_messages_before`` runs on the isolated test hub,
  machine-scoped to ``LOCAL_MACHINE_ID``, over seeded rows it removes again before returning.
  - ``input``: ``cutoff``, ``limit`` and ``messages``. Each message has ``label``, ``direction``,
    ``created_at`` and ``attachments``; each attachment has ``label``, ``machine`` (``local`` or
    ``remote``) and ``local_path`` (relative to the vector's workdir, or null).
  - ``observed``: ``deleted_count``, ``local_paths`` (relative to the workdir),
    ``remaining_messages`` and ``remaining_attachments`` (labels, sorted).
- ``files``: ``AttachmentManager.delete_paths`` or ``AttachmentManager.cleanup_old`` runs on a
  storage directory inside the vector's workdir.
  - ``input``: ``op``, ``files`` (each ``{"path", "age_days"}``, relative to the workdir), and
    ``paths`` for ``delete_paths`` or ``days`` and ``limit`` for ``cleanup_old``.
  - ``observed``: ``removed`` and ``remaining_files`` (relative to the workdir, sorted).

Every path in a vector is relative to the vector's workdir, and no step reads or writes outside
it: the loop's attachment manager is scripted, and the file steps get their storage directory
explicitly, never the default under the user's home.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.storage.hub.protocol import HubDatabase

VECTORS_PATH = Path(__file__).resolve().parent / "retention_vectors.json"
CUTOFF_TOKEN = "@CUTOFF:{}@"
LOCAL_MACHINE_ID = "cccccccc-cccc-4ccc-8ccc-000000000001"
REMOTE_MACHINE_ID = "cccccccc-cccc-4ccc-8ccc-000000000002"
STORAGE_DIR = "storage"

_MAINTENANCE_TESTS = "tests/communications/test_communications_maintenance.py"
_CLEANUP_TESTS = "tests/communications/test_cleanup.py"
_ATTACHMENT_TESTS = "tests/communications/test_communications_attachments.py"

# Each retention vector, the kind of step it runs and the existing test it mirrors.
SOURCES: dict[str, str] = {
    "cleanup_loop_runs_each_retention_step_once_per_cycle": (
        f"{_MAINTENANCE_TESTS}::test_cleanup_comms_messages_loop"
    ),
    "cleanup_loop_store_error_is_logged_and_the_next_cycle_runs": (
        f"{_CLEANUP_TESTS}::test_cleanup_handles_db_error_gracefully"
    ),
    "message_delete_returns_the_local_attachment_paths": (
        f"{_ATTACHMENT_TESTS}::test_attachment_cascade_on_message_delete"
    ),
    "message_delete_returns_only_managed_attachment_paths": (
        f"{_ATTACHMENT_TESTS}::test_message_cleanup_returns_only_managed_attachment_paths"
    ),
    "message_delete_keeps_messages_with_another_machines_attachment": (
        f"{_ATTACHMENT_TESTS}::test_attachment_crud_and_message_cleanup_are_machine_scoped"
    ),
    "delete_paths_only_unlinks_files_in_the_storage_directory": (
        f"{_ATTACHMENT_TESTS}::test_delete_paths_only_unlinks_files_in_storage_directory"
    ),
    "cleanup_old_removes_files_older_than_the_retention_days": (
        f"{_ATTACHMENT_TESTS}::test_cleanup_old"
    ),
}
KINDS: dict[str, str] = {
    "cleanup_loop_runs_each_retention_step_once_per_cycle": "loop",
    "cleanup_loop_store_error_is_logged_and_the_next_cycle_runs": "loop",
    "message_delete_returns_the_local_attachment_paths": "store",
    "message_delete_returns_only_managed_attachment_paths": "store",
    "message_delete_keeps_messages_with_another_machines_attachment": "store",
    "delete_paths_only_unlinks_files_in_the_storage_directory": "files",
    "cleanup_old_removes_files_older_than_the_retention_days": "files",
}
VECTOR_NAMES: tuple[str, ...] = tuple(SOURCES)


def load_vectors(path: Path = VECTORS_PATH) -> list[dict[str, Any]]:
    """The vectors in the committed file, in file order."""
    return []


async def run_vector(
    kind: str,
    vector_input: Mapping[str, Any],
    workdir: Path,
    db: HubDatabase | None = None,
) -> dict[str, Any]:
    """Run one retention step of ``kind`` against ``vector_input`` and return its ``observed``.

    ``workdir`` holds every file the step touches; ``db`` is the isolated test hub, which only a
    ``store`` step reads.
    """
    return {}


async def record_vectors(workdir: Path, db: HubDatabase) -> dict[str, Any]:
    """Record every vector in ``VECTOR_NAMES`` order under ``workdir`` and return the file body."""
    return {"vectors": []}


def write_vectors(
    path: Path = VECTORS_PATH, *, db: HubDatabase, scratch_root: Path | None = None
) -> None:
    """Record the vectors and write them at ``path`` through the one writer.

    ``path`` must be the committed path, or lie under ``scratch_root`` outside the checkout. The
    writer's target, secret and shape refusals raise WriteRefusedError and write nothing.
    """
