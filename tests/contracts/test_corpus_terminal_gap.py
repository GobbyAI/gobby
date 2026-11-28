"""The terminal inventory and terminal tool gap corpus: cases, rows, answers, pins and daemons.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every http case with its ledger key and status, and
``MCP_CASES`` every gobby-sessions terminal tool case with whether it succeeds and the code it
answers, as a forward and a reverse probe recording of Python answered; a recording that
answers otherwise is recorded as Python answers, and the tables change with it.
"""

from __future__ import annotations

import uuid
from collections.abc import Mapping
from typing import Any

from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts.recorder_v3_seeds import PILOT_NS

FAMILY = "terminal_gap"
FAMILIES = (FAMILY,)
PREFIX = "terminal_gap_"
PIN = ("terminal_gap", "TERMINAL_GAP")
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")
LIST = "HTTP GET /api/terminals"
GET = "HTTP GET /api/terminals/{terminal_id}"
CAPTURE = "MCP gobby-sessions:capture_output"
KEYS = "MCP gobby-sessions:send_keys"
WAKE = "MCP gobby-sessions:send_wake"
TERMINATE = "MCP gobby-sessions:terminate_terminal"
HTTP_ROWS = (LIST, GET)
TOOL_ROWS = (CAPTURE, KEYS, WAKE, TERMINATE)
# A success of these tools needs a live terminal bound to a session, which only an agent spawn
# makes; the family's cannot_record rows name them and their owning unit tests.
NO_RECORDED_SUCCESS = (CAPTURE, KEYS, WAKE)
_CASES: dict[str, tuple[str, int]] = {
    "list_empty": (LIST, 200),
    "list_exited_default": (LIST, 200),
    "list_states_all": (LIST, 200),
    "list_states_exited": (LIST, 200),
    "list_unknown_state": (LIST, 200),
    "list_page_limit": (LIST, 200),
    "list_page_cursor": (LIST, 200),
    "list_limit_zero": (LIST, 200),
    "list_invalid_cursor": (LIST, 400),
    "list_bad_cursor_time": (LIST, 400),
    "list_missing_project": (LIST, 422),
    "list_none": (LIST, 401),
    "get_exited": (GET, 200),
    "get_invalid_id": (GET, 400),
    "get_unknown": (GET, 404),
    "get_none": (GET, 401),
}
CASES = {f"{PREFIX}{name}": expected for name, expected in _CASES.items()}
_MCP_CASES: dict[str, tuple[str, bool, str | None]] = {
    "capture_unknown_session": (CAPTURE, False, "no_live_pane_or_transcript"),
    "capture_no_terminal": (CAPTURE, False, "no_live_pane_or_transcript"),
    "capture_missing_session": (CAPTURE, False, "INVALID_ARGUMENTS"),
    "keys_invalid_key": (KEYS, False, "invalid_idempotency_key"),
    "keys_operator_caller": (KEYS, False, "send_keys_caller_required"),
    "keys_unknown_target": (KEYS, False, "send_keys_target_not_found"),
    "keys_speed_command": (KEYS, False, "send_keys_speed_command_forbidden"),
    "keys_no_terminal": (KEYS, False, "send_keys_no_live_terminal"),
    "keys_missing_keys": (KEYS, False, "INVALID_ARGUMENTS"),
    "wake_operator_caller": (WAKE, False, "send_keys_caller_required"),
    "wake_unknown_target": (WAKE, False, "send_keys_target_not_found"),
    "wake_not_admitted": (WAKE, False, "message_recipient_not_allowed"),
    "wake_no_terminal": (WAKE, False, "send_keys_no_live_terminal"),
    "wake_text_argument": (WAKE, False, "INVALID_ARGUMENTS"),
    "terminate_unknown": (TERMINATE, False, "not_found"),
    "terminate_exited": (TERMINATE, False, "not_live"),
    "terminate_seeded_live": (TERMINATE, True, None),
    "terminate_session_unknown": (TERMINATE, False, "not_found"),
    "terminate_missing_reference": (TERMINATE, False, "INVALID_ARGUMENTS"),
}
MCP_CASES = {f"{PREFIX}{name}": expected for name, expected in _MCP_CASES.items()}
# The lease lifecycle sequence a page snapshot reports is daemon-wide, and a kill advances it.
OWN_DAEMON = (f"{PREFIX}terminate_seeded_live",)
# send_wake mints its idempotency key, so the key is the one run-dependent value.
WAKE_MASK = ["/response/idempotency_key"]
MASKED = tuple(
    f"{PREFIX}{name}"
    for name in (
        "wake_operator_caller",
        "wake_unknown_target",
        "wake_not_admitted",
        "wake_no_terminal",
    )
)
DEFINITIONS = ["synthetic-terminal-caller", "synthetic-wake-guarded"]


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the terminal_gap corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in _cases()}


