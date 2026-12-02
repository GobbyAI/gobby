"""The nightly code-index reconcile vectors: six in-process records of Python's calls and results.

Each vector replays against Python's ``reconcile_project`` with its scripted gateway, holds the
behaviour its unit test pins, and carries no run-volatile value or credential shape.
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_writer
from tests.contracts.code_index import reconcile_vectors
from tests.contracts.code_index.reconcile_vectors import (
    SOURCE_TESTS,
    TIMESTAMP,
    VECTOR_NAMES,
    VECTORS_PATH,
)
from tests.contracts.comms.credential_scan import find_credential_shapes

pytestmark = pytest.mark.unit

# Shapes a run directory or a wall clock leaves behind.
VOLATILE_PATTERNS = (
    ("temp directory", re.compile(r"/private/var/|/var/folders/|/tmp/|pytest-of-")),
    ("ISO-8601 timestamp", re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}")),
)


def _vectors() -> list[dict[str, Any]]:
    """The committed vectors; the assertion names the absent file."""
    assert VECTORS_PATH.is_file(), f"the reconcile vector file {VECTORS_PATH.name} is not recorded"
    return reconcile_vectors.load_vectors()


def _vector(name: str) -> dict[str, Any]:
    """One committed vector; the assertion names a vector the file lacks."""
    by_name = {vector["name"]: vector for vector in _vectors()}
    assert name in by_name, f"vector {name} is not recorded ({len(by_name)} vectors in the file)"
    return by_name[name]


def _label(call: dict[str, Any]) -> str:
    """A gateway call's short label: dry, apply, index or rebuild."""
    labels = {"maintenance_index": "index", "vector_rebuild": "rebuild"}
    if call["op"] == "vector_reconcile":
        return "apply" if call["apply"] else "dry"
    return labels[call["op"]]


def _dry_result(digest: str) -> dict[str, Any]:
    return {
        "returncode": 0,
        "stdout": {
            "success": True,
            "mode": "dry_run",
            "points_scanned": 10,
            "pg_symbols": 10,
            "orphans": {"stale": {"count": 3, "ids": []}},
            "missing": {},
            "inventory_digest": digest,
        },
        "stderr": "",
    }


def _receipt(**fields: Any) -> dict[str, Any]:
    base: dict[str, Any] = {
        "run_id": "run-1",
        "project_id": "project-1",
        "retries": 0,
        "error": None,
        "started_at": TIMESTAMP,
        "finished_at": TIMESTAMP,
    }
    return {**base, **fields}


# Inline runs that hold the runner to the observed shape, independent of the committed file.
RUNNER_CASES = (
    pytest.param(
        {
            "run_id": "run-1",
            "project_id": "project-1",
            "apply_enabled": False,
            "max_attempts": 3,
            "dry_runs": [_dry_result("d1")],
            "applies": [],
        },
        {
            "calls": [{"op": "vector_reconcile", "apply": False}],
            "receipt": _receipt(
                mode="dry_run",
                digest="d1",
                class_counts={
                    "points_scanned": 10,
                    "pg_symbols": 10,
                    "orphans": {"stale": 3},
                    "missing": {},
                },
                outcome="completed",
            ),
            "receipt_files": [],
        },
        id="dry_run_counts",
    ),
    pytest.param(
        {
            "run_id": "run-1",
            "project_id": "project-1",
            "apply_enabled": True,
            "max_attempts": 1,
            "dry_runs": [{"returncode": 1, "stdout": None, "stderr": "read error"}],
            "applies": [],
        },
        {
            "calls": [{"op": "vector_reconcile", "apply": False}],
            "receipt": _receipt(
                mode="apply",
                digest=None,
                class_counts={},
                outcome="failed",
                error="dry run: read error",
            ),
            "receipt_files": [],
        },
        id="single_failed_read",
    ),
    pytest.param(
        {
            "run_id": "run-1",
            "project_id": "project-1",
            "apply_enabled": True,
            "max_attempts": 3,
            "dry_runs": [_dry_result("d1")],
            "applies": [
                {
                    "returncode": 0,
                    "stdout": {
                        "success": True,
                        "mode": "apply",
                        "inventory_digest": "d1",
                        "deleted_points": 3,
                        "versions_reset": 0,
                        "complete": True,
                    },
                    "stderr": "",
                }
            ],
        },
        {
            "calls": [
                {"op": "vector_reconcile", "apply": False},
                {
                    "op": "vector_reconcile",
                    "apply": True,
                    "expect_digest": "d1",
                    "receipt_path": "run-1-project-1-attempt-1.json",
                },
            ],
            "receipt": _receipt(
                mode="apply",
                digest="d1",
                class_counts={
                    "points_scanned": 10,
                    "pg_symbols": 10,
                    "orphans": {"stale": 3},
                    "missing": {},
                },
                outcome="completed",
            ),
            "receipt_files": ["run-1-project-1-attempt-1.json"],
        },
        id="apply_with_receipt",
    ),
)


