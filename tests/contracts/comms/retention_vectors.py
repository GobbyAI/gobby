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
  - ``observed``: ``deleted_count``, ``local_paths`` (relative to the workdir, sorted),
    ``remaining_messages`` and ``remaining_attachments`` (labels, sorted).
- ``files``: ``AttachmentManager.delete_paths`` or ``AttachmentManager.cleanup_old`` runs on a
  storage directory inside the vector's workdir.
  - ``input``: ``op``, ``files`` (each ``{"path", "age_days"}``, relative to the workdir), and
    ``paths`` for ``delete_paths`` or ``days`` and ``limit`` for ``cleanup_old``.
  - ``observed``: ``removed`` and ``remaining_files`` (relative to the workdir, sorted).

Every path in a vector is relative to the vector's workdir, and no step reads or writes outside
it: the loop's attachment manager is scripted, and the file steps get their storage directory
explicitly, never the default under the user's home.

The ``store`` vectors need the isolated test hub, so the committed file is recorded by the gated
test ``test_record_retention_vectors`` in ``test_retention_vectors.py``
(``GOBBY_RECORD_RETENTION_VECTORS=1``), which writes it through ``pilot_writer.write_committed``.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import tempfile
import time
from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from unittest.mock import patch

from gobby.communications.attachments import AttachmentManager
from gobby.communications.models import ChannelConfig, CommsAttachment, CommsMessage
from gobby.runner_maintenance import cleanup_comms_messages_loop
from gobby.storage.communications import LocalCommunicationsStore
from gobby.storage.hub.protocol import HubDatabase
from tests.contracts import pilot_writer
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.fixtures.postgres import TEST_USER_ID

VECTORS_PATH = Path(__file__).resolve().parent / "retention_vectors.json"
CUTOFF_TOKEN = "@CUTOFF:{}@"
LOCAL_MACHINE_ID = "cccccccc-cccc-4ccc-8ccc-000000000001"
REMOTE_MACHINE_ID = "cccccccc-cccc-4ccc-8ccc-000000000002"
STORAGE_DIR = "storage"

_MAINTENANCE_TESTS = "tests/communications/test_communications_maintenance.py"
_CLEANUP_TESTS = "tests/communications/test_cleanup.py"
_ATTACHMENT_TESTS = "tests/communications/test_communications_attachments.py"
_LOGGER = "gobby.runner_maintenance"
_PROJECT_ID = "00000000-0000-0000-0000-000000000000"
_CHANNEL_NAME = "retention-vector"
_SEEDED_AT = datetime(2024, 1, 1, tzinfo=UTC)
_DAY_SECONDS = 86400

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


def _message(
    label: str, direction: str, attachments: list[tuple[str, str, str | None]]
) -> dict[str, Any]:
    """A seeded message from 2024, each attachment as ``(label, machine, local_path)``."""
    return {
        "label": label,
        "direction": direction,
        "created_at": _SEEDED_AT.isoformat(),
        "attachments": [
            {"label": name, "machine": machine, "local_path": path}
            for name, machine, path in attachments
        ],
    }


def _cycle(
    messages: Mapping[str, Any], mailbox: int = 0, paths: int = 0, old: int = 0
) -> dict[str, Any]:
    return {
        "messages": dict(messages),
        "mailbox_deleted": mailbox,
        "paths_deleted": paths,
        "old_files_deleted": old,
    }


_STORE_CUTOFF = "2025-01-01T00:00:00+00:00"
VECTOR_INPUTS: dict[str, dict[str, Any]] = {
    "cleanup_loop_runs_each_retention_step_once_per_cycle": {
        "retention_days": 30,
        "interval_seconds": 123,
        "cycles": [
            _cycle(
                {"deleted": 5, "local_paths": ["storage/first.txt", "storage/second.txt"]},
                mailbox=3,
                paths=2,
                old=4,
            )
        ],
    },
    "cleanup_loop_store_error_is_logged_and_the_next_cycle_runs": {
        "retention_days": 30,
        "interval_seconds": _DAY_SECONDS,
        "cycles": [_cycle({"error": "DB locked"}), _cycle({"deleted": 3, "local_paths": []})],
    },
    "message_delete_returns_the_local_attachment_paths": {
        "cutoff": _STORE_CUTOFF,
        "limit": 500,
        "messages": [
            _message("outbound", "outbound", [("cascade", "local", "storage/cascade.txt")])
        ],
    },
    "message_delete_returns_only_managed_attachment_paths": {
        "cutoff": _STORE_CUTOFF,
        "limit": 500,
        "messages": [
            _message("outbound", "outbound", [("caller-owned", "local", None)]),
            _message("inbound", "inbound", [("managed", "local", "storage/inbound.txt")]),
        ],
    },
    "message_delete_keeps_messages_with_another_machines_attachment": {
        "cutoff": _STORE_CUTOFF,
        "limit": 500,
        "messages": [
            _message(
                "outbound",
                "outbound",
                [
                    ("local", "local", "storage/local.txt"),
                    ("remote", "remote", "storage/remote.txt"),
                ],
            )
        ],
    },
    "delete_paths_only_unlinks_files_in_the_storage_directory": {
        "op": "delete_paths",
        "files": [
            {"path": "storage/stored.txt", "age_days": 0},
            {"path": "outside/outside.txt", "age_days": 0},
        ],
        "paths": ["storage/stored.txt", "outside/outside.txt"],
    },
    "cleanup_old_removes_files_older_than_the_retention_days": {
        "op": "cleanup_old",
        "files": [
            {"path": "storage/old_file.txt", "age_days": 60},
            {"path": "storage/new_file.txt", "age_days": 0},
        ],
        "days": 30,
        "limit": 500,
    },
}


