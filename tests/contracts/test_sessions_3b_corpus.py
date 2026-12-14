"""Require a pinned Python recording for each SES-3B contract case."""

import json
import re
from pathlib import Path
from typing import Any

CORPUS_DIR = Path(__file__).with_name("sessions_3b")
PROVENANCES = {"provider_fixture", "synthetic"}

HTTP_CASES = {
    "messages.head",
    "messages.tail",
    "messages.offset",
    "messages.limit_low",
    "messages.limit_high",
    "messages.archive_fallback",
    "messages.large_page_degraded",
    "messages.no_reader",
    "messages.unknown_session",
    "messages.remote_owner",
    "messages.unassigned_owner",
    "messages.unavailable_local_machine",
    "messages.confined_same_project",
    "messages.confined_foreign_project",
    "token_events.default",
    "token_events.limit_low",
    "token_events.limit_high",
    "token_events.tied_order",
    "token_events.api_calls",
    "token_events.legacy_columns",
    "token_events.since_empty",
    "token_events.since_valid",
    "token_events.since_malformed",
    "token_events.since_whitespace",
    "token_events.unknown_session",
    "token_events.confined_foreign_project",
}

SUMMARY_CASES = {
    "update_summary.missing_fields",
    "update_summary.unknown_session",
    "update_summary.no_service",
    "update_summary.success",
    "update_summary.preserve_markdown_and_provenance",
    "update_summary.verbatim_path",
    "update_summary.notify_after_commit",
    "update_summary.missing_row_no_notification",
    "update_summary.confined_post",
    "generate_summary.no_body",
    "generate_summary.unknown_session",
    "generate_summary.remote_owner",
    "generate_summary.provider_failure",
    "generate_summary.source_exception",
    "generate_summary.route_source_exception",
    "generate_summary.no_service",
    "generate_summary.internal_error",
    "generate_summary.concurrent_join",
    "generate_summary.confined_post",
}

MCP_CASES = {
    "mcp_get_messages.schema",
    "mcp_get_messages.full_content_noop",
    "mcp_get_messages.limit_low",
    "mcp_get_messages.limit_high",
    "mcp_get_messages.machine_refusal",
    "mcp_get_messages.confined_tool_door",
    "mcp_search_messages.schema",
    "mcp_search_messages.limit_low",
    "mcp_search_messages.limit_high",
    "mcp_search_messages.tied_groups",
    "mcp_search_messages.continuation",
    "mcp_search_messages.foreign_cursor",
    "mcp_search_messages.malformed_cursor",
    "mcp_search_messages.machine_refusal",
    "mcp_search_messages.confined_tool_door",
}

JOB_CASES = {
    "expiry.owned_step_order",
    "expiry.idle_threshold_equality",
    "expiry.orphan_handoff_threshold_equality",
    "expiry.released_handoff_only",
    "expiry.guarded_variable_deletion",
    "expiry.stale_threshold_equality",
    "expiry.empty_expiry_threshold_equality",
    "expiry.empty_prune_threshold_equality",
    "expiry.keep_sessions_parent",
    "expiry.keep_tasks_created_in",
    "expiry.keep_tasks_closed_in",
    "expiry.keep_tasks_claimed_by",
    "expiry.keep_memories_source",
    "expiry.keep_agent_runs_parent",
    "expiry.keep_agent_runs_child",
    "expiry.keep_agent_runs_claimed",
    "expiry.keep_workflow_audit_log",
    "expiry.keep_pending_approvals_when_present",
    "expiry.prune_unreferenced_control",
    "expiry.idle_failure",
    "expiry.orphan_handoff_failure",
    "expiry.guarded_variable_deletion_failure",
    "expiry.stale_failure",
    "expiry.empty_expiry_failure",
    "expiry.empty_prune_failure",
    "expiry.retire_hook_effects_continues",
    "processing.ascending_page_order",
    "processing.low_turn_fallback",
    "processing.nonhuman_fallback",
    "processing.remote_unchanged",
    "processing.unassigned_unchanged",
    "processing.stale_source_refusal",
    "processing.failure_limit_three",
    "processing.retry_without_duplicate_events",
    "processing.usage_ledger_dedupe",
    "processing.reported_run_timestamp_gate",
}

PROCESSOR_CASES = {
    "processor.lifecycle_order",
    "processor.sidecar_valid",
    "processor.sidecar_corrupt",
    "processor.sidecar_missing",
    "processor.sidecar_partial_tail",
    "processor.sidecar_source_replacement",
    "processor.interrupt_claude",
    "processor.interrupt_codex",
    "processor.interrupt_grok",
    "processor.usage_and_quota_once_caught_up",
    "processor.mirror_order_and_hold",
    "processor.hold_write_failure",
    "processor.mirror_failure_keeps_speech_and_broadcast",
    "processor.mirror_speech_broadcast_order",
}

CANDIDATE_CASES = {
    "messages.remote_owner",
    "messages.unassigned_owner",
    "messages.unavailable_local_machine",
    "messages.confined_foreign_project",
    "token_events.confined_foreign_project",
    "generate_summary.provider_failure",
    "generate_summary.source_exception",
    "generate_summary.route_source_exception",
}

POSITIVE_EFFECT_CASES = (
    JOB_CASES
    | PROCESSOR_CASES
    | {
        "update_summary.success",
        "update_summary.notify_after_commit",
        "generate_summary.no_body",
        "generate_summary.concurrent_join",
    }
)


def _recorded_cases(manifest_path: Path) -> dict[str, Any]:
    cases: dict[str, Any] = {}
    if manifest_path.is_file():
        for shard in sorted((CORPUS_DIR / "cases").glob("*.json")):
            shard_cases = json.loads(shard.read_text(encoding="utf-8"))
            duplicates = cases.keys() & shard_cases.keys()
            assert not duplicates, f"Duplicate SES-3B oracle cases: {sorted(duplicates)}"
            cases.update(shard_cases)
    return cases


def test_sessions_3b_records_complete_public_and_effect_matrix() -> None:
    manifest_path = CORPUS_DIR / "manifest.json"
    cases = _recorded_cases(manifest_path)
    required = HTTP_CASES | SUMMARY_CASES | MCP_CASES | JOB_CASES | PROCESSOR_CASES
    missing = required - cases.keys()
    assert not missing, f"Missing SES-3B oracle cases: {', '.join(sorted(missing))}"

    corpus = json.loads(manifest_path.read_text(encoding="utf-8"))
    oracle = corpus.get("oracle", {})
    assert oracle.get("language") == "python", "Expected a Python oracle recording"
    commit = oracle.get("commit")
    assert isinstance(commit, str) and re.fullmatch(r"[0-9a-f]{40}", commit), (
        "Expected the full Git SHA of the recorded Python oracle"
    )

    effect_cases = SUMMARY_CASES | JOB_CASES | PROCESSOR_CASES
    for case_id, case in cases.items():
        assert case.get("provenance") in PROVENANCES, case_id
        assert isinstance(case.get("request"), dict) and case["request"], case_id
        response = case.get("response", {})
        assert type(response.get("status")) is int and "body" in response, case_id
        if case_id in MCP_CASES:
            assert re.fullmatch(r"[0-9a-f]{64}", case.get("schema_hash", "")), case_id
        if case_id in effect_cases:
            assert isinstance(case.get("effects"), list), case_id
        if case_id in POSITIVE_EFFECT_CASES:
            assert case["effects"], f"Expected effects for {case_id}"
        if case_id in CANDIDATE_CASES:
            candidate = case.get("candidate_response", {})
            assert type(candidate.get("status")) is int and "body" in candidate, case_id
