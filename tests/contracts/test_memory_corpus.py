"""The memory corpus: the 25 memory HTTP ledger rows and their admission matrix, and the 32
gobby-memory and gobby-review-learning MCP rows with their discovery records.

Every test reads the committed corpus or the admission helper. Each one first requires the
family, its cells or its cases to exist, so none passes on an absent corpus. The rows are the
ledger's HTTP keys that name memory; each has a success case, a failure case and one admission
case per caller class, and the outcomes pinned here are the ones the product's own admission
code decides (the agent capability matrix and the browser route rule). The MCP rows each have a
success and a failure case, a listing per server whose briefs equal the registry's, and a schema
case per tool whose definition hash equals the registry's. The surface_memories cases pin the
turn prompt floor and its assistant-text fallback, and the review_task_memories cases pin the
closure lineage gate. Each of the 64 behaviours in the memory plan's waiver inventory maps to a
recorded Python baseline on its exact surface, to the CLI case that records it in the operator
CLI corpus, or to a cannot-record row of the family policy file, and each recorded baseline
shows the Python branch the waiver changes.

The memory_engines family records the graph, dream and surfacing engines on a daemon whose
model outputs are pinned at the loopback LLM edge. Each model-backed case names the edge
script it was recorded with and records every edge hit, so a case passes only when every
scripted page was served once and nothing unscripted was asked. The graph cases record the
pinned extraction and a canonical reclustering partition, the dream cases record the pinned
plan applied and reverted, an interrupted run and the nightly job's restart lease binding, and
the surfacing case records hits whose index lines carry their when clauses.
"""

from __future__ import annotations

import importlib
import json
import re
from collections import Counter
from collections.abc import Collection, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock

import pytest
from jsonschema import Draft202012Validator

from gobby.mcp_proxy.models import ToolProxyErrorCode
from gobby.mcp_proxy.schema_hash import compute_schema_hash
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.memory import create_memory_registry
from gobby.mcp_proxy.tools.memory_surface import TURN_MIN_PROMPT_WORDS
from gobby.mcp_proxy.tools.review_learning import create_review_learning_registry
from gobby.memory.dream.cron import MEMORY_DREAM_CRON_HANDLER
from gobby.memory.dream.planner import (
    DEFAULT_MIN_ACTION_CONFIDENCE,
    DEFAULT_MIN_DELETE_CONFIDENCE,
    DEFAULT_MIN_PROMOTE_CONFIDENCE,
)
from gobby.memory.falkor_client import normalize_relationship_type
from gobby.memory.generation_schemas import DREAM_ACTIONS_SCHEMA, ENTITY_EXTRACTION_SCHEMA
from gobby.memory.identity import normalize_entity_name
from gobby.memory.prompt_triage import is_substantive_prompt
from gobby.memory.services.knowledge_graph.normalization import display_entity_name
from gobby.memory.surface_format import format_memory_index
from gobby.servers.auth_service import _AGENT_CAPABILITY_MATRIX
from gobby.servers.browser_sessions import browser_route_allowed
from tests.contracts import llm_edge, memory_admission, pilot_family, pilot_policy
from tests.contracts.recorder_v3_credentials import parse_credential
from tests.contracts.recorder_v3_stores import ENGINES_KEY

FAMILY = "memory"
PIN = ("memory", "MEMORY")
HTTP_ROW_COUNT = 25
ROUTE_PREFIXES = ("/api/memories", "/memory/dream")
EXPECTED_CALLERS = (
    "none",
    "api_key",
    "local_operator",
    "cookie",
    "managed_cookie",
    "agent_token",
    "own_session_token",
    "machine_key_selector",
    "api_key_selector",
    "break_glass_selector",
)
# The caller classes the brief requires on every row; the selector classes may be recorded too.
REQUIRED_CALLERS = EXPECTED_CALLERS[:7]
SELECTOR_CALLERS = frozenset(EXPECTED_CALLERS[7:])
AGENT_CALLERS = ("agent_token", "own_session_token")
# The credential recipe kinds whose wire class is each caller class (pilot_policy.DECLARED_CLASS).
CALLER_KINDS: dict[str, frozenset[str]] = {
    "none": frozenset({"none"}),
    "api_key": frozenset({"api_key"}),
    "local_operator": frozenset({"operator"}),
    "cookie": frozenset({"cookie"}),
    "managed_cookie": frozenset({"browser"}),
    "agent_token": frozenset({"session", "agent_run"}),
    "own_session_token": frozenset({"session", "agent_run"}),
    "machine_key_selector": frozenset({"machine"}),
    "api_key_selector": frozenset({"api_key"}),
    "break_glass_selector": frozenset({"break_glass"}),
}
SESSION_SELECTOR = "x-gobby-session-id"
REFUSED = frozenset({401, 403})
MUTATIONS = frozenset({"POST", "PUT", "PATCH", "DELETE"})
GRAPH_CLEAR_KEY = "HTTP POST /api/memories/graph/clear"
INVALIDATE_KEY = "HTTP POST /api/memories/invalidate"
_MEMORY_KEY = re.compile(r"^HTTP (GET|POST|PUT|PATCH|DELETE) (/\S+)$")


def _rows() -> list[tuple[str, str]]:
    """The memory HTTP ledger rows as (method, route), in ledger order."""
    rows: list[tuple[str, str]] = []
    for key in pilot_family.ledger_keys():
        match = _MEMORY_KEY.match(key)
        if match and re.search("memor", key, re.IGNORECASE):
            rows.append((match.group(1), match.group(2)))
    return rows


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _cells() -> list[memory_admission.Cell]:
    rows = _rows()
    assert len(rows) == HTTP_ROW_COUNT, f"the ledger holds {len(rows)} memory HTTP rows"
    cells = memory_admission.build_cells(FAMILY, rows)
    assert len(cells) == HTTP_ROW_COUNT * len(EXPECTED_CALLERS), (
        f"the memory admission matrix has {len(cells)} cells"
    )
    return cells


def _by_name(cases: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in cases}


def _status(case: Mapping[str, Any] | None) -> int | None:
    return None if case is None else pilot_family.http_status(case)


def _agent_admitted(method: str, route: str) -> bool:
    return any(
        entry.method == method and pilot_policy.route_matches(entry.route, route)
        for entry in _AGENT_CAPABILITY_MATRIX
    )


def test_build_cells_orders_rows_then_callers_then_extra() -> None:
    assert memory_admission.CALLER_CLASSES == EXPECTED_CALLERS, (
        f"the caller classes are {memory_admission.CALLER_CLASSES}"
    )
    rows = [("GET", "/api/widgets/{widget_id}"), ("POST", "/api/widgets")]
    cells = memory_admission.build_cells("fam", rows, extra=("cors_preflight",))
    callers = (*EXPECTED_CALLERS, "cors_preflight")
    assert [(c.method, c.route, c.caller) for c in cells] == [
        (method, route, caller) for method, route in rows for caller in callers
    ], "the cells do not follow the row order and then the caller order"
    for cell in cells:
        assert cell.case_name.startswith(f"fam_admission_{cell.method.lower()}_"), cell
        assert cell.case_name.endswith(f"_{cell.caller}"), cell
    names = [cell.case_name for cell in cells]
    assert len(set(names)) == len(names), "two cells share a case name"


def test_policy_rows_reads_routes_under_a_prefix_once_in_order() -> None:
    policy = {
        "routes": {
            "first": [
                {"method": "GET", "route": "/api/widgets"},
                {"method": "GET", "route": "/api/widgetsmith"},
                {"method": "GET", "route": "/api/gadgets"},
            ],
            "second": [
                {"method": "POST", "route": "/api/widgets/{widget_id}"},
                {"method": "GET", "route": "/api/widgets"},
            ],
        }
    }
    assert memory_admission.policy_rows(policy, "/api/widgets") == [
        ("GET", "/api/widgets"),
        ("POST", "/api/widgets/{widget_id}"),
    ], "policy_rows does not read the prefix's routes once each in policy order"


def test_memory_http_rows_are_in_the_send_policy() -> None:
    rows = _rows()
    assert len(rows) == HTTP_ROW_COUNT, f"the ledger holds {len(rows)} memory HTTP rows"
    pilot = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=pilot)
    assert FAMILY in families, f"no family policy file names the {FAMILY} family"
    policy = pilot_policy.effective_policy(pilot, families)
    listed = {
        row for prefix in ROUTE_PREFIXES for row in memory_admission.policy_rows(policy, prefix)
    }
    missing = sorted(set(rows) - listed)
    assert not missing, f"memory HTTP rows the send policy does not list: {missing}"


def test_memory_family_declared_with_engine_startup() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    engines = pilot_family.startup(FAMILY).get(ENGINES_KEY) or {}
    off = [name for name in ("memory", "graph", "dream") if engines.get(name) is not True]
    assert not off, f"the {FAMILY} startup leaves engines off: {off}"
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_every_memory_http_row_has_a_success_and_a_failure_case() -> None:
    cases = _cases()
    behaviour = [
        case
        for case in cases
        if case.get("kind") == "http"
        and "_admission_" not in str(case["name"])
        and case.get("target", "front_door") != "backend"
    ]
    excused = _excused_sides()
    missing: list[str] = []
    for method, route in _rows():
        key = f"HTTP {method} {route}"
        outcomes = {pilot_family.succeeded(c) for c in behaviour if c.get("ledger_key") == key}
        needed = {side for side in (True, False) if (key, side) not in excused}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"memory HTTP rows without a success and a failure case: {missing}"


