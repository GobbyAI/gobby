"""The catalog_plans corpus: plan registry, plan-file validation and the render mechanism.

Each test reads the committed v3 corpus, the pin module and the family policy file. Each one
first requires the case, pin or policy row it reads, so none passes on an absent corpus.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy

FAMILY = "catalog_plans"
PREFIX = f"{FAMILY}_"
PIN_MODULE = FAMILY
PIN_NAME = "CATALOG_PLANS"
PLANS_SERVER = "gobby-plans"
OPS_SERVER = "gobby-tasks-ops"
RENDER_OWNER = "#25987"
SWEEP_NOTE_KEY = "cannot_port_as_written"
SWEEP_FILE = "hardcoded-role-sweep-2026-11-24.md"

REGISTRY_TOOLS = (
    "create_plan",
    "get_plan",
    "list_plans",
    "archive_plan",
    "update_plan_hash",
    "regenerate_coverage_manifest",
    "delete_plan",
    "validate_plan",
)
EVIDENCE_TOOLS = (
    "prepare_plan_review_round",
    "get_plan_review_snapshot",
    "bind_static_review_seats",
    "expire_plan_review_evidence",
    "verify_plan_unchanged",
    "derive_plan_review_manifest",
    "derive_plan_handoff_manifest",
    "apply_plan_handoff_manifest",
    "validate_plan_review_coverage",
    "apply_plan_review_manifest",
    "render_plan_changelog_round",
    "append_plan_changelog_round",
    "finalize_plan_review_evidence",
    "apply_plan_review_repairs",
    "checkpoint_plan_review_lesson_mint",
)
# The identity-bound evidence tools and the sweep rows each one's note must name. The snapshot
# read takes only an evidence id and returns no identity field, so it carries no note.
SWEEP_ROWS: dict[str, tuple[int, ...]] = {
    "bind_static_review_seats": (45, 48),
    "apply_plan_review_manifest": (45,),
    "expire_plan_review_evidence": (45,),
    "append_plan_changelog_round": (46,),
    "apply_plan_review_repairs": (46,),
    "finalize_plan_review_evidence": (47,),
    "checkpoint_plan_review_lesson_mint": (47,),
}

REGISTRY_CASES = (
    "list_tools_gobby_plans",
    "create_plan_ok",
    "create_plan_invalid_kind",
    "create_plan_without_root_task_ref",
    "create_plan_duplicate",
    "create_plan_reactivate_archived",
    "get_plan_by_id",
    "get_plan_by_ref",
    "get_plan_not_found",
    "list_plans_state_filter",
    "list_plans_by_project",
    "archive_plan_ok",
    "archive_plan_with_reason",
    "delete_plan_ok",
    "update_plan_hash_match",
    "update_plan_hash_drift",
    "regenerate_coverage_manifest_ok",
    "validate_plan_valid",
    "validate_plan_missing_file",
    "validate_plan_contract_invalid",
    "validate_plan_with_warning",
)
# The round-preparing tool takes only its two path refusals; every
# other evidence tool takes one happy path and one refusal.
EVIDENCE_CASES = (
    *(
        f"{tool}_{outcome}"
        for tool in EVIDENCE_TOOLS
        if tool != "prepare_plan_review_round"
        for outcome in ("ok", "refused")
    ),
    "prepare_plan_review_round_outside_root",
    "prepare_plan_review_round_symlinked_path",
)
VALIDATION_CASES = (
    "validate_plan_file_phase_heading_p_form",
    "validate_plan_file_phase_heading_word_form",
    "validate_plan_file_phase_heading_number_form",
    "validate_plan_file_marker_without_entries",
    "validate_plan_file_no_deliverables",
    "validate_plan_file_warnings_as_errors",
    "validate_plan_file_missing_acceptance_artifacts",
    "validate_plan_file_symbol_validation",
    "validate_plan_file_compile_regression_fixture",
    "validate_plan_file_routing_bridge_fixture",
    "validate_plan_file_missing_file",
)
# The render mechanism through a synthetic template: the override route stores the caller's
# template, and an expansion run rendering it fails before any model call.
RENDER_HTTP_CASES = (
    "prompt_override_save_synthetic_template",
    "prompt_override_empty_content_refused",
)
RENDER_MCP_CASES = (
    "render_synthetic_template_missing_variable",
    "render_synthetic_template_sandbox_refused",
)
# Every render case sends PUT /api/config/prompts/<prompt path>, which the send policy does
# not yet match to its {path:path} inventory route, so it refuses the send. These cases are
# recorded once the policy matches that route, and are not required until then.
DEFERRED_CASES = (
    *(f"{PREFIX}mcp_{case}" for case in RENDER_MCP_CASES),
    *(f"{PREFIX}http_{case}" for case in RENDER_HTTP_CASES),
)
NAMED_CASES = tuple(
    f"{PREFIX}mcp_{case}" for case in (*REGISTRY_CASES, *EVIDENCE_CASES, *VALIDATION_CASES)
)


def _cases() -> dict[str, dict[str, Any]]:
    cases = {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _family_policy() -> Mapping[str, Any]:
    families = pilot_policy.load_family_policies()
    assert FAMILY in families, f"tests/contracts/family_policy/{FAMILY}.json does not exist"
    return families[FAMILY]


def _family_tools() -> dict[tuple[str, str], Mapping[str, Any]]:
    return {
        (str(entry["server"]), str(entry["tool"])): entry
        for entries in _family_policy().get("tools", {}).values()
        for entry in entries
    }


def test_named_cases_are_distinct() -> None:
    assert len(set(NAMED_CASES)) == len(NAMED_CASES), "a named case id repeats"


def test_family_declared_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare {FAMILY} as a python proxy family"
    )
    assert FAMILY in manifest.get("startup", {}), f"the manifest has no {FAMILY} startup entry"


@pytest.mark.parametrize("name", NAMED_CASES)
def test_named_case_recorded(name: str) -> None:
    cases = {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}
    assert name in cases, f"{name} is not a recorded {FAMILY} case"


@pytest.mark.parametrize("name", DEFERRED_CASES)
def test_deferred_case_is_named_once_recorded(name: str) -> None:
    cases = {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}
    assert name not in cases, f"{name} is recorded, so it belongs in NAMED_CASES"


def test_cases_carry_the_family_prefix() -> None:
    wrong = [name for name in _cases() if not name.startswith(PREFIX)]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_pins_match_the_manifest() -> None:
    pinned = pilot_family.pin(PIN_MODULE, PIN_NAME)
    assert pinned is not None, f"tests/contracts/v3_pins/{PIN_MODULE}.py has no {PIN_NAME}"
    files = pilot_family.case_file_names(list(_cases().values()))
    assert list(pinned) == files, f"{PIN_NAME} differs from the manifest's {FAMILY} cases"
    everything = pilot_family.pin(None, "ALL") or ()
    absent = [name for name in files if name not in everything]
    assert not absent, f"v3_pins ALL lacks {absent}"


def test_cases_name_no_bundled_definition() -> None:
    findings = pilot_family.bundled_name_findings(list(_cases().values()), [FAMILY])
    assert not findings, f"{FAMILY} cases name bundled definitions: {findings}"


def test_policy_lists_every_plans_tool() -> None:
    known = set(_family_tools())
    wanted = {(PLANS_SERVER, tool) for tool in (*REGISTRY_TOOLS, *EVIDENCE_TOOLS)}
    wanted.add((OPS_SERVER, "validate_plan_file"))
    absent = sorted(wanted - known)
    assert not absent, f"the {FAMILY} policy tools blocks lack {absent}"


@pytest.mark.parametrize("tool", sorted(SWEEP_ROWS))
def test_identity_bound_tool_carries_its_sweep_note(tool: str) -> None:
    entry = _family_tools().get((PLANS_SERVER, tool))
    assert entry is not None, f"the {FAMILY} policy does not list {PLANS_SERVER}:{tool}"
    note = entry.get(SWEEP_NOTE_KEY)
    assert isinstance(note, str) and SWEEP_FILE in note, (
        f"{tool} carries no {SWEEP_NOTE_KEY} note naming {SWEEP_FILE}"
    )
    missing = [row for row in SWEEP_ROWS[tool] if f"row {row}" not in note]
    assert not missing, f"the {tool} note names no sweep row {missing}"


def test_rendered_bytes_are_a_cannot_record_row() -> None:
    # A successful render's bytes reach only the model, whose received arguments no case
    # matches on, so only those bytes are a cannot_record row; the refusals are cases.
    rows = [
        row
        for row in _family_policy().get("cannot_record", [])
        if all(
            word in str(row.get("item", "")) for word in ("rendered bytes", "synthetic template")
        )
    ]
    assert len(rows) == 1, f"the {FAMILY} policy holds {len(rows)} rendered-bytes rows"
    row = rows[0]
    assert str(row.get("reason", "")).strip(), "the rendered-bytes row gives no reason"
    assert RENDER_OWNER in str(row.get("owner", "")), (
        f"the rendered-bytes row names no {RENDER_OWNER}"
    )
