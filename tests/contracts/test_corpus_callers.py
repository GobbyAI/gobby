"""The caller-class corpus: the agent matrix, activation, backend twins, grants and sign-in.

Every test reads the committed corpus and the policy blocks of ``pilot_policy.json``. Each one
first requires the family or the cases it reads to exist, so none passes on an absent corpus.
Matrix rows are read from the auth service's own table and mapped to cases by ledger key.
"""

from __future__ import annotations

import re
from collections.abc import Iterator, Mapping
from typing import Any

from gobby.servers.auth_service import _AGENT_CAPABILITY_MATRIX
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts.recorder_v3_redact import placeholder

FAMILY = "callers"
EXPECTED_AGENTS = {"default", "synthetic-caller", "synthetic-activator"}
STARTUP_KEYS = {"definitions", "break_glass"}
BACKEND = "backend"
SESSION_LIVE = "session:live"
SESSION_ENDED = "session:ended"
AGENT_UNBOUND = "agent_run_unbound"
GRANT_FOR = "grant_for"
SIMULATED_PEER = "callers_backend_break_glass_simulated_peer"
PEER_TAG = "scope:simulated-peer"
FORWARDED = "x-forwarded-for"
SIGN_IN_ROUTE = ("POST", "/api/auth/sign-in-link")
# The credential a backend case sends for the bearer its front-door twin names.
BACKEND_OF = {"operator": "machine:bootstrap"}
GRANT_STATUSES = frozenset({"admitted", "refusal_only"})
SELECTOR_ROUTES = (("GET", "/api/tasks"), ("POST", "/api/mcp/tools/call"))
_PARAMETER = re.compile(r"\{[^}]+\}")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the callers corpus has no recorded case"
    return cases


def _policy() -> dict[str, Any]:
    return pilot_policy.load_policy()


