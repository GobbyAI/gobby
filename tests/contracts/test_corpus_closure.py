"""The closure corpus: one allowed and one blocked vector per closure subject, through the daemon.

Subjects are the closure facts, the snapshot roots and the helpers the closure engine exposes;
roots and helpers are read from the engine itself. Installed project-policy writers live in
their own startup groups. Each test first requires its family, rules or cases to exist.
"""

from __future__ import annotations

import fnmatch
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.tasks.closure_policy import ClosureSnapshot, build_closure_condition_helpers
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.rule_validation import validate_rule
from tests.contracts import pilot_family, pilot_scan

FAMILIES = ("closure", "closure_nodefault")
POLICY_GROUPS = {"policy_installed": "installed", "policy_untrusted": "custom"}
POLICY_CASES = {
    "closure_project_policy_allowed": None,
    "closure_project_policy_blocked": "policy_installed",
    "closure_project_policy_available_allowed": "policy_installed",
    "closure_project_policy_available_blocked": "policy_untrusted",
}
CLOSE_FACTS = (
    "closure_intent",
    "superseded_by",
    "repository_available",
    "commit_shas",
    "candidate_commit_sha",
    "candidate_covers_linked_commits",
    "attribution_complete",
    "task_files_clean",
    "dirty_checkouts",
    "unavailable_checkouts",
    "integration_ancestry",
    "candidate_paths",
    "candidate_paths_available",
    "children",
    "children_closed",
    "descendants",
    "descendants_closed",
    "subtree_revision",
    "claimants",
    "project_policy",
    "project_policy_available",
    "landing_receipts",
)
LAND_FACTS = (
    "integration_branch",
    "integration_base",
    "candidate_contains_integration_base",
    "integration_path_grant",
)
# Subjects with no allowed form, each recorded once as blocked. A closure rule whose effect is
# not a block is refused when it is stored, so closure never sees one and no case records it.
BLOCKED_ONLY = ("when_exception",)
CLOSE_REFUSALS = (
    "task_not_found",
    "no_session_context",
    "invalid_session",
    "task_close_scope_forbidden",
    "task_protected",
    "close_state_changed",
)
SPECIAL_RULES = {"synthetic-raises-when": "synthetic-closer-raises"}
CLOSER_SEATS = ("synthetic-closer", "synthetic-noland")
EXPECTED_AGENTS = {"default", *CLOSER_SEATS, *SPECIAL_RULES.values()}
POLICY_VARIABLE = "project_policy"
# The one validator warning a synthetic definition may carry: a name the dry run cannot resolve.
UNRESOLVED = "unresolved"


def _cases(*families: str) -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*families)
    assert cases, f"the {', '.join(families)} corpus has no recorded case"
    return cases


def _roots() -> tuple[str, ...]:
    fields = [name for name in ClosureSnapshot.model_fields if name != "facts"]
    return (*fields, "all_attestations")


def _helpers() -> tuple[str, ...]:
    return tuple(build_closure_condition_helpers({}))


def _paired_subjects() -> list[str]:
    return [
        *CLOSE_FACTS,
        *LAND_FACTS,
        "land_candidate_paths",
        *(f"root_{root}" for root in _roots()),
        *(f"helper_{helper}" for helper in _helpers()),
        "block_effect",
    ]


def _expected_names() -> set[str]:
    paired = {f"closure_{s}_{o}" for s in _paired_subjects() for o in ("allowed", "blocked")}
    blocked = {f"closure_{subject}_blocked" for subject in BLOCKED_ONLY}
    refusals = {f"closure_{code}_blocked" for code in CLOSE_REFUSALS}
    return paired | blocked | refusals


def _rules(entry: Mapping[str, Any]) -> list[dict[str, Any]]:
    return pilot_family.definitions(entry, "rules")


def _writes_policy(rule: Mapping[str, Any]) -> bool:
    effects = (rule.get("definition") or {}).get("effects", []) or []
    return any(
        effect.get("type") == "set_variable" and effect.get("variable") == POLICY_VARIABLE
        for effect in effects
    )


def _selected(agent: Mapping[str, Any], names: list[str]) -> set[str]:
    selectors = agent["definition"]["workflows"]["rule_selectors"]

    def matches(patterns: list[str], name: str) -> bool:
        return any(
            fnmatch.fnmatchcase(name, p.removeprefix("name:"))
            if p.startswith("name:")
            else p == "*"
            for p in patterns
        )

    return {
        name
        for name in names
        if matches(selectors.get("include", ["*"]), name)
        and not matches(selectors.get("exclude", []), name)
    }


def test_closure_families_in_manifest() -> None:
    manifest = pilot_family.manifest()
    for family in FAMILIES:
        declared = manifest.get("families", {}).get(family)
        assert declared == {"parity": "proxy", "origin": "python"}, (
            f"the manifest does not declare the {family} family as a python proxy family"
        )
        assert family in manifest.get("shared_families", []), f"{family} is not a shared family"
        assert "definitions" in pilot_family.startup(family), f"the {family} startup is empty"
    wrong = [c["name"] for c in _cases(*FAMILIES) if not str(c["name"]).startswith("closure_")]
    assert not wrong, f"closure cases outside the family prefix: {wrong}"