def load_vectors(path: Path = VECTORS_PATH) -> list[dict[str, Any]]:
    """The vectors in the committed file, in file order."""
    body = json.loads(path.read_text(encoding="utf-8"))
    vectors: list[dict[str, Any]] = body["vectors"]
    return vectors


class _LoopScript:
    """The loop's scripted boundaries: one script entry per cycle, every call recorded."""

    def __init__(self, vector_input: Mapping[str, Any]) -> None:
        self.cycles: list[Mapping[str, Any]] = list(vector_input["cycles"])
        self.index = -1
        self.calls: list[dict[str, Any]] = []
        self.cutoffs: list[datetime] = []
        self.shutdown_checks = 0

    def _cutoff(self, cutoff: datetime) -> str:
        for ordinal, seen in enumerate(self.cutoffs, start=1):
            if seen is cutoff:
                return CUTOFF_TOKEN.format(ordinal)
        self.cutoffs.append(cutoff)
        return CUTOFF_TOKEN.format(len(self.cutoffs))

    def delete_messages_before(self, cutoff: datetime, *, limit: int) -> tuple[int, list[str]]:
        self.index += 1
        self.calls.append(
            {"op": "delete_messages_before", "cutoff": self._cutoff(cutoff), "limit": limit}
        )
        messages = self.cycles[self.index]["messages"]
        if "error" in messages:
            raise RuntimeError(messages["error"])
        return int(messages["deleted"]), list(messages["local_paths"])

    def delete_delivered_before(self, cutoff: datetime, *, limit: int) -> int:
        self.calls.append(
            {"op": "delete_delivered_before", "cutoff": self._cutoff(cutoff), "limit": limit}
        )
        return int(self.cycles[self.index]["mailbox_deleted"])

    def delete_paths(self, paths: list[str]) -> int:
        self.calls.append({"op": "delete_paths", "paths": list(paths)})
        return int(self.cycles[self.index]["paths_deleted"])

    def cleanup_old(self, *, days: int, limit: int) -> int:
        self.calls.append({"op": "cleanup_old", "days": days, "limit": limit})
        return int(self.cycles[self.index]["old_files_deleted"])

    async def sleep(self, seconds: float) -> None:
        self.calls.append({"op": "sleep", "seconds": seconds})

    def is_shutdown_requested(self) -> bool:
        # One check before the first cycle, then one after each cycle's sleep.
        self.shutdown_checks += 1
        return self.shutdown_checks > len(self.cycles)

    def store(self, _db: object) -> _LoopScript:
        return self

    def attachments(self) -> _LoopScript:
        return self


class _LogRecorder(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.INFO)
        self.records: list[dict[str, str]] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append({"level": record.levelname, "message": record.getMessage()})


@contextmanager
def _recorded_logs() -> Iterator[_LogRecorder]:
    logger = logging.getLogger(_LOGGER)
    recorder = _LogRecorder()
    level = logger.level
    logger.addHandler(recorder)
    logger.setLevel(logging.INFO)
    try:
        yield recorder
    finally:
        logger.removeHandler(recorder)
        logger.setLevel(level)


async def _run_loop(vector_input: Mapping[str, Any]) -> dict[str, Any]:
    script = _LoopScript(vector_input)

    async def run_db(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return func(*args, **kwargs)

    with (
        patch("gobby.storage.communications.LocalCommunicationsStore", script.store),
        patch("gobby.storage.inter_session_messages.InterSessionMessageManager", script.store),
        patch("gobby.communications.attachments.AttachmentManager", script.attachments),
        _recorded_logs() as logs,
    ):
        await cleanup_comms_messages_loop(
            object(),
            script.is_shutdown_requested,
            retention_days=int(vector_input["retention_days"]),
            run_db=run_db,
            interval_seconds=int(vector_input["interval_seconds"]),
            startup_delay_seconds=0,
            sleep=script.sleep,
        )
    now = datetime.now(UTC)
    return {
        "calls": script.calls,
        "logs": logs.records,
        "cutoff_age_days": [
            round((now - cutoff).total_seconds() / _DAY_SECONDS) for cutoff in script.cutoffs
        ],
    }


def _relative(path: str, workdir: Path) -> str:
    return Path(path).relative_to(workdir).as_posix()


def _seed_machines(db: HubDatabase) -> None:
    for machine_id in (LOCAL_MACHINE_ID, REMOTE_MACHINE_ID):
        db.execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s) "
            "ON CONFLICT (id) DO NOTHING",
            (machine_id, f"retention-{machine_id[-4:]}", TEST_USER_ID),
        )


