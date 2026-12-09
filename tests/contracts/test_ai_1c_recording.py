"""Inventory and replay of the isolated provider maintenance characterization."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from tests.contracts.catalog import corpus

FIXTURE_ROOT = Path(__file__).parent / "fixtures" / "ai_1c"
REQUIRED = {
    "collectors": {
        *(
            f"collector_{provider}_{outcome}"
            for provider in ("agy", "claude", "codex", "droid", "grok")
            for outcome in ("ok", "source_failure")
        ),
        "refresh_prepare_seed",
        "refresh_provider_cooldown",
        "refresh_failed_sources",
        "refresh_coverage_audit",
    },
    "metadata": {"model_metadata_refresh", "metadata_empty", "metadata_duplicate_context"},
    "quota": {
        "capacity_get_fresh",
        "capacity_get_no_reporter_persisted",
        "capacity_get_no_reporter_empty",
        "capacity_refresh_transient_stale",
        "capacity_refresh_transient_unknown",
        "capacity_single_flight",
        "capacity_cas_retry",
        "capacity_cas_contention",
        "quota_alerts_after_commit",
        "quota_alerts_sink_failure",
        "quota_pane_generations",
    },
    "health": {"health_pending", "health_failure", "health_config_epoch"},
}


def _cases(root: Path) -> dict[str, list[dict[str, Any]]]:
    return {
        group: json.loads(path.read_text(encoding="utf-8"))["cases"] if path.exists() else []
        for group in REQUIRED
        for path in (root / f"{group}.json",)
    }


def _assert_inventory(groups: dict[str, list[dict[str, Any]]]) -> None:
    for group, required in REQUIRED.items():
        cases = groups[group]
        ids = {case["id"] for case in cases}
        assert not (missing := required - ids), (
            f"{group}: missing required vectors {sorted(missing)}"
        )
        assert len(ids) == len(cases), f"{group}: duplicate vector ID"
        for case in cases:
            assert case["target"].startswith("tests.contracts.catalog.catalog_ai."), case["id"]
            assert "expect" in case, case["id"]


def test_ai_1c_recordings_use_synthetic_edges_only() -> None:
    _assert_inventory(_cases(FIXTURE_ROOT))


def test_ai_1c_recording_matches_python() -> None:
    groups = _cases(FIXTURE_ROOT)
    _assert_inventory(groups)
    for cases in groups.values():
        for case in cases:
            assert corpus.replay_case(case) == case["expect"], case["id"]
