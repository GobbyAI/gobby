"""The memory corpus: the 25 memory HTTP ledger rows and their admission matrix.

Every test reads the committed corpus or the admission helper. Each one first requires the
family, its cells or its cases to exist, so none passes on an absent corpus. The rows are the
ledger's HTTP keys that name memory; each has a success case, a failure case and one admission
case per caller class, and the outcomes pinned here are the ones the product's own admission
code decides (the agent capability matrix and the browser route rule).
"""

from __future__ import annotations

import re
from collections.abc import Mapping
from typing import Any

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
