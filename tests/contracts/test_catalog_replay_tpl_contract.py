"""The template registry corpus: the HTTP and MCP rows it names, its policy, pins and lint.

Every test reads the committed corpus and first requires the family's cases, pins or policy
file to exist, so none passes on an absent corpus. The rows are the template registry
surfaces: rules, pipeline definitions, agent definitions, variables, prompts and the config
template over HTTP, and the rule, variable, agent-definition and pipeline-definition tools of
gobby-workflows. Pipeline execution tools are not registry rows and are not named here. The
cache reload tool is not a registry row either; its one case records the refusal of an invalid
rule file entry by the workflow import it runs.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import yaml

from gobby.workflows.sync_rules import PROJECT_IMPORT_TAG
from tests.contracts import pilot_family, pilot_policy, pilot_scan, recorder_v3_seeds
from tests.contracts.catalog.catalog_tpl import dryrun

FAMILY = "catalog_tpl"
FAMILIES = (FAMILY,)
PREFIXES = {"http": f"{FAMILY}_http_", "mcp": f"{FAMILY}_mcp_"}
PIN_MODULE, PIN_NAME = FAMILY, "CATALOG_TPL"
HTTP_PREFIXES = (
    "/api/rules",
    "/api/pipelines/definitions",
    "/api/agents/definitions",
    "/api/variables",
    "/api/config/prompts",
    "/api/config/template",
)
AGENT_DEFINITION_PREFIX = "/api/agents/definitions"
SERVER = "gobby-workflows"
REGISTRY_TOOLS = (
    "list_rules",
    "get_rule",
    "toggle_rule",
    "create_rule",
    "delete_rule",
    "update_rule",
    "list_variables",
    "get_variable_definition",
    "create_variable",
    "update_variable",
    "delete_variable",
    "export_variable",
    "list_agent_definitions",
    "get_agent_definition",
    "create_agent_definition",
    "toggle_agent_definition",
    "delete_agent_definition",
    "update_agent_rules",
    "update_agent_variables",
    "update_agent_step_workflow",
    "list_pipelines",
    "get_pipeline",
    "create_pipeline",
    "update_pipeline",
    "delete_pipeline",
    "export_pipeline",
)
# The tool that runs the workflow import (workflows/imports.py). Its answer reports an import
# refusal beside success true, so it has no success and refusal pair to hold.
IMPORT_TOOLS = ("reload_cache",)
IMPORT_CASE = f"{FAMILY}_mcp_reload_cache_rule_refused"
IMPORT_SIBLING = "synthetic-tpl-mw-sibling"
IMPORT_ERROR = (
    "Failed to sync imported workflow @checkout@/.gobby/workflows/rules/mixed.yaml: Failed to"
    " sync rule 'synthetic-tpl-mw-refused' from mixed.yaml: Rule 'synthetic-tpl-mw-refused':"
    " when: Function not allowed: synthetic_tpl_missing"
)
# A view over rule_definitions that the case's SQL seed creates: the reload also syncs the bundled
# tree, whose rows a case file may not name.
IMPORT_ROWS = "synthetic_tpl_rule_rows"
# The rule sync surfaces no daemon case drives, each with the owner of its refusal.
RULE_SYNC_LEGS = {
    "invalid rule refusal, CLI rule import leg": "REC-CLI #25947",
    "invalid rule refusal, startup bundled sync leg": "TPL",
    "invalid rule refusal, installer user rule sync leg": "V1B: the user rule sync",
}
# Agent API tokens are refused on every agent-definition route. Python's gateway answers first,
# 401 with code route_not_permitted, before the route's own 403 "Agent API tokens cannot access
# agent definitions" (servers/routes/agents.py) can run; either refusal counts.
AGENT_TOKEN_KINDS = ("session", "agent_run")
AGENT_TOKEN_REFUSALS = {
    401: '"code": "route_not_permitted"',
    403: "Agent API tokens cannot access agent definitions",
}


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _family_policy() -> Mapping[str, Any]:
    families = pilot_policy.load_family_policies()
    assert FAMILY in families, f"family_policy/{FAMILY}.json is absent"
    return families[FAMILY]


def _registry_rows() -> list[str]:
    keys = pilot_family.ledger_keys()
    http = [
        key
        for key in keys
        if key.startswith("HTTP ") and key.split(" ", 2)[2].startswith(HTTP_PREFIXES)
    ]
    mcp = [f"MCP {SERVER}:{tool}" for tool in REGISTRY_TOOLS]
    missing = [key for key in mcp if key not in keys]
    assert not missing, f"registry tools absent from the ledger: {missing}"
    assert http, "the ledger holds no template registry HTTP row"
    return [*http, *mcp]


def _cannot_record_items(document: Mapping[str, Any]) -> set[str]:
    return {str(row["item"]) for row in document.get("cannot_record", [])}


def _excusal_item(key: str) -> str:
    """The cannot_record item that excuses a ledger row: the key without its transport word.

    An HTTP row is excused by the pilot's ``f"{method} {route}"`` item (pilot_policy's
    never-sent check), so ``HTTP GET /api/rules`` by ``GET /api/rules``; an MCP row is excused
    by ``server:tool``, so ``MCP gobby-workflows:list_rules`` by ``gobby-workflows:list_rules``.
    """
    transport, _, rest = key.partition(" ")
    assert transport in ("HTTP", "MCP") and rest, f"not an HTTP or MCP ledger key: {key}"
    return rest


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def test_tpl_family_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    entry = pilot_family.startup(FAMILY)
    assert "definitions" in entry, f"the {FAMILY} startup declares no synthetic definitions"
    cases = _cases()
    wrong = [
        str(case["name"])
        for case in cases
        if not str(case["name"]).startswith(PREFIXES.get(str(case.get("kind")), "\0"))
    ]
    assert not wrong, f"{FAMILY} cases outside the http and mcp prefixes: {wrong}"


def test_excusal_items_follow_the_pilot_item_spelling() -> None:
    assert _excusal_item("HTTP GET /api/rules") == "GET /api/rules"
    assert _excusal_item("HTTP PUT /api/rules/{name}") == "PUT /api/rules/{name}"
    assert _excusal_item(f"MCP {SERVER}:list_rules") == f"{SERVER}:list_rules"
    never_sent = {"cannot_record": [{"item": "GET /api/rules", "owner": "x"}]}
    assert pilot_policy._never_sent(never_sent, "GET", "/api/rules")
    assert _excusal_item("HTTP GET /api/rules") in _cannot_record_items(never_sent)


def test_every_registry_row_has_success_and_refusal() -> None:
    cases = _cases()
    rows = _registry_rows()
    excused = _cannot_record_items(_family_policy())
    missing: list[str] = []
    for key in rows:
        outcomes = {pilot_family.succeeded(case) for case in cases if case.get("ledger_key") == key}
        needed = {False} if _excusal_item(key) in excused else {True, False}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"registry rows without a success and a refusal case: {missing}"


def test_cases_name_only_registry_rows() -> None:
    rows = {*_registry_rows(), *(f"MCP {SERVER}:{tool}" for tool in IMPORT_TOOLS)}
    stray = [
        f"{case['name']}: {case.get('ledger_key')}"
        for case in _cases()
        if case.get("ledger_key") not in rows or case.get("kind") not in PREFIXES
    ]
    assert not stray, f"{FAMILY} cases outside the registry rows or kinds: {stray}"


def test_agent_definition_routes_refuse_agent_tokens() -> None:
    cases = _cases()
    routes = [
        key
        for key in _registry_rows()
        if key.startswith("HTTP ") and key.split(" ", 2)[2].startswith(AGENT_DEFINITION_PREFIX)
    ]
    missing: list[str] = []
    for key in routes:
        refusals = [
            case
            for case in cases
            if case.get("ledger_key") == key
            and str(case.get("credential", "")).partition(":")[0] in AGENT_TOKEN_KINDS
            and (status := pilot_family.http_status(case)) in AGENT_TOKEN_REFUSALS
            and AGENT_TOKEN_REFUSALS[status] in json.dumps(case.get("response"))
        ]
        if not refusals:
            missing.append(key)
    assert not missing, f"agent-definition routes without an agent-token refusal: {missing}"


def test_rule_import_records_the_refused_rule_and_its_written_sibling() -> None:
    cases = {str(case["name"]): case for case in _cases()}
    assert IMPORT_CASE in cases, f"{IMPORT_CASE} is not recorded"
    case = cases[IMPORT_CASE]
    assert case["ledger_key"] == f"MCP {SERVER}:{IMPORT_TOOLS[0]}"
    result = case["response"]["result"]
    assert case["response"]["success"] is True and result["success"] is True
    assert result["imported_workflows_synced"] == 0
    assert result["imported_workflow_sync_errors"] == [IMPORT_ERROR]
    [delta] = case["db_delta"]
    assert delta["table"] == IMPORT_ROWS
    recorded = delta["recorded"]
    assert recorded["removed"] == [] and recorded["changed"] == []
    [row] = recorded["added"]
    assert row["name"] == IMPORT_SIBLING
    assert row["project_id"] == recorder_v3_seeds.case_project_id(IMPORT_CASE)
    assert row["tags"] == ["user", PROJECT_IMPORT_TAG]


def test_rule_import_template_syncs_only_its_own_rule_file(tmp_path: Path) -> None:
    path = pilot_family.V3_DIR / "templates" / f"{IMPORT_CASE}.json"
    assert path.is_file(), f"{IMPORT_CASE} has no template"
    template = json.loads(path.read_text())
    # The reload writes the bundled tree into the daemon's database, so no other case shares it.
    assert template["daemon"] == "own"
    assert template["credential"] == "operator"
    assert template["invocation"]["arguments"] == {
        "project_path": "@checkout@",
        "project_id": recorder_v3_seeds.case_project_id(IMPORT_CASE),
    }
    [file] = [step["file"] for step in template["seed"] if "file" in step]
    assert file["path"] == ".gobby/workflows/rules/mixed.yaml"
    # The real rule sync over a registry stub: it refuses the first entry and writes the second.
    (tmp_path / "mixed.yaml").write_text(file["text"], encoding="utf-8")
    synced = dryrun.rule_sync_path(tmp_path, tmp_path / "mixed.yaml")
    [error] = synced["errors"]
    assert IMPORT_ERROR.endswith(error)
    assert list(yaml.safe_load(file["text"])["rules"])[1:] == [IMPORT_SIBLING]
    assert synced["synced"] == 1 and len(synced["created"]) == 1


def test_each_rule_sync_leg_without_a_daemon_case_is_owned() -> None:
    rows = _family_policy()["cannot_record"]
    owners = {
        item: [str(row["owner"]) for row in rows if row["item"] == item] for item in RULE_SYNC_LEGS
    }
    missing = [item for item, named in owners.items() if len(named) != 1]
    assert not missing, f"rule sync legs without one cannot_record row: {missing}"
    wrong = [
        item for item, owner in RULE_SYNC_LEGS.items() if not owners[item][0].startswith(owner)
    ]
    assert not wrong, f"rule sync legs under another owner: {wrong}"


def test_tpl_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(PIN_MODULE, PIN_NAME)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_tpl_cases_pass_pilot_lint() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in cases
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"{FAMILY} cases break the pilot lint: {problems}"


def test_tpl_cases_pass_send_policy() -> None:
    cases = _cases()
    _family_policy()
    pilot = pilot_policy.load_policy()
    policy = pilot_policy.effective_policy(pilot, pilot_policy.load_family_policies(policy=pilot))
    tools = {
        (str(item["server"]), str(item["tool"]))
        for entries in policy.get("tools", {}).values()
        for item in entries
    }
    refused: list[str] = []
    for case in cases:
        name = str(case["name"])
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        request = case.get("request")
        if isinstance(request, Mapping):
            steps.append(request)
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                refused.append(f"{name}: {step.get('method')} {step.get('path')}")
        invocation = case.get("invocation")
        if case.get("kind") == "mcp" and isinstance(invocation, Mapping):
            tool = (str(invocation.get("server")), str(invocation.get("tool")))
            if tool not in tools:
                refused.append(f"{name}: {tool[0]}:{tool[1]}")
    assert not refused, f"{FAMILY} cases the send policy refuses: {refused}"


def test_tpl_global_state_scoped_or_isolated() -> None:
    cases = _cases()
    problems = pilot_scan.check_global_state(FAMILY, cases=cases)
    assert not problems, f"{FAMILY} cases touching global state: {problems}"


def test_tpl_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"
