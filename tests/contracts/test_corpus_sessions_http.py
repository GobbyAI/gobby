"""The sessions HTTP corpus: route coverage, startup, debt, machine ownership and admission.

Every test reads the committed corpus. Each one first requires the family or its cases to exist,
so none passes on an absent corpus, and each required set is built from the route inventory (the
pilot's policy merged with ``family_policy/sessions_http.json``), never from the recorded cases,
so a test cannot pass on an empty subset. An item the daemon cannot reach is satisfied by a
``cannot_record`` row of the family file that names it, with its reason; the injected fault of a
row is named ``fault <METHOD> <route>``. Synthetic definitions only: the one bundled name the
startup may declare is ``default``.
"""

from __future__ import annotations

import copy
import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.utils.session_context import SESSION_SELECTOR_HEADERS
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_time_gate
from tests.contracts.admission_matrix import (
    OPERATOR_ONLY_EXTRA,
    SESSIONS_EXTRA,
    Cell,
    build_cells,
    policy_rows,
)

FAMILY = "sessions_http"
PREFIX = "/api/sessions"
FAMILY_FILE = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
PIN = (FAMILY, "SESSIONS_HTTP")
# The second time-gate tuple, holding this corpus's own replay targets.
TIME_TARGETS = "SESSIONS_AGENTS_TARGETS"
ADMISSION = f"{FAMILY}_admission_"
READ_METHODS = frozenset({"GET"})
STOP_ROUTE = "/api/sessions/{session_id}/stop"
STOP_TABLE = "session_stop_signals"
RUN_TABLE = "agent_runs"
TERMINAL_TABLE = "terminals"
# Every table whose name starts with this prefix belongs to terminal composition.
TERMINAL_TABLE_PREFIX = "terminal"
REACH_TABLES = (RUN_TABLE, TERMINAL_TABLE)
PREFLIGHT_CALLER = "cors_preflight"
PREFLIGHT_METHOD = "OPTIONS"
ALLOW_ORIGIN = "access-control-allow-origin"
# Each caller class and the credential kinds (the part before ``:``) a cell of it may send.
CALLER_CREDENTIALS: dict[str, frozenset[str]] = {
    "none": frozenset({"none"}),
    "api_key": frozenset({"api_key"}),
    "local_operator": frozenset({"operator"}),
    "cookie": frozenset({"cookie"}),
    "managed_cookie": frozenset({"browser"}),
    "agent_token": frozenset({"agent_run"}),
    "own_session_token": frozenset({"session"}),
    "machine_key_selector": frozenset({"operator", "machine"}),
    "api_key_selector": frozenset({"api_key"}),
    "break_glass_selector": frozenset({"break_glass"}),
    PREFLIGHT_CALLER: frozenset({"none"}),
}
# The operator-only extras share the ``invalid`` kind, so each is told apart by its whole label.
CALLER_LABELS: dict[str, str] = {
    "forged_identity": "invalid:front_door_forged",
    "wrong_break_glass": "invalid:break_glass_wrong",
}
# The caller classes that carry a session selector header.
SELECTOR_CALLERS = frozenset({"machine_key_selector", "api_key_selector", "break_glass_selector"})
# A cannot-record row names the injected fault of a row as ``fault <METHOD> <route>``.
FAULT_ITEM = "fault"
FAULT_PREFIX = f"{FAMILY}_fault_"
_HTTP_METHODS = frozenset({"GET", "POST", "PUT", "PATCH", "DELETE", PREFLIGHT_METHOD})
_VARIABLE = re.compile(r"\{[^{}/]+\}")

