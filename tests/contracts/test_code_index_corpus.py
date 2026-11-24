"""The code-index corpus: the 10 /api/code-index routes and the BM25 startup cases.

Every test reads the committed corpus and the send policy. Each one first requires the family,
its rows or its cases to exist, so none passes on an absent corpus. The routes are the ledger's
HTTP keys under /api/code-index/; each has a success case and a failure case recorded on the
run's own gcode index. The BM25 startup cases read the startup verification from the daemon
status route: an intact index verifies healthy, and an index the pre-start state removed leaves
the code-index BM25 service degraded. A row the send policy keeps refusal-only owes a failure case
and an entry in the family's own cannot-record index in place of its success. The operator CLI rows
are recorded by the CLI family, so this family holds no CLI case.
"""

from __future__ import annotations

import importlib
import json
import re
from collections.abc import Mapping
from typing import Any

from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts.recorder_v3_stores import ENGINES_KEY

FAMILY = "code_index"
PIN = ("code_index", "CODE_INDEX")
ROUTE_ROW_COUNT = 10
_ROUTE_KEY = re.compile(r"^HTTP (GET|POST) (/api/code-index/\S+)$")
_ROUTE_PARAMETER = re.compile(r"\{[^{}]+\}")
# The routes whose success changes the index: each success runs on an index of its own.
MUTATING_ROUTES = frozenset(
    {
        "/api/code-index/graph/clear",
        "/api/code-index/graph/rebuild",
        "/api/code-index/invalidate",
        "/api/code-index/prune",
    }
)
REFUSAL_ONLY_BLOCK = "matrix_post_refusal_only"
STATUS_METHOD = "GET"
STATUS_ROUTE = "/api/admin/status"
# BM25 startup behaviour -> (case name, the verification's healthy value).
BM25_CASES: dict[str, tuple[str, bool]] = {
    "healthy": ("code_index_bm25_startup_healthy", True),
    "degraded": ("code_index_bm25_startup_degraded", False),
}
# A damaged index needs corruption that pre-start state may not produce: a case or an index entry.
BM25_REPAIRED_CASE = "code_index_bm25_startup_repaired"
BM25_REPAIRED_ITEM = "code_index BM25 startup repair of a damaged index"
# The family pin module, whose CANNOT_RECORD lists {item, reason, owner} for what it cannot record.
PIN_MODULE = f"{pilot_family.PIN_PACKAGE}.{PIN[0]}"


def _rows() -> list[tuple[str, str]]:
    """The code-index HTTP ledger rows as (method, route), in ledger order."""
    rows: list[tuple[str, str]] = []
    for key in pilot_family.ledger_keys():
        match = _ROUTE_KEY.match(key)
        if match:
            rows.append((match.group(1), match.group(2)))
    assert len(rows) == ROUTE_ROW_COUNT, f"the ledger holds {len(rows)} code-index HTTP rows"
    return rows


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _by_name(cases: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in cases}


def _route_shape(route: str) -> str:
    return _ROUTE_PARAMETER.sub("*", route)


def _policy_blocks(policy: Mapping[str, Any], method: str, route: str) -> set[str]:
    """The send-policy blocks that list ``method`` ``route`` (parameters compared as ``*``)."""
    shape = _route_shape(route)
    return {
        str(block)
        for block, pairs in (policy.get("routes") or {}).items()
        for pair in pairs
        if pair.get("method") == method and _route_shape(str(pair.get("route"))) == shape
    }


def _refusal_only(policy: Mapping[str, Any], method: str, route: str) -> bool:
    return REFUSAL_ONLY_BLOCK in _policy_blocks(policy, method, route)


def _success_item(method: str, route: str) -> str:
    return f"HTTP {method} {route} success"


def _family_cannot_record() -> dict[str, Mapping[str, Any]]:
    """The family's cannot-record index by item, or empty while the pin module does not exist."""
    try:
        module = importlib.import_module(PIN_MODULE)
    except ModuleNotFoundError:
        return {}
    entries = getattr(module, "CANNOT_RECORD", ()) or ()
    return {str(entry.get("item")): entry for entry in entries if isinstance(entry, Mapping)}


