"""Require the catalog's named generation, chat, vision, decision and switch recordings."""

from __future__ import annotations

import pytest

from tests.contracts import pilot_family, pilot_policy
from tests.contracts.catalog.catalog_ai import llm_cases
from tests.contracts.test_catalog_replay_ai import CASES, FAMILY, recorded_name

DEFERRED = {
    f"{FAMILY}_switch_start_{name}": llm_cases.CRASH_DEFERRED_REASON
    for name in llm_cases.CRASH_POINTS
}
CANNOT_RECORD = {
    f"{FAMILY}_chat_claude_tool_callback": "chat_claude_tool_callback",
    f"{FAMILY}_chat_droid_tool_callback": "chat_droid_tool_callback",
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
    policy = pilot_policy.load_family_policies()[FAMILY]
    kind, selector = RECORDED[name].split(" ", 1)
    if kind == "HTTP":
        method, route = selector.split(" ", 1)
        assert selector in policy["admits"] or any(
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
def test_deferred_switch_crash_point(name: str) -> None:
    assert DEFERRED[name]
    assert recorded_name(name) not in CASES


@pytest.mark.parametrize("name", CANNOT_RECORD)
def test_llm_callback_has_owned_evidence(name: str) -> None:
    assert recorded_name(name) not in CASES
    rows = pilot_policy.load_family_policies()[FAMILY]["cannot_record"]
    owned = [row for row in rows if name in row["item"]]
    assert len(owned) == 1, f"{name} has no single cannot_record row"
    assert owned[0]["owner"]
    assert CANNOT_RECORD[name] in owned[0]["reason"]
