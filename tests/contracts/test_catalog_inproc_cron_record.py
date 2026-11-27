"""Record entry point for the catalog_cron in-process cases (``GOBBY_CORPUS_RECORD=1``).

``test_record_catalog_cron`` re-records ``catalog/catalog_cron/*.json`` in place through the one
writer. With ``GOBBY_CATALOG_CRON_SCRATCH`` set to an empty directory outside the checkout, it
also records the family forward and in reverse into ``<scratch>/forward`` and
``<scratch>/reverse`` and leaves both trees there, so ``diff -r`` can be run on them.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from tests.contracts.catalog import recorder
from tests.contracts.catalog.catalog_cron import lifecycle_targets, targets
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILY = "catalog_cron"
SCRATCH_ENV = "GOBBY_CATALOG_CRON_SCRATCH"

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(
        not recorder.recording_requested(), reason="recording runs only with GOBBY_CORPUS_RECORD=1"
    ),
]


def test_record_catalog_cron(request: pytest.FixtureRequest) -> None:
    db = request.getfixturevalue("temp_db")
    every_target = {
        **targets.schedule_targets(),
        **targets.service_targets(db),
        **targets.route_targets(db),
        **lifecycle_targets.lifecycle_targets(db),
    }
    written = recorder.record_family(FAMILY, registry=SecretRegistry(), targets=every_target)
    assert {path.name for path in written} == {
        "lifecycle.json",
        "routes.json",
        "schedules.json",
        "services.json",
    }, written
    scratch = os.environ.get(SCRATCH_ENV)
    if scratch:
        check = recorder.forward_reverse_check(
            FAMILY, registry=SecretRegistry(), scratch_root=Path(scratch), targets=every_target
        )
        assert check.differing == (), f"forward and reverse differ in {check.differing}"
