"""The code-index corpus: the 10 /api/code-index routes and the BM25 startup cases.

Every test reads the committed corpus, the send policy and the family's policy file. The send
policy test first requires the family file; every other test first requires the family, its rows
or its cases to exist, so none passes on an absent corpus. The routes are the ledger's HTTP keys
under /api/code-index/; each has a success case and a failure case recorded on the run's own gcode
index, the POST rows included: the pilot keeps those refusal-only or never sent, so the family's
policy file admits their successes for this family's cases. One success is still owed: the global
prune's success opens a maintenance launch, which mints a maintenance database role, and only the
pilot policy names the cases allowed to mint one, so that success follows once a family policy
file can name them. Until then its route records the failure alone, and no row may close it.
The GET rows and the daemon status route sit in the family file's own routes blocks, and the
effective send policy must hold them.
The BM25 startup cases read the startup verification from the daemon status route: intact
indexes verify healthy; a verifier the pre-start state makes fail leaves the code-index BM25
service degraded (the front door refuses a schema whose BM25 index is missing); and indexes the
pre-start state makes read as damaged, with a corruption SQLSTATE, are rebuilt by the startup
repair and then verify healthy. Cannot-record rows come from the family's policy file, and none
may close a route's success or failure or a BM25 startup case. The operator CLI rows are recorded
by the CLI family, so this family holds no CLI case.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import httpx

from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts.recorder_v3_stores import ENGINES_KEY

FAMILY = "code_index"
PIN = ("code_index", "CODE_INDEX")
FAMILY_POLICY = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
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
# Routes whose success is owed by a later commit: the global prune's success mints a maintenance
# database role, and a family policy file cannot yet name the cases allowed to mint one. Each
# records its failure alone until then; the later commit removes the route from this set.
OWED_SUCCESS_ROUTES = frozenset({"/api/code-index/prune"})
STATUS_METHOD = "GET"
STATUS_ROUTE = "/api/admin/status"
# One path segment per route parameter, so a probe matches a family route row segment for segment.
# The file route is recorded and probed on a one-segment file path: a multi-segment file path
# depends on the pilot's route segment grammar, whose placeholder matches one segment.
PROBE_VALUE = "main.py"
PROBE_ORIGIN = "http://127.0.0.1:60999"
# BM25 startup behaviour -> (case name, the verification's healthy value). Every case but the
# healthy one starts from pre-start state that a named group's sql writes.
BM25_CASES: dict[str, tuple[str, bool]] = {
    "healthy": ("code_index_bm25_startup_healthy", True),
    "degraded": ("code_index_bm25_startup_degraded", False),
    "repaired": ("code_index_bm25_startup_repaired", True),
}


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


def _family_document() -> Mapping[str, Any]:
    assert FAMILY_POLICY.is_file(), f"{FAMILY_POLICY.name} does not exist"
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    assert isinstance(document, Mapping), f"{FAMILY_POLICY.name} is not a JSON object"
    return document


def _family_rows() -> list[Any]:
    """The family file's cannot-record rows as written, or none while the file does not exist."""
    if not FAMILY_POLICY.is_file():
        return []
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    rows = document.get("cannot_record", []) if isinstance(document, Mapping) else []
    return rows if isinstance(rows, list) else [rows]


def _block_shapes(blocks: Any) -> set[tuple[str, str]]:
    """The (method, route shape) pairs a routes section lists."""
    if not isinstance(blocks, Mapping):
        return set()
    return {
        (str(pair.get("method")), _route_shape(str(pair.get("route"))))
        for pairs in blocks.values()
        if isinstance(pairs, list)
        for pair in pairs
        if isinstance(pair, Mapping)
    }


def _send_refusal(method: str, route: str, run_root: Path) -> str | None:
    """Why the send policy refuses an uncredentialed probe of ``method`` ``route`` for a case of
    this family, or None."""
    path = _ROUTE_PARAMETER.sub(PROBE_VALUE, route)
    request = httpx.Request(method, f"{PROBE_ORIGIN}{path}")
    case = {"name": f"{FAMILY}_policy_probe", "family": FAMILY, "credential": "none"}
    try:
        pilot_policy.check_send(request, case=case, run_root=run_root, origin=PROBE_ORIGIN)
    except pilot_policy.SendRefusedError as error:
        return str(error)
    return None


