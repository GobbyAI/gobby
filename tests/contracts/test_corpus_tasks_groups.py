"""The tasks_http startup groups: configured CORS origins, and a close rule on open children.

One named group keeps the product's configured CORS origins in force under test mode, through
one variable in its daemon's environment, and records the two preflights whose answers depend
on the origin list. Another named group adds one synthetic close rule that blocks while a child
is open, and records the reparent updates whose former parent keeps an open child. Neither
group changes the shared family startup.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import pytest

from gobby.workflows.definitions import RuleDefinitionBody
from tests.contracts import corpus_v3, pilot_family, pilot_replay, recorder_v3_startup
from tests.contracts.http_corpus import CorpusError

pytestmark = pytest.mark.unit

FAMILY = "tasks_http"
KEEP_KEY = "keep_cors_origins"
KEEP_VARIABLE = {"GOBBY_TEST_KEEP_CORS_ORIGINS": "1"}
CHILDREN_FACT = "children_closed"
CLOSE_PREFIX = "synthetic-close-"
DISALLOWED_PREFLIGHT = "tasks_http_preflight_disallowed_origin"
REPARENT_CASES = (
    "tasks_http_update_parent_move",
    "tasks_http_update_null_parent_task_id",
    "tasks_http_update_branch_parent",
)
LOCALHOST_ORIGIN = re.compile(r"http://localhost:\d+")
PROBE_FAMILY = "groups_probe"


def _kept_origin_groups() -> list[str]:
    return [
        name for name, entry in pilot_family.groups(FAMILY).items() if entry.get(KEEP_KEY) is True
    ]


def _added_rules(entry: Mapping[str, Any]) -> list[dict[str, Any]]:
    return pilot_family.definitions(entry, "rules")


def _children_rule_groups() -> list[str]:
    return [
        name
        for name, entry in pilot_family.groups(FAMILY).items()
        if any(CHILDREN_FACT in str(rule.get("definition")) for rule in _added_rules(entry))
    ]


def _group_cases(group: str | None) -> list[dict[str, Any]]:
    if group is None:
        return []
    return [case for case in pilot_family.family_cases(FAMILY) if case.get("group") == group]


def _group_preflights(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """The preflight (OPTIONS) cases among a group's cases, in their order."""
    return [case for case in cases if (case.get("request") or {}).get("method") == "OPTIONS"]


def _only(names: list[str]) -> str | None:
    return names[0] if len(names) == 1 else None


