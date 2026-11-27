"""The workspace tool gap corpus: cases, rows, outcomes, pins, daemons and the dead-pane sweep.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every gobby-workspaces tool case with its ledger key,
whether it succeeds and the refusal code it answers, as a forward and a reverse probe recording
of the Python tools answered; a recording that answers otherwise is recorded as Python answers,
and the table changes with it.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from tests.contracts import pilot_family, pilot_policy, pilot_scan

FAMILY = "workspace_gap"
FAMILIES = (FAMILY,)
PREFIX = "workspace_gap_"
PIN = ("workspace_gap", "WORKSPACE_GAP")
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")
TOOLS = (
    "list_nodes",
    "list_workspaces",
    "get_workspace",
    "create_workspace",
    "close_workspace",
    "create_tab",
    "close_tab",
    "move_tab",
    "split_pane",
    "close_pane",
    "move_pane",
    "swap_panes",
    "rebalance_tab",
    "rename_workspace_item",
    "send_text",
    "send_pane_keys",
    "read_pane",
    "wait_for_pane_output",
)
ROWS = tuple(f"MCP gobby-workspaces:{tool}" for tool in TOOLS)


def _row(tool: str) -> str:
    return f"MCP gobby-workspaces:{tool}"


_CASES: dict[str, tuple[str, bool, str | None]] = {
    "nodes_local": (_row("list_nodes"), True, None),
    "nodes_unknown": (_row("list_nodes"), False, "not_found"),
    "list_local": (_row("list_workspaces"), True, None),
    "list_unknown_node": (_row("list_workspaces"), False, "not_found"),
    "get_seeded": (_row("get_workspace"), True, None),
    "get_by_name": (_row("get_workspace"), True, None),
    "get_unknown": (_row("get_workspace"), False, "not_found"),
    "get_malformed_ref": (_row("get_workspace"), False, "invalid_ref"),
    "get_sweeps_null_pane": (_row("get_workspace"), True, None),
    "get_sweeps_exited_pane": (_row("get_workspace"), True, None),
    "get_sweeps_empty_tab": (_row("get_workspace"), True, None),
    "get_keeps_orphaned": (_row("get_workspace"), True, None),
    "create_new": (_row("create_workspace"), True, None),
    "create_existing": (_row("create_workspace"), True, None),
    "create_ref_name": (_row("create_workspace"), False, "invalid_op"),
    "create_blank_name": (_row("create_workspace"), False, "invalid_op"),
    "close_seeded": (_row("close_workspace"), True, None),
    "close_unknown": (_row("close_workspace"), False, "not_found"),
    "tab_unknown_workspace": (_row("create_tab"), False, "not_found"),
    "tab_unknown_project": (_row("create_tab"), False, "project_scope_unresolved"),
    "tab_adopt_terminal": (_row("create_tab"), True, None),
    "tab_adopt_unknown": (_row("create_tab"), False, "not_found"),
    "close_tab_seeded": (_row("close_tab"), True, None),
    "close_tab_unknown": (_row("close_tab"), False, "not_found"),
    "close_tab_workspace_ref": (_row("close_tab"), False, "invalid_ref"),
    "move_tab_position": (_row("move_tab"), True, None),
    "move_tab_out_of_range": (_row("move_tab"), True, None),
    "move_tab_unknown": (_row("move_tab"), False, "not_found"),
    "split_adopt": (_row("split_pane"), True, None),
    "split_unknown": (_row("split_pane"), False, "not_found"),
    "split_bad_axis": (_row("split_pane"), False, "INVALID_ARGUMENTS"),
    "split_adopt_bound": (_row("split_pane"), False, "busy"),
    "close_pane_split": (_row("close_pane"), True, None),
    "close_pane_last": (_row("close_pane"), True, None),
    "close_pane_unknown": (_row("close_pane"), False, "not_found"),
    "move_pane_to_tab": (_row("move_pane"), True, None),
    "move_pane_beside": (_row("move_pane"), True, None),
    "move_pane_unknown": (_row("move_pane"), False, "not_found"),
    "swap_seeded": (_row("swap_panes"), True, None),
    "swap_self": (_row("swap_panes"), True, None),
    "swap_unknown": (_row("swap_panes"), False, "not_found"),
    "rebalance_seeded": (_row("rebalance_tab"), True, None),
    "rebalance_tiled": (_row("rebalance_tab"), True, None),
    "rebalance_bad_seat": (_row("rebalance_tab"), False, "invalid_ref"),
    "rebalance_unknown": (_row("rebalance_tab"), False, "not_found"),
    "rename_workspace": (_row("rename_workspace_item"), True, None),
    "rename_tab": (_row("rename_workspace_item"), True, None),
    "rename_pane_clear": (_row("rename_workspace_item"), True, None),
    "rename_workspace_no_name": (_row("rename_workspace_item"), False, "invalid_op"),
    "rename_unknown": (_row("rename_workspace_item"), False, "not_found"),
    "send_text_stale": (_row("send_text"), False, "terminal_failed"),
    "send_text_unknown": (_row("send_text"), False, "not_found"),
    "send_text_live": (_row("send_text"), True, None),
    "keys_stale": (_row("send_pane_keys"), False, "invalid_op"),
    "keys_unknown": (_row("send_pane_keys"), False, "not_found"),
    "keys_live": (_row("send_pane_keys"), True, None),
    "read_stale": (_row("read_pane"), True, None),
    "read_unknown": (_row("read_pane"), False, "not_found"),
    "wait_stale": (_row("wait_for_pane_output"), True, None),
    "wait_unknown": (_row("wait_for_pane_output"), False, "not_found"),
    "wait_bad_pattern": (_row("wait_for_pane_output"), False, "invalid_op"),
}
CASES = {f"{PREFIX}{name}": expected for name, expected in _CASES.items()}
# Node and workspace lists, a minted workspace ref and the shells a live pane opens are
# daemon-wide, so those cases run alone.
OWN_DAEMON = tuple(
    f"{PREFIX}{name}"
    for name in ("nodes_local", "list_local", "create_new", "send_text_live", "keys_live")
)
# The local node's hostname and os are the recording host's, and its first and last sighting
# are stamped when the daemon registers it, before the case's run window opens.
HOST_MASK = {
    f"{PREFIX}nodes_local": [
        f"/response/result/nodes/0/{field}"
        for field in ("hostname", "os", "first_seen", "last_seen")
    ]
}
REFUSED_STATUS = {f"{PREFIX}tab_unknown_project": 400}


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the workspace_gap corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in _cases()}


def _result(case: Mapping[str, Any] | None) -> Mapping[str, Any]:
    response = (case or {}).get("response")
    result = response.get("result") if isinstance(response, Mapping) else None
    return result if isinstance(result, Mapping) else {}


def _code(case: Mapping[str, Any]) -> str | None:
    response = case.get("response")
    if not isinstance(response, Mapping):
        return None
    detail = response.get("detail")
    nested = detail.get("error_code") if isinstance(detail, Mapping) else None
    return response.get("code") or response.get("error_code") or nested


def _succeeded(case: Mapping[str, Any]) -> bool:
    """A tool case declaring a refused REST status is a refusal, whatever its body says."""
    invocation = case.get("invocation")
    if isinstance(invocation, Mapping) and invocation.get("expected_status", 200) != 200:
        return False
    return pilot_family.succeeded(case)


def _removed(case: Mapping[str, Any] | None, table: str) -> list[Mapping[str, Any]]:
    return [
        row for found, row in pilot_family.recorded_rows(case or {}, "removed") if found == table
    ]


def test_workspace_gap_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the workspace_gap family as {declared}"
    )
    assert FAMILY in manifest.get("shared_families", []), "workspace_gap is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"workspace_gap cases outside the family prefix: {wrong}"


def test_every_named_workspace_gap_case_is_recorded() -> None:
    recorded = set(_by_name())
    missing = sorted(set(CASES) - recorded)
    extra = sorted(recorded - set(CASES))
    assert not missing, f"named workspace_gap cases with no recording: {missing}"
    assert not extra, f"recorded workspace_gap cases this table does not name: {extra}"


def test_workspace_gap_cases_carry_their_row_outcome_and_code() -> None:
    wrong = [
        f"{name}: {case.get('ledger_key')} {_succeeded(case)} {_code(case)}"
        for name, case in _by_name().items()
        if name in CASES and (case.get("ledger_key"), _succeeded(case), _code(case)) != CASES[name]
    ]
    assert not wrong, f"workspace_gap cases off their row, outcome or code: {wrong}"
    statuses = {
        name: case["invocation"].get("expected_status")
        for name, case in _by_name().items()
        if case["invocation"].get("expected_status") is not None
    }
    assert statuses == REFUSED_STATUS, f"workspace_gap cases declaring a REST status {statuses}"


def test_every_workspace_tool_has_success_and_refusal() -> None:
    cases = _cases()
    ledger = set(pilot_family.ledger_keys())
    assert set(ROWS) <= ledger, f"workspace rows absent from the ledger: {set(ROWS) - ledger}"
    missing: list[str] = []
    for row in ROWS:
        matching = [case for case in cases if case.get("ledger_key") == row]
        if not any(_succeeded(case) for case in matching):
            missing.append(f"{row}: no success")
        if not any(not _succeeded(case) for case in matching):
            missing.append(f"{row}: no refusal")
    assert not missing, f"workspace_gap rows short of their cases: {missing}"


def test_workspace_gap_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the workspace_gap pin module is absent"
    assert sorted(pinned) == sorted(files), "the workspace_gap pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "workspace_gap is not in the full pin"


def test_daemon_wide_cases_run_on_their_own_daemon() -> None:
    found = sorted(name for name, case in _by_name().items() if case.get("daemon") == "own")
    assert found == sorted(OWN_DAEMON), f"workspace_gap cases on their own daemon {found}"
    grouped = sorted(name for name, case in _by_name().items() if case.get("group"))
    assert grouped == [], f"workspace_gap cases on a group daemon {grouped}"


def test_only_the_host_fields_are_masked() -> None:
    found = {name: list(case["mask"]) for name, case in _by_name().items() if case.get("mask")}
    assert found == HOST_MASK, f"workspace_gap masks {found}"


def test_read_sweeps_dead_panes_and_keeps_orphaned_ones() -> None:
    by_name = _by_name()
    labels = {
        name: (
            sorted(
                str(pane.get("label"))
                for pane in _result(by_name.get(f"{PREFIX}{name}")).get("panes", [])
            ),
            sorted(
                str(row.get("label"))
                for row in _removed(by_name.get(f"{PREFIX}{name}"), "workspace_panes")
            ),
            len(_removed(by_name.get(f"{PREFIX}{name}"), "workspace_tabs")),
        )
        for name in ("get_sweeps_null_pane", "get_sweeps_exited_pane", "get_sweeps_empty_tab")
    }
    kept = by_name.get(f"{PREFIX}get_keeps_orphaned")
    labels["get_keeps_orphaned"] = (
        sorted(str(pane.get("label")) for pane in _result(kept).get("panes", [])),
        sorted(str(row.get("label")) for row in _removed(kept, "workspace_panes")),
        len(_removed(kept, "workspace_tabs")),
    )
    expected = {
        "get_sweeps_null_pane": (["p0"], ["p1"], 0),
        "get_sweeps_exited_pane": (["p0"], ["p1"], 0),
        "get_sweeps_empty_tab": (["p0"], ["p1"], 1),
        "get_keeps_orphaned": (["p0", "p1"], [], 0),
    }
    assert labels == expected, f"read-time sweep (panes kept, panes removed, tabs removed) {labels}"
    survivor = _result(by_name.get(f"{PREFIX}get_sweeps_null_pane")).get("tabs", [{}])[0]
    assert survivor.get("layout", {}).get("kind") == "pane", (
        f"the split did not collapse: {survivor}"
    )


def test_adopted_terminal_cannot_sit_in_two_panes() -> None:
    case = _by_name().get(f"{PREFIX}split_adopt_bound") or {}
    error = str((case.get("response") or {}).get("error", ""))
    assert _code(case) == "busy" and "is held by pane" in error, f"a bound adopt answers {error}"
    added = [
        row
        for found, row in pilot_family.recorded_rows(case, "added")
        if found == "workspace_panes"
    ]
    assert added == [], f"a refused adopt added panes {added}"


def test_wait_on_a_stale_pane_answers_pane_lost() -> None:
    """The host reconcile orphans a live row of another host epoch on any health ping, so the
    case seeds it already orphaned and its answer cannot depend on when a ping falls."""
    case = _by_name().get(f"{PREFIX}wait_stale")
    result = _result(case)
    assert (result.get("matched"), result.get("reason")) == (False, "pane_lost"), (
        f"a wait on a stale pane answers {dict(result)}"
    )


def test_workspace_gap_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"workspace_gap cases break the pilot lint: {problems}"


def test_workspace_gap_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the workspace_gap family policy file is absent"
    named = str(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the workspace_gap family policy names an activation route"
    )
    effective = pilot_policy.effective_policy(policy, families)
    tools = [entry for entries in effective.get("tools", {}).values() for entry in entries]
    refused = [
        f"{case['name']}: {case['invocation'].get('tool')}"
        for case in cases
        if not any(
            entry.get("server") == case["invocation"].get("server")
            and entry.get("tool") == case["invocation"].get("tool")
            for entry in tools
        )
    ]
    assert not refused, f"workspace_gap invocations the send policy refuses: {refused}"


def test_workspace_gap_bundled_name_scan() -> None:
    cases = _cases()
    names = sorted(pilot_family.bundled_definition_names())
    assert names, "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"workspace_gap files name bundled definitions: {findings}"


def test_sentinel_workspace_gap_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"workspace_gap files hold refused shapes: {hits}"
