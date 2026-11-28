"""Record entry point for the catalog_tpl in-process cases (``GOBBY_CORPUS_RECORD=1``).

``test_record_catalog_tpl`` re-records ``catalog/catalog_tpl/*.json`` in place through the one
writer. With ``GOBBY_CATALOG_TPL_SCRATCH`` set to an empty directory outside the checkout, it
also records the family forward and in reverse into ``<scratch>/forward`` and
``<scratch>/reverse`` and leaves both trees there, so ``diff -r`` can be run on them.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from tests.contracts.catalog import recorder
from tests.contracts.catalog.catalog_tpl import targets
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILY = "catalog_tpl"
SCRATCH_ENV = "GOBBY_CATALOG_TPL_SCRATCH"

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(
        not recorder.recording_requested(), reason="recording runs only with GOBBY_CORPUS_RECORD=1"
    ),
]


def test_record_catalog_tpl(request: pytest.FixtureRequest) -> None:
    db = request.getfixturevalue("temp_db")
    every_target = {**targets.sync_targets(db), **targets.dryrun_targets()}
    written = recorder.record_family(FAMILY, registry=SecretRegistry(), targets=every_target)
    assert {path.name for path in written} == {"sync.json", "dryrun.json", "generator.json"}, (
        written
    )
    scratch = os.environ.get(SCRATCH_ENV)
    if scratch:
        check = recorder.forward_reverse_check(
            FAMILY, registry=SecretRegistry(), scratch_root=Path(scratch), targets=every_target
        )
        assert check.differing == (), f"forward and reverse differ in {check.differing}"