def test_each_fact_root_and_helper_has_allowed_and_blocked() -> None:
    names = {str(case["name"]) for case in _cases("closure")}
    missing = [
        f"{subject}/{outcome}"
        for subject in _paired_subjects()
        for outcome in ("allowed", "blocked")
        if f"closure_{subject}_{outcome}" not in names
    ]
    assert not missing, f"closure subjects without both vectors: {missing}"


def test_closure_definitions_declared_and_inventory_holds(tmp_path: Path) -> None:
    entry = pilot_family.startup("closure")
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert set(agents) == EXPECTED_AGENTS, f"the closure startup declares {sorted(agents)}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    names = {str(rule["name"]) for rule in _rules(entry)}
    assert names, "the closure startup declares no rule"
    stray = sorted(n for n in names if not n.startswith("synthetic-"))
    assert not stray, f"closure rules outside the synthetic names: {stray}"
    assert set(SPECIAL_RULES) <= names, "the special closure rule is not declared"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), f"undeclared rows after the closure startup: {check.undeclared}"
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_policy_writer_groups_declared() -> None:
    declared = pilot_family.groups("closure")
    assert set(declared) == set(POLICY_GROUPS), f"the closure groups are {sorted(declared)}"
    for group, source in POLICY_GROUPS.items():
        rules = _rules(declared[group])
        assert len(rules) == 1 and _writes_policy(rules[0]), f"{group} adds no single writer"
        assert rules[0].get("source", "installed") == source, f"{group} writer source differs"
    main = [str(r["name"]) for r in _rules(pilot_family.startup("closure")) if _writes_policy(r)]
    assert not main, f"the main closure group holds policy writers: {main}"


def test_policy_cases_sit_in_their_groups() -> None:
    cases = {str(case["name"]): case for case in _cases("closure")}
    wrong = [
        name
        for name, group in POLICY_CASES.items()
        if name not in cases or cases[name].get("group") != group
    ]
    assert not wrong, f"policy cases outside their groups: {wrong}"
    others = [
        name
        for name, case in cases.items()
        if name not in POLICY_CASES and case.get("group") in POLICY_GROUPS
    ]
    assert not others, f"other closure cases run in a policy group: {others}"


def test_nodefault_family_declares_no_default() -> None:
    entry = pilot_family.startup("closure_nodefault")
    agents = pilot_family.definition_names(entry, "agents")
    assert agents == {"synthetic-closer"}, f"the no-default startup declares {sorted(agents)}"
    cases = _cases("closure_nodefault")
    assert len(cases) == 1, f"the no-default family holds {len(cases)} cases"


def test_closure_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases(*FAMILIES))
    pinned = pilot_family.pin("closure", "CLOSURE")
    assert pinned is not None, "the closure pin module is absent"
    assert sorted(pinned) == sorted(files), "the closure pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "closure cases are not in the full pin"


def test_closure_bundled_name_scan() -> None:
    cases = _cases(*FAMILIES)
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"closure files name bundled definitions: {findings}"


def test_closure_rule_seats_are_disjoint() -> None:
    entry = pilot_family.startup("closure")
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    rules = {str(rule["name"]): rule["definition"] for rule in _rules(entry)}
    assert set(SPECIAL_RULES) <= set(rules), "the special closure rule is not declared"
    names = sorted(rules)
    for seat in CLOSER_SEATS:
        for name in _selected(agents[seat], names):
            effects = rules[name].get("effects", [])
            assert all(e.get("type") == "block" for e in effects), f"{seat} selects {name}"
            assert "task.get('labels')" in str(rules[name].get("when")), f"{name} is unguarded"
    assert not set(SPECIAL_RULES) & _selected(agents["default"], names), "default selects one"
    for rule, seat in SPECIAL_RULES.items():
        holders = [agent for agent in agents if rule in _selected(agents[agent], names)]
        assert holders == [seat], f"{rule} is selected by {holders}"


def test_closure_case_count_matches_enumeration() -> None:
    names = {str(case["name"]) for case in _cases("closure")}
    expected = _expected_names()
    fallback = [name for name in names if name.startswith("closure_default_fallback_")]
    assert len(fallback) == 1, f"{len(fallback)} default-fallback cases are recorded"
    assert names - set(fallback) == expected, (
        f"missing {sorted(expected - names)}; unexpected {sorted(names - expected - set(fallback))}"
    )


def test_closure_global_state_cases_scoped_or_isolated() -> None:
    for family in FAMILIES:
        problems = pilot_scan.check_global_state(family, cases=_cases(family))
        assert not problems, f"{family} cases touching global state: {problems}"


def test_synthetic_when_expressions_pass_closure_validator() -> None:
    entries = [pilot_family.startup(f) for f in FAMILIES]
    entries.extend(pilot_family.groups("closure").values())
    rules = [rule for entry in entries for rule in _rules(entry)]
    closing = [r for r in rules if r["definition"].get("event") in ("task_close", "task_land")]
    assert closing, "the closure startup declares no closure rule"
    refused: dict[str, list[str]] = {}
    for rule in closing:
        report = validate_rule(rule["definition"], name=str(rule["name"]))
        issues = [*report.errors, *(w for w in report.warnings if w.code != UNRESOLVED)]
        if issues:
            refused[str(rule["name"])] = [f"{issue.code}: {issue.message}" for issue in issues]
    assert not refused, f"closure rules with an issue other than an unresolved warning: {refused}"
