"""The agents HTTP corpus: the agents and attention routes, their refusals and admission.

Every test reads the committed corpus. Each one first requires the family's cases to exist, so
none passes on an absent corpus, and each required set is built from the route blocks of
``family_policy/agents_http.json`` or from a table in this file, never from the recorded cases,
so a test cannot pass on an empty subset. The rows are read from the family file alone: the
agent definition rows under the same path prefix belong to another corpus. An item the daemon
cannot reach is satisfied only by a ``cannot_record`` row of the family file that names it, in
``item`` or in ``rows``:

- a whole row, never sent, as ``<METHOD> <route>``;
- one half of a row as ``success <METHOD> <route>`` or ``refusal <METHOD> <route>``, since a
  daemon case cannot launch, signal or write to a terminal, so spawn, cancel and respond can
  record their refusals but not their success;
- a route refusal of the tables below as ``<METHOD> <route> <code>``;
- an admission cell as its case name.

A free-text row that names none of these satisfies nothing. Synthetic definitions only: the one
bundled name the startup may declare is ``default``.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.utils.session_context import SESSION_SELECTOR_HEADERS
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_time_gate
from tests.contracts.admission_matrix import Cell, build_cells, policy_rows

FAMILY = "agents_http"
AGENTS_PREFIX = "/api/agents"
ATTENTION_PREFIX = "/api/attention"
FAMILY_FILE = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
PIN = (FAMILY, "AGENTS_HTTP")
# The second time-gate tuple, holding this corpus's own replay targets.
TIME_TARGETS = "SESSIONS_AGENTS_TARGETS"
ADMISSION = f"{FAMILY}_admission_"
READ_METHODS = frozenset({"GET"})
SUCCESS = "success"
REFUSAL = "refusal"
SPAWN_ROUTES = frozenset(
    {"/api/agents/spawn", "/api/agents/spawn/batch", "/api/agents/spawn/prompt-preview"}
)
CANCEL = ("POST", "/api/agents/runs/{run_id}/cancel")
SEEN = ("POST", "/api/attention/{entry_id}/seen")
RESPOND = ("POST", "/api/attention/{entry_id}/respond")
RUN_TABLE = "agent_runs"
TERMINAL_TABLE = "terminals"
# Every table whose name starts with this prefix belongs to terminal composition.
TERMINAL_TABLE_PREFIX = "terminal"
REACH_TABLES = (RUN_TABLE, TERMINAL_TABLE)
_HTTP_METHODS = frozenset({"GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"})
_VARIABLE = re.compile(r"\{[^{}/]+\}")

# The cancel refusals, each a status and a text its body carries (None: the status alone), for an
# unknown run, a run another machine owns and a run that is no longer active.
CANCEL_REFUSALS: dict[str, str | None] = {
    "404": "not found",
    "403": None,
    "400": "is not active",
}
# The attention refusals each row returns before any pane is written, by the body's code.
ATTENTION_REFUSALS: dict[tuple[str, str], tuple[str, ...]] = {
    SEEN: ("attention_not_found", "stale_episode"),
    RESPOND: (
        "attention_not_found",
        "stale_episode",
        "not_actionable",
        "invalid_option",
        "injection_failed",
    ),
}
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
}
# The caller classes that carry a session selector header, which every route refuses with this
# code unless the credential is bound to that session.
SELECTOR_CALLERS = frozenset({"machine_key_selector", "api_key_selector", "break_glass_selector"})
BOUND_CODE = "session_requires_bound_credential"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the agents_http corpus has no recorded case"
    return cases


def _family_file() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(FAMILY_FILE.read_text())
    return document


def _effective() -> Mapping[str, Any]:
    policy = pilot_policy.load_policy()
    return pilot_policy.effective_policy(policy, pilot_policy.load_family_policies(policy=policy))


def _shape(method: str, route: str) -> str:
    return f"{method} {_VARIABLE.sub('*', route)}"


def _rows(prefix: str) -> list[tuple[str, str]]:
    rows = policy_rows(_family_file(), prefix)
    assert rows, f"the agents_http family file holds no {prefix} row"
    return rows


def _cells() -> list[Cell]:
    return build_cells(FAMILY, [*_rows(AGENTS_PREFIX), *_rows(ATTENTION_PREFIX)])


def _key_shape(name: str) -> str | None:
    """The row shape of an ``HTTP <METHOD> <route>`` ledger key or a ``<METHOD> <route>`` item."""
    method, _, route = name.removeprefix("HTTP ").partition(" ")
    if method not in _HTTP_METHODS or not route.startswith("/") or " " in route:
        return None
    return _shape(method, route)


def _case_shape(case: Mapping[str, Any]) -> str | None:
    key = case.get("ledger_key")
    return _key_shape(key) if isinstance(key, str) else None


def _behaviour(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    front_door = [case for case in cases if case.get("target", "front_door") != "backend"]
    return [case for case in front_door if not str(case["name"]).startswith(ADMISSION)]


def _exempt_names() -> set[str]:
    """Every row, half row, refusal or case name a cannot-record row of the family file names."""
    named: set[str] = set()
    for row in _family_file().get("cannot_record", []):
        named.add(str(row.get("item")))
        named.update(str(item) for item in row.get("rows", []) or [])
    return named


def _half_exempt(half: str, method: str, route: str, exempt: set[str]) -> bool:
    """Whether the row, or the named half of it, is satisfied by a cannot-record row."""
    shape = _shape(method, route)
    for name in exempt:
        prefix, _, rest = name.partition(" ")
        if _key_shape(name) == shape or (prefix == half and _key_shape(rest) == shape):
            return True
    return False


def _missing_outcomes(rows: list[tuple[str, str]]) -> list[str]:
    cases = _behaviour(_cases())
    exempt = _exempt_names()
    missing: list[str] = []
    for method, route in rows:
        shape = _shape(method, route)
        outcomes = {pilot_family.succeeded(case) for case in cases if _case_shape(case) == shape}
        if True not in outcomes and not _half_exempt(SUCCESS, method, route, exempt):
            missing.append(f"{method} {route}: no success")
        if False not in outcomes and not _half_exempt(REFUSAL, method, route, exempt):
            missing.append(f"{method} {route}: no refusal")
    return missing


def _body(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("body") if isinstance(response, Mapping) else None


def _codes(case: Mapping[str, Any]) -> set[str]:
    """The error codes a case's body carries, at its top level or under ``detail``."""
    body = _body(case)
    found: set[str] = set()
    for part in (body, body.get("detail") if isinstance(body, Mapping) else None):
        if isinstance(part, Mapping) and isinstance(part.get("code"), str):
            found.add(str(part["code"]))
    return found


