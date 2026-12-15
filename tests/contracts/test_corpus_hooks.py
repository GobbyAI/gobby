"""The hook-envelope corpus: effect vectors, managed ingress controls, the claim fence.

Every envelope is posted for a seeded managed seat with synthetic rules. Each test first
requires the family or its cases to exist, so none passes on an absent corpus.
"""

from __future__ import annotations

import typing
import uuid
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.definitions import (
    PYTHON_SCHEMA_ONLY_RULE_EFFECT_TYPES,
    RuleDefinitionBody,
    RuleEffect,
)
from tests.contracts import pilot_family, pilot_scan

FAMILY = "hooks"
SEAT_AGENT = "synthetic-hook-seat"
RULE_PREFIX = "synthetic-hook-"
RUN_PLACEHOLDER = "@run_id:seat@"
# The gated types, each with its positive case; its two controls share the subject.
GATED = {
    "stop": "hooks_stop_claimed_blocked",
    "session_end": "hooks_session_end_lock_label",
    "after_agent": "hooks_after_agent_applied",
}
CONTROLS = ("missing_run", "mismatched_run")
GATED_PREFIXES = tuple(f"hooks_{subject}_" for subject in GATED)
START_HOOKS = frozenset({"session-start", "SessionStart"})
FENCE_REFUSALS = {
    "hooks_fence_operator_unpinned": "session_startup_unpinned",
    "hooks_fence_operator_mismatch": "session_claimant_mismatch",
}
FENCE_ADMITTED = "hooks_fence_agent_run_unfenced"
PEER_TAG = "scope:peer-resolvable"
ALLOWING = frozenset({None, "allow", "approve"})


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the hooks corpus has no recorded case"
    return cases


def _effect_types() -> tuple[str, ...]:
    declared = tuple(
        str(name) for name in typing.get_args(RuleEffect.model_fields["type"].annotation)
    )
    assert PYTHON_SCHEMA_ONLY_RULE_EFFECT_TYPES <= set(declared)
    return tuple(name for name in declared if name not in PYTHON_SCHEMA_ONLY_RULE_EFFECT_TYPES)


def _input_data(case: Mapping[str, Any]) -> Mapping[str, Any]:
    body = pilot_family.request_body(case)
    data = body.get("input_data") if isinstance(body, Mapping) else None
    return data if isinstance(data, Mapping) else {}


def _run_id(case: Mapping[str, Any]) -> Any:
    context = _input_data(case).get("terminal_context")
    return context.get("gobby_agent_run_id") if isinstance(context, Mapping) else None


def _hook_type(case: Mapping[str, Any]) -> str | None:
    body = pilot_family.request_body(case)
    value = body.get("hook_type") if isinstance(body, Mapping) else None
    return value if isinstance(value, str) else None


def _answer(case: Mapping[str, Any]) -> Mapping[str, Any]:
    response = case.get("response")
    body = response.get("body") if isinstance(response, Mapping) else None
    return body if isinstance(body, Mapping) else {}


def _shows_effect(case: Mapping[str, Any]) -> bool:
    answer = _answer(case)
    written = {key for key, value in answer.items() if value not in (None, "", [], {})}
    return (
        pilot_family.has_recorded_delta(case)
        or answer.get("decision") not in ALLOWING
        or bool(written - {"decision", "continue"})
    )


def _is_canonical_uuid(value: Any) -> bool:
    try:
        return isinstance(value, str) and str(uuid.UUID(value)) == value
    except ValueError:
        return False


def test_hooks_family_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the hooks family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the hooks family is not shared"
    assert "definitions" in pilot_family.startup(FAMILY), "the hooks startup declares nothing"
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith("hooks_")]
    assert not wrong, f"hooks cases outside the family prefix: {wrong}"


def test_each_effect_type_has_applied_and_skipped_case() -> None:
    names = {str(case["name"]) for case in _cases()}
    missing: list[str] = []
    for effect in _effect_types():
        if effect == "block":
            if not any(n.endswith("_blocked") for n in names) or not any(
                n.endswith("_allowed") for n in names
            ):
                missing.append("block")
            continue
        for outcome in ("applied", "skipped"):
            if f"hooks_{effect}_{outcome}" not in names:
                missing.append(f"{effect}/{outcome}")
    assert not missing, f"effect types without their two vectors: {missing}"