def _redaction_baseline(case: Mapping[str, Any]) -> bool:
    """Whether a case records a redaction waiver's seeded store fault, not the row's behaviour."""
    return any(waiver_id.endswith(f".{REDACTION}") for waiver_id in _waived_tags(case))


def _behaviour_statuses(key: str) -> list[int | None]:
    return sorted(
        (
            _status(case)
            for case in _cases()
            if case.get("ledger_key") == key
            and "_admission_" not in str(case["name"])
            and not _redaction_baseline(case)
        ),
        key=lambda status: -1 if status is None else status,
    )


def test_graph_clear_records_its_success_and_its_graph_off_refusal() -> None:
    assert (GRAPH_CLEAR_KEY, True) not in _excused_sides(), "a row excuses the graph clear success"
    assert (GRAPH_CLEAR_KEY, False) not in _excused_sides(), "a row excuses the graph clear failure"
    statuses = _behaviour_statuses(GRAPH_CLEAR_KEY)
    assert statuses == [200, 400], f"the graph clear behaviour answers are {statuses}"
    requeued = [
        _body(case).get("memories_marked_pending")
        for case in _cases()
        if case.get("ledger_key") == GRAPH_CLEAR_KEY
        and "_admission_" not in str(case["name"])
        and case.get("seed")
        and _status(case) == 200
    ]
    assert requeued == [1], f"the seeded graph clear requeued {requeued} memories, not its one"


def test_invalidate_failure_closes_by_its_family_row_and_its_success_is_recorded() -> None:
    rows = [row for row in _cannot_record_rows() if row.get("item") == f"{INVALIDATE_KEY} failure"]
    assert [row.get("owner") for row in rows] == ["MEM-1"], f"the invalidate rows are {rows}"
    assert (INVALIDATE_KEY, True) not in _excused_sides(), "a row excuses the invalidate success"
    statuses = _behaviour_statuses(INVALIDATE_KEY)
    assert statuses == [200], f"the invalidate behaviour answers are {statuses}"


def test_memory_admission_matrix_has_a_case_per_cell() -> None:
    cells = _cells()
    cases = _by_name(_cases())
    problems: list[str] = []
    for cell in cells:
        case = cases.get(cell.case_name)
        if case is None:
            if cell.caller in REQUIRED_CALLERS:
                problems.append(f"{cell.case_name}: absent")
            continue
        request = case.get("request") or {}
        if case.get("kind") != "http" or case.get("family") != FAMILY:
            problems.append(f"{cell.case_name}: not an http {FAMILY} case")
        if case.get("ledger_key") != f"HTTP {cell.method} {cell.route}":
            problems.append(f"{cell.case_name}: ledger key {case.get('ledger_key')}")
        if case.get("target", "front_door") == "backend":
            problems.append(f"{cell.case_name}: sent to the backend")
        path = str(request.get("path", "")).split("?", 1)[0]
        if request.get("method") != cell.method or not pilot_policy.route_matches(cell.route, path):
            problems.append(f"{cell.case_name}: sends {request.get('method')} {path}")
        kind = parse_credential(str(case.get("credential"))).kind
        if kind not in CALLER_KINDS[cell.caller]:
            problems.append(f"{cell.case_name}: credential kind {kind}")
        headers = {str(name).lower() for name in (request.get("headers") or {})}
        if cell.caller in SELECTOR_CALLERS and SESSION_SELECTOR not in headers:
            problems.append(f"{cell.case_name}: no session selector header")
    assert not problems, f"memory admission cells without a matching case: {problems}"


def test_unauthenticated_and_agent_callers_are_refused_outside_the_capability_matrix() -> None:
    cells = _cells()
    cases = _by_name(_cases())
    wrong: list[str] = []
    for cell in cells:
        status = _status(cases.get(cell.case_name))
        admitted_route = _agent_admitted(cell.method, cell.route)
        if cell.caller == "none" and status not in REFUSED:
            wrong.append(f"{cell.case_name}: {status}")
        elif cell.caller in AGENT_CALLERS and not admitted_route and status not in REFUSED:
            wrong.append(f"{cell.case_name}: {status}")
        elif cell.caller == "own_session_token" and admitted_route:
            if status is None or status in REFUSED:
                wrong.append(f"{cell.case_name}: {status}")
    assert not wrong, f"memory admission cells with the wrong outcome: {wrong}"


def test_managed_cookie_is_refused_on_every_memory_mutation() -> None:
    cells = [cell for cell in _cells() if cell.caller == "managed_cookie"]
    assert cells, "the matrix has no managed cookie cell"
    cases = _by_name(_cases())
    mutations = [
        cell
        for cell in cells
        if cell.method in MUTATIONS and not browser_route_allowed(cell.method, cell.route)
    ]
    assert mutations, "no memory mutation row is refused to a managed cookie"
    admitted = [
        f"{cell.case_name}: {_status(cases.get(cell.case_name))}"
        for cell in mutations
        if _status(cases.get(cell.case_name)) != 403
    ]
    assert not admitted, f"managed cookies not refused on memory mutations: {admitted}"


def test_memory_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_memory_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"


MCP_SERVERS = ("gobby-memory", "gobby-review-learning")
MCP_ROW_COUNT = 32
SURFACE_TOOL = ("gobby-memory", "surface_memories")
REVIEW_TOOL = ("gobby-memory", "review_task_memories")
REVIEW_KEY = "MCP gobby-memory:review_task_memories"
FOREIGN_CLOSURE = "foreign_session_closure"
# Who closed the reviewed task, relative to the reviewing session, and the error the gate
# answers (None when the tool accepts the call).
LINEAGE_CASES: dict[str, str | None] = {
    "memory_mcp_review_task_memories_closed_by_caller": None,
    "memory_mcp_review_task_memories_closed_by_descendant": None,
    "memory_mcp_review_task_memories_closed_by_ancestor": FOREIGN_CLOSURE,
    "memory_mcp_review_task_memories_closed_by_unrelated_session": FOREIGN_CLOSURE,
    "memory_mcp_review_task_memories_closed_without_session": FOREIGN_CLOSURE,
}
FAMILY_POLICY_PATH = pilot_policy.POLICY_PATH.parent / "family_policy" / f"{FAMILY}.json"
_MCP_KEY = re.compile(r"^MCP (gobby-memory|gobby-review-learning):(\w+)$")


def _mcp_rows() -> list[tuple[str, str]]:
    """The memory MCP ledger rows as (server, tool), in ledger order."""
    rows = [
        (match.group(1), match.group(2))
        for key in pilot_family.ledger_keys()
        if (match := _MCP_KEY.match(key))
    ]
    assert len(rows) == MCP_ROW_COUNT, f"the ledger holds {len(rows)} memory MCP rows"
    return rows


def _registries() -> dict[str, InternalToolRegistry]:
    """The two registries built in process; their definitions are what the daemon serves."""
    return {
        "gobby-memory": create_memory_registry(
            lambda: None,
            lambda: None,
            session_manager=MagicMock(),
            dream_coordinator_resolver=lambda: None,
            task_manager=MagicMock(),
        ),
        "gobby-review-learning": create_review_learning_registry(MagicMock()),
    }


def _mcp_cases() -> list[dict[str, Any]]:
    cases = [case for case in _cases() if case.get("kind") == "mcp"]
    assert cases, f"the {FAMILY} corpus has no recorded MCP case"
    return cases


def _tool_of(case: Mapping[str, Any]) -> tuple[str, str] | None:
    invocation = case.get("invocation")
    if case.get("kind") != "mcp" or not isinstance(invocation, Mapping):
        return None
    return str(invocation.get("server")), str(invocation.get("tool"))


def _arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    arguments = (case.get("invocation") or {}).get("arguments")
    return arguments if isinstance(arguments, Mapping) else {}


def _answer(case: Mapping[str, Any]) -> Any:
    """The tool's own answer: the JSON-RPC text content, or the REST body without its wrapper."""
    response = case.get("response")
    if isinstance(response, Mapping) and "jsonrpc" in response:
        result = response.get("result")
        for item in (result.get("content") if isinstance(result, Mapping) else None) or []:
            text = item.get("text") if isinstance(item, Mapping) else None
            if isinstance(text, str):
                try:
                    return json.loads(text)
                except ValueError:
                    return text
        return result
    if (
        isinstance(response, Mapping)
        and set(response) == {"success", "result"}
        and response["success"] is True
    ):
        return response["result"]
    return response


def _excused_sides() -> set[tuple[str, bool]]:
    """(ledger key, side) pairs the family's cannot-record rows name as unrecordable."""
    if not FAMILY_POLICY_PATH.exists():
        return set()
    rows = json.loads(FAMILY_POLICY_PATH.read_text()).get("cannot_record", [])
    sides = {"success": True, "failure": False}
    excused: set[tuple[str, bool]] = set()
    for row in rows:
        key, _, side = str(row.get("item", "")).rpartition(" ")
        if side in sides:
            excused.add((key, sides[side]))
    return excused


