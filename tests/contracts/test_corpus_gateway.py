"""The gateway corpus: the /mcp and REST tool routes, their paired completion effects and seams.

Every test reads the committed corpus and the policy blocks of ``pilot_policy.json``. Each one
first requires the family, its cases or its synthetic definitions to exist, so none passes on
an absent corpus. Synthetic definitions only: the one bundled name the startup declares is
``default``, and the CLI-internal group literal is read from the manifest, never written here.
"""

from __future__ import annotations

import json
import re
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest
from jinja2.exceptions import SecurityError

from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.definitions import RuleDefinitionBody
from gobby.workflows.rule_validation import validate_rule
from gobby.workflows.safe_evaluator import SafeExpressionEvaluator
from gobby.workflows.templates import create_workflow_template_environment
from tests.contracts import pilot_family, pilot_family_calls, pilot_policy, pilot_scan

FAMILY = "gateway"
CALLER_AGENT = "synthetic-caller"
RULE_PREFIX = "synthetic-gw-"
EXPECTED_RULES = {
    "synthetic-gw-schema-gate",
    "synthetic-gw-message-gate",
    "synthetic-gw-rewrite",
    "synthetic-gw-after-fails",
    "synthetic-gw-after-big",
}
# The two rules whose template passes creation and raises when the engine renders it.
RAISING_RULES = {"synthetic-gw-rewrite": "pre_dispatch", "synthetic-gw-after-fails": "after_pass"}
FIXTURE_SERVER = "corpus-stdio"
FIXTURE_COMMAND = {
    "command": "@python@",
    "args": ["-I", "@fixtures@/gateway/fixture_mcp_server.py"],
}
STORE_FAILURE_GROUP = "store_failure"
STARTUP_KEYS = {"definitions", "config", "mcp_servers"}
PROXY_SERVER = "gobby"
MCP_PATH = "/mcp"
PER_TOOL = re.compile(r"^/api/mcp/([^/]+)/tools/([^/]+)$")
BODY_CALL = "/api/mcp/tools/call"
BODY_SCHEMA = "/api/mcp/tools/schema"
# Wrapper argument keys of the proxy's call_tool; every other key is the inner tool's.
WRAPPER_KEYS = frozenset({"server_name", "tool_name", "arguments", "intent", "session_id"})
# Request headers every transport sends; a seam is what a REST case sets beyond these.
COMMON_HEADERS = frozenset({"content-type", "accept", "origin", "x-gobby-project-id"})
SESSION_ARGUMENT = re.compile(r"^@session_id:([a-z][a-z0-9_]*)@$")
TOOL_BLOCKED = "TOOL_BLOCKED"
EVALUATION_FAILED = "Workflow evaluation failed"
AUDIT_RULE = "proxy-evaluation-failure"
OPEN_ERRORS = "open_tool_errors"
OBSERVED = "observed:"
LOST_PAIRS = {
    "pre_dispatch": "A before pass that fails before dispatch, through a live request",
    "after_pass": "An after pass that raises, through a live request",
}
# The pilot's own Python code, which must not hold the CLI-internal group literal.
PILOT_CODE = ("pilot_*.py", "recorder_v3*.py", "test_pilot_*.py", "test_corpus_*.py")
RUST_REPLAY = pilot_family.REPO_ROOT / "crates" / "gdaemon" / "tests" / "http_replay"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the gateway corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}


def _policy() -> dict[str, Any]:
    return pilot_policy.load_policy()


def _template(case: Mapping[str, Any]) -> Mapping[str, Any]:
    """The committed request template of a case, or the case itself when it has none."""
    path = pilot_family.V3_DIR / "templates" / f"{case['name']}.json"
    if path.is_file():
        document = json.loads(path.read_text())
        if isinstance(document, Mapping):
            return document
    return case