def _request(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    return request if isinstance(request, Mapping) else {}


def _headers(case: Mapping[str, Any]) -> dict[str, Any]:
    headers = _request(case).get("headers") or {}
    return {str(key).lower(): value for key, value in headers.items()}


def _credential(case: Mapping[str, Any]) -> str:
    return str(case.get("credential", "none"))


def _kind(case: Mapping[str, Any]) -> str:
    return _credential(case).split(":", 1)[0]


def _is_backend(case: Mapping[str, Any]) -> bool:
    return str(case.get("target", "front_door")) == BACKEND


def _shape(ledger_key: Any) -> str | None:
    """A ledger key in the matrix's form: ``<METHOD> <route>`` with each parameter as ``*``."""
    if not isinstance(ledger_key, str) or not ledger_key.startswith("HTTP "):
        return None
    method, _, route = ledger_key.removeprefix("HTTP ").partition(" ")
    return f"{method} {_PARAMETER.sub('*', route)}"


def _row(entry: Any) -> str:
    return f"{entry.method} {entry.route}"


def _matrix_rows() -> dict[str, Any]:
    return {_row(entry): entry for entry in _AGENT_CAPABILITY_MATRIX}


def _cases_by_row(cases: list[dict[str, Any]]) -> dict[str, list[dict[str, Any]]]:
    """The front-door cases of each matrix row, matched by ledger key."""
    rows = _matrix_rows()
    found: dict[str, list[dict[str, Any]]] = {row: [] for row in rows}
    for case in cases:
        shape = _shape(case.get("ledger_key"))
        if shape in found and not _is_backend(case):
            found[shape].append(case)
    return found


def _activation_rows(policy: Mapping[str, Any]) -> list[str]:
    return [f"{pair['method']} {pair['route']}" for pair in policy["routes"]["activation"]]


def _on_route(case: Mapping[str, Any], method: str, route: str) -> bool:
    request = _request(case)
    return request.get("method") == method and pilot_policy.route_matches(
        route, str(request.get("path", ""))
    )


def _twin_name(name: str) -> str:
    return name.replace(f"{FAMILY}_{BACKEND}_", f"{FAMILY}_", 1)


def _twin_credential(backend: str) -> str:
    """The front-door credential that sends the same bearer as a backend credential."""
    for front, back in BACKEND_OF.items():
        if back == backend:
            return front
    kind, _, label = backend.partition(":")
    return f"api_key:{label}" if kind == "machine" else backend


def _same_request(left: Mapping[str, Any], right: Mapping[str, Any]) -> bool:
    keys = ("method", "path", "query", "body")
    return all(_request(left).get(k) == _request(right).get(k) for k in keys) and _headers(
        left
    ) == _headers(right)


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def _strings(node: Any) -> Iterator[str]:
    if isinstance(node, Mapping):
        for value in node.values():
            yield from _strings(value)
    elif isinstance(node, list):
        for value in node:
            yield from _strings(value)
    elif isinstance(node, str):
        yield node


def test_callers_family_in_manifest() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the callers family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the callers family is not shared"
    entry = pilot_family.startup(FAMILY)
    assert STARTUP_KEYS <= set(entry), f"the callers startup declares only {sorted(entry)}"
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert set(agents) == EXPECTED_AGENTS, f"the callers startup declares {sorted(agents)}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"callers cases outside the family prefix: {wrong}"


def test_every_matrix_row_has_session_cases() -> None:
    by_row = _cases_by_row(_cases())
    missing = [
        f"{row}: {credential}"
        for row, cases in by_row.items()
        for credential in (SESSION_LIVE, SESSION_ENDED)
        if not any(_credential(case) == credential for case in cases)
    ]
    assert not missing, f"matrix rows without their session cases: {missing}"


def test_matrix_counts_18_get_21_post() -> None:
    rows = list(_AGENT_CAPABILITY_MATRIX)
    methods = [entry.method for entry in rows]
    unbound = [entry for entry in rows if not entry.bind_identity]
    assert (len(rows), methods.count("GET"), methods.count("POST")) == (39, 18, 21), (
        f"the agent matrix has {len(rows)} rows: {methods.count('GET')} GET, "
        f"{methods.count('POST')} POST"
    )
    assert len(unbound) == 8, f"{len(unbound)} matrix rows do not bind identity"
    by_row = _cases_by_row(pilot_family.family_cases(FAMILY))
    matrix = _matrix_rows()
    covered = [
        row for row, cases in by_row.items() if any(_credential(c) == SESSION_LIVE for c in cases)
    ]
    get = sum(1 for row in covered if matrix[row].method == "GET")
    post = sum(1 for row in covered if matrix[row].method == "POST")
    assert (get, post) == (18, 21), (
        f"{get} of 18 GET and {post} of 21 POST rows have a session case"
    )
    activation = set(_activation_rows(_policy()))
    binding = {row for row, entry in matrix.items() if entry.bind_identity} - activation
    with_unbound = {
        row for row, cases in by_row.items() if any(_kind(c) == AGENT_UNBOUND for c in cases)
    }
    assert len(binding) == 29, f"{len(binding)} identity-binding rows lie outside activation"
    assert with_unbound == binding, (
        f"unbound agent-run cases on {sorted(with_unbound - binding)}; "
        f"missing on {sorted(binding - with_unbound)}"
    )


def test_activation_rows_have_only_session_cases() -> None:
    cases = _cases()
    wrong: list[str] = []
    for row in _activation_rows(_policy()):
        method, route = row.split(" ", 1)
        on_row = [case for case in cases if _on_route(case, method, route)]
        credentials = {_credential(case) for case in on_row}
        if not {SESSION_LIVE, SESSION_ENDED} <= credentials:
            wrong.append(f"{row}: no live and ended session case")
        wrong.extend(
            f"{row}: {case['name']} sends {_credential(case)}"
            for case in on_row
            if _kind(case) not in pilot_policy.SESSION_KINDS
        )
    assert not wrong, f"activation rows with other than session cases: {wrong}"


def test_backend_cases_labelled_and_twinned() -> None:
    cases = {str(case["name"]): case for case in _cases()}
    backend = {name: case for name, case in cases.items() if _is_backend(case)}
    assert backend, "the callers family has no backend case"
    wrong: list[str] = []
    for name, case in cases.items():
        labelled = name.startswith(f"{FAMILY}_{BACKEND}_")
        if labelled != _is_backend(case):
            wrong.append(f"{name}: its name and its target disagree")
    for name, case in backend.items():
        if name == SIMULATED_PEER:
            continue
        twin = cases.get(_twin_name(name))
        if twin is None or _is_backend(twin):
            wrong.append(f"{name}: no front-door twin")
        elif not _same_request(case, twin):
            wrong.append(f"{name}: its twin sends another request")
        elif _credential(twin) != _twin_credential(_credential(case)):
            wrong.append(f"{name}: its twin sends {_credential(twin)}")
    assert not wrong, f"backend cases that are not labelled and twinned: {wrong}"


def test_simulated_peer_case_is_loopback_with_forwarded_header() -> None:
    cases = {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}
    assert SIMULATED_PEER in cases, f"the case {SIMULATED_PEER} is not recorded"
    case = cases[SIMULATED_PEER]
    assert _is_backend(case), "the simulated peer case is not sent to the backend listener"
    assert _credential(case) == "break_glass", f"the simulated peer sends {_credential(case)}"
    assert PEER_TAG in (case.get("tags") or []), "the simulated peer case names no scope"
    forwarded = _headers(case).get(FORWARDED)
    assert isinstance(forwarded, str) and forwarded, "the simulated peer forwards no address"
    assert not forwarded.startswith(("127.", "::1")), "the forwarded peer is a loopback address"
    assert _twin_name(SIMULATED_PEER) not in cases, "the simulated peer has a front-door twin"
    tagged = [
        n for n, c in cases.items() if PEER_TAG in (c.get("tags") or []) and n != SIMULATED_PEER
    ]
    assert not tagged, f"other cases carry the simulated peer scope: {tagged}"


def test_callers_cases_pass_send_policy() -> None:
    policy = _policy()
    activation = _activation_rows(policy)
    refused: list[str] = []
    for case in _cases():
        name = str(case["name"])
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        if isinstance(case.get("request"), Mapping):
            steps.append(case["request"])
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                refused.append(f"{name}: {step.get('method')} {step.get('path')}")
        for row in activation:
            method, route = row.split(" ", 1)
            if _on_route(case, method, route) and _kind(case) not in pilot_policy.SESSION_KINDS:
                refused.append(f"{name}: {_credential(case)} on {row}")
        if FORWARDED in _headers(case) and not _is_backend(case):
            refused.append(f"{name}: a forwarded header on a front-door case")
    assert not refused, f"callers cases the send policy refuses: {refused}"


def test_callers_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin("callers", "CALLERS")
    assert pinned is not None, "the callers pin module is absent"
    assert sorted(pinned) == sorted(files), "the callers pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "callers cases are not in the full pin"


def test_callers_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"callers files name bundled definitions: {findings}"


def _twinned(
    backend: list[dict[str, Any]], front: Mapping[str, dict[str, Any]], credential: str
) -> list[dict[str, Any]]:
    """The backend cases whose front-door twin sends ``credential``."""
    return [
        case
        for case in backend
        if _twin_name(str(case["name"])) in front
        and _credential(front[_twin_name(str(case["name"]))]) == credential
    ]


def test_backend_twins_cover_front_door_altered_shapes() -> None:
    shapes = _policy()["backend_twins"]
    assert shapes, "the backend_twins block is empty"
    cases = _cases()
    front = {str(c["name"]): c for c in cases if not _is_backend(c)}
    backend = [c for c in cases if _is_backend(c) and c["name"] != SIMULATED_PEER]
    assert backend, "the callers family has no backend case"
    missing: list[str] = []
    for shape in shapes:
        own = [c for c in backend if _credential(c) == shape["backend"]]
        twinned = _twinned(own, front, str(shape["front_door"]))
        if not twinned:
            missing.append(f"{shape['shape']}: no twinned backend case")
            continue
        for route in shape.get("routes", []):
            method, path = route.split(" ", 1)
            if not any(_on_route(case, method, path) for case in twinned):
                missing.append(f"{shape['shape']}: no case on {route}")
        routes = {(_request(c).get("method"), _request(c).get("path")) for c in twinned}
        if len(routes) < len(shape.get("classes", [])):
            missing.append(f"{shape['shape']}: {len(routes)} routes for its classes")
        if shape.get("selectors"):
            for method, path in SELECTOR_ROUTES:
                for header in pilot_policy.SELECTOR_HEADERS:
                    if not any(
                        _on_route(c, method, path) and header in _headers(c) for c in twinned
                    ):
                        missing.append(f"{shape['shape']}: no {header} case on {method} {path}")
    pairs = {(str(s["backend"]), str(s["front_door"])) for s in shapes}
    unlisted = [
        str(case["name"])
        for case in backend
        if _twin_name(str(case["name"])) in front
        and (_credential(case), _credential(front[_twin_name(str(case["name"]))])) not in pairs
    ]
    assert not missing and not unlisted, f"uncovered {missing}; unlisted backend cases {unlisted}"


def test_callers_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"callers cases touching global state: {problems}"


def test_sentinel_sign_in_link_token_redacted() -> None:
    cases = _cases()
    method, route = SIGN_IN_ROUTE
    minted = [c for c in cases if _on_route(c, method, route) and pilot_family.succeeded(c)]
    assert minted, "no callers case records a minted sign-in link"
    kinds = {
        str(field["kind"])
        for field in _policy()["RESPONSE_SECRET_FIELDS"]
        if field.get("route") == f"{method} {route}"
    }
    assert kinds, "the sign-in link route has no declared secret field"
    expected = {placeholder(kind) for kind in kinds}
    wrong = [
        str(case["name"])
        for case in minted
        if ((case.get("response") or {}).get("body") or {}).get("url") not in expected
    ]
    assert not wrong, f"sign-in link answers whose url is not a placeholder: {wrong}"
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))
    assert not hits, f"callers files hold refused shapes: {hits}"
    raw = [
        str(case["name"])
        for case in cases
        for text in _strings(case.get("response"))
        if re.search(r"[?&]token=(?!@)", text)
    ]
    assert not raw, f"callers answers that hold a raw sign-in token: {raw}"