def _discovery(cases: list[dict[str, Any]], tool: str, argument: str, value: str) -> list[Any]:
    return [
        _answer(case)
        for case in cases
        if pilot_family.is_discovery_case(case)
        and _tool_of(case) == ("gobby", tool)
        and _arguments(case).get(argument) == value
    ]


def _surface_turn_cases() -> list[tuple[str, Any]]:
    """(prompt text, answer) of every recorded turn-trigger surface_memories call."""
    found = [
        (str(_arguments(case)["text"]), _answer(case))
        for case in _mcp_cases()
        if _tool_of(case) == SURFACE_TOOL
        and _arguments(case).get("trigger") == "turn"
        and isinstance(_arguments(case).get("text"), str)
    ]
    assert found, "no turn-trigger surface_memories case is recorded"
    return found


def _searched(answer: Any) -> bool:
    """Whether a surface answer came from a search: the empty early exit has no reshow horizon."""
    return isinstance(answer, Mapping) and "reshow_after_injections" in answer


def _accepted_review(answer: Mapping[str, Any]) -> bool:
    """Whether a review_task_memories answer is an acceptance.

    The daemon strips a top-level ``success: true`` from internal tool results, so an
    acceptance is told by the absence of an error and the fields only an acceptance returns.
    """
    return (
        answer.get("success") is not False
        and "error" not in answer
        and isinstance(answer.get("task_id"), str)
        and bool(answer["task_id"])
        and isinstance(answer.get("candidates"), list)
    )


def _argument_refusal(case: Mapping[str, Any]) -> bool:
    """Whether the proxy refused the call's arguments before the tool ran.

    The proxy's argument check answers ``INVALID_ARGUMENTS`` with the validation errors and the
    schema, and no ``fallback_suggestions``. A tool that raises is answered from the proxy's
    exception path, which adds ``fallback_suggestions`` to every answer, even one it classifies
    as ``INVALID_ARGUMENTS``. A failure the tool itself returns carries no error code. So only an
    argument refusal has that code without that key.
    """
    response = case.get("response")
    return (
        isinstance(response, Mapping)
        and response.get("error_code") == ToolProxyErrorCode.INVALID_ARGUMENTS.value
        and "fallback_suggestions" not in response
    )


def _mcp_behaviour(rows: list[tuple[str, str]]) -> dict[str, list[dict[str, Any]]]:
    """Each MCP row's behaviour cases, keyed by ledger key."""
    cases = _mcp_cases()
    return {
        f"MCP {server}:{tool}": [
            case
            for case in cases
            if case.get("ledger_key") == f"MCP {server}:{tool}" and _tool_of(case) == (server, tool)
        ]
        for server, tool in rows
    }


def test_every_memory_mcp_row_has_a_success_and_a_failure_case() -> None:
    rows = _mcp_rows()
    registries = _registries()
    for server in MCP_SERVERS:
        served = {str(tool["name"]) for tool in registries[server].list_tools()}
        ledger = {tool for row_server, tool in rows if row_server == server}
        assert served == ledger, f"{server} serves {sorted(served ^ ledger)} unlike the ledger"
    excused = _excused_sides()
    missing: list[str] = []
    for key, matching in _mcp_behaviour(rows).items():
        # An argument refusal is the proxy's answer, never the tool's own failure.
        outcomes = {
            pilot_family.succeeded(case) for case in matching if not _argument_refusal(case)
        }
        needed = {side for side in (True, False) if (key, side) not in excused}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"memory MCP rows without a success and a failure case: {missing}"


def test_memory_mcp_failure_cases_are_the_tools_own_refusals() -> None:
    behaviour = _mcp_behaviour(_mcp_rows())
    refused = sorted(
        str(case["name"])
        for cases in behaviour.values()
        for case in cases
        if _argument_refusal(case)
    )
    assert not refused, f"memory MCP cases that record the proxy's argument refusal: {refused}"


def test_excused_memory_mcp_sides_have_a_reason_and_no_recorded_case() -> None:
    behaviour = _mcp_behaviour(_mcp_rows())
    rows = {str(row.get("item")): row for row in _cannot_record_rows()}
    problems: list[str] = []
    for key, side in sorted(_excused_sides()):
        if key not in behaviour:
            continue
        label = "success" if side else "failure"
        row = rows[f"{key} {label}"]
        if not str(row.get("reason") or "").strip() or row.get("owner") not in CANNOT_RECORD_OWNERS:
            problems.append(
                f"{key} {label}: reason {row.get('reason')!r}, owner {row.get('owner')}"
            )
        recorded = [
            str(case["name"])
            for case in behaviour[key]
            if pilot_family.succeeded(case) is side and not _argument_refusal(case)
        ]
        if recorded:
            problems.append(f"{key} {label}: excused, yet recorded by {recorded}")
    assert not problems, f"memory MCP cannot-record rows that do not hold: {problems}"


def test_memory_mcp_tools_are_in_the_effective_send_policy() -> None:
    rows = _mcp_rows()
    pilot = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=pilot)
    assert FAMILY in families, f"no family policy file names the {FAMILY} family"
    policy = pilot_policy.effective_policy(pilot, families)
    entries = [item for block in policy.get("tools", {}).values() for item in block]
    listed = {(str(item["server"]), str(item["tool"])) for item in entries}
    missing = sorted(f"{server}:{tool}" for server, tool in rows if (server, tool) not in listed)
    assert not missing, f"memory MCP tools the effective send policy does not list: {missing}"


def test_memory_mcp_listings_record_the_registry_briefs() -> None:
    cases = _mcp_cases()
    registries = _registries()
    problems: list[str] = []
    for server in MCP_SERVERS:
        listings = _discovery(cases, "list_tools", "server_name", server)
        if not listings:
            problems.append(f"{server}: no list_tools case")
            continue
        expected = {str(t["name"]): str(t["brief"]) for t in registries[server].list_tools()}
        for answer in listings:
            tools = answer.get("tools") if isinstance(answer, Mapping) else None
            recorded = {
                str(t.get("name")): t.get("brief") for t in tools or [] if isinstance(t, Mapping)
            }
            if recorded != expected:
                problems.append(
                    f"{server}: listing differs on {sorted(set(recorded) ^ set(expected))}"
                )
    assert not problems, f"memory MCP listings without the registry briefs: {problems}"


def test_memory_mcp_schemas_record_the_registry_definition_hash() -> None:
    cases = _mcp_cases()
    registries = _registries()
    problems: list[str] = []
    for server, tool in _mcp_rows():
        definition = registries[server].get_schema(tool) or {}
        expected = compute_schema_hash(definition.get("inputSchema"), definition.get("description"))
        schemas = [
            answer
            for answer in _discovery(cases, "get_tool_schema", "tool_name", tool)
            if isinstance(answer, Mapping)
        ]
        if not schemas:
            problems.append(f"{server}:{tool}: no get_tool_schema case")
            continue
        for answer in schemas:
            tool_entry = answer.get("tool")
            recorded: Mapping[str, Any] = tool_entry if isinstance(tool_entry, Mapping) else {}
            if not recorded.get("description") or "inputSchema" not in recorded:
                problems.append(f"{server}:{tool}: no description or input schema recorded")
                continue
            actual = compute_schema_hash(recorded["inputSchema"], recorded["description"])
            if actual != expected:
                problems.append(f"{server}:{tool}: definition hash {actual} != {expected}")
    assert not problems, f"memory MCP schema cases without the registry definition: {problems}"


def test_surface_memories_turn_prompts_under_the_floor_return_the_empty_answer() -> None:
    cases = _surface_turn_cases()
    under = [
        (text, answer) for text, answer in cases if 0 < len(text.split()) < TURN_MIN_PROMPT_WORDS
    ]
    lengths = {len(text.split()) for text, _ in under}
    bounds = {1, TURN_MIN_PROMPT_WORDS - 1}
    assert bounds <= lengths, f"under-floor prompt lengths recorded: {sorted(lengths)}"
    empty = {"trigger": "turn", "count": 0, "memories": []}
    wrong = [(text, answer) for text, answer in under if answer != empty]
    assert not wrong, f"under-floor prompts that did not return the empty answer: {wrong}"


def test_surface_memories_floor_prompt_is_searched() -> None:
    floor = [
        answer
        for text, answer in _surface_turn_cases()
        if len(text.split()) == TURN_MIN_PROMPT_WORDS and is_substantive_prompt(text)
    ]
    assert floor, "no substantive turn prompt of exactly the floor length is recorded"
    assert all(_searched(answer) for answer in floor), f"floor prompts not searched: {floor}"


def test_surface_memories_falls_back_to_the_last_agent_reply() -> None:
    cases = _surface_turn_cases()
    fallbacks = {
        "six-word non-substantive": [
            answer
            for text, answer in cases
            if len(text.split()) == TURN_MIN_PROMPT_WORDS and not is_substantive_prompt(text)
        ],
        "missing": [answer for text, answer in cases if text == ""],
    }
    problems: list[str] = []
    for label, answers in fallbacks.items():
        if not answers:
            problems.append(f"{label} prompt: no case")
        for answer in answers:
            count = answer.get("count") if isinstance(answer, Mapping) else None
            if not _searched(answer) or not isinstance(count, int) or count < 1:
                problems.append(f"{label} prompt: {answer}")
    assert not problems, f"turn prompts that did not search the last agent reply: {problems}"


