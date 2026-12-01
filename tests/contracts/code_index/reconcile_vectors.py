"""In-process vectors of Python's nightly code-index vector reconcile.

The nightly reconcile is driven by a clock and the gcode gateway, so no daemon recording reaches
it deterministically. Each vector scripts the gateway's gcode results through the scripted fake
that ``tests/code_index/test_nightly_reconcile.py`` drives, runs
``gobby.code_index.nightly_reconcile.reconcile_project`` once, and holds Python's calls and
result. A native replay feeds the same results to its own reconcile and requires the same calls
and receipt.

File shape (``reconcile_vectors.json``): ``{"vectors": [vector, ...]}`` in ``VECTOR_NAMES`` order.
Each vector has:

- ``name``: one of ``VECTOR_NAMES``.
- ``source``: the unit test it mirrors, ``tests/code_index/test_nightly_reconcile.py::test_<name>``.
- ``input``: ``run_id``, ``project_id``, ``apply_enabled``, ``max_attempts``, and ``dry_runs`` and
  ``applies``, the ordered gcode results the gateway answers with. Each result is
  ``{"returncode", "stdout", "stderr"}``, where ``stdout`` is the JSON payload as an object, or
  null for empty output.
- ``observed``: Python's result.
  - ``calls``: the ordered gateway calls. A dry run is ``{"op": "vector_reconcile", "apply":
    false}``. An apply is ``{"op": "vector_reconcile", "apply": true, "expect_digest",
    "receipt_path"}``. An index is ``{"op": "maintenance_index", "full"}``, and a rebuild is
    ``{"op": "vector_rebuild"}``.
  - ``receipt``: the run's receipt, with ``started_at`` and ``finished_at`` replaced by
    ``TIMESTAMP``.
  - ``receipt_files``: the sorted names of the receipt files left in the receipt dir.

Receipt paths are names relative to the receipt dir, so no run directory enters a vector.

Record the committed file with
``uv run python -m tests.contracts.code_index.reconcile_vectors [OUT]`` (``OUT`` defaults to the
committed path). Every write goes through ``pilot_writer.write_committed``: the committed path is
one of the writer's targets, and an ``OUT`` elsewhere must lie outside the checkout, where its
own directory is the scratch root of a recording made only to be compared.
"""

from __future__ import annotations

import asyncio
import json
import sys
import tempfile
from collections.abc import Mapping
from dataclasses import asdict
from pathlib import Path
from typing import Any

from gobby.code_index.gcode_gateway import GcodeCommandResult
from gobby.code_index.nightly_reconcile import reconcile_project
from tests.code_index.test_nightly_reconcile import ScriptedGateway
from tests.contracts import pilot_writer
from tests.contracts.recorder_v3_redact import SecretRegistry

VECTORS_PATH = Path(__file__).resolve().parent / "reconcile_vectors.json"
SOURCE_TESTS = "tests/code_index/test_nightly_reconcile.py"
TIMESTAMP = "@TIMESTAMP@"

# The six nightly reconcile behaviours, each named after the unit test it mirrors.
VECTOR_NAMES = (
    "key_off_dry_run_records_counts_and_never_applies",
    "key_on_applies_observed_digest_without_volume_cap",
    "empty_symbol_table_is_indexed_before_reconcile",
    "empty_vector_collection_is_re_embedded_before_apply",
    "failed_apply_retries_from_a_fresh_dry_run",
    "failed_read_retries_then_records_failure_and_never_deletes",
)


def _dry(*, points: int = 10, symbols: int = 10, orphans: int = 0, digest: str) -> dict[str, Any]:
    """A successful dry-run result, as the unit test's ``_dry`` scripts it."""
    return {
        "returncode": 0,
        "stdout": {
            "success": True,
            "mode": "dry_run",
            "points_scanned": points,
            "pg_symbols": symbols,
            "orphans": {"stale": {"count": orphans, "ids": []}},
            "missing": {},
            "inventory_digest": digest,
        },
        "stderr": "",
    }


def _applied(digest: str, deleted: int = 0) -> dict[str, Any]:
    """A complete apply result, as the unit test's ``_applied`` scripts it."""
    return {
        "returncode": 0,
        "stdout": {
            "success": True,
            "mode": "apply",
            "inventory_digest": digest,
            "deleted_points": deleted,
            "versions_reset": 0,
            "complete": True,
        },
        "stderr": "",
    }


FAILED_READ: dict[str, Any] = {"returncode": 1, "stdout": None, "stderr": "read error"}


