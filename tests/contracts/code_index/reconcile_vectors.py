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
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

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


def load_vectors(path: Path = VECTORS_PATH) -> list[dict[str, Any]]:
    """The vectors in the committed file, in file order."""
    return []


async def run_vector(vector_input: Mapping[str, Any], workdir: Path) -> dict[str, Any]:
    """Run ``reconcile_project`` once against ``vector_input``'s scripted gateway.

    ``workdir`` holds the project root and the receipt dir. Returns the vector's ``observed``.
    """
    return {}


async def record_vectors(workdir: Path) -> dict[str, Any]:
    """Record every vector in ``VECTOR_NAMES`` order under ``workdir`` and return the file body."""
    return {"vectors": []}