def test_review_task_memories_lineage_cases() -> None:
    cases = _by_name(_mcp_cases())
    problems: list[str] = []
    for name, error in LINEAGE_CASES.items():
        case = cases.get(name)
        if case is None:
            problems.append(f"{name}: absent")
            continue
        if _tool_of(case) != REVIEW_TOOL or case.get("ledger_key") != REVIEW_KEY:
            problems.append(f"{name}: not a review_task_memories case")
            continue
        answer = _answer(case)
        if not isinstance(answer, Mapping):
            problems.append(f"{name}: answer {answer}")
        elif error is None and not _accepted_review(answer):
            problems.append(f"{name}: refused with {answer.get('error')}: {answer}")
        elif error is not None and answer.get("error") != error:
            problems.append(f"{name}: answered {answer.get('error')} instead of {error}")
    assert not problems, f"review_task_memories lineage cases: {problems}"


PLAN_PATH = pilot_family.REPO_ROOT / ".gobby" / "plans" / "memory-family.md"
INVENTORY_HEADING = "**Waiver inventory:**"
INVENTORY_COUNT = 64
INVENTORY_BEHAVIOURS = {
    "internal-error-redaction": 49,
    "unsupported-prompt-syntax": 8,
    "tracked-rebuild": 2,
    "reported-failures": 2,
    "project-backup-path": 2,
    "state-conflict-status": 1,
}
# The map from each inventory id to the case that records its Python baseline. It is
# hand-written, so it lives outside the pin package, whose modules the recorder regenerates.
WAIVER_MAP_MODULE = "tests.contracts.memory_waivers"
WAIVER_MAP_NAME = "WAIVER_BASELINES"
# The tag a waived baseline case carries: ``debt:<inventory id>``.
WAIVED_TAG = "debt:"
# The four CLI behaviours are recorded by the operator CLI corpus, under these case names.
CLI_RECORDER = {"recorded_by": "REC-CLI", "family": "cli_v4"}
CLI_BASELINES: dict[str, str] = {
    "memory.cli-dream.unsupported-prompt-syntax": "cli_v4_memory_dream_unsupported_prompt_syntax",
    "memory.cli-dream-status.unsupported-prompt-syntax": (
        "cli_v4_memory_dream_status_unsupported_prompt_syntax"
    ),
    "memory.cli-invalidate.tracked-rebuild": "cli_v4_memory_invalidate_tracked_rebuild",
    "memory.cli-rebuild-graph.unsupported-prompt-syntax": (
        "cli_v4_memory_rebuild_graph_unsupported_prompt_syntax"
    ),
}
# Behaviours that seeded state or a plain call reaches, so no cannot-record row closes them:
# the prompt overrides are seeded rows, the revert conflict is a seeded run status, the
# invalidate, backup and crossref baselines are ordinary calls, and each redaction is a fault
# the case's seeded state produces in the store (an unreadable row, or a trigger that refuses
# the write), or the embeddings reindex's refusal of a project id the write fence does not admit.
MUST_RECORD = frozenset(
    {
        "memory.http-embeddings-reindex.internal-error-redaction",
        "memory.http-graph-rebuild.unsupported-prompt-syntax",
        "memory.http-graph-rebuild-status.unsupported-prompt-syntax",
        "memory.http-dream-status.unsupported-prompt-syntax",
        "memory.mcp-memory-dream-status.unsupported-prompt-syntax",
        "memory.mcp-rebuild-knowledge-graph.unsupported-prompt-syntax",
        "memory.http-invalidate.tracked-rebuild",
        "memory.http-dream-revert.state-conflict-status",
        "memory.mcp-backup-memories.project-backup-path",
        "memory.mcp-restore-memories.project-backup-path",
        "memory.http-crossrefs-rebuild.reported-failures",
        "memory.mcp-rebuild-crossrefs.reported-failures",
        "memory.http-list.internal-error-redaction",
        "memory.http-get.internal-error-redaction",
        "memory.http-stats.internal-error-redaction",
        "memory.http-graph.internal-error-redaction",
        "memory.http-search.internal-error-redaction",
        "memory.http-create.internal-error-redaction",
        "memory.http-update.internal-error-redaction",
        "memory.http-delete.internal-error-redaction",
        "memory.http-restore.internal-error-redaction",
        "memory.http-promote.internal-error-redaction",
        "memory.http-demote.internal-error-redaction",
        "memory.http-move.internal-error-redaction",
        "memory.http-crossrefs-rebuild.internal-error-redaction",
        "memory.http-graph-rebuild.internal-error-redaction",
        "memory.http-graph-rebuild-status.internal-error-redaction",
        "memory.http-graph-clear.internal-error-redaction",
        "memory.mcp-backup-memories.internal-error-redaction",
        "memory.mcp-create-memory.internal-error-redaction",
        "memory.mcp-delete-memory.internal-error-redaction",
        "memory.mcp-demote-memory-from-global.internal-error-redaction",
        "memory.mcp-get-memory.internal-error-redaction",
        "memory.mcp-get-related-memories.internal-error-redaction",
        "memory.mcp-list-memories.internal-error-redaction",
        "memory.mcp-memory-stats.internal-error-redaction",
        "memory.mcp-move-memory.internal-error-redaction",
        "memory.mcp-promote-memory-to-global.internal-error-redaction",
        "memory.mcp-rebuild-crossrefs.internal-error-redaction",
        "memory.mcp-rebuild-knowledge-graph.internal-error-redaction",
        "memory.mcp-reindex-embeddings.internal-error-redaction",
        "memory.mcp-restore-memories.internal-error-redaction",
        "memory.mcp-restore-memory.internal-error-redaction",
        "memory.mcp-review-task-memories.internal-error-redaction",
        "memory.mcp-search-memories.internal-error-redaction",
        "memory.mcp-update-memory.internal-error-redaction",
        "memory.mcp-list-check-keys.internal-error-redaction",
        "memory.mcp-recall-review-context.internal-error-redaction",
        "memory.mcp-recall-review-lessons-by-class.internal-error-redaction",
        "memory.mcp-recall-review-lessons-for-files.internal-error-redaction",
        "memory.mcp-record-review-lesson.internal-error-redaction",
        "memory.mcp-retire-review-lesson.internal-error-redaction",
    }
)
# The two excused handler redactions: no seeded state reaches the invalidate or reconcile 500
# handler. Invalidate's one unguarded step is the graph clear, which fails only on a store fault
# mid-request, and reconcile's are two id selects that the hub's superuser test role, which has
# bypassrls, reads past every trigger, grant and row policy. Every later store error of either is
# caught into the 200 report. Each row names the Python oracle for its 500 path.
EXCUSED_HANDLER_REDACTIONS = frozenset(
    {
        "memory.http-invalidate.internal-error-redaction",
        "memory.http-reconcile.internal-error-redaction",
    }
)
# The six graph-store redactions need a graph store that fails while the graph is on, which no
# startup group can point at a closed port.
GRAPH_STORE_REDACTIONS = frozenset(
    {
        "memory.http-graph-counts.internal-error-redaction",
        "memory.http-graph-entities.internal-error-redaction",
        "memory.http-entity-neighbors.internal-error-redaction",
        "memory.mcp-recluster-knowledge-graph-entities.internal-error-redaction",
        "memory.mcp-densify-knowledge-graph-cooccurrence.internal-error-redaction",
        "memory.mcp-search-knowledge-graph.internal-error-redaction",
    }
)
# The only behaviours a cannot-record row may close, each for the reason its row gives.
CANNOT_RECORD_BEHAVIOURS = EXCUSED_HANDLER_REDACTIONS | GRAPH_STORE_REDACTIONS
# How an excused handler row names its Python oracle: a test by path and name, or none.
PYTHON_ORACLE = re.compile(r"Python oracle for the 500 path: (none,|tests/\S+\.py::test_\w+)")
# A fault state cannot produce is pinned natively by the memory leaf that owns the surface.
CANNOT_RECORD_OWNERS = frozenset({"MEM-1", "MEM-2", "MEM-3", "MEM-4"})
REDACTION = "internal-error-redaction"
PROMPT_SYNTAX = "unsupported-prompt-syntax"
GRAPH_PROMPT = "memory/extract_relations"
DREAM_PROMPT = "memory/dream"
CONDITIONAL_BLOCK = "{% if"
REBUILD_STATUS_KEY = "HTTP GET /api/memories/graph/rebuild/status"
FORFEITED_DETAIL = "Dream run cannot be reverted because its snapshots were forfeited"
BACKUP_COUNTS = {
    "MCP gobby-memory:backup_memories": "backed_up",
    "MCP gobby-memory:restore_memories": "restored",
}
_REVERT_FAILED_DETAIL = re.compile(r"^Failed to revert \d+ memory dream snapshot\(s\)$")
_INVENTORY_ROW = re.compile(r"^\| `(memory\.[a-z0-9-]+\.([a-z-]+))` \| `([^`]+)` \| [0-9.]+ \|$")
_WAIVER_ID = re.compile(r"^memory\.[a-z0-9-]+\.[a-z-]+$")


@dataclass(frozen=True)
class Behaviour:
    """One row of the waiver inventory: its id, behaviour slug and exact ledger surface."""

    waiver_id: str
    slug: str
    surface: str