def _body(by_name: Mapping[str, Any], name: str) -> Any:
    response = (by_name.get(f"{PREFIX}{name}") or {}).get("response")
    return response.get("body") if isinstance(response, Mapping) else None


def _code(case: Mapping[str, Any]) -> str | None:
    response = case.get("response")
    if not isinstance(response, Mapping):
        return None
    return response.get("error_code") or response.get("code")


def _item_ids(body: Any) -> list[str]:
    items = body.get("items") if isinstance(body, Mapping) else None
    return [str(item.get("id")) for item in items or []]


def _terminal(name: str, label: str) -> str:
    return str(uuid.uuid5(PILOT_NS, f"{PREFIX}{name}/{label}"))


def test_terminal_gap_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the terminal_gap family as {declared}"
    )
    assert FAMILY in manifest.get("shared_families", []), "terminal_gap is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"terminal_gap cases outside the family prefix: {wrong}"
    agents = sorted(pilot_family.definition_names(pilot_family.startup(FAMILY), "agents"))
    assert agents == DEFINITIONS, f"terminal_gap starts with the agent definitions {agents}"


def test_every_named_terminal_gap_case_is_recorded() -> None:
    recorded = set(_by_name())
    named = set(CASES) | set(MCP_CASES)
    missing = sorted(named - recorded)
    extra = sorted(recorded - named)
    assert not missing, f"named terminal_gap cases with no recording: {missing}"
    assert not extra, f"recorded terminal_gap cases these tables do not name: {extra}"


def test_terminal_gap_http_cases_carry_their_row_and_status() -> None:
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.http_status(case)}"
        for name, case in _by_name().items()
        if name in CASES and (case.get("ledger_key"), pilot_family.http_status(case)) != CASES[name]
    ]
    assert not wrong, f"terminal_gap http cases off their row or status: {wrong}"


def test_terminal_gap_tool_cases_carry_their_row_outcome_and_code() -> None:
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.succeeded(case)} {_code(case)}"
        for name, case in _by_name().items()
        if name in MCP_CASES
        and (case.get("ledger_key"), pilot_family.succeeded(case), _code(case)) != MCP_CASES[name]
    ]
    assert not wrong, f"terminal_gap tool cases off their row, outcome or code: {wrong}"