@pytest.mark.parametrize(("vector_input", "expected"), RUNNER_CASES)
async def test_runner_records_python_calls_and_receipt(
    vector_input: dict[str, Any], expected: dict[str, Any], tmp_path: Path
) -> None:
    observed = await reconcile_vectors.run_vector(vector_input, tmp_path)

    assert observed == expected, "the runner's record differs from Python's reconcile run"


def test_vector_file_holds_exactly_the_six_reconcile_vectors() -> None:
    vectors = _vectors()

    assert [vector["name"] for vector in vectors] == list(VECTOR_NAMES), (
        "the vector file does not hold the six reconcile vectors in order"
    )
    assert [vector["source"] for vector in vectors] == [
        f"{SOURCE_TESTS}::test_{name}" for name in VECTOR_NAMES
    ], "a vector does not name the unit test it mirrors"


@pytest.mark.parametrize("name", VECTOR_NAMES)
async def test_recorded_vector_replays_against_python(name: str, tmp_path: Path) -> None:
    vector = _vector(name)

    observed = await reconcile_vectors.run_vector(vector["input"], tmp_path)

    assert observed == vector["observed"], f"Python's reconcile no longer produces vector {name}"


# Per vector: whether apply is on, the gateway call labels, the outcome, the retries and how many
# receipt files the run leaves.
BEHAVIOUR_PINS = (
    ("key_off_dry_run_records_counts_and_never_applies", False, ["dry"], "completed", 0, 0),
    (
        "key_on_applies_observed_digest_without_volume_cap",
        True,
        ["dry", "apply"],
        "completed",
        0,
        1,
    ),
    (
        "empty_symbol_table_is_indexed_before_reconcile",
        True,
        ["dry", "index", "dry", "apply"],
        "completed",
        0,
        1,
    ),
    (
        "empty_vector_collection_is_re_embedded_before_apply",
        True,
        ["dry", "rebuild", "dry", "apply"],
        "completed",
        0,
        1,
    ),
    (
        "failed_apply_retries_from_a_fresh_dry_run",
        True,
        ["dry", "apply", "dry", "apply"],
        "completed",
        1,
        2,
    ),
    (
        "failed_read_retries_then_records_failure_and_never_deletes",
        True,
        ["dry", "dry", "dry"],
        "failed",
        2,
        0,
    ),
)


@pytest.mark.parametrize(
    ("name", "apply_enabled", "labels", "outcome", "retries", "receipt_files"), BEHAVIOUR_PINS
)
def test_recorded_vector_holds_the_pinned_behaviour(
    name: str,
    apply_enabled: bool,
    labels: list[str],
    outcome: str,
    retries: int,
    receipt_files: int,
) -> None:
    vector = _vector(name)
    observed = vector["observed"]

    assert vector["input"]["apply_enabled"] is apply_enabled, f"{name} scripts the wrong key"
    assert [_label(call) for call in observed["calls"]] == labels, f"{name} calls differ"
    assert observed["receipt"]["outcome"] == outcome, f"{name} records the wrong outcome"
    assert observed["receipt"]["retries"] == retries, f"{name} records the wrong retries"
    assert observed["receipt"]["mode"] == ("apply" if apply_enabled else "dry_run")
    assert len(observed["receipt_files"]) == receipt_files, f"{name} leaves the wrong receipts"