def _inventory() -> list[Behaviour]:
    """The memory plan's waiver inventory, read from the table under its heading."""
    lines = PLAN_PATH.read_text().splitlines()
    assert INVENTORY_HEADING in lines, f"{PLAN_PATH.name} has no waiver inventory heading"
    behaviours: list[Behaviour] = []
    for line in lines[lines.index(INVENTORY_HEADING) + 1 :]:
        if behaviours and not line.startswith("|"):
            break
        if match := _INVENTORY_ROW.match(line):
            behaviours.append(Behaviour(match.group(1), match.group(2), match.group(3)))
    ids = {behaviour.waiver_id for behaviour in behaviours}
    assert len(behaviours) == len(ids) == INVENTORY_COUNT, (
        f"the waiver inventory holds {len(behaviours)} rows and {len(ids)} ids"
    )
    slugs = dict(Counter(behaviour.slug for behaviour in behaviours))
    assert slugs == INVENTORY_BEHAVIOURS, f"the waiver inventory behaviours are {slugs}"
    outside = sorted(
        {behaviour.surface for behaviour in behaviours} - set(pilot_family.ledger_keys())
    )
    assert not outside, f"waiver inventory surfaces that are not ledger keys: {outside}"
    return behaviours


def _waiver_map(module_name: str = WAIVER_MAP_MODULE) -> Mapping[str, Any]:
    """The pinned map from each inventory id to the case that records its baseline.

    Only the absence of the map module itself reads as no map; a missing import inside it is
    the module's own error and propagates.
    """
    try:
        module = importlib.import_module(module_name)
    except ModuleNotFoundError as error:
        if error.name != module_name:
            raise
        module = None
    mapping = getattr(module, WAIVER_MAP_NAME, None)
    assert isinstance(mapping, Mapping), f"{module_name} holds no {WAIVER_MAP_NAME} map"
    return mapping


MANIFEST_PATH = pilot_family.REPO_ROOT / "docs" / "contracts" / "parity-waivers.json"
_INVENTORY_OWNER = re.compile(r"^\| `(memory\.[a-z0-9-]+\.[a-z-]+)` \| `[^`]+` \| ([0-9.]+) \|$")


def test_parity_manifest_holds_exactly_the_recorded_memory_waivers() -> None:
    """The manifest's memory entries are the waiver map's ids: one source of truth for readiness.

    Each entry names its inventory surface and cites its owning plan leaf as its decision.
    """
    manifest = json.loads(MANIFEST_PATH.read_text())
    entries = {
        entry["id"]: entry for entry in manifest["waivers"] if entry["id"].startswith("memory.")
    }
    assert sorted(entries) == sorted(_waiver_map()), "manifest memory ids differ from the map"
    surfaces = {behaviour.waiver_id: behaviour.surface for behaviour in _inventory()}
    owners = {
        match.group(1): match.group(2)
        for line in PLAN_PATH.read_text().splitlines()
        if (match := _INVENTORY_OWNER.match(line))
    }
    for waiver_id, entry in entries.items():
        assert entry["surface"] == surfaces[waiver_id], waiver_id
        assert entry["decision"] == f".gobby/plans/memory-family.md#{owners[waiver_id]}", waiver_id


def test_waiver_map_reports_an_absent_map_module(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))
    with pytest.raises(AssertionError, match=f"waiver_probe_absent holds no {WAIVER_MAP_NAME}"):
        _waiver_map("waiver_probe_absent")


def test_waiver_map_reraises_a_missing_import_inside_the_map_module(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "waiver_probe_broken.py").write_text("import waiver_probe_missing_dependency\n")
    monkeypatch.syspath_prepend(str(tmp_path))
    with pytest.raises(ModuleNotFoundError) as raised:
        _waiver_map("waiver_probe_broken")
    assert raised.value.name == "waiver_probe_missing_dependency", (
        f"the map module's own broken import was reported as {raised.value.name!r}"
    )


def _cannot_record_rows() -> list[Mapping[str, Any]]:
    """The family policy file's cannot-record rows; an absent file has none."""
    if not FAMILY_POLICY_PATH.exists():
        return []
    rows = json.loads(FAMILY_POLICY_PATH.read_text()).get("cannot_record", [])
    return [row for row in rows if isinstance(row, Mapping)]


def _cannot_record_items() -> set[str]:
    return {str(row.get("item")) for row in _cannot_record_rows()}


def _body(case: Mapping[str, Any]) -> Mapping[str, Any]:
    response = case.get("response")
    body = response.get("body") if isinstance(response, Mapping) else None
    return body if isinstance(body, Mapping) else {}


def _reply(case: Mapping[str, Any]) -> Any:
    """What the surface answered: the HTTP body, or the tool's own answer."""
    return _body(case) if case.get("kind") == "http" else _answer(case)


def _reports_failed_job(node: Any) -> bool:
    if isinstance(node, Mapping):
        return node.get("status") == "failed" or any(
            _reports_failed_job(value) for value in node.values()
        )
    if isinstance(node, list):
        return any(_reports_failed_job(value) for value in node)
    return False


def _built_from_text(case: Mapping[str, Any]) -> str:
    """The text of the seed steps and the startup group a case runs on."""
    parts: list[str] = []
    for step in case.get("seed") or []:
        sql = step.get("sql") if isinstance(step, Mapping) else None
        path = pilot_family.V3_DIR / "seeds" / str(sql)
        if isinstance(sql, str) and path.is_file():
            parts.append(path.read_text())
        else:
            parts.append(json.dumps(step))
    group = case.get("group")
    if isinstance(group, str):
        parts.append(json.dumps(pilot_family.groups(FAMILY).get(group, {})))
    return "\n".join(parts)


def _recorded_baselines(slugs: Collection[str]) -> list[tuple[Behaviour, dict[str, Any] | None]]:
    """Each behaviour of ``slugs`` this corpus records, with its mapped case or None.

    A behaviour a cannot-record row closes, and a CLI behaviour the CLI corpus records, is left
    out; a reachable behaviour is kept whatever row names it.
    """
    mapping = _waiver_map()
    excused = _cannot_record_items() - MUST_RECORD
    cases = _by_name(pilot_family.family_cases(FAMILY))
    found: list[tuple[Behaviour, dict[str, Any] | None]] = []
    for behaviour in _inventory():
        if (
            behaviour.slug not in slugs
            or behaviour.waiver_id in CLI_BASELINES
            or behaviour.waiver_id in excused
        ):
            continue
        target = mapping.get(behaviour.waiver_id)
        found.append((behaviour, cases.get(target) if isinstance(target, str) else None))
    assert found, f"no {sorted(slugs)} behaviour is left for this corpus to record"
    return found


def _redaction_problem(behaviour: Behaviour, case: Mapping[str, Any]) -> str | None:
    """Why a case does not show the raw diagnostic reaching the caller, or None."""
    status = _status(case)
    body = _body(case)
    if behaviour.surface == REBUILD_STATUS_KEY:
        error = body.get("error")
        if status != 200 or body.get("status") != "failed" or not isinstance(error, str):
            return f"status {status}, job {body.get('status')}, error {error!r}"
        return None if error else "the failed job carries an empty error"
    if case.get("kind") == "http":
        detail = body.get("detail")
        if status != 500 or not isinstance(detail, str) or not detail:
            return f"answered {status} with detail {detail!r}, not 500 with the raw text"
        return None
    answer = _answer(case)
    error = answer.get("error") if isinstance(answer, Mapping) else answer
    if pilot_family.succeeded(case) or not isinstance(error, str) or not error:
        return f"answered {answer!r}, not a failure carrying the raw text"
    return None


def _prompt_syntax_problem(behaviour: Behaviour, case: Mapping[str, Any]) -> str | None:
    """Why a case does not render a conditional prompt override and complete, or None."""
    prompt = DREAM_PROMPT if "dream" in behaviour.surface else GRAPH_PROMPT
    seeded = _built_from_text(case)
    if CONDITIONAL_BLOCK not in seeded or prompt not in seeded:
        return f"seeds no {prompt} override holding {CONDITIONAL_BLOCK!r}"
    reply = _reply(case)
    if not pilot_family.succeeded(case) or _reports_failed_job(reply):
        return f"did not complete: {reply!r}"
    return None


def _changed_branch_problem(behaviour: Behaviour, case: Mapping[str, Any]) -> str | None:
    """Why a case does not show the Python branch its waiver changes, or None."""
    status = _status(case)
    reply = _reply(case)
    fields: Mapping[str, Any] = reply if isinstance(reply, Mapping) else {}
    if behaviour.slug == "tracked-rebuild":
        if status != 200 or fields.get("rebuild_status") != "started":
            return f"answered {status} {reply!r}, not the untracked rebuild start"
    elif behaviour.slug == "reported-failures":
        processed = fields.get("memories_processed")
        if not pilot_family.succeeded(case) or not isinstance(processed, int) or processed < 1:
            return f"answered {reply!r}, not a success over at least one memory"
        if "crossrefs_failed" in fields:
            return "reports crossrefs_failed, which Python does not"
    elif behaviour.slug == "project-backup-path":
        count = fields.get(BACKUP_COUNTS.get(behaviour.surface, ""))
        if not pilot_family.succeeded(case) or not isinstance(count, int):
            return f"answered {reply!r}, not a success with its memory count"
    elif behaviour.slug == "state-conflict-status":
        detail = fields.get("detail")
        conflict = detail == FORFEITED_DETAIL or (
            isinstance(detail, str) and _REVERT_FAILED_DETAIL.match(detail) is not None
        )
        if status != 404 or not conflict:
            return f"answered {status} {detail!r}, not 404 for a revert state conflict"
    else:
        return f"no check for {behaviour.slug}"
    return None


