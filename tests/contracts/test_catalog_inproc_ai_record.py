"""Record entry point for the catalog_ai in-process cases (``GOBBY_CORPUS_RECORD=1``).

``test_record_catalog_ai`` re-records ``catalog/catalog_ai/*.json`` in place through the one
writer. With ``GOBBY_CATALOG_AI_SCRATCH`` set to an empty directory outside the checkout, it
also records the family forward and in reverse into ``<scratch>/forward`` and
``<scratch>/reverse`` and leaves both trees there, so ``diff -r`` can be run on them. Every
case names its target as ``<module>:<attribute>``, so no targets mapping is passed.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from tests.contracts.catalog import recorder
from tests.contracts.recorder_v3_redact import SecretRegistry

FAMILY = "catalog_ai"
SCRATCH_ENV = "GOBBY_CATALOG_AI_SCRATCH"

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(
        not recorder.recording_requested(), reason="recording runs only with GOBBY_CORPUS_RECORD=1"
    ),
]


def test_record_catalog_ai() -> None:
    written = recorder.record_family(FAMILY, registry=SecretRegistry())
    assert {path.name for path in written} == {
        "capacity.json",
        "collectors.json",
        "embedding_reload.json",
        "llm_effects.json",
        "llm_more_effects.json",
        "quota.json",
        "refresh.json",
        "startup.json",
        "vision_effects.json",
    }, written
    scratch = os.environ.get(SCRATCH_ENV)
    if scratch:
        check = recorder.forward_reverse_check(
            FAMILY, registry=SecretRegistry(), scratch_root=Path(scratch)
        )
        assert check.differing == (), f"forward and reverse differ in {check.differing}"