def _row_cases(cases: list[dict[str, Any]], row: tuple[str, str]) -> list[dict[str, Any]]:
    shape = _shape(*row)
    return [case for case in cases if _case_shape(case) == shape]


def _delta_tables(case: Mapping[str, Any]) -> dict[str, Mapping[str, Any]]:
    return {
        str(entry.get("table")): entry
        for entry in case.get("db_delta", []) or []
        if isinstance(entry, Mapping)
    }


def _reach_problems(case: Mapping[str, Any]) -> list[str]:
    """How a case misses the run and terminal checks: an uncompared table or a recorded row."""
    tables = _delta_tables(case)
    wrong = [
        f"{case['name']}: no {table} delta is compared"
        for table in REACH_TABLES
        if table not in tables
    ]
    touched = {
        table
        for part in ("added", "removed", "changed")
        for table, _row in pilot_family.recorded_rows(case, part)
    }
    reached = sorted(t for t in touched if t == RUN_TABLE or t.startswith(TERMINAL_TABLE_PREFIX))
    if reached:
        wrong.append(f"{case['name']}: records rows in {reached}")
    return wrong


def _request(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    return request if isinstance(request, Mapping) else {}


def _sends_selector(case: Mapping[str, Any]) -> bool:
    headers = _request(case).get("headers")
    sent = {str(name).lower() for name in (headers if isinstance(headers, Mapping) else ())}
    return any(header.lower() in sent for header in SESSION_SELECTOR_HEADERS)


def _credential_mismatch(case: Mapping[str, Any], cell: Cell) -> list[str]:
    """How a cell's case misses its caller class: the credential kind and the selector header."""
    wrong: list[str] = []
    kind = str(case.get("credential", "none")).partition(":")[0]
    if kind not in CALLER_CREDENTIALS[cell.caller]:
        wrong.append(f"{cell.case_name} sends a {kind!r} credential, not a {cell.caller} one")
    if _sends_selector(case) != (cell.caller in SELECTOR_CALLERS):
        wrong.append(f"{cell.case_name} does not match its caller's session selector header")
    return wrong


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def test_agents_http_family_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the agents_http family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the agents_http family is not shared"
    assert "definitions" in pilot_family.startup(FAMILY), "the agents_http startup declares nothing"
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"agents_http cases outside the family prefix: {wrong}"


def test_agents_http_definitions_synthetic_and_inventory_holds(tmp_path: Path) -> None:
    _cases()
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert "default" in agents, f"the agents_http startup declares agents {sorted(agents)}"
    foreign = [name for name in agents if name != "default" and not name.startswith("synthetic-")]
    assert not foreign, f"agents_http startup agents that are not synthetic: {foreign}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    for kind in ("rules", "pipelines"):
        names = pilot_family.definition_names(entry, kind)
        wrong = sorted(name for name in names if not name.startswith("synthetic-"))
        assert not wrong, f"agents_http startup {kind} that are not synthetic: {wrong}"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), (
        f"undeclared rows after the agents_http startup: {check.undeclared}"
    )
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_every_agents_row_has_success_and_refusal() -> None:
    _cases()
    missing = _missing_outcomes(_rows(AGENTS_PREFIX))
    assert not missing, f"agents rows without a success and a refusal case: {missing}"