@pytest.mark.parametrize("name", VECTOR_NAMES)
def test_every_apply_carries_the_digest_of_the_dry_run_before_it(name: str) -> None:
    vector = _vector(name)
    scripted = [result["stdout"] for result in vector["input"]["dry_runs"]]
    dry_runs = 0
    last_digest: str | None = None
    applies: list[tuple[str | None, str | None]] = []
    for call in vector["observed"]["calls"]:
        if _label(call) == "dry":
            payload = scripted[dry_runs]
            last_digest = payload["inventory_digest"] if payload else None
            dry_runs += 1
        elif _label(call) == "apply":
            applies.append((call["expect_digest"], last_digest))
        elif _label(call) == "index":
            assert call["full"] is True, f"{name} runs an incremental index before reconcile"

    assert dry_runs == len(scripted), f"{name} leaves a scripted dry run unread"
    assert all(expect == observed for expect, observed in applies), (
        f"{name} applies a digest other than the one its dry run observed"
    )
    receipt_paths = [
        call["receipt_path"] for call in vector["observed"]["calls"] if "receipt_path" in call
    ]
    assert len(set(receipt_paths)) == len(receipt_paths), f"{name} reuses a receipt across attempts"


def test_vectors_hold_no_run_volatile_values_or_credentials() -> None:
    vectors = _vectors()
    text = VECTORS_PATH.read_text(encoding="utf-8")

    found = [label for label, pattern in VOLATILE_PATTERNS if pattern.search(text)]
    assert found == [], f"the vector file holds run-volatile values: {found}"
    assert find_credential_shapes(text) == [], "the vector file holds a credential shape"
    stamps = {
        (vector["observed"]["receipt"]["started_at"], vector["observed"]["receipt"]["finished_at"])
        for vector in vectors
    }
    assert stamps == {(TIMESTAMP, TIMESTAMP)}, "a receipt keeps its wall-clock timestamps"


async def test_recording_twice_reproduces_the_committed_file(tmp_path: Path) -> None:
    _vectors()
    committed = json.loads(VECTORS_PATH.read_text(encoding="utf-8"))

    first = await reconcile_vectors.record_vectors(tmp_path / "first")
    second = await reconcile_vectors.record_vectors(tmp_path / "second")

    assert first == second, "two recordings of the reconcile vectors differ"
    assert first == committed, "a fresh recording differs from the committed vector file"


def test_committed_vector_path_is_a_writer_target() -> None:
    assert pilot_writer.target_refusal(VECTORS_PATH) is None, (
        "the one writer refuses the committed reconcile vector path"
    )


def test_write_vectors_writes_the_committed_bytes_through_the_writer(tmp_path: Path) -> None:
    _vectors()
    out = tmp_path / "recording" / VECTORS_PATH.name

    reconcile_vectors.write_vectors(out, scratch_root=tmp_path)

    assert out.read_bytes() == VECTORS_PATH.read_bytes(), "the written file differs from the corpus"
    leftovers = sorted(path.name for path in out.parent.iterdir() if path != out)
    assert leftovers == [], f"the writer left staging files behind: {leftovers}"


def test_write_vectors_refuses_a_checkout_path_outside_the_targets(tmp_path: Path) -> None:
    misplaced = VECTORS_PATH.parent / "unlisted_reconcile_vectors.json"

    with pytest.raises(pilot_writer.WriteRefusedError, match="outside the writer's targets"):
        reconcile_vectors.write_vectors(misplaced, scratch_root=tmp_path)

    assert not misplaced.exists(), "a refused write left a file in the checkout"
