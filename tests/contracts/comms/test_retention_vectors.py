"""The communications retention vectors: in-process records of Python's retention calls and results.

Each vector replays against Python's retention code: the maintenance loop against its scripted
boundaries, the message store on the isolated test hub, and the attachment manager on a storage
directory of its own. A vector holds the behaviour its existing test pins and carries no wall
clock, run directory or credential shape.
"""

from __future__ import annotations

import json
import os
import re
from pathlib import Path
from typing import Any

import pytest

from gobby.storage.hub.protocol import HubDatabase
from tests.contracts import pilot_writer
from tests.contracts.comms import retention_vectors
from tests.contracts.comms.credential_scan import find_credential_shapes
from tests.contracts.comms.retention_vectors import KINDS, SOURCES, VECTOR_NAMES, VECTORS_PATH

BATCH_LIMIT = 500
CUTOFF = re.compile(r"^@CUTOFF:\d+@$")
TEMP_DIR = re.compile(r"/private/var/|/var/folders/|/tmp/|pytest-of-")
STORE_CALLS = ("delete_messages_before", "delete_delivered_before")
LOOP_LOGS = [
    {"level": "INFO", "message": "Comms message cleanup: removed 5 old messages"},
    {"level": "INFO", "message": "Comms attachment cleanup: removed 2 files for retained messages"},
    {"level": "INFO", "message": "Mailbox message cleanup: removed 3 old delivered messages"},
    {"level": "INFO", "message": "Comms attachment cleanup: removed 4 old local files"},
]


def _vectors() -> list[dict[str, Any]]:
    """The committed vectors; the assertion names the absent file."""
    assert VECTORS_PATH.is_file(), f"the retention vector file {VECTORS_PATH.name} is not recorded"
    return retention_vectors.load_vectors()


def _vector(name: str) -> dict[str, Any]:
    """One committed vector; the assertion names a vector the file lacks."""
    by_name = {vector["name"]: vector for vector in _vectors()}
    assert name in by_name, f"vector {name} is not recorded ({len(by_name)} vectors in the file)"
    return by_name[name]


def _ops(observed: dict[str, Any]) -> list[str]:
    return [call["op"] for call in observed["calls"]]


def _paths(vector: dict[str, Any]) -> list[str]:
    """Every path a vector names, in its input and its result."""
    found: list[str] = []
    for part in (vector["input"], vector["observed"]):
        for key in ("local_paths", "paths", "remaining_files"):
            found.extend(part.get(key, []))
        for item in part.get("files", []):
            found.append(item["path"])
        for message in part.get("messages", []):
            found.extend(a["local_path"] for a in message["attachments"] if a["local_path"])
    return found


# Inline runs that hold the runner to Python's observed shape, independent of the committed file.
LOOP_CASE = (
    {
        "retention_days": 30,
        "interval_seconds": 123,
        "cycles": [
            {
                "messages": {"deleted": 5, "local_paths": ["storage/first.txt", "storage/b.txt"]},
                "mailbox_deleted": 3,
                "paths_deleted": 2,
                "old_files_deleted": 4,
            }
        ],
    },
    {
        "calls": [
            {"op": "delete_messages_before", "cutoff": "@CUTOFF:1@", "limit": BATCH_LIMIT},
            {"op": "delete_paths", "paths": ["storage/first.txt", "storage/b.txt"]},
            {"op": "delete_delivered_before", "cutoff": "@CUTOFF:1@", "limit": BATCH_LIMIT},
            {"op": "cleanup_old", "days": 30, "limit": BATCH_LIMIT},
            {"op": "sleep", "seconds": 123},
        ],
        "logs": LOOP_LOGS,
        "cutoff_age_days": [30],
    },
)
FILE_CASES = (
    pytest.param(
        {
            "op": "delete_paths",
            "files": [
                {"path": "storage/stored.txt", "age_days": 0},
                {"path": "outside/outside.txt", "age_days": 0},
            ],
            "paths": ["storage/stored.txt", "outside/outside.txt"],
        },
        {"removed": 1, "remaining_files": ["outside/outside.txt"]},
        id="delete_paths_confined",
    ),
    pytest.param(
        {
            "op": "cleanup_old",
            "files": [
                {"path": "storage/old_file.txt", "age_days": 60},
                {"path": "storage/new_file.txt", "age_days": 0},
            ],
            "days": 30,
            "limit": BATCH_LIMIT,
        },
        {"removed": 1, "remaining_files": ["storage/new_file.txt"]},
        id="cleanup_old_by_age",
    ),
)
STORE_CASE = (
    {
        "cutoff": "2025-01-01T00:00:00+00:00",
        "limit": BATCH_LIMIT,
        "messages": [
            {
                "label": "outbound",
                "direction": "outbound",
                "created_at": "2024-01-01T00:00:00+00:00",
                "attachments": [
                    {"label": "cascade", "machine": "local", "local_path": "storage/cascade.txt"}
                ],
            }
        ],
    },
    {
        "deleted_count": 1,
        "local_paths": ["storage/cascade.txt"],
        "remaining_messages": [],
        "remaining_attachments": [],
    },
)