def test_every_memory_waiver_behaviour_maps_to_a_baseline_or_a_cannot_record_row() -> None:
    behaviours = _inventory()
    mapping = _waiver_map()
    cases = _by_name(pilot_family.family_cases(FAMILY))
    rows = _cannot_record_rows()
    excused = _cannot_record_items()
    inventory = {behaviour.waiver_id for behaviour in behaviours}
    problems = [f"{key}: mapped, not in the inventory" for key in sorted(set(mapping) - inventory)]
    problems.extend(
        f"{item}: cannot-record row for no inventory behaviour"
        for item in sorted(excused - inventory)
        if _WAIVER_ID.match(item)
    )
    mapped = Counter(target for target in mapping.values() if isinstance(target, str))
    problems.extend(f"{name}: mapped to {n} behaviours" for name, n in mapped.items() if n > 1)
    for row in rows:
        if str(row.get("item")) in inventory:
            if not str(row.get("reason") or "").strip():
                problems.append(f"{row.get('item')}: cannot-record row gives no reason")
            if row.get("owner") not in CANNOT_RECORD_OWNERS:
                problems.append(f"{row.get('item')}: cannot-record owner {row.get('owner')!r}")
    for behaviour in behaviours:
        waiver_id = behaviour.waiver_id
        target = mapping.get(waiver_id)
        if (target is None) == (waiver_id not in excused):
            ways = "both a mapping and a cannot-record row" if target else "nothing"
            problems.append(f"{waiver_id}: closed by {ways}")
            continue
        if waiver_id in CLI_BASELINES:
            expected = {**CLI_RECORDER, "case": CLI_BASELINES[waiver_id]}
            if target != expected:
                problems.append(f"{waiver_id}: maps to {target!r}, not {expected}")
            continue
        if target is None:
            continue
        case = cases.get(target) if isinstance(target, str) else None
        if case is None:
            problems.append(f"{waiver_id}: {target!r} is not a recorded {FAMILY} case")
        elif case.get("ledger_key") != behaviour.surface:
            problems.append(f"{waiver_id}: {target} records {case.get('ledger_key')}")
    assert not problems, f"memory waiver behaviours without one baseline: {problems}"


def test_reachable_memory_waiver_behaviours_close_by_a_recorded_case() -> None:
    inventory = {behaviour.waiver_id for behaviour in _inventory()}
    assert MUST_RECORD <= inventory, f"not in the inventory: {sorted(MUST_RECORD - inventory)}"
    mapping = _waiver_map()
    excused = _cannot_record_items()
    cases = _by_name(pilot_family.family_cases(FAMILY))
    problems: list[str] = []
    for waiver_id in sorted(MUST_RECORD):
        if waiver_id in excused:
            problems.append(f"{waiver_id}: closed by a cannot-record row")
        target = mapping.get(waiver_id)
        if not isinstance(target, str) or target not in cases:
            problems.append(f"{waiver_id}: no recorded case ({target!r})")
    assert not problems, f"reachable memory waiver behaviours not recorded: {problems}"


def test_only_the_named_memory_waiver_behaviours_close_by_a_cannot_record_row() -> None:
    """Every inventory behaviour is recorded, recorded by the CLI corpus, or excused, never two.

    The excused set is the invalidate and reconcile handler redactions, which no seeded state
    reaches, and the six graph-store redactions; a row for any other behaviour, or an excused
    behaviour without a row, fails.
    """
    inventory = {behaviour.waiver_id for behaviour in _inventory()}
    named = {
        "recorded": MUST_RECORD,
        "excused": CANNOT_RECORD_BEHAVIOURS,
        "CLI": frozenset(CLI_BASELINES),
    }
    problems = [
        f"{left} and {right} both name {sorted(named[left] & named[right])}"
        for left, right in (("recorded", "excused"), ("recorded", "CLI"), ("excused", "CLI"))
        if named[left] & named[right]
    ]
    covered = frozenset().union(*named.values())
    problems.extend(f"{item}: in no set" for item in sorted(inventory - covered))
    problems.extend(f"{item}: not an inventory id" for item in sorted(covered - inventory))
    closed = _cannot_record_items() & inventory
    problems.extend(
        f"{item}: closed by an unnamed row" for item in sorted(closed - named["excused"])
    )
    problems.extend(f"{item}: has no row" for item in sorted(named["excused"] - closed))
    assert not problems, f"memory waiver behaviours closed outside the named set: {problems}"


def test_each_excused_handler_row_names_the_python_oracle_for_its_500_path() -> None:
    """The invalidate and reconcile rows, and the invalidate failure row, name their oracle.

    A port of an excused 500 has no recording to replay, so its row names the Python test it
    ports against by path and name, or says that none exists.
    """
    items = EXCUSED_HANDLER_REDACTIONS | {f"{INVALIDATE_KEY} failure"}
    reasons = {
        str(row["item"]): str(row.get("reason", ""))
        for row in _cannot_record_rows()
        if row.get("item") in items
    }
    assert set(reasons) == items, f"excused handler rows present: {sorted(reasons)}"
    unnamed = sorted(item for item, reason in reasons.items() if not PYTHON_ORACLE.search(reason))
    assert unnamed == [], f"excused handler rows that name no Python oracle: {unnamed}"


def _waived_tags(case: Mapping[str, Any]) -> set[str]:
    """The inventory ids a case's ``debt:`` tags name."""
    return {
        tag.removeprefix(WAIVED_TAG)
        for tag in case.get("tags") or []
        if isinstance(tag, str) and _WAIVER_ID.match(tag.removeprefix(WAIVED_TAG))
    }


def test_memory_waiver_map_and_the_waived_case_tags_name_each_other() -> None:
    inventory = {behaviour.waiver_id for behaviour in _inventory()}
    mapping = _waiver_map()
    manifest = set(pilot_family.manifest()["cases"])
    cases = _by_name(pilot_family.family_cases(FAMILY))
    problems = [f"{key}: not an inventory id" for key in sorted(set(mapping) - inventory)]
    for key, target in sorted(mapping.items()):
        if not isinstance(target, str):
            continue
        case = cases.get(target)
        if f"{target}.json" not in manifest or case is None:
            problems.append(f"{key}: {target!r} is not a {FAMILY} case in the manifest")
        elif key not in _waived_tags(case):
            problems.append(f"{key}: {target} carries no {WAIVED_TAG}{key} tag")
    for name, case in sorted(cases.items()):
        for waiver_id in sorted(_waived_tags(case)):
            if mapping.get(waiver_id) != name:
                problems.append(f"{name}: tagged {WAIVED_TAG}{waiver_id}, which maps elsewhere")
    assert not problems, f"the memory waiver map and the waived cases disagree: {problems}"


def test_memory_redaction_baselines_record_the_raw_error_branch() -> None:
    problems: list[str] = []
    for behaviour, case in _recorded_baselines({REDACTION}):
        problem = "no recorded baseline" if case is None else _redaction_problem(behaviour, case)
        if problem:
            problems.append(f"{behaviour.waiver_id}: {problem}")
    assert not problems, f"memory redaction baselines without the raw error: {problems}"


def test_memory_prompt_syntax_baselines_render_a_conditional_override() -> None:
    problems: list[str] = []
    for behaviour, case in _recorded_baselines({PROMPT_SYNTAX}):
        problem = (
            "no recorded baseline" if case is None else _prompt_syntax_problem(behaviour, case)
        )
        if problem:
            problems.append(f"{behaviour.waiver_id}: {problem}")
    assert not problems, f"memory prompt-syntax baselines without the override: {problems}"


def test_memory_changed_branch_baselines_record_the_python_branch() -> None:
    slugs = set(INVENTORY_BEHAVIOURS) - {REDACTION, PROMPT_SYNTAX}
    problems: list[str] = []
    for behaviour, case in _recorded_baselines(slugs):
        problem = (
            "no recorded baseline" if case is None else _changed_branch_problem(behaviour, case)
        )
        if problem:
            problems.append(f"{behaviour.waiver_id}: {problem}")
    assert not problems, f"memory waiver baselines without the Python branch: {problems}"