# Each sessions debt entry (its waiver id, hyphenated) on the row its case is sent to; the
# websocket stop request has no HTTP row.
DEBT_ROWS: dict[str, tuple[str, str] | None] = {
    "sessions.http-list.resumability-exact-page": ("GET", "/api/sessions"),
    "sessions.http-list.resumability-storage-errors": ("GET", "/api/sessions"),
    "sessions.http-stop-post.ref-resolution": ("POST", STOP_ROUTE),
    "sessions.http-stop-get.ref-resolution": ("GET", STOP_ROUTE),
    "sessions.http-stop-delete.ref-resolution": ("DELETE", STOP_ROUTE),
    "sessions.http-get.unified-time-bounds": ("GET", "/api/sessions/{session_id}"),
    "sessions.http-get.stats-storage-errors": ("GET", "/api/sessions/{session_id}"),
    "sessions.http-bulk-move.typed-row-errors": ("POST", "/api/sessions/bulk-move"),
    "sessions.http-update-status.invalid-transition": ("POST", "/api/sessions/update_status"),
    "sessions.http-generate-summary.remote-owner-served": (
        "POST",
        "/api/sessions/{session_id}/generate-summary",
    ),
    "sessions.http-messages.remote-owner-served": ("GET", "/api/sessions/{session_id}/messages"),
    "sessions.ws-stop-request.ref-resolution": None,
}
# The debt entries whose case sends a session another machine owns.
OWNERSHIP_ENTRIES = (
    "sessions.http-generate-summary.remote-owner-served",
    "sessions.http-messages.remote-owner-served",
)
OWNER_TEXT = "belongs to remote machine"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the sessions_http corpus has no recorded case"
    return cases


def _family_file() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(FAMILY_FILE.read_text())
    return document


def _effective() -> Mapping[str, Any]:
    policy = pilot_policy.load_policy()
    return pilot_policy.effective_policy(policy, pilot_policy.load_family_policies(policy=policy))


def _shape(method: str, route: str) -> str:
    return f"{method} {_VARIABLE.sub('*', route)}"


def _rows() -> list[tuple[str, str]]:
    rows = policy_rows(_effective(), PREFIX)
    assert rows, "the route inventory holds no sessions row"
    return rows


def _operator_only() -> list[tuple[str, str]]:
    pairs = _family_file()["routes"].get("operator_only", [])
    return [(str(pair["method"]), str(pair["route"])) for pair in pairs]


def _cells() -> list[Cell]:
    operator_only = _operator_only()
    ordinary = [row for row in _rows() if row not in operator_only]
    return [
        *build_cells(FAMILY, ordinary, extra=SESSIONS_EXTRA),
        *build_cells(FAMILY, operator_only, extra=(*SESSIONS_EXTRA, *OPERATOR_ONLY_EXTRA)),
    ]


def _case_shape(case: Mapping[str, Any]) -> str | None:
    key = case.get("ledger_key")
    return _key_shape(key) if isinstance(key, str) else None


