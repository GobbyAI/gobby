"""The SRC recording the native source-control port is held to (task #25986, plan 3.1).

Two inventories must be recorded against isolated Python before the native family claims a
row:

* The admission matrix: every caller class of ``admission_matrix.CALLER_CLASSES`` on each of
  the five ``/api/source-control`` rows of ``family_policy/catalog_src.json``. Each cell sends
  its class's credential and session selector, seeds a checkout with the ``src_base`` history,
  and records its response and the checkout's git delta.
* The confined-caller variants of the four GET rows (rulings.md section 1, coordinator round
  2 item 2): a class B browser cookie with an absent, own and foreign project selector, with
  no selector while the first checkout by name belongs to the other fixture project
  (``source_control_git.py:99-131``), and with an own selector whose checkout is a plain
  directory inside the enclosing run-root repository. These rows stay served by Python for a
  confined caller; the recording is what the native claim's pass-through is checked against.
"""

from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from typing import Any

from gobby.utils.session_context import SESSION_SELECTOR_HEADERS
from tests.contracts import pilot_family
from tests.contracts.admission_matrix import Cell, build_cells, policy_rows

FAMILY = "catalog_src"
POLICY_FILE = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
ROUTE_PREFIX = "/api/source-control"
ADMISSION = f"{FAMILY}_admission_"
CONFINED = f"{FAMILY}_confined_"
GIT_HISTORY = "src_base"
CHECKOUT_REPO = "checkout"
CONFINED_CREDENTIAL = "browser"
OTHER = "other"
# The checkout routes' branch, and the branch of the enclosing run-root repository
# (recorder_daemon_v3.py builds it with initial_branch main).
TRUNK = "trunk"
ENCLOSING_BRANCH = "main"
ENCLOSING_REPO = "enclosing_git_repo"

# The credential kinds that carry each caller class (the recorder's credential forms).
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
SELECTOR_CALLERS = frozenset({"machine_key_selector", "api_key_selector", "break_glass_selector"})
# The principal kind a caller class's credential is minted from.
PRINCIPAL_CALLERS = {
    "managed_cookie": "session",
    "own_session_token": "session",
    "agent_token": "agent_run",
}

GET_ROUTES = {
    "status": f"{ROUTE_PREFIX}/status",
    "branches": f"{ROUTE_PREFIX}/branches",
    "commits": f"{ROUTE_PREFIX}/branches/{{branch_name:path}}/commits",
    "diff": f"{ROUTE_PREFIX}/diff",
}
# Each confined variant: (selector it sends, project the caller is confined to, seeds the other
# fixture project, runs on its own group daemon, carries the checkout's git delta).
SELECTOR_ABSENT = "absent"
SELECTOR_OWN = "own"
SELECTOR_OTHER = "other"
VARIANTS: dict[str, tuple[str, str | None, bool, bool, bool]] = {
    "no_selector": (SELECTOR_ABSENT, None, False, True, True),
    "selector_own": (SELECTOR_OWN, None, False, False, True),
    "selector_foreign": (SELECTOR_OTHER, None, True, False, True),
    "other_checkout_first": (SELECTOR_ABSENT, OTHER, True, True, True),
    ENCLOSING_REPO: (SELECTOR_OWN, None, False, False, False),
}


def _cases() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}


def _cells() -> list[Cell]:
    policy = json.loads(POLICY_FILE.read_text(encoding="utf-8"))
    return build_cells(FAMILY, policy_rows(policy, ROUTE_PREFIX))


