"""In-process catalog_ai cases: provider collectors, capability refresh, quota and startup reasons.

These effects have no daemon-visible answer, so each one is a call-log or vector case under
tests/contracts/catalog/catalog_ai/, replayed in process.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.contracts.catalog import corpus

FAMILY = "catalog_ai"
CASES = {str(case["id"]): case for case in corpus.load_family(FAMILY)}
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

COLLECTORS = ("agy", "claude", "codex", "droid", "grok")
EXPECTED: tuple[str, ...] = (
    *(
        f"collector_{provider}_{edge}"
        for provider in COLLECTORS
        for edge in ("ok", "source_failure")
    ),
    "refresh_prepare_seed",
    "refresh_all",
    "refresh_provider_cooldown",
    "refresh_failed_sources",
    "refresh_coverage_audit",
    "model_metadata_refresh",
    "capacity_get_fresh",
    "capacity_get_stale_refresh",
    "capacity_get_no_reporter_persisted",
    "capacity_get_no_reporter_empty",
    "capacity_refresh_transient_stale",
    "capacity_refresh_transient_unknown",
    "capacity_single_flight",
    "capacity_cas_retry",
    "capacity_cas_contention",
    "quota_alerts_after_commit",
    "quota_alerts_sink_failure",
    "embeddings_lmstudio_cli_missing_reason",
    "embeddings_ollama_not_found_reload",
    "chat_claude_tool_callback",
    "chat_droid_tool_callback",
    "vision_startup_sweep",
    "switch_lmstudio_missing_base",
    "decisions_malformed_reply",
    "decisions_log_state_redaction",
    "generate_breaker_opens",
    "generate_retry_after_breaker",
    "generate_claude_usage",
    "generate_agy_models",
    "decisions_workers_choice",
    "switch_start_journal_round_trip",
    "switch_abort_running_staging",
    "config_switch_mutation_blocked",
    "vision_claude_upload",
    "vision_codex_responses",
    "vision_hostile_filename",
    "vision_upload_parent_segment_filename",
    "vision_temp_mode_and_cleanup",
)


def test_inproc_has_cases() -> None:
    assert CASES, "the catalog_ai family has no recorded in-process case"


def test_family_policy_records_binary_seed_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert (
        "Rust seed loader must accept content_base64 file seeds "
        "(tests/contracts/recorder_v3_seeds.py, key content_base64)"
    ) in policy.read_text(encoding="utf-8")


def test_family_policy_records_loopback_request_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert (
        "Rust replay must expand @loopback:<name>@ in request templates "
        "to the fake's base URL at send time"
    ) in policy.read_text(encoding="utf-8")


def test_family_policy_records_request_order_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert 'Rust replay must honour provider_loopback match order "request"' in policy.read_text(
        encoding="utf-8"
    )


@pytest.mark.parametrize("case_id", EXPECTED)
def test_named_case_is_recorded(case_id: str) -> None:
    assert case_id in CASES, f"{case_id} is not recorded"
    assert "expect" in CASES[case_id], f"{case_id} has no recorded expect block"


@pytest.mark.parametrize("case_id", list(CASES) or [NO_CASE])
def test_inproc_case(case_id: str) -> None:
    assert case_id in CASES, "the catalog_ai family has no recorded in-process case"
    case = CASES[case_id]
    assert corpus.replay_case(case) == case["expect"], f"{case_id} replays a different answer"


def test_family_policy_records_restart_replay_debt() -> None:
    policy = Path(__file__).parent / "catalog" / FAMILY / "family-policy.md"
    assert (
        "Rust replay must honor restart_daemon by waiting for the declared held request, "
        "crashing only the run's own daemon, dropping the held request, and continuing on a "
        "fresh client with the same database, run root, and fakes."
    ) in policy.read_text(encoding="utf-8")
