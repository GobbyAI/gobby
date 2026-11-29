"""Require the catalog's named generation, chat, vision, decision and switch recordings."""

from __future__ import annotations

import pytest

from tests.contracts import pilot_family, pilot_policy
from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_ai import llm_cases
from tests.contracts.test_catalog_replay_ai import CASES, FAMILY, recorded_name

DEFERRED = {
    **{
        f"{FAMILY}_switch_start_{name}": llm_cases.CRASH_DEFERRED_REASON
        for name in llm_cases.CRASH_POINTS
    },
    **{
        f"{FAMILY}_chat_{name}": "Session-bound grant seeding is credential work for a Claude seat."
        for name in llm_cases.BEHAVIOUR["chat"]
        if name
        not in (
            "missing_session",
            "invalid_request_id",
            "claude_tool_callback",
            "droid_tool_callback",
        )
    },
    **{
        f"{FAMILY}_{surface}_{name}": "A binary file seed is required."
        for surface, names in {
            "vision": (
                "claude_upload",
                "local_upload",
                "codex_responses",
                "hostile_filename",
                "error_mapping",
                "invalid_description",
                "temp_mode_and_cleanup",
            ),
            "decisions": ("box", "box_dimensions"),
        }.items()
        for name in names
    },
    **{
        f"{FAMILY}_switch_start_{name}": (
            "The daemon harness needs a Qdrant hold seed and a post-answer Qdrant state capture."
        )
        for name in (
            "complete",
            "legacy_bare_flip",
            "legacy_resume_flip",
            "gc_legacy_alias",
            "gc_generation_acks",
        )
    },
    f"{FAMILY}_switch_abort_already_flipping": (
        "The daemon harness needs a Qdrant hold seed to pause the flip before abort."
    ),
    **{
        f"{FAMILY}_switch_start_{name}": (
            "The daemon harness substitutes loopback URLs in startup config only. This request "
            "needs its fake's runtime URL in the HTTP body."
        )
        for name in ("lmstudio_loaded_model", "lmstudio_model_count")
    },
}
CANNOT_RECORD = {
    f"{FAMILY}_chat_claude_tool_callback": "chat_claude_tool_callback",
    f"{FAMILY}_chat_droid_tool_callback": "chat_droid_tool_callback",
    f"{FAMILY}_vision_startup_sweep": "vision_startup_sweep",
    f"{FAMILY}_switch_start_lmstudio_missing_base": "switch_lmstudio_missing_base",
    f"{FAMILY}_decisions_malformed_reply": "decisions_malformed_reply",
    f"{FAMILY}_decisions_log_state_redaction": "decisions_log_state_redaction",
    f"{FAMILY}_generate_breaker_opens": "generate_breaker_opens",
    f"{FAMILY}_generate_retry_after_breaker": "generate_retry_after_breaker",
    f"{FAMILY}_generate_claude_usage": "generate_claude_usage",
    f"{FAMILY}_generate_agy_models": "generate_agy_models",
    f"{FAMILY}_decisions_workers_choice": "decisions_workers_choice",
    f"{FAMILY}_switch_start_journal_round_trip": "switch_start_journal_round_trip",
    f"{FAMILY}_config_switch_mutation_blocked": "config_switch_mutation_blocked",
    f"{FAMILY}_switch_abort_running_staging": "switch_abort_running_staging",
}
EXPECTED = {
    f"{FAMILY}_{surface}_{name}": llm_cases.SURFACES[surface]
    for surface, names in llm_cases.BEHAVIOUR.items()
    for name in names
}
RECORDED = {
    name: key
    for name, key in EXPECTED.items()
    if name not in DEFERRED and name not in CANNOT_RECORD
}


@pytest.mark.parametrize("name", RECORDED)
def test_named_llm_case(name: str) -> None:
    case_name = recorded_name(name)
    assert case_name in CASES, f"{case_name} is not recorded"
    assert CASES[case_name]["ledger_key"] == RECORDED[name]
    assert f"{case_name}.json" in (pilot_family.pin(FAMILY, "CATALOG_AI") or ())
    families = pilot_policy.load_family_policies()
    policy = pilot_policy.effective_policy(pilot_policy.load_policy(), families)
    kind, selector = RECORDED[name].split(" ", 1)
    if kind == "HTTP":
        method, route = selector.split(" ", 1)
        assert selector in families[FAMILY]["admits"] or any(
            row == {"method": method, "route": route}
            for rows in policy.get("routes", {}).values()
            for row in rows
        ), f"{selector} has no family policy row"
    else:
        server, tool = selector.split(":", 1)
        assert any(
            row == {"server": server, "tool": tool}
            for rows in policy.get("tools", {}).values()
            for row in rows
        ), f"{selector} has no family policy row"


@pytest.mark.parametrize("name", DEFERRED)
def test_deferred_llm_case(name: str) -> None:
    assert DEFERRED[name]
    assert recorded_name(name) not in CASES


@pytest.mark.parametrize("name", CANNOT_RECORD)
def test_cannot_record_has_owned_evidence(name: str) -> None:
    assert recorded_name(name) not in CASES
    rows = pilot_policy.load_family_policies()[FAMILY]["cannot_record"]
    owned = [row for row in rows if name in row["item"]]
    assert len(owned) == 1, f"{name} has no single cannot_record row"
    assert owned[0]["owner"]
    evidence = CANNOT_RECORD[name]
    assert evidence in owned[0]["reason"]
    assert any(case["id"] == evidence for case in corpus.load_family(FAMILY))