def _run_store(vector_input: Mapping[str, Any], workdir: Path, db: HubDatabase) -> dict[str, Any]:
    _seed_machines(db)
    stores = {
        machine: LocalCommunicationsStore(db, project_id=_PROJECT_ID, machine_id=machine_id)
        for machine, machine_id in (("local", LOCAL_MACHINE_ID), ("remote", REMOTE_MACHINE_ID))
    }
    local = stores["local"]
    channel = local.create_channel(
        ChannelConfig(
            id="",
            channel_type="test",
            name=_CHANNEL_NAME,
            enabled=True,
            config_json={},
            created_at=_SEEDED_AT,
            updated_at=_SEEDED_AT,
        )
    )
    messages: dict[str, str] = {}
    attachments: dict[str, str] = {}
    try:
        for seeded in vector_input["messages"]:
            message = local.create_message(
                CommsMessage(
                    id="",
                    channel_id=channel.id,
                    direction=seeded["direction"],
                    content=seeded["label"],
                    content_type="attachment",
                    created_at=datetime.fromisoformat(seeded["created_at"]),
                )
            )
            # Creation time is owned by the database, so the seed backdates the row.
            db.execute(
                "UPDATE comms_messages SET created_at = %s WHERE id = %s",
                (datetime.fromisoformat(seeded["created_at"]), message.id),
            )
            messages[message.id] = seeded["label"]
            for item in seeded["attachments"]:
                path = item["local_path"]
                store = stores[item["machine"]]
                attachment = store.create_attachment(
                    CommsAttachment(
                        id="",
                        message_id=message.id,
                        filename=f"{item['label']}.txt",
                        content_type="text/plain",
                        size_bytes=0,
                        machine_id=store.machine_id,
                        local_path=str(workdir / path) if path is not None else None,
                    )
                )
                attachments[attachment.id] = item["label"]
        deleted, paths = local.delete_messages_before(
            datetime.fromisoformat(vector_input["cutoff"]), limit=int(vector_input["limit"])
        )
        kept_messages = db.fetchall(
            "SELECT id FROM comms_messages WHERE channel_id = %s", (channel.id,)
        )
        kept_attachments = db.fetchall(
            "SELECT id FROM comms_attachments WHERE id = ANY(%s)", (list(attachments),)
        )
    finally:
        local.delete_channel(channel.id)
    return {
        "deleted_count": deleted,
        "local_paths": sorted(_relative(path, workdir) for path in paths),
        "remaining_messages": sorted(messages[str(row["id"])] for row in kept_messages),
        "remaining_attachments": sorted(attachments[str(row["id"])] for row in kept_attachments),
    }


def _run_files(vector_input: Mapping[str, Any], workdir: Path) -> dict[str, Any]:
    now = time.time()
    for item in vector_input["files"]:
        path = workdir / item["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(path.name, encoding="utf-8")
        mtime = now - float(item["age_days"]) * _DAY_SECONDS
        os.utime(path, (mtime, mtime))
    manager = AttachmentManager(storage_dir=workdir / STORAGE_DIR)
    if vector_input["op"] == "delete_paths":
        removed = manager.delete_paths([str(workdir / path) for path in vector_input["paths"]])
    else:
        removed = manager.cleanup_old(
            days=int(vector_input["days"]), limit=int(vector_input["limit"])
        )
    remaining = sorted(
        path.relative_to(workdir).as_posix() for path in workdir.rglob("*") if path.is_file()
    )
    return {"removed": removed, "remaining_files": remaining}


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
    workdir.mkdir(parents=True, exist_ok=True)
    if kind == "loop":
        return await _run_loop(vector_input)
    if kind == "store":
        if db is None:
            raise ValueError("a store vector needs the isolated test hub")
        return _run_store(vector_input, workdir, db)
    if kind == "files":
        return _run_files(vector_input, workdir)
    raise ValueError(f"unknown retention vector kind {kind!r}")


async def record_vectors(workdir: Path, db: HubDatabase) -> dict[str, Any]:
    """Record every vector in ``VECTOR_NAMES`` order under ``workdir`` and return the file body."""
    vectors: list[dict[str, Any]] = []
    for name in VECTOR_NAMES:
        vector_input = VECTOR_INPUTS[name]
        vectors.append(
            {
                "name": name,
                "kind": KINDS[name],
                "source": SOURCES[name],
                "input": vector_input,
                "observed": await run_vector(KINDS[name], vector_input, workdir / name, db),
            }
        )
    return {"vectors": vectors}


def write_vectors(
    path: Path = VECTORS_PATH, *, db: HubDatabase, scratch_root: Path | None = None
) -> None:
    """Record the vectors and write them at ``path`` through the one writer.

    ``path`` must be the committed path, or lie under ``scratch_root`` outside the checkout. The
    writer's target, secret and shape refusals raise WriteRefusedError and write nothing.
    """
    with tempfile.TemporaryDirectory(prefix="gobby_retention_vectors_") as scratch:
        body = asyncio.run(record_vectors(Path(scratch), db))
    pilot_writer.write_committed(path, body, registry=SecretRegistry(), scratch_root=scratch_root)