def _request_headers(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    headers = request.get("headers") if isinstance(request, Mapping) else None
    return headers if isinstance(headers, Mapping) else {}


def _response_headers(case: Mapping[str, Any]) -> Mapping[str, Any]:
    response = case.get("response")
    headers = response.get("headers") if isinstance(response, Mapping) else None
    return headers if isinstance(headers, Mapping) else {}


def _probe_error(root: Path, additions: Mapping[str, Any]) -> str | None:
    """The loader's refusal of a manifest declaring one probe group, or None when it loads."""
    root.mkdir(parents=True)
    manifest = {
        "schema_version": 3,
        "cases": [],
        "families": {PROBE_FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [PROBE_FAMILY],
        "groups": {PROBE_FAMILY: {"probe": dict(additions)}},
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    try:
        corpus_v3.load_manifest(root)
    except CorpusError as error:
        return str(error)
    return None


def test_loader_accepts_the_keep_origins_key_only_as_true(tmp_path: Path) -> None:
    accepted = _probe_error(tmp_path / "true", {KEEP_KEY: True})
    refused_false = _probe_error(tmp_path / "false", {KEEP_KEY: False})
    refused_text = _probe_error(tmp_path / "text", {KEEP_KEY: "1"})

    assert accepted is None, f"a group that keeps the configured origins is refused: {accepted}"
    assert refused_false is not None, "the keep-origins key is accepted as false"
    assert refused_text is not None, "the keep-origins key is accepted as text"


def test_keep_origins_startup_sets_one_daemon_variable() -> None:
    manifest = pilot_family.manifest()
    group = _only(_kept_origin_groups())
    merged = (
        pilot_replay.group_startup(f"{FAMILY}/{group}", FAMILY, manifest)
        if group
        else {KEEP_KEY: True}
    )

    variables = recorder_v3_startup.daemon_variables(merged)
    family_variables = recorder_v3_startup.daemon_variables(pilot_family.startup(FAMILY))

    assert variables == KEEP_VARIABLE, f"the keep-origins startup sets {sorted(variables)}"
    assert family_variables == {}, "the shared family startup sets a daemon variable"


def test_exactly_one_tasks_group_keeps_the_configured_origins() -> None:
    """Per family at most one group keeps the origins; tasks has exactly one; no startup does."""
    manifest = pilot_family.manifest()
    keeping = {
        family: sorted(name for name, entry in (declared or {}).items() if KEEP_KEY in entry)
        for family, declared in (manifest.get("groups") or {}).items()
    }
    crowded = {family: names for family, names in keeping.items() if len(names) > 1}
    in_startup = sorted(
        family for family, entry in (manifest.get("startup") or {}).items() if KEEP_KEY in entry
    )

    assert len(_kept_origin_groups()) == 1, f"tasks groups keeping origins: {_kept_origin_groups()}"
    assert crowded == {}, f"families with more than one group keeping origins: {crowded}"
    assert in_startup == [], f"family startups keep the configured origins: {in_startup}"


def test_keep_origins_group_records_two_preflights() -> None:
    cases = _group_preflights(_group_cases(_only(_kept_origin_groups())))
    names = sorted(str(case.get("name")) for case in cases)
    shapes = [
        (
            (case.get("request") or {}).get("method"),
            case.get("cors_headers"),
            case.get("credential"),
        )
        for case in cases
    ]

    assert len(cases) == 2, f"the keep-origins group records {names}"
    assert DISALLOWED_PREFLIGHT in names, f"the disallowed-origin preflight is not in {names}"
    assert shapes == [("OPTIONS", True, "none")] * 2, f"the group's cases are {shapes}"


def test_disallowed_origin_preflight_echoes_no_origin() -> None:
    found = [
        case
        for case in _group_cases(_only(_kept_origin_groups()))
        if case.get("name") == DISALLOWED_PREFLIGHT
    ]
    case = found[0] if found else {}
    origin = str(_request_headers(case).get("Origin", ""))
    echoed = _response_headers(case).get("access-control-allow-origin")

    assert found, "the disallowed-origin preflight is not recorded in the keep-origins group"
    assert origin and LOCALHOST_ORIGIN.fullmatch(origin) is None, f"its Origin is {origin!r}"
    assert echoed is None, f"the disallowed origin is answered with allow-origin {echoed!r}"


def test_allowed_localhost_preflight_echoes_its_origin() -> None:
    others = [
        case
        for case in _group_preflights(_group_cases(_only(_kept_origin_groups())))
        if case.get("name") != DISALLOWED_PREFLIGHT
    ]
    case = others[0] if len(others) == 1 else {}
    origin = str(_request_headers(case).get("Origin", ""))
    echoed = _response_headers(case).get("access-control-allow-origin")

    assert len(others) == 1, f"the keep-origins group holds {len(others)} allowed preflights"
    assert LOCALHOST_ORIGIN.fullmatch(origin), f"the allowed preflight's Origin is {origin!r}"
    assert echoed == origin, f"the localhost origin is answered with allow-origin {echoed!r}"


def test_keep_origins_preflights_admit_other_cases_in_the_group() -> None:
    recorded = _group_cases(_only(_kept_origin_groups()))
    cookie_write = {
        "name": "synthetic_cookie_write",
        "request": {"method": "POST", "path": "/api/tasks", "headers": {}},
        "credential": "cookie",
    }

    preflights = _group_preflights([*recorded, cookie_write])
    names = sorted(str(case.get("name")) for case in preflights)
    allowed = [case for case in preflights if case.get("name") != DISALLOWED_PREFLIGHT]
    options = sorted(
        str(case.get("name"))
        for case in recorded
        if (case.get("request") or {}).get("method") == "OPTIONS"
    )

    assert len(options) == 2, f"the keep-origins group records the preflights {options}"
    assert names == options, f"the group's preflights are taken as {names}"
    assert len(allowed) == 1, f"the group's allowed preflights are {len(allowed)}"


def test_children_closed_rule_is_one_synthetic_close_rule_in_one_group() -> None:
    group = _only(_children_rule_groups())
    rules = _added_rules(pilot_family.groups(FAMILY).get(group or "", {}))
    rule = rules[0] if len(rules) == 1 else {"name": "", "definition": {}}
    definition = rule.get("definition")
    shared = pilot_family.definition_names(pilot_family.startup(FAMILY), "rules")

    assert group is not None, f"tasks groups adding a children rule: {_children_rule_groups()}"
    assert len(rules) == 1, f"the group adds {len(rules)} rules"
    assert isinstance(definition, Mapping) and definition, "the children rule has no definition"
    assert str(rule["name"]).startswith(CLOSE_PREFIX), f"the rule is named {rule['name']!r}"
    body = RuleDefinitionBody.model_validate(definition)
    effects = [effect.get("type") for effect in definition.get("effects") or []]
    assert body.event == "task_close", f"the rule runs on {body.event!r}"
    assert CHILDREN_FACT in str(body.when), "the rule does not read the children-closed fact"
    assert effects == ["block"], f"the rule's effects are {effects}"
    assert rule["name"] not in shared, "the shared tasks startup declares the children rule"


def _former_parent_closed(case: Mapping[str, Any]) -> tuple[str | None, bool]:
    """The former parent's id and whether the recorded delta closes it."""
    changed = [row for _table, row in pilot_family.recorded_rows(case, "changed")]
    moved = [row for row in changed if row.get("column") == "parent_task_id"]
    parent = moved[0].get("before") if len(moved) == 1 else None
    closed = any(
        (row.get("key") or {}).get("id") == parent
        and row.get("column") == "state_bucket"
        and row.get("after") == "closed"
        for row in changed
    )
    return (str(parent) if parent else None, closed)


@pytest.mark.parametrize("name", REPARENT_CASES)
def test_reparent_case_keeps_the_former_parent_open(name: str) -> None:
    group = _only(_children_rule_groups())
    found = [case for case in _group_cases(group) if case.get("name") == name]
    parent, closed = _former_parent_closed(found[0] if found else {})

    assert found, f"{name} is not recorded in the children-closed group"
    assert parent is not None, f"{name} records no single parent move"
    assert not closed, f"{name} closes its former parent while a child is open"