def _input(
    *,
    apply_enabled: bool,
    dry_runs: list[dict[str, Any]],
    applies: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    return {
        "run_id": "run-1",
        "project_id": "project-1",
        "apply_enabled": apply_enabled,
        "max_attempts": 3,
        "dry_runs": dry_runs,
        "applies": applies or [],
    }


# Each vector's scripted gateway results, copied from the unit test of the same name.
VECTOR_INPUTS: dict[str, dict[str, Any]] = {
    "key_off_dry_run_records_counts_and_never_applies": _input(
        apply_enabled=False, dry_runs=[_dry(orphans=3, digest="d1")]
    ),
    "key_on_applies_observed_digest_without_volume_cap": _input(
        apply_enabled=True,
        dry_runs=[_dry(points=9000, symbols=9000, orphans=5000, digest="obs")],
        applies=[_applied("obs", deleted=5000)],
    ),
    "empty_symbol_table_is_indexed_before_reconcile": _input(
        apply_enabled=True,
        dry_runs=[
            _dry(points=0, symbols=0, digest="none"),
            _dry(points=7, symbols=7, digest="built"),
        ],
        applies=[_applied("built")],
    ),
    "empty_vector_collection_is_re_embedded_before_apply": _input(
        apply_enabled=True,
        dry_runs=[
            _dry(points=0, symbols=5, digest="empty"),
            _dry(points=5, symbols=5, digest="full"),
        ],
        applies=[_applied("full")],
    ),
    "failed_apply_retries_from_a_fresh_dry_run": _input(
        apply_enabled=True,
        dry_runs=[_dry(digest="a"), _dry(digest="b")],
        applies=[FAILED_READ, _applied("b")],
    ),
    "failed_read_retries_then_records_failure_and_never_deletes": _input(
        apply_enabled=True, dry_runs=[FAILED_READ, FAILED_READ, FAILED_READ]
    ),
}


def load_vectors(path: Path = VECTORS_PATH) -> list[dict[str, Any]]:
    """The vectors in the committed file, in file order."""
    body = json.loads(path.read_text(encoding="utf-8"))
    vectors: list[dict[str, Any]] = body["vectors"]
    return vectors


def _result(scripted: Mapping[str, Any]) -> GcodeCommandResult:
    """The gateway result a scripted ``{"returncode", "stdout", "stderr"}`` stands for."""
    stdout = scripted["stdout"]
    return GcodeCommandResult(
        command=("gcode",),
        returncode=scripted["returncode"],
        stdout=json.dumps(stdout) if stdout is not None else "",
        stderr=scripted["stderr"],
        started_at=TIMESTAMP,
        completed_at=TIMESTAMP,
        duration_seconds=0.0,
        timeout_seconds=None,
    )


def _calls(gateway: ScriptedGateway, receipt_dir: Path) -> list[dict[str, Any]]:
    """The gateway's calls in order, with each receipt path relative to the receipt dir."""
    applies = iter(zip(gateway.apply_digests, gateway.apply_receipt_paths, strict=True))
    index_flags = iter(gateway.index_full_flags)
    calls: list[dict[str, Any]] = []
    for label in gateway.calls:
        if label == "dry":
            calls.append({"op": "vector_reconcile", "apply": False})
        elif label == "apply":
            digest, receipt_path = next(applies)
            relative = (
                str(receipt_path.relative_to(receipt_dir)) if receipt_path is not None else None
            )
            calls.append(
                {
                    "op": "vector_reconcile",
                    "apply": True,
                    "expect_digest": digest,
                    "receipt_path": relative,
                }
            )
        elif label == "index":
            calls.append({"op": "maintenance_index", "full": next(index_flags)})
        else:
            calls.append({"op": "vector_rebuild"})
    return calls


async def run_vector(vector_input: Mapping[str, Any], workdir: Path) -> dict[str, Any]:
    """Run ``reconcile_project`` once against ``vector_input``'s scripted gateway.

    ``workdir`` holds the project root and the receipt dir. Returns the vector's ``observed``.
    """
    root = workdir / "project"
    receipt_dir = workdir / "receipts"
    root.mkdir(parents=True, exist_ok=True)
    gateway = ScriptedGateway(
        dry_runs=[_result(scripted) for scripted in vector_input["dry_runs"]],
        applies=[_result(scripted) for scripted in vector_input["applies"]],
    )
    receipt = await reconcile_project(
        run_id=vector_input["run_id"],
        project_id=vector_input["project_id"],
        root=root,
        gateway=gateway,
        apply_enabled=vector_input["apply_enabled"],
        receipt_dir=receipt_dir,
        max_attempts=vector_input["max_attempts"],
    )
    recorded = {**asdict(receipt), "started_at": TIMESTAMP, "finished_at": TIMESTAMP}
    files = sorted(path.name for path in receipt_dir.iterdir()) if receipt_dir.is_dir() else []
    return {"calls": _calls(gateway, receipt_dir), "receipt": recorded, "receipt_files": files}


async def record_vectors(workdir: Path) -> dict[str, Any]:
    """Record every vector in ``VECTOR_NAMES`` order under ``workdir`` and return the file body."""
    vectors: list[dict[str, Any]] = []
    for name in VECTOR_NAMES:
        vector_input = VECTOR_INPUTS[name]
        vectors.append(
            {
                "name": name,
                "source": f"{SOURCE_TESTS}::test_{name}",
                "input": vector_input,
                "observed": await run_vector(vector_input, workdir / name),
            }
        )
    return {"vectors": vectors}


def write_vectors(path: Path = VECTORS_PATH, *, scratch_root: Path | None = None) -> None:
    """Record the vectors and write them at ``path`` through the one writer.

    ``path`` must be the committed path, or lie under ``scratch_root`` outside the checkout. The
    writer's target, secret and shape refusals raise WriteRefusedError and write nothing.
    """
    with tempfile.TemporaryDirectory(prefix="gobby_reconcile_vectors_") as scratch:
        body = asyncio.run(record_vectors(Path(scratch)))
    pilot_writer.write_committed(path, body, registry=SecretRegistry(), scratch_root=scratch_root)


if __name__ == "__main__":
    if len(sys.argv) > 1:
        out = Path(sys.argv[1])
        write_vectors(out, scratch_root=out.parent)
    else:
        write_vectors()