def _request(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    return request if isinstance(request, Mapping) else {}


def _headers(case: Mapping[str, Any]) -> dict[str, Any]:
    headers = _request(case).get("headers") or {}
    return {str(key).lower(): value for key, value in headers.items()}


def _invocation(case: Mapping[str, Any]) -> Mapping[str, Any]:
    invocation = case.get("invocation")
    return invocation if isinstance(invocation, Mapping) else {}


def _wrapper_arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    arguments = _invocation(case).get("arguments")
    return arguments if isinstance(arguments, Mapping) else {}


def _is_mcp(case: Mapping[str, Any]) -> bool:
    """Whether a case reaches ``/mcp``: a raw message, or an MCP call over the http transport."""
    if case.get("kind") == "http":
        return _request(case).get("path") == MCP_PATH
    return case.get("kind") == "mcp" and _invocation(case).get("transport") == "http"


def _logical_call(case: Mapping[str, Any]) -> tuple[Any, ...] | None:
    """The inner (server, tool, arguments, intent) a case calls, whatever its transport."""
    if case.get("kind") == "mcp" and _invocation(case).get("server") == PROXY_SERVER:
        arguments = _wrapper_arguments(case)
        inner = arguments.get("arguments") if _invocation(case).get("tool") == "call_tool" else None
        return (
            arguments.get("server_name"),
            arguments.get("tool_name"),
            inner or None,
            arguments.get("intent"),
        )
    request = _request(case)
    path = str(request.get("path", ""))
    raw = request.get("body")
    body: Mapping[str, Any] = raw if isinstance(raw, Mapping) else {}
    per_tool = PER_TOOL.match(path)
    if per_tool:
        query = request.get("query") or {}
        return (per_tool.group(1), per_tool.group(2), dict(body) or None, query.get("intent"))
    if path in (BODY_CALL, BODY_SCHEMA):
        inner = body.get("arguments") if path == BODY_CALL else None
        return (body.get("server_name"), body.get("tool_name"), inner or None, body.get("intent"))
    return None


def _answer(case: Mapping[str, Any]) -> Mapping[str, Any]:
    """The tool answer of a case: the REST body, or the JSON text of an MCP result."""
    response = case.get("response")
    if not isinstance(response, Mapping):
        return {}
    if case.get("kind") == "http":
        body = response.get("body")
        return body if isinstance(body, Mapping) else {}
    result = response.get("result")
    for item in (result.get("content") if isinstance(result, Mapping) else None) or []:
        text = item.get("text") if isinstance(item, Mapping) else None
        if isinstance(text, str):
            try:
                parsed = json.loads(text)
            except ValueError:
                continue
            if isinstance(parsed, Mapping):
                return parsed
    return result if isinstance(result, Mapping) else {}


def _succeeded(case: Mapping[str, Any]) -> bool:
    """Whether a case shows a success. A REST tool route answers a tool-level refusal with HTTP
    200 and ``success: false``, so that body is a refusal too."""
    if not pilot_family.succeeded(case):
        return False
    if case.get("kind") != "http":
        return True
    response = case.get("response")
    body = response.get("body") if isinstance(response, Mapping) else None
    return not (isinstance(body, Mapping) and body.get("success") is False)


def _error_entries(case: Mapping[str, Any]) -> int:
    """How many open tool error records the case's db_delta adds to its session's variables."""
    added = 0
    for table, row in pilot_family.recorded_rows(case, "added"):
        variables = row.get("variables")
        if table == "session_variables" and isinstance(variables, Mapping):
            added += len(variables.get(OPEN_ERRORS) or [])
    for table, row in pilot_family.recorded_rows(case, "changed"):
        if table != "session_variables" or row.get("column") != "variables":
            continue
        before = row.get("before")
        after = row.get("after")
        old = before.get(OPEN_ERRORS) if isinstance(before, Mapping) else None
        new = after.get(OPEN_ERRORS) if isinstance(after, Mapping) else None
        added += len(new or []) - len(old or [])
    return added


def _audit_rules(case: Mapping[str, Any]) -> list[Any]:
    return [
        row.get("rule_id")
        for table, row in pilot_family.recorded_rows(case, "added")
        if table == "workflow_audit_log"
    ]


def _seeded_labels(case: Mapping[str, Any]) -> set[str]:
    return {
        str(step["principal"].get("label"))
        for step in case.get("seed", []) or []
        if isinstance(step, Mapping) and isinstance(step.get("principal"), Mapping)
    }


def _session_keyed_tables(case: Mapping[str, Any]) -> list[str]:
    tables: list[str] = []
    for entry in case.get("db_delta", []) or []:
        if not isinstance(entry, Mapping):
            continue
        keyed = [*(entry.get("key") or []), *(entry.get("columns") or [])]
        if "session_id" in keyed:
            tables.append(str(entry.get("table")))
    return tables


def _gateway_rule(entry: Mapping[str, Any], name: str) -> dict[str, Any] | None:
    for rule in pilot_family.definitions(entry, "rules"):
        definition = rule.get("definition")
        if rule.get("name") == name and isinstance(definition, Mapping):
            return dict(definition)
    return None


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def _known_tools(policy: Mapping[str, Any]) -> set[tuple[str, str]]:
    return {
        (str(item["server"]), str(item["tool"]))
        for entries in policy.get("tools", {}).values()
        for item in entries
    }


def _gateway_ledger_rows(policy: Mapping[str, Any]) -> tuple[list[str], list[str]]:
    """The gateway ledger rows: those owed a success and a refusal, and those owed a success.

    The HTTP rows come from the gateway route block, the MCP rows from the proxy's tools. A
    pipeline run and the proxy's discovery tools have no refusal row in the enumerated grid.
    """
    keys = set(pilot_family.ledger_keys())
    both: list[str] = []
    success: list[str] = []
    for pair in policy["routes"][FAMILY]:
        exact = f"HTTP {pair['method']} {pair['route']}"
        key = exact if exact in keys else f"HTTP * {pair['route']}"
        if key in keys and key not in (*both, *success):
            pipeline = pair["route"] == pilot_policy.PIPELINE_RUN_ROUTE[1]
            (success if pipeline else both).append(key)
    for item in policy["tools"][PROXY_SERVER]:
        key = f"MCP HTTP {PROXY_SERVER}:{item['tool']}"
        (both if item["tool"] == "call_tool" else success).append(key)
    return both, success


def _seam_markers(cases: Mapping[str, Mapping[str, Any]], names: list[str]) -> set[str]:
    """The headers and body flags the seam's REST cases set beyond what every transport sends."""
    markers: set[str] = set()
    for name in names:
        case = cases[name]
        markers.update(f"header:{key}" for key in _headers(case) if key not in COMMON_HEADERS)
        body = _request(case).get("body")
        if _request(case).get("path") == BODY_CALL and isinstance(body, Mapping):
            markers.update(f"argument:{key}" for key in body if key not in WRAPPER_KEYS)
    return markers


def _mcp_markers(case: Mapping[str, Any]) -> set[str]:
    found = {f"header:{key}" for key in _headers(case)}
    found.update(f"header:{str(key).lower()}" for key in (_invocation(case).get("headers") or {}))
    found.update(f"argument:{key}" for key in _wrapper_arguments(case) if key not in WRAPPER_KEYS)
    return found


def _token_values(node: Any, key: str = "") -> Iterator[tuple[str, str]]:
    if isinstance(node, Mapping):
        for child, value in node.items():
            yield from _token_values(value, str(child))
    elif isinstance(node, list):
        for value in node:
            yield from _token_values(value, key)
    elif isinstance(node, str) and key.lower().endswith("token"):
        yield key, node


def _failure_names(policy: Mapping[str, Any], kind: str) -> list[str]:
    return [
        str(pair[side])
        for pair in policy["transport_pairs"]
        if pair.get("failure") == kind
        for side in ("mcp", "rest")
    ]


def test_gateway_family_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the gateway family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the gateway family is not shared"
    entry = pilot_family.startup(FAMILY)
    assert STARTUP_KEYS <= set(entry), f"the gateway startup declares only {sorted(entry)}"
    assert STORE_FAILURE_GROUP in pilot_family.groups(FAMILY), "the store-failure group is absent"
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith("gateway_")]
    assert not wrong, f"gateway cases outside the family prefix: {wrong}"


