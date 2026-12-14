"""Inventory and replay of the isolated provider maintenance characterization."""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
from typing import Any, Literal

import pytest

from gobby.config.ai import GenerationEndpointConfig
from gobby.providers.capacity_service import ProviderCapacityService
from gobby.providers.quota_signals import PaneQuotaHint
from gobby.servers.generation_endpoint_health import GenerationEndpointHealthCoordinator
from gobby.servers.local_provider_models import generation_endpoint_probe_result
from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_ai.capacity_targets import Clock, RaceStorage, _inline
from tests.contracts.catalog.catalog_ai.plain import instant, plain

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


def _assert_required_ids(group: str, required: set[str], ids: set[str]) -> None:
    assert not (missing := required - ids), f"{group}: missing required vectors {sorted(missing)}"


def _assert_inventory(groups: dict[str, list[dict[str, Any]]]) -> None:
    for group, required in REQUIRED.items():
        cases = groups[group]
        ids = {case["id"] for case in cases}
        _assert_required_ids(group, required, ids)
        assert len(ids) == len(cases), f"{group}: duplicate vector ID"
        for case in cases:
            assert case["target"].startswith("tests.contracts.catalog.catalog_ai.") or case[
                "target"
            ] in {
                "tests.contracts.test_ai_1c_recording:health_scenario",
                "tests.contracts.test_ai_1c_recording:quota_pane_generations",
            }, case["id"]
            assert case.get("expect"), case["id"]


def test_ai_1c_recordings_use_synthetic_edges_only() -> None:
    groups = _cases(FIXTURE_ROOT)
    _assert_inventory(groups)
    incomplete = {name: list(cases) for name, cases in groups.items()}
    removed = incomplete["collectors"].pop(0)
    with pytest.raises(AssertionError, match=f"missing required vectors.*{removed['id']}"):
        _assert_inventory(incomplete)


def test_ai_1c_missing_vector_fails_inventory() -> None:
    # Exercise the exact inventory guard on IDs only. No corpus loading or replay.
    required = REQUIRED["collectors"]
    _assert_required_ids("collectors", required, set(required))
    removed = "refresh_prepare_seed"
    with pytest.raises(AssertionError, match=f"missing required vectors.*{removed}"):
        _assert_required_ids("collectors", required, required - {removed})


def test_ai_1c_recording_matches_python() -> None:
    groups = _cases(FIXTURE_ROOT)
    _assert_inventory(groups)
    for cases in groups.values():
        for case in cases:
            assert corpus.replay_case(case) == case["expect"], case["id"]


async def quota_pane_generations() -> dict[str, Any]:
    """Record only synthetic occurrence admission and lifecycle in the in-memory store."""
    clock = Clock(instant("2026-08-04T12:00:00+00:00"))
    store = RaceStorage(clock)
    service = ProviderCapacityService(
        store, reporters={}, support_resolvers={}, clock=clock, run_db=_inline
    )
    hint = PaneQuotaHint("agy", "synthetic occurrence", "possible_limit", clock())
    first = await service.observe_pane_hint(hint, generation="old", owner="owner-a")
    duplicate = await service.observe_pane_hint(hint, generation="old", owner="owner-a")
    live = await service.observe_pane_hint(hint, generation="live", owner="owner-a")
    other = await service.observe_pane_hint(hint, generation="other", owner="owner-b")
    await service.retire_pane_generations("agy", ["live"], owner="owner-a")
    return {
        "admitted": [first, duplicate, live, other],
        "writes": plain(store.writes),
        "row": store.row("agy"),
    }


async def health_scenario(*, mode: Literal["pending", "failure", "epoch"]) -> dict[str, Any]:
    """Use a controlled probe, never a network client or a configured endpoint."""
    endpoints = {
        "local": GenerationEndpointConfig(api_base="http://127.0.0.1:1/v1", model="fixture-a")
    }
    started = asyncio.Event()
    release = asyncio.Event()
    calls: list[list[str]] = []
    between: list[dict[str, Any]] = []
    stopped = False

    async def probe(current: dict[str, GenerationEndpointConfig]) -> list[dict[str, Any]]:
        nonlocal stopped, between
        calls.append([endpoint.model for endpoint in current.values()])
        if mode == "failure":
            stopped = True
            raise RuntimeError("fixture probe unavailable")
        if mode == "epoch" and len(calls) == 1:
            started.set()
            await release.wait()
        else:
            between = coordinator.snapshot()
            stopped = True
        rows = []
        for name, endpoint in current.items():
            row = generation_endpoint_probe_result(name, endpoint)
            row.update(healthy=True, served_model=endpoint.model, model_count=1)
            rows.append(row)
        return rows

    coordinator = GenerationEndpointHealthCoordinator(lambda: endpoints, probe=probe)
    pending = coordinator.snapshot()
    if mode == "pending":
        return {"pending": pending, "calls": calls}
    if mode == "epoch":
        async with asyncio.TaskGroup() as group:
            group.create_task(coordinator.run(lambda: stopped))
            await started.wait()
            endpoints["local"] = GenerationEndpointConfig(
                api_base="http://127.0.0.1:1/v1", model="fixture-b"
            )
            coordinator.configuration_changed()
            release.set()
    else:
        await coordinator.run(lambda: stopped)
    return {"pending": pending, "between": between, "final": coordinator.snapshot(), "calls": calls}


@pytest.mark.skipif(os.environ.get("GOBBY_AI_1C_RECORD") != "1", reason="explicit recording only")
def test_record_ai_1c_new_vectors() -> None:
    """Fill only the new synthetic inputs; landed recordings stay byte-for-byte equivalent."""
    new_ids = {
        *(
            f"collector_{provider}_source_failure"
            for provider in ("agy", "claude", "codex", "droid", "grok")
        ),
        "metadata_empty",
        "metadata_duplicate_context",
        "quota_pane_generations",
        "health_pending",
        "health_failure",
        "health_config_epoch",
    }
    for name, cases in _cases(FIXTURE_ROOT).items():
        for case in cases:
            if case["id"] in new_ids:
                recorded = corpus.replay_case(case)
                assert "result" in recorded, (case["id"], recorded)
                case["expect"] = recorded
        (FIXTURE_ROOT / f"{name}.json").write_text(
            json.dumps({"schema_version": 1, "cases": cases}, indent=2) + "\n",
            encoding="utf-8",
        )