@pytest.mark.unit
async def test_runner_records_one_loop_cycle_as_python_runs_it(tmp_path: Path) -> None:
    vector_input, expected = LOOP_CASE

    observed = await retention_vectors.run_vector("loop", vector_input, tmp_path)

    assert observed == expected, "the runner's record differs from Python's cleanup loop"


@pytest.mark.unit
@pytest.mark.parametrize(("vector_input", "expected"), FILE_CASES)
async def test_runner_records_attachment_file_steps(
    vector_input: dict[str, Any], expected: dict[str, Any], tmp_path: Path
) -> None:
    observed = await retention_vectors.run_vector("files", vector_input, tmp_path)

    assert observed == expected, "the runner's record differs from Python's attachment manager"


@pytest.mark.integration
async def test_runner_records_the_message_store_delete(
    tmp_path: Path, temp_db: HubDatabase
) -> None:
    vector_input, expected = STORE_CASE

    observed = await retention_vectors.run_vector("store", vector_input, tmp_path, temp_db)

    assert observed == expected, "the runner's record differs from Python's message delete"
    leftover = temp_db.fetchone("SELECT COUNT(*) AS n FROM comms_messages", ())
    assert leftover is not None and leftover["n"] == 0, "the store vector left seeded rows behind"


@pytest.mark.unit
def test_vector_file_holds_exactly_the_retention_vectors() -> None:
    vectors = _vectors()

    assert [vector["name"] for vector in vectors] == list(VECTOR_NAMES), (
        "the vector file does not hold the retention vectors in order"
    )
    assert [(vector["kind"], vector["source"]) for vector in vectors] == [
        (KINDS[name], SOURCES[name]) for name in VECTOR_NAMES
    ], "a vector does not name its kind or the existing test it mirrors"


@pytest.mark.integration
@pytest.mark.parametrize("name", VECTOR_NAMES)
async def test_recorded_vector_replays_against_python(
    name: str, tmp_path: Path, temp_db: HubDatabase
) -> None:
    vector = _vector(name)

    observed = await retention_vectors.run_vector(
        vector["kind"], vector["input"], tmp_path, temp_db
    )

    assert observed == vector["observed"], f"Python's retention no longer produces vector {name}"


# Per loop vector: the ordered boundary calls and the error lines it logs.
LOOP_PINS: tuple[tuple[str, list[str], list[str]], ...] = (
    (
        "cleanup_loop_runs_each_retention_step_once_per_cycle",
        [
            "delete_messages_before",
            "delete_paths",
            "delete_delivered_before",
            "cleanup_old",
            "sleep",
        ],
        [],
    ),
    (
        "cleanup_loop_store_error_is_logged_and_the_next_cycle_runs",
        [
            "delete_messages_before",
            "sleep",
            "delete_messages_before",
            "delete_paths",
            "delete_delivered_before",
            "cleanup_old",
            "sleep",
        ],
        ["Error in comms message cleanup loop: DB locked"],
    ),
)


@pytest.mark.unit
@pytest.mark.parametrize(("name", "ops", "errors"), LOOP_PINS)
def test_loop_vector_holds_the_pinned_calls(name: str, ops: list[str], errors: list[str]) -> None:
    observed = _vector(name)["observed"]

    assert _ops(observed) == ops, f"{name} calls the retention steps in a different order"
    logged = [log["message"] for log in observed["logs"] if log["level"] == "ERROR"]
    assert logged == errors, f"{name} logs different errors"


@pytest.mark.unit
@pytest.mark.parametrize("name", [name for name in VECTOR_NAMES if KINDS[name] == "loop"])
def test_each_loop_cycle_gives_both_stores_one_cutoff_and_the_batch_limit(name: str) -> None:
    vector = _vector(name)
    days = vector["input"]["retention_days"]
    calls = vector["observed"]["calls"]
    store_calls = [call for call in calls if call["op"] in STORE_CALLS]

    assert all(CUTOFF.match(call["cutoff"]) for call in store_calls), f"{name} keeps a clock"
    assert {call["limit"] for call in store_calls} == {BATCH_LIMIT}, f"{name} changes the batch"
    for call in calls:
        if call["op"] == "delete_delivered_before":
            previous = [c for c in calls[: calls.index(call)] if c["op"] == STORE_CALLS[0]]
            assert previous[-1]["cutoff"] == call["cutoff"], f"{name} gives the stores two cutoffs"
    assert set(vector["observed"]["cutoff_age_days"]) == {days}, f"{name} cutoff is not {days}d"
    old = [call for call in calls if call["op"] == "cleanup_old"]
    assert all(call["days"] == days for call in old), f"{name} sweeps files at another age"
    sleeps = {call["seconds"] for call in calls if call["op"] == "sleep"}
    assert sleeps == {vector["input"]["interval_seconds"]}, f"{name} sleeps another interval"