def test_every_gateway_ledger_row_has_success_and_refusal() -> None:
    cases = _cases()
    both, success = _gateway_ledger_rows(_policy())
    assert both, "the ledger holds no gateway row"
    front = [case for case in cases if case.get("target", "front_door") != "backend"]
    owed = [*((key, {True, False}) for key in both), *((key, {True}) for key in success)]
    missing: list[str] = []
    for key, needed in owed:
        outcomes = {_succeeded(c) for c in front if c.get("ledger_key") == key}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"gateway ledger rows without their success and refusal cases: {missing}"


def test_transport_pairs_complete_and_equal() -> None:
    pairs = _policy()["transport_pairs"]
    assert pairs, "the transport_pairs block is empty"
    cases = _by_name()
    absent = sorted({p[side] for p in pairs for side in ("mcp", "rest")} - set(cases))
    assert not absent, f"transport pair cases that are not case files: {absent}"
    unequal: list[str] = []
    for pair in pairs:
        mcp, rest = cases[pair["mcp"]], cases[pair["rest"]]
        if not _is_mcp(mcp) or _is_mcp(rest):
            unequal.append(f"{pair['effect']}: the sides are not /mcp and REST")
            continue
        left, right = _logical_call(_template(mcp)), _logical_call(_template(rest))
        if left is None or left != right:
            unequal.append(f"{pair['effect']}: {left} differs from {right}")
    assert not unequal, f"transport pairs that do not call the same tool alike: {unequal}"