def _outcome_items(method: str, route: str) -> tuple[str, str]:
    return f"HTTP {method} {route} success", f"HTTP {method} {route} failure"


def _must_record() -> frozenset[str]:
    """What seeded state on the run's own index reaches, so only a recorded case covers it."""
    items = {item for method, route in _rows() for item in _outcome_items(method, route)}
    items.update(f"code_index BM25 startup {behaviour}" for behaviour in BM25_CASES)
    return frozenset(items)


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


def test_code_index_rows_are_held_by_the_effective_send_policy(tmp_path: Path) -> None:
    rows = _rows()
    document = _family_document()
    assert document.get("family") == FAMILY, f"{FAMILY_POLICY.name} names another family"
    families = pilot_policy.load_family_policies()
    assert FAMILY in families, f"the family policy loader does not read {FAMILY_POLICY.name}"
    reads = [(method, route) for method, route in rows if method == "GET"]
    reads.append((STATUS_METHOD, STATUS_ROUTE))
    family_shapes = _block_shapes(document.get("routes"))
    unlisted = [
        f"{method} {route}"
        for method, route in reads
        if (method, _route_shape(route)) not in family_shapes
    ]
    assert not unlisted, f"{FAMILY_POLICY.name} routes miss {unlisted}"
    refused = {
        f"{method} {route}": why
        for method, route in reads
        if (why := _send_refusal(method, route, tmp_path))
    }
    assert not refused, f"the effective send policy refuses the code-index reads: {refused}"
    admits = {str(entry) for entry in document.get("admits", [])}
    unadmitted = [
        f"{method} {route}"
        for method, route in rows
        if method == "POST" and f"{method} {route}" not in admits
    ]
    assert not unadmitted, f"{FAMILY_POLICY.name} does not admit the successes of {unadmitted}"


def test_family_cannot_record_rows_close_no_code_index_route_or_startup_case() -> None:
    _cases()
    must_record = _must_record()
    problems: list[str] = []
    for row in _family_rows():
        if not isinstance(row, Mapping):
            problems.append(f"{row!r}: not a row")
            continue
        blank = [
            key
            for key in ("item", "reason", "owner")
            if not isinstance(row.get(key), str) or not row[key].strip()
        ]
        if blank:
            problems.append(f"{row.get('item')!r}: the row needs {blank}")
        elif row["item"] in must_record or "/api/code-index/" in row["item"]:
            problems.append(f"{row['item']}: a code-index route or startup case has a row")
    assert not problems, (
        f"{FAMILY_POLICY.name} cannot-record rows that close owed cases: {problems}"
    )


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
    missing: list[str] = []
    for method, route in _rows():
        key = f"HTTP {method} {route}"
        outcomes = {pilot_family.succeeded(c) for c in cases if c.get("ledger_key") == key}
        # An owed success is not covered yet, so its route holds exactly its failure.
        expected = {False} if route in OWED_SUCCESS_ROUTES else {True, False}
        if outcomes != expected:
            missing.append(f"{key}: outcomes {sorted(outcomes)}, expected {sorted(expected)}")
    assert not missing, f"code-index routes without their success and failure cases: {missing}"


def test_code_index_mutation_successes_run_on_their_own_index() -> None:
    cases = _front_door_http(_cases())
    mutations = [
        case
        for case in cases
        if pilot_family.succeeded(case)
        and any(case.get("ledger_key") == f"HTTP POST {route}" for route in sorted(MUTATING_ROUTES))
    ]
    routes = {str(case["ledger_key"]).split(" ", 2)[2] for case in mutations}
    assert routes == MUTATING_ROUTES - OWED_SUCCESS_ROUTES, (
        f"mutating routes with a success case: {sorted(routes)}"
    )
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
        if behaviour == "healthy":
            if group is not None:
                problems.append(f"{behaviour}: runs in group {group!r}, not on intact indexes")
        elif group is None or not (groups.get(str(group)) or {}).get("sql"):
            problems.append(f"{behaviour}: no named group with pre-start sql")
    assert not problems, f"BM25 startup cases missing or wrong: {problems}"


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