ENGINES_FAMILY = "memory_engines"
ENGINES_PIN = ("memory_engines", "MEMORY_ENGINES")
EDGE_CHANNEL = "llm_edge"
# Ranking reads no wall clock with decay off, and one rebuild worker serves the pinned pages
# in memory order, so the same page always reaches the same memory.
ENGINE_CONFIG: dict[str, int] = {
    "memory.temporal_decay_half_life_days": 0,
    "memory.kg.max_rebuild_concurrency": 1,
}
GRAPH_REBUILD_CASE = "memory_engines_graph_rebuild_extracts"
GRAPH_ENTITIES_CASE = "memory_engines_graph_entities_rebuilt"
RECLUSTER_CASE = "memory_engines_graph_recluster"
DREAM_RUN_CASE = "memory_engines_dream_run_applies_plan"
DREAM_STATUS_CASE = "memory_engines_dream_status_after_run"
DREAM_REVERT_CASE = "memory_engines_dream_revert_restores"
DREAM_INTERRUPTED_CASE = "memory_engines_dream_interrupted_status"
DREAM_JOB_CASE = "memory_engines_dream_job_is_restart_protected"
SURFACE_INDEX_CASE = "memory_engines_surface_index_lines"
# Each required case and the ledger key of the surface it records.
ENGINE_CASES: dict[str, str] = {
    GRAPH_REBUILD_CASE: "HTTP POST /api/memories/graph/rebuild",
    GRAPH_ENTITIES_CASE: "HTTP GET /api/memories/graph/entities",
    RECLUSTER_CASE: "MCP gobby-memory:recluster_knowledge_graph_entities",
    DREAM_RUN_CASE: "HTTP POST /memory/dream",
    DREAM_STATUS_CASE: "HTTP GET /memory/dream/{run_id}",
    DREAM_REVERT_CASE: "HTTP POST /memory/dream/{run_id}/revert",
    DREAM_INTERRUPTED_CASE: "HTTP GET /memory/dream/{run_id}",
    DREAM_JOB_CASE: "HTTP GET /api/cron/jobs",
    SURFACE_INDEX_CASE: "MCP gobby-memory:surface_memories",
}
# The cases whose surface calls the model, so each records the edge script it ran with.
SCRIPTED_CASES = frozenset({GRAPH_REBUILD_CASE, DREAM_RUN_CASE})
# Cases that read what an earlier case of the same daemon wrote: (writer, reader).
ENGINE_SEQUENCES = (
    (GRAPH_REBUILD_CASE, GRAPH_ENTITIES_CASE),
    (GRAPH_ENTITIES_CASE, RECLUSTER_CASE),
    (DREAM_RUN_CASE, DREAM_STATUS_CASE),
    (DREAM_STATUS_CASE, DREAM_REVERT_CASE),
)
# The derived edge type the graph writer adds beside the extracted relations (writer.py).
COOCCURRENCE_TYPE = "CO_OCCURS"
RELATION_FIELDS = ("source", "relationship", "destination")
DREAM_THRESHOLDS = (
    DEFAULT_MIN_ACTION_CONFIDENCE,
    DEFAULT_MIN_DELETE_CONFIDENCE,
    DEFAULT_MIN_PROMOTE_CONFIDENCE,
)
# A pinned confidence keeps at least this distance from every planner threshold.
CONFIDENCE_MARGIN = 0.05
# Columns a dream apply stamps with the run time; a revert need not restore them.
DREAM_STAMP_COLUMNS = frozenset({"updated_at", "last_dreamed_at"})
WHEN_CLAUSE = " | when: "


def _engine_cases() -> dict[str, dict[str, Any]]:
    cases = pilot_family.family_cases(ENGINES_FAMILY)
    assert cases, f"the {ENGINES_FAMILY} corpus has no recorded case"
    return _by_name(cases)


def _engine_case(name: str) -> dict[str, Any]:
    case = _engine_cases().get(name)
    assert case is not None, f"the {ENGINES_FAMILY} case {name} is not recorded"
    return case