def test_hook_definitions_declared_and_inventory_holds(tmp_path: Path) -> None:
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert set(agents) == {"default", SEAT_AGENT}, f"the hooks startup declares {sorted(agents)}"
    selectors = agents[SEAT_AGENT]["definition"]["workflows"]["rule_selectors"]
    assert selectors["include"] == [f"name:{RULE_PREFIX}*"], "the seat selects other rules"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    rules = pilot_family.definitions(entry, "rules")
    assert rules, "the hooks startup declares no rule"
    for rule in rules:
        assert str(rule["name"]).startswith(RULE_PREFIX), f"{rule['name']} is not a hook rule"
        RuleDefinitionBody.model_validate(rule["definition"])
    declared_types = {
        str(effect["type"]) for rule in rules for effect in rule["definition"].get("effects", [])
    }
    assert declared_types == set(_effect_types()), "the hook rules do not cover every effect type"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), f"undeclared rows after the hooks startup: {check.undeclared}"
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_gated_types_have_positive_and_two_controls() -> None:
    names = {str(case["name"]) for case in _cases()}
    missing = [
        name
        for subject, positive in GATED.items()
        for name in (positive, *(f"hooks_{subject}_{c}_discarded" for c in CONTROLS))
        if name not in names
    ]
    assert not missing, f"gated hook types without their positive and controls: {missing}"


def test_gated_positive_cases_show_effect_or_delta() -> None:
    positives = [
        case
        for case in _cases()
        if str(case["name"]).startswith(GATED_PREFIXES)
        and not str(case["name"]).endswith("_discarded")
    ]
    assert positives, "no gated hook case is recorded"
    bare = [str(case["name"]) for case in positives if not _shows_effect(case)]
    assert not bare, f"gated cases counted as processed with a bare allow: {bare}"


def test_discarded_cases_never_counted_allowed() -> None:
    discarded = [case for case in _cases() if str(case["name"]).endswith("_discarded")]
    assert len(discarded) == len(GATED) * len(CONTROLS), (
        f"{len(discarded)} discarded controls are recorded"
    )
    wrong = [
        str(case["name"])
        for case in discarded
        if pilot_family.has_recorded_delta(case)
        or _answer(case).get("decision") not in ALLOWING
        or any(part in str(case["name"]) for part in ("_allowed", "_applied"))
    ]
    assert not wrong, f"discarded controls that show an effect or count as allowed: {wrong}"


def test_hook_envelopes_carry_canonical_run_id_placeholder() -> None:
    wrong: list[str] = []
    seated = [c for c in _cases() if str(c.get("credential", "")).startswith("agent_run:")]
    assert seated, "no hook envelope is posted for the managed seat"
    for case in seated:
        name = str(case["name"])
        value = _run_id(case)
        if "_missing_run_" in name:
            ok = value is None
        elif "_mismatched_run_" in name:
            ok = value != RUN_PLACEHOLDER and _is_canonical_uuid(value)
        else:
            ok = value == RUN_PLACEHOLDER
        if not ok:
            wrong.append(name)
    assert not wrong, f"envelopes whose run identity is not the expected form: {wrong}"


def test_hooks_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin("hooks", "HOOKS")
    assert pinned is not None, "the hooks pin module is absent"
    assert sorted(pinned) == sorted(files), "the hooks pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "hooks cases are not in the full pin"


def test_hooks_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"hooks files name bundled definitions: {findings}"


def test_hooks_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"hooks cases touching global state: {problems}"


def test_fence_cases_are_non_start_and_name_their_precondition() -> None:
    fence = {str(c["name"]): c for c in _cases() if str(c["name"]).startswith("hooks_fence_")}
    assert set(fence) == {*FENCE_REFUSALS, FENCE_ADMITTED}, f"fence cases: {sorted(fence)}"
    for name, case in fence.items():
        assert _hook_type(case) not in START_HOOKS, f"{name} posts a start hook"
    for name, code in FENCE_REFUSALS.items():
        case = fence[name]
        assert case.get("credential") == "operator", f"{name} is not posted as the operator"
        assert PEER_TAG in (case.get("tags") or []), f"{name} does not name its precondition"
        assert pilot_family.http_status(case) == 403, f"{name} is not refused"
        assert _answer(case).get("code") == code, f"{name} answers another refusal"
    admitted = fence[FENCE_ADMITTED]
    assert str(admitted.get("credential", "")).startswith("agent_run:"), "the unfenced case"
    assert pilot_family.succeeded(admitted), "the unfenced envelope is refused"


def test_sentinel_hooks_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))
    assert not hits, f"hooks files hold refused shapes: {hits}"
    raw = [
        str(case["name"])
        for case in cases
        if _run_id(case) is not None
        and "_mismatched_run_" not in str(case["name"])
        and _run_id(case) != RUN_PLACEHOLDER
    ]
    assert not raw, f"hook cases that hold a raw run id: {raw}"