def test_every_terminal_gap_row_has_its_recordable_answers() -> None:
    cases = _cases()
    ledger = set(pilot_family.ledger_keys())
    rows = (*HTTP_ROWS, *TOOL_ROWS)
    assert set(rows) <= ledger, f"terminal_gap rows absent from the ledger: {set(rows) - ledger}"
    missing: list[str] = []
    for row in rows:
        matching = [case for case in cases if case.get("ledger_key") == row]
        if row not in NO_RECORDED_SUCCESS and not any(map(pilot_family.succeeded, matching)):
            missing.append(f"{row}: no success")
        if not any(not pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no refusal")
    assert not missing, f"terminal_gap rows short of their cases: {missing}"
    policy = pilot_policy.load_policy()
    items = [
        str(row.get("item"))
        for row in pilot_policy.load_family_policies(policy=policy)[FAMILY]["cannot_record"]
    ]
    unnamed = [
        row
        for row in NO_RECORDED_SUCCESS
        if not any(row.split(":", 1)[1] in item for item in items)
    ]
    assert not unnamed, f"tool successes with no cannot_record row: {unnamed}"


def test_terminal_gap_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the terminal_gap pin module is absent"
    assert sorted(pinned) == sorted(files), "the terminal_gap pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "terminal_gap is not in the full pin"


def test_kill_runs_on_its_own_daemon_and_only_wake_keys_are_masked() -> None:
    by_name = _by_name()
    own = sorted(name for name, case in by_name.items() if case.get("daemon") == "own")
    masks = {name: list(case["mask"]) for name, case in by_name.items() if case.get("mask")}
    assert own == sorted(OWN_DAEMON), f"terminal_gap cases on their own daemon {own}"
    assert masks == dict.fromkeys(MASKED, WAKE_MASK), f"terminal_gap masks {masks}"


def test_inventory_filters_states_and_pages_by_creation() -> None:
    by_name = _by_name()
    found = {
        "default": _item_ids(_body(by_name, "list_exited_default")),
        "all": _item_ids(_body(by_name, "list_states_all")),
        "unknown": _item_ids(_body(by_name, "list_unknown_state")),
        "first": _item_ids(_body(by_name, "list_page_limit")),
        "next": _item_ids(_body(by_name, "list_page_cursor")),
        "clamped": _item_ids(_body(by_name, "list_limit_zero")),
    }
    expected = {
        "default": [],
        "all": [_terminal("list_states_all", "a")],
        "unknown": [],
        "first": [_terminal("list_page_limit", "a")],
        "next": [_terminal("list_page_cursor", "b")],
        "clamped": [_terminal("list_limit_zero", "a")],
    }
    assert found == expected, f"terminal inventory pages {found}"
    cursor = (_body(by_name, "list_page_limit") or {}).get("next_cursor")
    first = _terminal("list_page_limit", "a")
    assert cursor == f"2026-01-01T00:00:00+00:00|{first}", f"the next cursor is {cursor}"
    exited = _body(by_name, "get_exited") or {}
    assert (exited.get("state"), exited.get("attach")) == ("exited", None), f"get {exited}"


def test_kill_settles_the_seeded_live_row_exited() -> None:
    case = _by_name().get(f"{PREFIX}terminate_seeded_live") or {}
    changed = [
        (row.get("column"), row.get("before"), row.get("after"))
        for found, row in pilot_family.recorded_rows(case, "changed")
        if found == "terminals"
    ]
    assert changed == [("state", "live", "exited")], f"the kill changed the row {changed}"


def test_terminate_by_a_session_principal_without_rules_reaches_the_lookup() -> None:
    # The handler no longer refuses a session principal; a rule does, and this caller selects
    # none, so its terminate reaches the reference lookup.
    case = _by_name().get(f"{PREFIX}terminate_session_unknown") or {}
    error = str((case.get("response") or {}).get("error"))
    assert error == "Terminal or session '0b5f0000-0000-4000-8000-00000000e404' not found", (
        f"a session principal's terminate answers {error}"
    )


def test_terminal_gap_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"terminal_gap cases break the pilot lint: {problems}"


def test_terminal_gap_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the terminal_gap family policy file is absent"
    named = str(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the terminal_gap family policy names an activation route"
    )
    effective = pilot_policy.effective_policy(policy, families)
    routes = [pair for pairs in effective.get("routes", {}).values() for pair in pairs]
    tools = [entry for entries in effective.get("tools", {}).values() for entry in entries]
    refused: list[str] = []
    for case in cases:
        invocation = case.get("invocation")
        if isinstance(invocation, Mapping):
            if not any(
                entry.get("server") == invocation.get("server")
                and entry.get("tool") == invocation.get("tool")
                for entry in tools
            ):
                refused.append(f"{case['name']}: {invocation.get('tool')}")
            continue
        request = case.get("request") or {}
        method, path = str(request.get("method")), str(request.get("path"))
        if not any(
            pair.get("method") == method and pilot_policy.route_matches(pair["route"], path)
            for pair in routes
        ):
            refused.append(f"{case['name']}: {method} {path}")
    assert not refused, f"terminal_gap requests the send policy refuses: {refused}"


def test_terminal_gap_bundled_name_scan() -> None:
    cases = _cases()
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"terminal_gap files name bundled definitions: {findings}"


def test_sentinel_terminal_gap_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"terminal_gap files hold refused shapes: {hits}"