def _edge_effects(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    return [
        effect
        for effect in case.get("side_effects") or []
        if isinstance(effect, Mapping) and effect.get("channel") == EDGE_CHANNEL
    ]


def _edge_script(effect: Mapping[str, Any]) -> tuple[str, list[dict[str, Any]] | None]:
    """The script an edge effect names and its routes, or None with the reason it is unusable."""
    match = effect.get("match")
    script = match.get("script") if isinstance(match, Mapping) else None
    if not isinstance(script, str) or not script:
        return "no script named", None
    path = llm_edge.SCRIPTS_DIR / script
    if not path.is_file():
        return f"{script}: no such script", None
    try:
        return script, llm_edge.load_completions(path)
    except llm_edge.LlmEdgeError as error:
        return f"{script}: {error}", None


def _case_routes(case: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Every completion route of the scripts a case's edge effects name."""
    routes: list[dict[str, Any]] = []
    for effect in _edge_effects(case):
        _, script_routes = _edge_script(effect)
        routes.extend(script_routes or [])
    return routes


def _pages_with(routes: list[dict[str, Any]], key: str) -> list[Any]:
    """The pages, in order, of the routes whose every page answers ``key``."""
    return [
        page
        for route in routes
        if route["pages"] and all(key in page for page in route["pages"])
        for page in route["pages"]
    ]


def _edge_problems(case: Mapping[str, Any]) -> list[str]:
    """Why a case's recorded edge hits are not exactly its script's pages, served once each."""
    name = str(case["name"])
    effects = _edge_effects(case)
    if not effects:
        return [f"{name}: no {EDGE_CHANNEL} side effect"]
    problems: list[str] = []
    for effect in effects:
        label, routes = _edge_script(effect)
        if routes is None:
            problems.append(f"{name}: {label}")
            continue
        hits = [hit for hit in effect.get("recorded") or [] if isinstance(hit, Mapping)]
        for hit in hits:
            if hit.get("status") != 200 or hit.get("route") is None:
                problems.append(f"{name}: unscripted or refused edge hit {dict(hit)}")
        for route in routes:
            served = [hit.get("page") for hit in hits if hit.get("route") == route["route"]]
            if served != list(range(len(route["pages"]))):
                problems.append(
                    f"{name}: route {route['route']} served pages {served} of {len(route['pages'])}"
                )
    return problems


def _norm(name: Any) -> str:
    return normalize_entity_name(display_entity_name(str(name)))


def _malformed_relation(item: Any) -> bool:
    """Whether ``item`` breaks the relation schema: not an object, or a field not a string."""
    return not isinstance(item, Mapping) or not all(
        isinstance(item.get(field), str) for field in RELATION_FIELDS
    )


def _expected_graph(
    entity_pages: list[Any], relation_pages: list[Any]
) -> tuple[set[str], set[tuple[str, str, str]], list[str]]:
    """The entity names and typed relations the pinned pages make, with any page problems.

    Page ``i`` of each route belongs to the same memory, so a relation keeps only when both of
    its endpoints are entities of its own memory's page. The generation call checks each page
    against the relation schema, so a page holding one malformed relation is refused whole and
    keeps none of its relations.
    """
    problems: list[str] = []
    if len(entity_pages) != len(relation_pages):
        problems.append(
            f"{len(entity_pages)} entity pages and {len(relation_pages)} relation pages"
        )
    names: set[str] = set()
    relations: set[tuple[str, str, str]] = set()
    for entity_page, relation_page in zip(entity_pages, relation_pages, strict=False):
        own = {_norm(item["entity"]) for item in entity_page["entities"]} - {""}
        names |= own
        items = relation_page.get("relations") or []
        if any(_malformed_relation(item) for item in items):
            continue
        for item in items:
            source, destination = _norm(item["source"]), _norm(item["destination"])
            if source not in own or destination not in own:
                continue
            try:
                kind = normalize_relationship_type(item["relationship"])
            except ValueError as error:
                problems.append(f"relation type {item['relationship']!r}: {error}")
                continue
            relations.add((source, kind, destination))
    return names, relations, problems


def _recorded_graph(body: Mapping[str, Any]) -> tuple[set[str], set[tuple[str, str, str]]]:
    """The entity names and typed (non-derived) relations a graph read answered."""
    entities = [item for item in body.get("entities") or [] if isinstance(item, Mapping)]
    by_key = {str(item.get("entity_key")): _norm(item.get("name")) for item in entities}
    relations = {
        (
            by_key.get(str(item.get("source_key")), ""),
            str(item.get("type")),
            by_key.get(str(item.get("target_key")), ""),
        )
        for item in body.get("relationships") or []
        if isinstance(item, Mapping) and item.get("type") != COOCCURRENCE_TYPE
    }
    return set(by_key.values()), relations


def _changes(case: Mapping[str, Any], table: str) -> dict[tuple[str, str], Mapping[str, Any]]:
    """The recorded changes of ``table`` keyed by (row key, column)."""
    return {
        (json.dumps(row.get("key"), sort_keys=True), str(row.get("column"))): row
        for row_table, row in pilot_family.recorded_rows(case, "changed")
        if row_table == table
    }


def test_memory_engines_family_declared_with_pinned_engine_startup() -> None:
    declared = pilot_family.manifest().get("families", {}).get(ENGINES_FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {ENGINES_FAMILY} family as a python proxy family"
    )
    entry = pilot_family.startup(ENGINES_FAMILY)
    engines = entry.get(ENGINES_KEY) or {}
    off = [name for name in ("memory", "graph", "dream") if engines.get(name) is not True]
    assert not off, f"the {ENGINES_FAMILY} startup leaves engines off: {off}"
    config = entry.get("config") or {}
    unpinned = {
        key: config.get(key) for key, value in ENGINE_CONFIG.items() if config.get(key) != value
    }
    assert not unpinned, f"the {ENGINES_FAMILY} startup does not pin {ENGINE_CONFIG}: {unpinned}"
    cases = _engine_cases()
    wrong = [name for name in cases if not name.startswith(f"{ENGINES_FAMILY}_")]
    assert not wrong, f"{ENGINES_FAMILY} cases outside the family prefix: {wrong}"


def test_memory_engines_cases_record_their_surfaces_in_order() -> None:
    cases = _engine_cases()
    order = list(cases)
    problems: list[str] = []
    for name, key in ENGINE_CASES.items():
        case = cases.get(name)
        if case is None:
            problems.append(f"{name}: absent")
        elif case.get("ledger_key") != key:
            problems.append(f"{name}: records {case.get('ledger_key')}, not {key}")
        elif not pilot_family.succeeded(case):
            problems.append(f"{name}: answered a failure")
    for writer, reader in ENGINE_SEQUENCES:
        if writer in cases and reader in cases:
            if cases[writer].get("group") != cases[reader].get("group"):
                problems.append(f"{reader}: not on the daemon of {writer}")
            elif order.index(writer) > order.index(reader):
                problems.append(f"{reader}: recorded before {writer}")
    assert not problems, f"{ENGINES_FAMILY} cases missing or out of order: {problems}"


def test_memory_engines_cases_serve_every_pinned_model_page() -> None:
    cases = _engine_cases()
    problems = [f"{name}: absent" for name in sorted(SCRIPTED_CASES - set(cases))]
    for name, case in cases.items():
        if name in SCRIPTED_CASES or _edge_effects(case):
            problems.extend(_edge_problems(case))
    assert not problems, f"{ENGINES_FAMILY} cases off their pinned model outputs: {problems}"


def test_memory_engines_graph_records_the_pinned_extraction() -> None:
    routes = _case_routes(_engine_case(GRAPH_REBUILD_CASE))
    entity_pages = _pages_with(routes, "entities")
    relation_pages = _pages_with(routes, "relations")
    assert entity_pages and relation_pages, (
        f"{GRAPH_REBUILD_CASE} pins no entity or no relation pages: {routes}"
    )
    validator = Draft202012Validator(ENTITY_EXTRACTION_SCHEMA)
    invalid = [page for page in entity_pages if not validator.is_valid(page)]
    assert not invalid, f"entity pages outside the extraction schema: {invalid}"
    malformed = [
        item
        for page in relation_pages
        for item in page.get("relations") or []
        if _malformed_relation(item)
    ]
    assert malformed, "no pinned relation exercises the refusal of a malformed relation page"
    names, relations, problems = _expected_graph(entity_pages, relation_pages)
    assert not problems, f"the pinned graph pages are inconsistent: {problems}"
    assert relations, "the pinned pages make no relation between entities of one memory"
    recorded_names, recorded_relations = _recorded_graph(_body(_engine_case(GRAPH_ENTITIES_CASE)))
    assert (recorded_names, recorded_relations) == (names, relations), (
        f"the graph read differs from the pinned extraction: entities "
        f"{sorted(recorded_names ^ names)}, relations {sorted(recorded_relations ^ relations)}"
    )


def test_memory_engines_recluster_records_a_canonical_partition() -> None:
    answer = _answer(_engine_case(RECLUSTER_CASE))
    assert isinstance(answer, Mapping), f"the recluster answer is {answer!r}"
    clusters = [item for item in answer.get("clusters") or [] if isinstance(item, Mapping)]
    count = answer.get("cluster_count")
    assert isinstance(count, int) and count >= 2 and len(clusters) == count, (
        f"the recluster partition needs two clusters or more: {answer}"
    )
    assert [item.get("cluster_id") for item in clusters] == list(range(count)), (
        f"cluster ids are not the canonical 0..{count - 1}: {clusters}"
    )
    sizes = sum(int(item.get("entity_count") or 0) for item in clusters)
    clustered, noise = answer.get("clustered_entity_count"), answer.get("noise_count")
    assert sizes == clustered and isinstance(noise, int), (
        f"cluster sizes {sizes} do not add up to {clustered} clustered entities: {answer}"
    )
    assert clustered + noise == answer.get("valid_entity_count"), (
        f"clustered and noise entities do not cover the valid ones: {answer}"
    )
    metrics = answer.get("quality_metrics")
    silhouette = metrics.get("silhouette") if isinstance(metrics, Mapping) else None
    assert isinstance(silhouette, float), f"no silhouette is recorded: {metrics}"


def test_memory_engines_dream_applies_the_pinned_plan() -> None:
    case = _engine_case(DREAM_RUN_CASE)
    body = pilot_family.request_body(case)
    assert not (isinstance(body, Mapping) and body.get("dry_run")), f"{DREAM_RUN_CASE} is a dry run"
    pages = _pages_with(_case_routes(case), "actions")
    assert pages, f"{DREAM_RUN_CASE} pins no planner page"
    validator = Draft202012Validator(DREAM_ACTIONS_SCHEMA)
    invalid = [page for page in pages if not validator.is_valid(page)]
    assert not invalid, f"planner pages outside the dream actions schema: {invalid}"
    actions = [action for page in pages for action in page["actions"]]
    near = [
        action
        for action in actions
        if any(abs(action["confidence"] - limit) < CONFIDENCE_MARGIN for limit in DREAM_THRESHOLDS)
    ]
    assert not near, f"pinned confidences within {CONFIDENCE_MARGIN} of a threshold: {near}"
    applied = [
        action
        for action in actions
        if action["action"] != "keep" and action["confidence"] >= max(DREAM_THRESHOLDS)
    ]
    assert applied, "the pinned plan holds no action above every threshold"
    assert _changes(case, "memories"), f"{DREAM_RUN_CASE} records no change to memories"
    status = _body(_engine_case(DREAM_STATUS_CASE)).get("run")
    assert isinstance(status, Mapping) and status.get("status") == "completed", (
        f"the dream run status after the pinned plan is {status!r}"
    )


def test_memory_engines_dream_revert_restores_the_applied_rows() -> None:
    applied = _changes(_engine_case(DREAM_RUN_CASE), "memories")
    reverted = _changes(_engine_case(DREAM_REVERT_CASE), "memories")
    restorable = {key: row for key, row in applied.items() if key[1] not in DREAM_STAMP_COLUMNS}
    assert restorable, f"{DREAM_RUN_CASE} changes no memory column a revert restores"
    unrestored = [
        f"{key}: {row.get('before')!r} came back as {reverted[key].get('after')!r}"
        if key in reverted
        else f"{key}: not changed back"
        for key, row in restorable.items()
        if key not in reverted or reverted[key].get("after") != row.get("before")
    ]
    assert not unrestored, f"the dream revert does not restore the applied rows: {unrestored}"


def test_memory_engines_dream_interrupted_run_and_restart_protected_job() -> None:
    run = _body(_engine_case(DREAM_INTERRUPTED_CASE)).get("run")
    assert isinstance(run, Mapping) and run.get("status") == "interrupted", (
        f"the orphaned dream run is not reported interrupted: {run!r}"
    )
    jobs = _body(_engine_case(DREAM_JOB_CASE)).get("jobs") or []
    dream_jobs = [
        job
        for job in jobs
        if isinstance(job, Mapping)
        and isinstance(job.get("action_config"), Mapping)
        and job["action_config"].get("handler") == MEMORY_DREAM_CRON_HANDLER
    ]
    assert len(dream_jobs) == 1, f"the job listing holds {len(dream_jobs)} memory dream jobs"
    job = dream_jobs[0]
    assert job.get("is_system") is True and job["action_config"].get("restart_protected") is True, (
        f"the memory dream job is not a restart-protected system job: {job}"
    )


def test_memory_engines_surface_index_lines_carry_their_when_clauses() -> None:
    case = _engine_case(SURFACE_INDEX_CASE)
    answer = _answer(case)
    assert _searched(answer), f"{SURFACE_INDEX_CASE} did not search: {answer!r}"
    memories = [item for item in answer.get("memories") or [] if isinstance(item, Mapping)]
    assert len(memories) >= 2 and answer.get("count") == len(memories), (
        f"{SURFACE_INDEX_CASE} surfaced {len(memories)} memories, not two or more"
    )
    with_reason = [memory for memory in memories if memory.get("rationale")]
    assert with_reason and len(with_reason) < len(memories), (
        "the surfaced hits need one with a rationale and one without"
    )
    lines = format_memory_index(str(answer.get("trigger")), [dict(m) for m in memories])
    hit_lines = lines.splitlines()[1 : 1 + len(memories)]
    problems: list[str] = []
    for rank, (line, memory) in enumerate(zip(hit_lines, memories, strict=True), start=1):
        via = str(memory.get("search_via") or "")
        if not line.startswith(f"{rank}. ") or not via or via.replace("|", "+") not in line:
            problems.append(f"rank {rank}: {line!r}")
        if (WHEN_CLAUSE in line) != bool(memory.get("rationale")):
            problems.append(f"rank {rank}: when clause does not follow the rationale: {line!r}")
    assert not problems, f"surfaced index lines off their recorded hits: {problems}"


def test_memory_engines_cases_pinned() -> None:
    files = pilot_family.case_file_names(list(_engine_cases().values()))
    pinned = pilot_family.pin(*ENGINES_PIN)
    assert pinned is not None, f"the {ENGINES_FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {ENGINES_FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), (
        f"{ENGINES_FAMILY} is not in the full pin"
    )


def test_memory_engines_bundled_name_scan() -> None:
    cases = list(_engine_cases().values())
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (ENGINES_FAMILY,))
    assert not findings, f"{ENGINES_FAMILY} files name bundled definitions: {findings}"