def test_single_transport_seams_listed_in_cannot_record() -> None:
    seams = [row for row in pilot_policy.cannot_record_index() if row.get("rest_cases")]
    assert len(seams) == 3, f"{len(seams)} single-transport seams are listed in cannot_record"
    cases = _by_name()
    absent = sorted({n for row in seams for n in row["rest_cases"]} - set(cases))
    assert not absent, f"seam cases that are not gateway case files: {absent}"
    mcp_cases = [case for case in cases.values() if _is_mcp(case)]
    assert mcp_cases, "the gateway family has no /mcp case"
    crossed: list[str] = []
    for row in seams:
        on_mcp = [name for name in row["rest_cases"] if _is_mcp(cases[name])]
        assert not on_mcp, f"{row['item']} names /mcp cases {on_mcp}"
        markers = _seam_markers(cases, list(row["rest_cases"]))
        assert markers, f"the REST cases of {row['item']} set no seam header or flag"
        crossed.extend(
            f"{case['name']}: {sorted(markers & _mcp_markers(case))}"
            for case in mcp_cases
            if markers & _mcp_markers(case)
        )
    assert not crossed, f"/mcp cases that carry a REST-only seam: {crossed}"


def test_gateway_definitions_declared_and_inventory_holds(tmp_path: Path) -> None:
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert set(agents) == {"default", CALLER_AGENT}, (
        f"the gateway startup declares {sorted(agents)}"
    )
    selectors = agents[CALLER_AGENT]["definition"]["workflows"]["rule_selectors"]
    assert selectors["include"] == [f"name:{RULE_PREFIX}*"], "the caller seat selects other rules"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    rules = {str(r["name"]): r for r in pilot_family.definitions(entry, "rules")}
    assert set(rules) == EXPECTED_RULES, f"the gateway startup declares rules {sorted(rules)}"
    for rule in rules.values():
        RuleDefinitionBody.model_validate(rule["definition"])
    pipelines = pilot_family.definition_names(entry, "pipelines")
    assert pipelines == set(_policy()["pipelines"]), f"the gateway pipelines are {pipelines}"
    servers = {str(s.get("name")): s for s in entry.get("mcp_servers", []) or []}
    assert set(servers) == {FIXTURE_SERVER}, f"the gateway startup serves {sorted(servers)}"
    fixture = servers[FIXTURE_SERVER]
    assert fixture.get("transport") == "stdio", "the fixture server is not a stdio server"
    command = {key: fixture.get(key) for key in FIXTURE_COMMAND}
    assert command == FIXTURE_COMMAND, f"the fixture server is launched as {command}"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), f"undeclared rows after the gateway startup: {check.undeclared}"
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_gateway_cases_pass_send_policy() -> None:
    cases = _cases()
    pilot = _policy()
    families = pilot_policy.load_family_policies(policy=pilot)
    policy = pilot_policy.effective_policy(pilot, families)
    tools = _known_tools(policy)
    tools.update((str(server), str(tool)) for server, tool in policy["discovery_refusals"]["tools"])
    unknown_servers = set(policy["discovery_refusals"]["servers"])
    exceptions = policy["mcp_credentials"]["exceptions"]
    refused: list[str] = []
    for case in cases:
        name = str(case["name"])
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        if isinstance(case.get("request"), Mapping):
            steps.append(case["request"])
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                refused.append(f"{name}: {step.get('method')} {step.get('path')}")
        call = _logical_call(case)
        if call is not None and call[1] is not None and call[0] not in unknown_servers:
            if (str(call[0]), str(call[1])) not in tools:
                refused.append(f"{name}: {call[0]}:{call[1]}")
        credential = str(case.get("credential", "none"))
        if _is_mcp(case) and credential != "operator":
            if credential.split(":", 1)[0] != exceptions.get(name):
                refused.append(f"{name}: {credential} on /mcp")
        if _request(case).get("path") == pilot_policy.PIPELINE_RUN_ROUTE[1]:
            body = _request(case).get("body")
            pipeline = body.get("name") if isinstance(body, Mapping) else None
            # The same family-scoped admission the send check applies.
            if pipeline not in pilot_family_calls.admitted_pipelines(policy, families, case):
                refused.append(f"{name}: pipeline {pipeline}")
    assert not refused, f"gateway cases the send policy refuses: {refused}"