def test_every_attention_row_has_success_and_refusal() -> None:
    _cases()
    missing = _missing_outcomes(_rows(ATTENTION_PREFIX))
    assert not missing, f"attention rows without a success and a refusal case: {missing}"


def test_cancel_refusals_cover_unknown_foreign_and_inactive_runs() -> None:
    cases = _row_cases(_behaviour(_cases()), CANCEL)
    exempt = _exempt_names()
    missing: list[str] = []
    for status, text in CANCEL_REFUSALS.items():
        if f"{CANCEL[0]} {CANCEL[1]} {status}" in exempt:
            continue
        answered = [
            case
            for case in cases
            if str(pilot_family.http_status(case)) == status
            and (text is None or text in json.dumps(_body(case)))
        ]
        if not answered:
            missing.append(f"{status} {text or ''}".strip())
    assert not missing, f"cancel refusals with no recorded case: {missing}"


def test_attention_refusal_codes_recorded() -> None:
    cases = _behaviour(_cases())
    exempt = _exempt_names()
    missing: list[str] = []
    for row, codes in ATTENTION_REFUSALS.items():
        on_row = _row_cases(cases, row)
        for code in codes:
            if f"{row[0]} {row[1]} {code}" in exempt:
                continue
            if not any(code in _codes(case) for case in on_row):
                missing.append(f"{row[0]} {row[1]} {code}")
    assert not missing, f"attention refusals with no recorded case: {missing}"


def test_spawn_cases_start_no_run_or_terminal() -> None:
    spawned = [
        case
        for case in _behaviour(_cases())
        if any(_case_shape(case) == _shape("POST", route) for route in SPAWN_ROUTES)
    ]
    assert spawned, "no spawn case is recorded"
    wrong = [problem for case in spawned for problem in _reach_problems(case)]
    assert not wrong, f"spawn cases that reach a run or a terminal: {wrong}"


def test_every_agents_admission_cell_recorded() -> None:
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
        if _case_shape(case) != _shape(cell.method, cell.route):
            missing.append(f"{cell.case_name} is sent to another row")
        missing.extend(_credential_mismatch(case, cell))
    assert not missing, f"{len(missing)} of {len(cells)} agents admission cells: {missing}"


def test_agents_admission_cases_are_cells_of_the_inventory() -> None:
    names = {cell.case_name for cell in _cells()}
    stray = sorted(
        str(case["name"])
        for case in _cases()
        if str(case["name"]).startswith(ADMISSION) and str(case["name"]) not in names
    )
    assert not stray, f"agents admission cases outside the inventory's cells: {stray}"


def test_selector_cells_refused_as_unbound_credentials() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    recorded = [
        by_name[cell.case_name]
        for cell in _cells()
        if cell.caller in SELECTOR_CALLERS and cell.case_name in by_name
    ]
    assert recorded, "no session selector cell of the agents matrix is recorded"
    wrong = [
        f"{case['name']} answers {pilot_family.http_status(case)} {sorted(_codes(case))}"
        for case in recorded
        if pilot_family.http_status(case) != 403 or BOUND_CODE not in _codes(case)
    ]
    assert not wrong, f"selector cells not refused as unbound credentials: {wrong}"


def test_write_cells_reach_no_run_or_terminal() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    recorded = [
        by_name[cell.case_name]
        for cell in _cells()
        if cell.method not in READ_METHODS and cell.case_name in by_name
    ]
    assert any(pilot_family.succeeded(case) for case in recorded), (
        "no admitted write cell of the agents matrix is recorded"
    )
    wrong = [problem for case in recorded for problem in _reach_problems(case)]
    assert not wrong, f"agents write cells that reach a run or a terminal: {wrong}"


def test_agents_http_replay_target_in_the_time_gate() -> None:
    _cases()
    targets = tuple(getattr(pilot_time_gate, TIME_TARGETS, ()))
    assert FAMILY in targets, "the agents_http replay target is not in the time gate"
    assert FAMILY not in pilot_time_gate.TARGETS, "the agents_http target is in the pilot sum"


def test_agents_http_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the agents_http pin module is absent"
    assert sorted(pinned) == sorted(files), "the agents_http pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "agents_http is not in the full pin"


def test_agents_http_cases_pass_pilot_lint_and_send_policy() -> None:
    policy = _effective()
    problems: dict[str, list[str]] = {}
    for case in _cases():
        name = str(case["name"])
        found = pilot_scan.lint_pilot_case(case, policy=policy)
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        if case.get("kind") == "http" and _request(case):
            steps.append(_request(case))
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                found.append(f"{step.get('method')} {step.get('path')} is not inventoried")
        if found:
            problems[name] = found
    assert not problems, f"agents_http cases the pilot lint or send policy refuses: {problems}"


def test_agents_http_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"agents_http files name bundled definitions: {findings}"


def test_agents_http_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"agents_http cases touching global state: {problems}"


def test_sentinel_agents_http_family_holds_no_server_minted_value() -> None:
    hits = pilot_scan.scan_dirs(pilot_family.family_files(_cases(), (FAMILY,)))
    assert not hits, f"agents_http files hold refused shapes: {hits}"