def _front_door_http(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [
        case
        for case in cases
        if case.get("kind") == "http" and case.get("target", "front_door") != "backend"
    ]


def _body(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("body") if isinstance(response, Mapping) else None


def _verification(case: Mapping[str, Any]) -> Any:
    body = _body(case)
    postgres = body.get("postgres") if isinstance(body, Mapping) else None
    code_index = postgres.get("code_index") if isinstance(postgres, Mapping) else None
    return code_index.get("verification") if isinstance(code_index, Mapping) else None


def test_code_index_rows_are_listed_by_the_send_policy() -> None:
    _cases()
    policy = pilot_policy.load_policy()
    missing = [
        f"{method} {route}"
        for method, route in [*_rows(), (STATUS_METHOD, STATUS_ROUTE)]
        if not _policy_blocks(policy, method, route)
    ]
    assert not missing, f"code-index rows the send policy does not list: {missing}"


def test_refusal_only_code_index_rows_index_their_success_as_cannot_record() -> None:
    _cases()
    policy = pilot_policy.load_policy()
    entries = _family_cannot_record()
    problems: list[str] = []
    for method, route in _rows():
        if not _refusal_only(policy, method, route):
            continue
        entry = entries.get(_success_item(method, route))
        if entry is None:
            problems.append(f"{method} {route}: no cannot-record entry")
        elif not (entry.get("reason") and entry.get("owner")):
            problems.append(f"{method} {route}: no reason or owner")
    assert not problems, f"refusal-only code-index rows with no indexed success: {problems}"


def test_code_index_family_declared_with_the_code_index_engine() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), f"{FAMILY} is not a shared family"
    engines = pilot_family.startup(FAMILY).get(ENGINES_KEY) or {}
    assert engines.get("code_index") is True, f"the {FAMILY} startup leaves the code index off"
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_every_code_index_route_has_its_success_and_failure_cases() -> None:
    cases = _front_door_http(_cases())
    policy = pilot_policy.load_policy()
    missing: list[str] = []
    for method, route in _rows():
        key = f"HTTP {method} {route}"
        outcomes = {pilot_family.succeeded(c) for c in cases if c.get("ledger_key") == key}
        owed = {False} if _refusal_only(policy, method, route) else {True, False}
        if outcomes != owed:
            missing.append(f"{key}: outcomes {sorted(outcomes)}, owed {sorted(owed)}")
    assert not missing, f"code-index routes without their success and failure cases: {missing}"


def test_code_index_mutation_successes_run_on_their_own_index() -> None:
    cases = _front_door_http(_cases())
    policy = pilot_policy.load_policy()
    owed = {route for route in MUTATING_ROUTES if not _refusal_only(policy, "POST", route)}
    mutations = [
        case
        for case in cases
        if pilot_family.succeeded(case)
        and any(case.get("ledger_key") == f"HTTP POST {route}" for route in sorted(MUTATING_ROUTES))
    ]
    routes = {str(case["ledger_key"]).split(" ", 2)[2] for case in mutations}
    assert routes == owed, f"mutating routes with a success case: {sorted(routes)}"
    shared = [
        str(case["name"])
        for case in mutations
        if case.get("daemon") != "own" and "group" not in case
    ]
    assert not shared, f"mutation successes on the family's shared index: {shared}"
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"{FAMILY} cases touching global state: {problems}"


def test_bm25_startup_cases_record_the_status_verification() -> None:
    cases = _by_name(_cases())
    groups = pilot_family.groups(FAMILY)
    problems: list[str] = []
    for behaviour, (name, healthy) in BM25_CASES.items():
        case = cases.get(name)
        if case is None:
            problems.append(f"{behaviour}: {name} absent")
            continue
        request = case.get("request") or {}
        if (request.get("method"), request.get("path")) != (STATUS_METHOD, STATUS_ROUTE):
            problems.append(f"{behaviour}: not a {STATUS_METHOD} {STATUS_ROUTE} case")
        if pilot_family.http_status(case) != 200:
            problems.append(f"{behaviour}: status {pilot_family.http_status(case)}")
        verification = _verification(case)
        if not isinstance(verification, Mapping) or verification.get("healthy") is not healthy:
            problems.append(f"{behaviour}: verification {verification!r}")
        if not healthy:
            body = _body(case)
            if not isinstance(body, Mapping) or body.get("status") != "degraded":
                problems.append(f"{behaviour}: the daemon status is not degraded")
            group = case.get("group")
            if group is None or not (groups.get(str(group)) or {}).get("sql"):
                problems.append(f"{behaviour}: no named group with pre-start sql")
    assert not problems, f"BM25 startup cases missing or wrong: {problems}"


def test_bm25_repair_of_a_damaged_index_is_recorded_or_indexed() -> None:
    cases = _by_name(_cases())
    entry = _family_cannot_record().get(BM25_REPAIRED_ITEM)
    assert BM25_REPAIRED_CASE in cases or entry is not None, (
        "the BM25 repair of a damaged index has neither a case nor a cannot-record entry"
    )
    if entry is not None:
        assert entry.get("reason") and entry.get("owner"), f"{BM25_REPAIRED_ITEM}: no owner"


def test_code_index_family_records_no_cli_case() -> None:
    cli = [
        str(case["name"])
        for case in _cases()
        if case.get("kind") == "cli" or str(case.get("ledger_key", "")).startswith("CLI ")
    ]
    assert not cli, f"{FAMILY} records CLI cases: {cli}"


def test_code_index_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_code_index_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"{FAMILY} cases break the pilot lint: {problems}"


def test_code_index_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"


def test_code_index_files_hold_no_refused_shape_or_checkout_path() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))
    assert not hits, f"{FAMILY} files hold refused shapes: {hits}"
    checkout = str(pilot_family.REPO_ROOT)
    leaked = [
        str(case["name"])
        for case in cases
        if checkout in (text := json.dumps(case)) or "/.gobby/bin/" in text
    ]
    assert not leaked, f"{FAMILY} cases name the checkout or the managed bin dir: {leaked}"