def test_group_literal_only_in_manifest() -> None:
    entry = pilot_family.startup(FAMILY)
    grouped = [
        str(rule["definition"]["group"])
        for rule in pilot_family.definitions(entry, "rules")
        if isinstance(rule.get("definition"), Mapping) and rule["definition"].get("group")
    ]
    assert len(grouped) == 1, f"{len(grouped)} gateway rules carry the CLI-internal group"
    literal = grouped[0]
    files = [p for p in pilot_family.family_files(_cases(), (FAMILY,)) if p.name != "manifest.json"]
    files.extend(p for pattern in PILOT_CODE for p in pilot_family.CONTRACTS_DIR.glob(pattern))
    files.extend((pilot_family.CONTRACTS_DIR / FAMILY).rglob("*.py"))
    files.extend(RUST_REPLAY.rglob("*.rs"))
    holding = sorted({p.name for p in files if literal in p.read_text(errors="replace")})
    assert not holding, f"files other than the manifest that hold the group literal: {holding}"


def test_gateway_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin("gateway", "GATEWAY")
    assert pinned is not None, "the gateway pin module is absent"
    assert sorted(pinned) == sorted(files), "the gateway pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "gateway cases are not in the full pin"


def test_gateway_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    assert any(pilot_family.is_discovery_case(case) for case in cases), (
        "the gateway family has no tool listing or schema case"
    )
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"gateway files name bundled definitions: {findings}"


def test_gateway_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"gateway cases touching global state: {problems}"


def test_sentinel_gateway_pipeline_token_redacted() -> None:
    cases = _cases()
    route = pilot_policy.PIPELINE_RUN_ROUTE[1]
    assert any(_request(c).get("path") == route for c in cases), "no pipeline run is recorded"
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))
    assert not hits, f"gateway files hold refused shapes: {hits}"
    raw = [
        f"{case['name']}: {key}"
        for case in cases
        for key, value in _token_values(case.get("response"))
        if not value.startswith("@")
    ]
    assert not raw, f"token fields in gateway answers that are not placeholders: {raw}"