def _request(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    return request if isinstance(request, Mapping) else {}


def _query(case: Mapping[str, Any]) -> Mapping[str, Any]:
    query = _request(case).get("query")
    return query if isinstance(query, Mapping) else {}


def _sends_selector(case: Mapping[str, Any]) -> bool:
    headers = _request(case).get("headers")
    sent = {str(name).lower() for name in (headers if isinstance(headers, Mapping) else ())}
    return any(header.lower() in sent for header in SESSION_SELECTOR_HEADERS)


def _credential_kind(case: Mapping[str, Any]) -> str:
    return str(case.get("credential", "none")).partition(":")[0]


def _seeds(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    seed = case.get("seed")
    return [step for step in seed if isinstance(step, Mapping)] if isinstance(seed, list) else []


def _principals(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    return [
        step["principal"] for step in _seeds(case) if isinstance(step.get("principal"), Mapping)
    ]


def _seeds_git(case: Mapping[str, Any]) -> bool:
    return any(step.get("git") == GIT_HISTORY for step in _seeds(case))


def _seeds_other_project(case: Mapping[str, Any]) -> bool:
    return any(
        isinstance(step.get("project"), Mapping) and step["project"].get("as") == OTHER
        for step in _seeds(case)
    )


def _recorded_git_delta(case: Mapping[str, Any]) -> bool:
    effects = case.get("side_effects")
    deltas = [
        effect
        for effect in (effects if isinstance(effects, list) else ())
        if isinstance(effect, Mapping) and effect.get("channel") == "git_delta"
    ]
    if len(deltas) != 1:
        return False
    match = deltas[0].get("match")
    recorded = deltas[0].get("recorded")
    return (
        isinstance(match, Mapping)
        and CHECKOUT_REPO in match.get("repos", ())
        and isinstance(recorded, list)
        and any(
            isinstance(entry, Mapping) and entry.get("repo") == CHECKOUT_REPO for entry in recorded
        )
    )


def _recorded_head(case: Mapping[str, Any]) -> bool:
    tags = case.get("tags")
    heads = [
        tag for tag in (tags if isinstance(tags, list) else ()) if str(tag).startswith("head:")
    ]
    return len(heads) == 1


def _shape(route: str, branch: str = TRUNK) -> str:
    return route.replace("{branch_name:path}", branch)


def _evidence_gaps(
    case: Mapping[str, Any], method: str, route: str, *, git_delta: bool, branch: str = TRUNK
) -> list[str]:
    """What a recorded case misses of its row, response and git evidence."""
    name = str(case.get("name"))
    gaps: list[str] = []
    if case.get("kind") != "http" or case.get("ledger_key") != f"HTTP {method} {route}":
        gaps.append(f"{name} is not an HTTP case of {method} {route}")
    request = _request(case)
    if request.get("method") != method or request.get("path") != _shape(route, branch):
        gaps.append(f"{name} is sent to another row")
    if pilot_family.http_status(case) is None:
        gaps.append(f"{name} records no response")
    if not _recorded_head(case):
        gaps.append(f"{name} records no single head tag")
    if not any(isinstance(step.get("project"), Mapping) for step in _seeds(case)):
        gaps.append(f"{name} seeds no project")
    if git_delta and not (_seeds_git(case) and _recorded_git_delta(case)):
        gaps.append(f"{name} records no {GIT_HISTORY} checkout git delta")
    return gaps


def _missing_cells(cells: Sequence[Cell], cases: Mapping[str, Mapping[str, Any]]) -> list[str]:
    missing: list[str] = []
    for cell in cells:
        case = cases.get(cell.case_name)
        if case is None:
            missing.append(cell.case_name)
            continue
        missing.extend(_evidence_gaps(case, cell.method, cell.route, git_delta=True))
        kind = _credential_kind(case)
        if kind not in CALLER_CREDENTIALS[cell.caller]:
            missing.append(f"{cell.case_name} sends a {kind!r} credential, not a {cell.caller} one")
        if _sends_selector(case) != (cell.caller in SELECTOR_CALLERS):
            missing.append(f"{cell.case_name} does not match its caller's session selector header")
        principal = PRINCIPAL_CALLERS.get(cell.caller)
        if principal is not None and not any(
            seeded.get("kind") == principal for seeded in _principals(case)
        ):
            missing.append(f"{cell.case_name} seeds no {principal} principal for its credential")
    return missing


def test_src_recording_has_complete_admission_and_git_contract() -> None:
    cells = _cells()
    rows = {(cell.method, cell.route) for cell in cells}
    assert len(rows) == 5, f"the SRC policy names {len(rows)} source-control rows, not 5"
    cases = _cases()
    missing = _missing_cells(cells, cases)
    assert not missing, f"{len(missing)} gaps over {len(cells)} SRC admission cells: {missing}"
    names = {cell.case_name for cell in cells}
    stray = sorted(name for name in cases if name.startswith(ADMISSION) and name not in names)
    assert not stray, f"SRC admission cases outside the inventory's cells: {stray}"


def _enclosing_gaps(name: str, route: str, case: Mapping[str, Any]) -> list[str]:
    """What a case misses of the enclosing run-root repository's Git answer."""
    gaps: list[str] = []
    if any("git" in step for step in _seeds(case)):
        gaps.append(f"{name} seeds git history, so its checkout is no plain directory")
    if pilot_family.http_status(case) != 200:
        gaps.append(f"{name} records no 200 answer from the enclosing repository")
    response = case.get("response")
    body = response.get("body") if isinstance(response, Mapping) else None
    if route in (GET_ROUTES["status"], GET_ROUTES["branches"]) and (
        not isinstance(body, Mapping) or body.get("current_branch") != ENCLOSING_BRANCH
    ):
        gaps.append(f"{name} does not answer the enclosing repository's {ENCLOSING_BRANCH}")
    if route == GET_ROUTES["diff"] and (_query(case).get("base"), _query(case).get("head")) != (
        ENCLOSING_BRANCH,
        ENCLOSING_BRANCH,
    ):
        gaps.append(f"{name} does not diff the enclosing repository's {ENCLOSING_BRANCH}")
    return gaps


def _variant_gaps(name: str, route: str, case: Mapping[str, Any]) -> list[str]:
    variant = name.removeprefix(CONFINED).partition("_")[2]
    selector, confined_to, other_project, own_group, git_delta = VARIANTS[variant]
    branch = ENCLOSING_BRANCH if variant == ENCLOSING_REPO else TRUNK
    gaps = _evidence_gaps(case, "GET", route, git_delta=git_delta, branch=branch)
    if variant == ENCLOSING_REPO:
        gaps.extend(_enclosing_gaps(name, route, case))
    if _credential_kind(case) != CONFINED_CREDENTIAL:
        gaps.append(f"{name} sends no class B browser credential")
    sessions = [seeded for seeded in _principals(case) if seeded.get("kind") == "session"]
    if len(sessions) != 1 or sessions[0].get("project") != confined_to:
        gaps.append(f"{name} does not confine its caller to the {confined_to or 'case'} project")
    if _seeds_other_project(case) != other_project:
        gaps.append(f"{name} does not match the variant's second fixture project")
    expected = {
        SELECTOR_ABSENT: None,
        SELECTOR_OWN: pilot_family.case_project_id(name),
        SELECTOR_OTHER: pilot_family.case_project_id(f"{name}/{OTHER}"),
    }[selector]
    if _query(case).get("project_id") != expected:
        gaps.append(f"{name} does not send the {selector} project selector")
    if own_group != (case.get("group") == name):
        gaps.append(f"{name} does not run on the daemon group its checkout order needs")
    return gaps


def test_src_recording_covers_confined_get_selector_and_checkout_variants() -> None:
    cases = _cases()
    gaps: list[str] = []
    for label, route in GET_ROUTES.items():
        for variant in VARIANTS:
            name = f"{CONFINED}{label}_{variant}"
            case = cases.get(name)
            if case is None:
                gaps.append(name)
                continue
            gaps.extend(_variant_gaps(name, route, case))
    checkout = next(
        (cell for cell in _cells() if cell.method == "POST" and cell.caller == "managed_cookie"),
        None,
    )
    if checkout is None or checkout.case_name not in cases:
        gaps.append("the class B checkout POST cell is not recorded")
    expected = {f"{CONFINED}{label}_{variant}" for label in GET_ROUTES for variant in VARIANTS}
    stray = sorted(name for name in cases if name.startswith(CONFINED) and name not in expected)
    gaps.extend(f"{name} is outside the confined variants" for name in stray)
    assert not gaps, f"{len(gaps)} gaps over {len(expected)} confined SRC variants: {gaps}"