def test_grant_status_rows_follow_policy_block() -> None:
    rows = _policy()["grant_status"]
    assert len(rows) == 5, f"the grant_status block has {len(rows)} rows"
    cases = pilot_family.family_cases(FAMILY)
    on_row = {
        f"{row['method']} {row['route']}": [
            c for c in cases if _on_route(c, str(row["method"]), str(row["route"]))
        ]
        for row in rows
    }
    empty = [row for row, found in on_row.items() if not found]
    assert not empty, f"grant status rows without a callers case: {empty}"
    wrong: list[str] = []
    for row in rows:
        key = f"{row['method']} {row['route']}"
        status = row.get("status")
        if status not in GRANT_STATUSES or not str(row.get("reason", "")).strip():
            wrong.append(f"{key}: no status or reason")
        admitting = [c for c in on_row[key] if _kind(c) == GRANT_FOR and pilot_family.succeeded(c)]
        refusals = [c for c in on_row[key] if not pilot_family.succeeded(c)]
        if not refusals:
            wrong.append(f"{key}: no refusal form")
        if status == "admitted" and (not admitting or not row.get("read")):
            wrong.append(f"{key}: admitted with no grant case or no read list")
        if status == "refusal_only" and admitting:
            wrong.append(f"{key}: refusal_only with an admitting case")
    assert not wrong, f"grant status rows that do not follow the block: {wrong}"