def _front_door(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [case for case in cases if case.get("target", "front_door") != "backend"]


def _behaviour(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [case for case in _front_door(cases) if not str(case["name"]).startswith(ADMISSION)]


def _exempt_names() -> set[str]:
    """Every ledger key, debt entry or case name a cannot-record row of the family file names."""
    named: set[str] = set()
    for row in _family_file().get("cannot_record", []):
        named.add(str(row.get("item")))
        named.update(str(item) for item in row.get("rows", []) or [])
        named.update(str(item) for item in row.get("rest_cases", []) or [])
    return named


def _key_shape(name: str) -> str | None:
    """The row shape of an ``HTTP <METHOD> <route>`` ledger key or a ``<METHOD> <route>`` item.

    A cannot-record row names its route as ``<METHOD> <route>``, the form the pilot policy
    reads as a never-sent row; a recorded case's ledger key carries the ``HTTP`` prefix.
    """
    method, _, route = name.removeprefix("HTTP ").partition(" ")
    return _shape(method, route) if method in _HTTP_METHODS and route.startswith("/") else None


def _row_exempt(method: str, route: str, exempt: set[str]) -> bool:
    shape = _shape(method, route)
    return any(_key_shape(name) == shape for name in exempt)


def _missing_outcomes(rows: list[tuple[str, str]]) -> list[str]:
    cases = _behaviour(_cases())
    exempt = _exempt_names()
    missing: list[str] = []
    for method, route in rows:
        shape = _shape(method, route)
        outcomes = {pilot_family.succeeded(case) for case in cases if _case_shape(case) == shape}
        if {True, False} <= outcomes or _row_exempt(method, route, exempt):
            continue
        missing.append(f"{method} {route}")
    return missing


def _tagged(cases: list[dict[str, Any]], entry: str) -> list[dict[str, Any]]:
    return [case for case in cases if f"debt:{entry}" in (case.get("tags") or [])]


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def _body_text(case: Mapping[str, Any]) -> str:
    response = case.get("response")
    body = response.get("body") if isinstance(response, Mapping) else None
    return json.dumps(body)


def _delta_tables(case: Mapping[str, Any]) -> dict[str, Mapping[str, Any]]:
    return {
        str(entry.get("table")): entry
        for entry in case.get("db_delta", []) or []
        if isinstance(entry, Mapping)
    }


def test_sessions_http_family_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the sessions_http family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the sessions_http family is not shared"
    assert "definitions" in pilot_family.startup(FAMILY), (
        "the sessions_http startup declares nothing"
    )
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"sessions_http cases outside the family prefix: {wrong}"


def test_sessions_http_definitions_synthetic_and_inventory_holds(tmp_path: Path) -> None:
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert "default" in agents, f"the sessions_http startup declares agents {sorted(agents)}"
    foreign = [name for name in agents if name != "default" and not name.startswith("synthetic-")]
    assert not foreign, f"sessions_http startup agents that are not synthetic: {foreign}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    for kind in ("rules", "pipelines"):
        names = pilot_family.definition_names(entry, kind)
        wrong = sorted(name for name in names if not name.startswith("synthetic-"))
        assert not wrong, f"sessions_http startup {kind} that are not synthetic: {wrong}"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), (
        f"undeclared rows after the sessions_http startup: {check.undeclared}"
    )
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_every_sessions_read_row_has_success_and_refusal() -> None:
    _cases()
    reads = [row for row in _rows() if row[0] in READ_METHODS]
    assert reads, "the route inventory holds no sessions read row"
    missing = _missing_outcomes(reads)
    assert not missing, f"sessions read rows without a success and a refusal case: {missing}"


def test_every_sessions_write_row_has_success_and_refusal() -> None:
    _cases()
    writes = [row for row in _rows() if row[0] not in READ_METHODS]
    assert writes, "the route inventory holds no sessions write row"
    missing = _missing_outcomes(writes)
    assert not missing, f"sessions write rows without a success and a refusal case: {missing}"


def test_every_sessions_debt_entry_recorded_on_its_row() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for entry, row in DEBT_ROWS.items():
        tagged = _tagged(cases, entry)
        if not tagged:
            if entry not in exempt:
                missing.append(f"{entry}: no case")
            continue
        for case in tagged:
            if row is None:
                on_row = case.get("kind") == "ws"
            else:
                on_row = case.get("kind") == "http" and _case_shape(case) == _shape(*row)
            if not on_row:
                missing.append(f"{entry}: {case['name']} is sent to another surface")
    assert not missing, f"sessions debt entries without their recorded case: {missing}"


def test_sessions_debt_tags_name_known_entries() -> None:
    unknown = sorted(
        f"{case['name']}: {tag}"
        for case in _cases()
        for tag in case.get("tags") or []
        if str(tag).startswith("debt:") and str(tag).removeprefix("debt:") not in DEBT_ROWS
    )
    assert not unknown, f"sessions_http cases tagged with an unknown debt entry: {unknown}"


def test_remote_owner_cases_refused_past_the_session_lookup() -> None:
    cases = _cases()
    exempt = _exempt_names()
    wrong: list[str] = []
    for entry in OWNERSHIP_ENTRIES:
        tagged = _tagged(cases, entry)
        if not tagged and entry in exempt:
            continue
        if not tagged:
            wrong.append(f"{entry}: no case")
        for case in tagged:
            status = pilot_family.http_status(case)
            if pilot_family.succeeded(case) or status in (None, 404):
                wrong.append(f"{case['name']} answers {status}")
    assert not wrong, f"remote-owner cases that are served or never reach the owner: {wrong}"


def test_remote_owner_refusal_text_names_the_owning_machine() -> None:
    cases = _cases()
    exempt = _exempt_names()
    unrecorded = [e for e in OWNERSHIP_ENTRIES if not _tagged(cases, e) and e not in exempt]
    assert not unrecorded, f"remote-owner entries with no recorded case: {unrecorded}"
    refused = [
        case
        for entry in OWNERSHIP_ENTRIES
        for case in _tagged(cases, entry)
        if pilot_family.http_status(case) == 403
    ]
    bare = [str(case["name"]) for case in refused if OWNER_TEXT not in _body_text(case)]
    assert not bare, f"remote-owner refusals that do not name the owning machine: {bare}"


def test_messages_row_serves_a_locally_owned_session() -> None:
    cases = _behaviour(_cases())
    shape = _shape("GET", "/api/sessions/{session_id}/messages")
    served = [case for case in cases if _case_shape(case) == shape and pilot_family.succeeded(case)]
    assert served, "no messages case serves a session this machine owns"


def test_stop_signal_cases_record_the_signal_row() -> None:
    cases = _behaviour(_cases())
    shape = _shape("POST", STOP_ROUTE)
    signaled = [c for c in cases if _case_shape(c) == shape and pilot_family.succeeded(c)]
    assert signaled, "no stop request is recorded as signaled"
    bare = [
        str(case["name"])
        for case in signaled
        if not any(table == STOP_TABLE for table, _row in pilot_family.recorded_rows(case, "added"))
    ]
    assert not bare, f"signaled stop cases that record no stop signal row: {bare}"


def _lowered(headers: Any) -> dict[str, Any]:
    """A header mapping keyed by lower-case name; anything else reads as no headers."""
    if not isinstance(headers, Mapping):
        return {}
    return {str(name).lower(): value for name, value in headers.items()}


def _request(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    return request if isinstance(request, Mapping) else {}


def _preflight_mismatch(case: Mapping[str, Any], cell: Cell) -> list[str]:
    """How a preflight cell's case misses its row or the credentialed CORS shape.

    The preflights of one route share its ``HTTP OPTIONS <route>`` ledger key, so only the
    request's ``Access-Control-Request-Method`` tells the row's method apart. A credentialed
    preflight also sends an ``Origin``, asks the recorder for the CORS headers and records the
    answer allowing that origin.
    """
    wrong: list[str] = []
    if _case_shape(case) != _shape(PREFLIGHT_METHOD, cell.route):
        wrong.append(f"{cell.case_name} is not keyed as the row's preflight")
    request = _request(case)
    if request.get("method") != PREFLIGHT_METHOD:
        wrong.append(f"{cell.case_name} sends {request.get('method')!r}, not a preflight")
    sent = _lowered(request.get("headers"))
    asked = sent.get("access-control-request-method")
    if asked != cell.method:
        wrong.append(f"{cell.case_name} asks for {asked!r}, not the row's {cell.method}")
    origin = sent.get("origin")
    if not origin:
        wrong.append(f"{cell.case_name} sends no Origin")
    if case.get("cors_headers") is not True:
        wrong.append(f"{cell.case_name} does not record the CORS headers")
    response = case.get("response")
    answered = _lowered(response.get("headers") if isinstance(response, Mapping) else None)
    if not origin or answered.get(ALLOW_ORIGIN) != origin:
        wrong.append(f"{cell.case_name} records no answer allowing its Origin")
    return wrong


def _sends_selector(case: Mapping[str, Any]) -> bool:
    sent = _lowered(_request(case).get("headers"))
    return any(header.lower() in sent for header in SESSION_SELECTOR_HEADERS)


def _credential_mismatch(case: Mapping[str, Any], cell: Cell) -> list[str]:
    """How a cell's case misses its caller class: the credential and the selector header."""
    wrong: list[str] = []
    credential = str(case.get("credential", "none"))
    label = CALLER_LABELS.get(cell.caller)
    if label is not None:
        if credential != label:
            wrong.append(f"{cell.case_name} sends {credential!r}, not {label!r}")
    elif credential.partition(":")[0] not in CALLER_CREDENTIALS[cell.caller]:
        wrong.append(f"{cell.case_name} sends a {credential!r} credential, not a {cell.caller} one")
    if _sends_selector(case) != (cell.caller in SELECTOR_CALLERS):
        wrong.append(f"{cell.case_name} does not match its caller's session selector header")
    return wrong


def _cell_mismatch(case: Mapping[str, Any], cell: Cell) -> list[str]:
    """How a recorded cell's case misses its row, its caller's credential or its CORS shape."""
    wrong = _credential_mismatch(case, cell)
    if cell.caller == PREFLIGHT_CALLER:
        wrong.extend(_preflight_mismatch(case, cell))
    elif _case_shape(case) != _shape(cell.method, cell.route):
        wrong.append(f"{cell.case_name} is sent to another row")
    return wrong


def test_every_sessions_admission_cell_recorded() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    exempt = _exempt_names()
    cells = _cells()
    missing: list[str] = []
    for cell in cells:
        case = by_name.get(cell.case_name)
        if case is None:
            if cell.case_name not in exempt:
                missing.append(cell.case_name)
            continue
        missing.extend(_cell_mismatch(case, cell))
    assert not missing, f"{len(missing)} of {len(cells)} sessions admission cells: {missing}"


def _recorded_cell(caller: str) -> tuple[dict[str, Any], Cell]:
    """A copy of the first recorded cell of this caller class, and its cell."""
    by_name = {str(case["name"]): case for case in _cases()}
    for cell in _cells():
        if cell.caller == caller and cell.case_name in by_name:
            return copy.deepcopy(by_name[cell.case_name]), cell
    raise AssertionError(f"no {caller} cell is recorded")


def test_cell_matcher_flags_a_preflight_without_the_cors_shape() -> None:
    case, cell = _recorded_cell(PREFLIGHT_CALLER)
    assert _cell_mismatch(case, cell) == [], f"{cell.case_name} is flagged as recorded"
    bare = copy.deepcopy(case)
    bare["request"]["headers"] = {
        name: value for name, value in bare["request"]["headers"].items() if name != "Origin"
    }
    unasked = {**copy.deepcopy(case), "cors_headers": False}
    other = copy.deepcopy(case)
    other["response"]["headers"][ALLOW_ORIGIN] = "http://synthetic.invalid"
    for variant, expected in (
        (bare, "sends no Origin"),
        (unasked, "does not record the CORS headers"),
        (other, "records no answer allowing its Origin"),
    ):
        found = _cell_mismatch(variant, cell)
        assert any(expected in item for item in found), f"{expected!r} not flagged: {found}"


def test_cell_matcher_flags_a_case_sent_with_another_callers_credential() -> None:
    case, cell = _recorded_cell("wrong_break_glass")
    assert _cell_mismatch(case, cell) == [], f"{cell.case_name} is flagged as recorded"
    unauthenticated = {**copy.deepcopy(case), "credential": "none"}
    forged = {**copy.deepcopy(case), "credential": CALLER_LABELS["forged_identity"]}
    for variant in (unauthenticated, forged):
        found = _cell_mismatch(variant, cell)
        assert any("sends" in item for item in found), f"a wrong credential passes: {found}"
    selector_case, selector_cell = _recorded_cell("machine_key_selector")
    selector_case["request"]["headers"] = {}
    found = _cell_mismatch(selector_case, selector_cell)
    assert any("selector header" in item for item in found), f"a bare selector passes: {found}"


def test_every_sessions_row_fault_recorded_or_named() -> None:
    cases = _cases()
    named = {
        _key_shape(name.removeprefix(f"{FAULT_ITEM} "))
        for name in _exempt_names()
        if name.startswith(f"{FAULT_ITEM} ")
    }
    missing: list[str] = []
    for method, route in _rows():
        shape = _shape(method, route)
        faults = [
            case
            for case in cases
            if str(case["name"]).startswith(FAULT_PREFIX) and _case_shape(case) == shape
        ]
        if not faults and shape not in named:
            missing.append(f"{method} {route}")
    assert not missing, f"sessions rows without an injected fault case or its row: {missing}"


def test_sessions_admission_cases_are_cells_of_the_inventory() -> None:
    names = {cell.case_name for cell in _cells()}
    stray = sorted(
        str(case["name"])
        for case in _cases()
        if str(case["name"]).startswith(ADMISSION) and str(case["name"]) not in names
    )
    assert not stray, f"sessions admission cases outside the inventory's cells: {stray}"


def test_write_cells_reach_no_run_or_terminal() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    recorded = [
        by_name[cell.case_name]
        for cell in _cells()
        if cell.method not in READ_METHODS and cell.case_name in by_name
    ]
    assert any(pilot_family.succeeded(case) for case in recorded), (
        "no admitted write cell of the sessions matrix is recorded"
    )
    wrong: list[str] = []
    for case in recorded:
        tables = _delta_tables(case)
        wrong.extend(
            f"{case['name']}: no {table} delta is compared"
            for table in REACH_TABLES
            if table not in tables
        )
        touched = {
            table
            for part in ("added", "removed", "changed")
            for table, _row in pilot_family.recorded_rows(case, part)
        }
        reached = sorted(
            t for t in touched if t == RUN_TABLE or t.startswith(TERMINAL_TABLE_PREFIX)
        )
        if reached:
            wrong.append(f"{case['name']}: records rows in {reached}")
    assert not wrong, f"sessions write cells that reach a run or a terminal: {wrong}"


def test_sessions_http_replay_target_in_the_time_gate() -> None:
    _cases()
    targets = tuple(getattr(pilot_time_gate, TIME_TARGETS, ()))
    assert FAMILY in targets, "the sessions_http replay target is not in the time gate"
    assert FAMILY not in pilot_time_gate.TARGETS, "the sessions_http target is in the pilot sum"


def test_sessions_http_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the sessions_http pin module is absent"
    assert sorted(pinned) == sorted(files), "the sessions_http pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "sessions_http is not in the full pin"


def test_sessions_http_cases_pass_pilot_lint_and_send_policy() -> None:
    policy = _effective()
    problems: dict[str, list[str]] = {}
    for case in _cases():
        name = str(case["name"])
        found = pilot_scan.lint_pilot_case(case, policy=policy)
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        request = case.get("request")
        if isinstance(request, Mapping) and case.get("kind") == "http":
            steps.append(request)
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                found.append(f"{step.get('method')} {step.get('path')} is not inventoried")
        if found:
            problems[name] = found
    assert not problems, f"sessions_http cases the pilot lint or send policy refuses: {problems}"


def test_sessions_http_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"sessions_http files name bundled definitions: {findings}"


def test_sessions_http_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"sessions_http cases touching global state: {problems}"


def test_sentinel_sessions_http_family_holds_no_server_minted_value() -> None:
    hits = pilot_scan.scan_dirs(pilot_family.family_files(_cases(), (FAMILY,)))
    assert not hits, f"sessions_http files hold refused shapes: {hits}"