def test_mcp_cases_bind_session_through_wrapper_argument() -> None:
    mcp = [case for case in pilot_family.family_cases(FAMILY) if _is_mcp(case)]
    assert mcp, "the gateway family has no /mcp case"
    exceptions = _policy()["mcp_credentials"]["exceptions"]
    selector_markers = {f"header:{header}" for header in pilot_policy.SELECTOR_HEADERS}
    wrong: list[str] = []
    for case in mcp:
        name = str(case["name"])
        if name in exceptions:
            continue
        if case.get("credential", "operator") != "operator":
            wrong.append(f"{name}: credential {case.get('credential')}")
        selectors = _mcp_markers(case) & selector_markers
        if selectors:
            wrong.append(f"{name}: selector headers {sorted(selectors)}")
        argument = _wrapper_arguments(case).get("session_id")
        keyed = _session_keyed_tables(case)
        if argument is None:
            if keyed:
                wrong.append(f"{name}: session-keyed deltas {keyed} with no wrapper session")
            continue
        bound = SESSION_ARGUMENT.match(str(argument))
        if bound is None or bound.group(1) not in _seeded_labels(case):
            wrong.append(f"{name}: wrapper session {argument} names no seeded principal")
    assert not wrong, f"/mcp cases that do not bind their session as ruled: {wrong}"


def test_agent_run_on_mcp_recorded_once_as_rejection() -> None:
    exceptions = _policy()["mcp_credentials"]["exceptions"]
    cases = _by_name()
    absent = sorted(set(exceptions) - set(cases))
    assert not absent, f"the /mcp rejection cases {absent} are not case files"
    agent_run = [
        str(case["name"])
        for case in cases.values()
        if _is_mcp(case) and str(case.get("credential", "")).startswith("agent_run:")
    ]
    assert agent_run == list(exceptions), f"/mcp cases with an agent-run credential: {agent_run}"
    for name in agent_run:
        case = cases[name]
        assert pilot_family.http_status(case) in (401, 403), f"{name} is not rejected"
        assert not pilot_family.has_recorded_delta(case), f"{name} records a db_delta"


def test_gateway_case_count_matches_enumeration() -> None:
    rows = _policy()["gateway_cases"]
    expected = [str(row["case"]) for row in rows]
    assert len(set(expected)) == len(expected), "the gateway_cases block repeats a case"
    names = [str(case["name"]) for case in _cases()]
    missing = [f"{row['row']}: {row['case']}" for row in rows if row["case"] not in names]
    extra = sorted(set(names) - set(expected))
    assert not missing and not extra, f"missing {missing}; not enumerated {extra}"
    assert len(names) == len(expected), f"{len(names)} gateway cases, {len(expected)} enumerated"


def _result_texts(case: Mapping[str, Any]) -> list[str]:
    response = case.get("response")
    result = response.get("result") if isinstance(response, Mapping) else None
    content = result.get("content") if isinstance(result, Mapping) else None
    return [
        str(item.get("text"))
        for item in content or []
        if isinstance(item, Mapping) and isinstance(item.get("text"), str)
    ]


def _pre_dispatch_reply_ok(case: Mapping[str, Any]) -> bool:
    """REST answers a pre-dispatch failure with its error code; /mcp with an error-flagged result
    whose text carries the same evaluation failure, and no error code."""
    if _is_mcp(case) and case.get("kind") == "mcp":
        answer = _answer(case)
        texts = _result_texts(case)
        return (
            answer.get("isError") is True
            and "error_code" not in answer
            and len(texts) == 1
            and texts[0].startswith(f"Error: {EVALUATION_FAILED}")
        )
    answer = _answer(case)
    blocked = answer.get("error_code") == TOOL_BLOCKED
    return blocked and str(answer.get("error", "")).startswith(EVALUATION_FAILED)


