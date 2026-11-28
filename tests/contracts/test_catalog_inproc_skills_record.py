"""Record entry point for the catalog_skills in-process cases (``GOBBY_CORPUS_RECORD=1``).

Set ``GOBBY_CATALOG_SKILLS_SCRATCH`` to keep both recorder outputs outside the checkout.
This test compares the two fresh recordings, forward and reverse. A comparison with a
committed recording, such as ``faults.json``, is a separate check.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from tests.contracts.catalog import recorder
from tests.contracts.catalog.catalog_skills import targets
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILY = "catalog_skills"
SCRATCH_ENV = "GOBBY_CATALOG_SKILLS_SCRATCH"

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(
        not recorder.recording_requested(), reason="recording runs only with GOBBY_CORPUS_RECORD=1"
    ),
]


def test_record_catalog_skills(request: pytest.FixtureRequest, tmp_path: Path) -> None:
    every_target = targets.all_targets(request.getfixturevalue("temp_db"))
    scratch = Path(os.environ.get(SCRATCH_ENV, str(tmp_path)))
    check = recorder.forward_reverse_check(
        FAMILY, registry=SecretRegistry(), scratch_root=scratch, targets=every_target
    )
    assert check.differing == (), f"forward and reverse differ in {check.differing}"