# Per store vector: the deleted count, how many attachment paths it returns, and how many
# seeded messages survive.
STORE_PINS = (
    ("message_delete_returns_the_local_attachment_paths", 1, 1, 0),
    ("message_delete_returns_only_managed_attachment_paths", 2, 1, 0),
    ("message_delete_keeps_messages_with_another_machines_attachment", 0, 0, 1),
)


@pytest.mark.unit
@pytest.mark.parametrize(("name", "deleted", "paths", "remaining"), STORE_PINS)
def test_store_vector_holds_the_pinned_delete(
    name: str, deleted: int, paths: int, remaining: int
) -> None:
    observed = _vector(name)["observed"]

    assert observed["deleted_count"] == deleted, f"{name} deletes a different number of messages"
    assert len(observed["local_paths"]) == paths, f"{name} returns different attachment paths"
    assert len(observed["remaining_messages"]) == remaining, f"{name} keeps different messages"


# Per file vector: how many files the step removes and how many remain.
FILE_PINS = (
    ("delete_paths_only_unlinks_files_in_the_storage_directory", 1, 1),
    ("cleanup_old_removes_files_older_than_the_retention_days", 1, 1),
)


@pytest.mark.unit
@pytest.mark.parametrize(("name", "removed", "remaining"), FILE_PINS)
def test_file_vector_holds_the_pinned_removal(name: str, removed: int, remaining: int) -> None:
    observed = _vector(name)["observed"]

    assert observed["removed"] == removed, f"{name} removes a different number of files"
    assert len(observed["remaining_files"]) == remaining, f"{name} keeps different files"


@pytest.mark.unit
def test_vectors_hold_no_run_directory_clock_or_credential() -> None:
    vectors = _vectors()
    text = VECTORS_PATH.read_text(encoding="utf-8")

    assert not TEMP_DIR.search(text), "the vector file holds a run directory"
    assert find_credential_shapes(text) == [], "the vector file holds a credential shape"
    absolute = [path for vector in vectors for path in _paths(vector) if Path(path).is_absolute()]
    assert absolute == [], f"the vector file holds absolute paths: {absolute}"


@pytest.mark.integration
async def test_recording_twice_reproduces_the_committed_file(
    tmp_path: Path, temp_db: HubDatabase
) -> None:
    _vectors()
    committed = json.loads(VECTORS_PATH.read_text(encoding="utf-8"))

    first = await retention_vectors.record_vectors(tmp_path / "first", temp_db)
    second = await retention_vectors.record_vectors(tmp_path / "second", temp_db)

    assert first == second, "two recordings of the retention vectors differ"
    assert first == committed, "a fresh recording differs from the committed vector file"


@pytest.mark.integration
async def test_recording_touches_nothing_under_the_home_directory(
    tmp_path: Path, temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    _vectors()
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))

    await retention_vectors.record_vectors(tmp_path / "run", temp_db)

    assert sorted(path.name for path in home.iterdir()) == [], "the recording wrote under HOME"


@pytest.mark.unit
def test_committed_vector_path_is_a_writer_target() -> None:
    assert pilot_writer.target_refusal(VECTORS_PATH) is None, (
        "the one writer refuses the committed retention vector path"
    )


@pytest.mark.integration
def test_write_vectors_writes_the_committed_bytes_through_the_writer(
    tmp_path: Path, temp_db: HubDatabase
) -> None:
    _vectors()
    out = tmp_path / "recording" / VECTORS_PATH.name

    retention_vectors.write_vectors(out, db=temp_db, scratch_root=tmp_path)

    assert out.read_bytes() == VECTORS_PATH.read_bytes(), "the written file differs from the corpus"
    leftovers = sorted(path.name for path in out.parent.iterdir() if path != out)
    assert leftovers == [], f"the writer left staging files behind: {leftovers}"


@pytest.mark.integration
def test_write_vectors_refuses_a_checkout_path_outside_the_targets(
    tmp_path: Path, temp_db: HubDatabase
) -> None:
    misplaced = VECTORS_PATH.parent / "unlisted_retention_vectors.json"

    with pytest.raises(pilot_writer.WriteRefusedError, match="outside the writer's targets"):
        retention_vectors.write_vectors(misplaced, db=temp_db, scratch_root=tmp_path)

    assert not misplaced.exists(), "a refused write left a file in the checkout"


RECORD_ENV = "GOBBY_RECORD_RETENTION_VECTORS"


@pytest.mark.integration
@pytest.mark.skipif(
    os.environ.get(RECORD_ENV) != "1",
    reason=f"records the committed vector file only when {RECORD_ENV}=1",
)
def test_record_retention_vectors(temp_db: HubDatabase) -> None:
    retention_vectors.write_vectors(db=temp_db)

    assert [vector["name"] for vector in retention_vectors.load_vectors()] == list(VECTOR_NAMES), (
        "the recording did not write every retention vector"
    )