def _pre_dispatch_ok(case: Mapping[str, Any]) -> bool:
    replied = _pre_dispatch_reply_ok(case)
    return replied and _error_entries(case) == 1 and _audit_rules(case) == [AUDIT_RULE]


def _after_pass_ok(case: Mapping[str, Any], tag: str) -> bool:
    own = not _succeeded(case) and _answer(case).get("error_code") != TOOL_BLOCKED
    tags = [t for t in case.get("tags", []) if str(t).startswith(OBSERVED)]
    return own and _error_entries(case) == 1 and tags == [tag]


def test_failure_pairs_carry_required_evidence() -> None:
    policy = _policy()
    observation = policy["after_pass_observation"]
    cases = _by_name()
    named = sorted({*_failure_names(policy, "pre_dispatch"), *_failure_names(policy, "after_pass")})
    absent = [name for name in named if name not in cases]
    assert not absent, f"failure pair cases that are not case files: {absent}"
    index = {str(row.get("item")) for row in pilot_policy.cannot_record_index(policy)}
    tag = f"{OBSERVED}after_tool_raised:{observation['exception_class']}"
    wrong: list[str] = []
    for kind, item in LOST_PAIRS.items():
        names = _failure_names(policy, kind)
        if not names and item not in index:
            wrong.append(f"{kind}: neither a pair nor its cannot_record entry")
        for name in names:
            held = (
                _pre_dispatch_ok(cases[name])
                if kind == "pre_dispatch"
                else _after_pass_ok(cases[name], tag)
            )
            if not held:
                wrong.append(f"{name}: the {kind} evidence is incomplete")
    after = sorted(_failure_names(policy, "after_pass"))
    if sorted(observation["cases"]) != after:
        wrong.append(f"after_pass_observation names {sorted(observation['cases'])}")
    tagged = sorted(
        name
        for name, case in cases.items()
        if name not in after and any(str(t).startswith(OBSERVED) for t in case.get("tags", []))
    )
    if tagged:
        wrong.append(f"cases outside the after-pass pair carry an observed tag: {tagged}")
    assert not wrong, f"failure pairs without their required evidence: {wrong}"


def _templates_of(definition: Mapping[str, Any]) -> list[str]:
    found: list[str] = []
    for effect in definition.get("effects", []) or []:
        values = [effect.get("template"), *(effect.get("input_updates") or {}).values()]
        found.extend(v for v in values if isinstance(v, str) and "{{" in v)
    return found


@pytest.mark.parametrize("rule_name", sorted(RAISING_RULES))
def test_raising_templates_pass_creation_and_raise_at_render(rule_name: str) -> None:
    definition = _gateway_rule(pilot_family.startup(FAMILY), rule_name)
    assert definition is not None, f"the gateway startup does not declare {rule_name}"
    report = validate_rule(definition, name=rule_name)
    issues = [*report.errors, *(w for w in report.warnings if w.code != "unresolved")]
    assert not issues, f"{rule_name} fails creation: {[issue.code for issue in issues]}"
    names = _failure_names(_policy(), RAISING_RULES[rule_name])
    cases = _by_name()
    assert names and set(names) <= set(cases), f"the cases {rule_name} serves are absent"
    templates = _templates_of(definition)
    assert templates, f"{rule_name} carries no template"
    environment = create_workflow_template_environment()
    for name in names:
        call = _logical_call(cases[name])
        assert call is not None, f"{name} calls no tool"
        tool_input = {**(call[2] or {}), "server_name": call[0], "tool_name": call[1]}
        evaluator = SafeExpressionEvaluator({"tool_input": tool_input}, {})
        assert evaluator.evaluate(str(definition.get("when"))), f"{rule_name} skips {name}"
        for template in templates:
            with pytest.raises(SecurityError):
                environment.from_string(template).render(tool_input=tool_input)
