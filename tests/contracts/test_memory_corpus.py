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
"""

from __future__ import annotations

import importlib
import json
import re
from collections import Counter
from collections.abc import Collection, Mapping
from dataclasses import dataclass
from typing import Any
from unittest.mock import MagicMock

from gobby.mcp_proxy.schema_hash import compute_schema_hash
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.memory import create_memory_registry
from gobby.mcp_proxy.tools.memory_surface import TURN_MIN_PROMPT_WORDS
from gobby.mcp_proxy.tools.review_learning import create_review_learning_registry
from gobby.memory.prompt_triage import is_substantive_prompt
from gobby.servers.auth_service import _AGENT_CAPABILITY_MATRIX
from gobby.servers.browser_sessions import browser_route_allowed
from tests.contracts import memory_admission, pilot_family, pilot_policy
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
# Rows whose Python answer has one side only, recorded as observed (rulings R5, R11):
# - graph clear passes its project id where the storage call reads a scope, so with the graph
#   configured it always answers 500, and with it off 400; it has no success form;
# - invalidate takes no typed input and reports vector and crossref errors inside a 200 body (an
#   invalid project id yields a 200 carrying crossrefs_error); its one unguarded step, the FalkorDB
#   clear, fails only on a store fault, which R5 does not inject, so no request answers a failure.
ONE_SIDED_ROWS: dict[str, set[bool]] = {
    "HTTP POST /api/memories/graph/clear": {False},
    "HTTP POST /api/memories/invalidate": {True},
}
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
    policy = pilot_policy.load_policy()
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
    missing: list[str] = []
    for method, route in _rows():
        key = f"HTTP {method} {route}"
        outcomes = {pilot_family.succeeded(c) for c in behaviour if c.get("ledger_key") == key}
        expected = ONE_SIDED_ROWS.get(key, {True, False})
        if outcomes != expected:
            missing.append(key)
    assert not missing, f"memory HTTP rows without a success and a failure case: {missing}"


def test_one_sided_rows_record_their_observed_answer() -> None:
    by_key: dict[str, list[dict[str, Any]]] = {}
    for case in _cases():
        if "_admission_" not in str(case["name"]):
            by_key.setdefault(str(case.get("ledger_key")), []).append(case)
    assert set(ONE_SIDED_ROWS) <= set(by_key), "a one-sided row has no behaviour case"
    clear = [_status(case) for case in by_key["HTTP POST /api/memories/graph/clear"]]
    assert 500 in clear, f"the graph clear scope error is not recorded: {clear}"
    invalidate = [_status(case) for case in by_key["HTTP POST /api/memories/invalidate"]]
    assert invalidate == [200], f"the invalidate answers are {invalidate}"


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


def test_every_memory_mcp_row_has_a_success_and_a_failure_case() -> None:
    rows = _mcp_rows()
    registries = _registries()
    for server in MCP_SERVERS:
        served = {str(tool["name"]) for tool in registries[server].list_tools()}
        ledger = {tool for row_server, tool in rows if row_server == server}
        assert served == ledger, f"{server} serves {sorted(served ^ ledger)} unlike the ledger"
    cases = _mcp_cases()
    excused = _excused_sides()
    missing: list[str] = []
    for server, tool in rows:
        key = f"MCP {server}:{tool}"
        matching = [
            c for c in cases if c.get("ledger_key") == key and _tool_of(c) == (server, tool)
        ]
        outcomes = {pilot_family.succeeded(case) for case in matching}
        needed = {side for side in (True, False) if (key, side) not in excused}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"memory MCP rows without a success and a failure case: {missing}"


def test_memory_mcp_tools_are_in_the_effective_send_policy() -> None:
    rows = _mcp_rows()
    policy = pilot_policy.load_policy()
    entries = [item for block in policy.get("tools", {}).values() for item in block]
    loader = getattr(pilot_policy, "load_family_policies", None)
    if loader is not None:
        family = loader(policy=policy).get(FAMILY, {})
        entries.extend(item for block in family.get("tools", {}).values() for item in block)
    listed = {(str(item["server"]), str(item["tool"])) for item in entries}
    missing = sorted(f"{server}:{tool}" for server, tool in rows if (server, tool) not in listed)
    assert not missing, f"memory MCP tools the effective send policy does not list: {missing}"
    assert loader is not None, "the send policy reads no family policy file"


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
# The map from each inventory id to the case that records its Python baseline.
WAIVER_MAP_MODULE = f"{pilot_family.PIN_PACKAGE}.memory"
WAIVER_MAP_NAME = "WAIVER_BASELINES"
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
# the prompt overrides are seeded rows, the revert conflict is a seeded run status, and the
# invalidate and backup baselines are ordinary calls.
MUST_RECORD = frozenset(
    {
        "memory.http-graph-rebuild.unsupported-prompt-syntax",
        "memory.http-graph-rebuild-status.unsupported-prompt-syntax",
        "memory.http-dream-status.unsupported-prompt-syntax",
        "memory.mcp-memory-dream-status.unsupported-prompt-syntax",
        "memory.mcp-rebuild-knowledge-graph.unsupported-prompt-syntax",
        "memory.http-invalidate.tracked-rebuild",
        "memory.http-dream-revert.state-conflict-status",
        "memory.mcp-backup-memories.project-backup-path",
        "memory.mcp-restore-memories.project-backup-path",
    }
)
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


def _waiver_map() -> Mapping[str, Any]:
    """The pinned map from each inventory id to the case that records its baseline."""
    try:
        module = importlib.import_module(WAIVER_MAP_MODULE)
    except ModuleNotFoundError:
        module = None
    mapping = getattr(module, WAIVER_MAP_NAME, None)
    assert isinstance(mapping, Mapping), f"{WAIVER_MAP_MODULE} holds no {WAIVER_MAP_NAME} map"
    return mapping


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
