"""The project route corpus: its cases, rows, pins, daemons, refusals, shapes and lint.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every http case with its ledger key and the status
a forward and a reverse probe recording of the Python routes answered, and ``MCP_CASES`` names
every tool case with whether it succeeds; a recording that answers otherwise is recorded as
Python answers, and these tables change with it.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from typing import Any

from tests.contracts import (
    pilot_family,
    pilot_policy,
    pilot_scan,
    recorder_v3_case,
    rules_corpus,
)
from tests.contracts.recorder_v3_redact import RUN_PLACEHOLDER
from tests.contracts.recorder_v3_seeds import CHECKOUT_PLACEHOLDER

FAMILY = "projects"
FAMILIES = (FAMILY,)
PREFIX = "projects_"
PIN = ("projects", "PROJECTS")
LIST = "HTTP GET /api/projects"
INIT = "HTTP POST /api/projects/init"
DETAIL = "HTTP GET /api/projects/{project_id}"
CHECKOUTS = "HTTP GET /api/projects/{project_id}/checkouts"
REGISTER = "HTTP POST /api/projects/{project_id}/checkouts"
REBIND = "HTTP POST /api/projects/{project_id}/checkouts/{machine_id}/rebind"
PUT = "HTTP PUT /api/projects/{project_id}"
PATCH = "HTTP PATCH /api/projects/{project_id}"
DELETE = "HTTP DELETE /api/projects/{project_id}"
PURGE = "HTTP POST /api/projects/{project_id}/purge"
LIST_ALL = "MCP gobby-hub:list_all_projects"
STDIO_INIT = "MCP stdio gobby:init_project"
ROWS = (LIST, INIT, DETAIL, CHECKOUTS, REGISTER, REBIND, PUT, PATCH, DELETE, PURGE)
TOOL_ROWS = (LIST_ALL, STDIO_INIT)
# Rows no recording daemon can show succeeding, each with a cannot-record row naming it.
NO_WIRE_SUCCESS = {
    STDIO_INIT: "MCP stdio gobby:init_project succeeding",
    PURGE: "POST /api/projects/{project_id}/purge completing",
}
CASES: dict[str, tuple[str, int]] = {
    "projects_list_default": (LIST, 200),
    "projects_list_local_machine": (LIST, 200),
    "projects_list_malformed_metadata": (LIST, 200),
    "projects_list_foreign_machine": (LIST, 403),
    "projects_list_none": (LIST, 401),
    "projects_init_existing_marker": (INIT, 200),
    "projects_init_relative_path": (INIT, 400),
    "projects_init_missing_path": (INIT, 422),
    "projects_init_none": (INIT, 401),
    "projects_get_detail": (DETAIL, 200),
    "projects_get_detail_malformed_metadata": (DETAIL, 200),
    "projects_get_unknown": (DETAIL, 404),
    "projects_get_soft_deleted": (DETAIL, 404),
    "projects_get_none": (DETAIL, 401),
    "projects_checkouts_get": (CHECKOUTS, 200),
    "projects_checkouts_get_no_checkout": (CHECKOUTS, 200),
    "projects_checkouts_get_unknown": (CHECKOUTS, 404),
    "projects_checkouts_get_none": (CHECKOUTS, 401),
    "projects_register_new_checkout": (REGISTER, 201),
    "projects_register_same_root": (REGISTER, 200),
    "projects_register_relative_root": (REGISTER, 400),
    "projects_register_soft_deleted": (REGISTER, 409),
    "projects_register_unknown": (REGISTER, 404),
    "projects_register_none": (REGISTER, 401),
    "projects_rebind_same_root": (REBIND, 200),
    "projects_rebind_foreign_machine": (REBIND, 409),
    "projects_rebind_relative_root": (REBIND, 400),
    "projects_rebind_unknown": (REBIND, 404),
    "projects_rebind_none": (REBIND, 401),
    "projects_put_rename": (PUT, 200),
    "projects_put_empty_body": (PUT, 200),
    "projects_put_approval_rules": (PUT, 200),
    "projects_put_validation_invalid": (PUT, 400),
    "projects_put_metadata_malformed": (PUT, 422),
    "projects_put_metadata_non_object": (PUT, 422),
    "projects_put_name_null": (PUT, 500),
    "projects_put_duplicate_name": (PUT, 500),
    "projects_put_soft_deleted": (PUT, 404),
    "projects_put_unknown": (PUT, 404),
    "projects_put_none": (PUT, 401),
    "projects_patch_rename": (PATCH, 200),
    "projects_patch_rename_malformed_metadata": (PATCH, 200),
    "projects_patch_metadata_malformed": (PATCH, 422),
    "projects_patch_metadata_non_object": (PATCH, 422),
    "projects_patch_unknown": (PATCH, 404),
    "projects_patch_none": (PATCH, 401),
    "projects_delete_ok": (DELETE, 200),
    "projects_delete_protected": (DELETE, 403),
    "projects_delete_soft_deleted": (DELETE, 404),
    "projects_delete_unknown": (DELETE, 404),
    "projects_delete_none": (DELETE, 401),
    "projects_purge_live": (PURGE, 500),
    "projects_purge_protected": (PURGE, 403),
    "projects_purge_unknown": (PURGE, 404),
    "projects_purge_none": (PURGE, 401),
}
MCP_CASES: dict[str, tuple[str, bool]] = {
    "projects_hub_list_all_default": (LIST_ALL, True),
    "projects_hub_list_all_include_system": (LIST_ALL, True),
    "projects_hub_list_all_unknown_argument": (LIST_ALL, False),
    "projects_stdio_init_project": (STDIO_INIT, False),
    "projects_stdio_init_project_named": (STDIO_INIT, False),
}
# Cases whose answer lists or changes rows of every project run on a daemon of their own.
OWN_DAEMON = (
    "projects_list_default",
    "projects_list_local_machine",
    "projects_list_malformed_metadata",
    "projects_purge_live",
    "projects_hub_list_all_default",
    "projects_hub_list_all_include_system",
)
# Cases that send the seeded checkout's own root through the request placeholder.
CHECKOUT_CASES = (
    "projects_init_existing_marker",
    "projects_register_new_checkout",
    "projects_register_same_root",
    "projects_rebind_same_root",
)
# Every checkout root an answer echoes, as written: the case's own checkout, or the harness
# project, whose checkout is the run root.
_ROOT = "/response/body/checkout/root_path"
_LISTED = {
    "/response/body/0/checkout/root_path": RUN_PLACEHOLDER,
    "/response/body/2/checkout/root_path": CHECKOUT_PLACEHOLDER,
}
ROOT_PATHS: dict[str, dict[str, str]] = {
    **{
        name: {_ROOT: CHECKOUT_PLACEHOLDER}
        for name in (
            "projects_checkouts_get",
            "projects_get_detail",
            "projects_get_detail_malformed_metadata",
            "projects_init_existing_marker",
            "projects_patch_rename",
            "projects_patch_rename_malformed_metadata",
            "projects_put_approval_rules",
            "projects_put_empty_body",
            "projects_put_rename",
            "projects_rebind_same_root",
            "projects_register_new_checkout",
            "projects_register_same_root",
        )
    },
    **{
        name: dict(_LISTED)
        for name in (
            "projects_list_default",
            "projects_list_local_machine",
            "projects_list_malformed_metadata",
        )
    },
}
# The cases that soft-delete their project and unregister its checkout.
SOFT_DELETES = ("projects_delete_ok", "projects_purge_live")
STDIO_CASES = ("projects_stdio_init_project", "projects_stdio_init_project_named")
METADATA_REFUSALS = (
    "projects_put_metadata_malformed",
    "projects_put_metadata_non_object",
    "projects_patch_metadata_malformed",
    "projects_patch_metadata_non_object",
)
INVALID_METADATA = {"detail": "Project metadata is invalid"}
# The harness run's own project and the personal project, ahead of the case project by name.
LISTED_NAMES = ("E2E Test Project", "_personal")
PERSONAL_DISPLAY = "Personal"
SYSTEM_NAMES = ("_global", "_migrated", "_orphaned", "_personal")
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the projects corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in _cases()}


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for part in pointer.strip("/").split("/"):
        if isinstance(node, Mapping) and part in node:
            node = node[part]
        elif isinstance(node, list) and part.isdigit() and int(part) < len(node):
            node = node[int(part)]
        else:
            return None
    return node


def _delta_rows(case: Mapping[str, Any] | None, table: str, part: str) -> list[Mapping[str, Any]]:
    return [row for found, row in pilot_family.recorded_rows(case or {}, part) if found == table]


def _hub_names(case: Mapping[str, Any] | None) -> list[str]:
    projects = _pointer(case, "/response/result/projects") or []
    return [str(project.get("name")) for project in projects if isinstance(project, Mapping)]


def test_projects_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the projects family as {declared}, not a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "projects is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"projects cases outside the family prefix: {wrong}"
    histories = sorted(pilot_family.startup(FAMILY).get("git_histories", {}))
    assert histories == ["base"], f"projects startup declares the git histories {histories}"


def test_every_named_projects_case_is_recorded() -> None:
    recorded = set(_by_name())
    named = set(CASES) | set(MCP_CASES)
    missing = sorted(named - recorded)
    extra = sorted(recorded - named)
    assert not missing, f"named projects cases with no recording: {missing}"
    assert not extra, f"recorded projects cases these tables do not name: {extra}"


def test_projects_http_cases_carry_their_row_and_status() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.http_status(case)}"
        for name, case in by_name.items()
        if name in CASES and (case.get("ledger_key"), pilot_family.http_status(case)) != CASES[name]
    ]
    assert not wrong, f"projects http cases off their ledger row or expected status: {wrong}"


def test_projects_tool_cases_carry_their_row_and_outcome() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} succeeded={pilot_family.succeeded(case)}"
        for name, case in by_name.items()
        if name in MCP_CASES
        and (case.get("ledger_key"), pilot_family.succeeded(case)) != MCP_CASES[name]
    ]
    assert not wrong, f"projects tool cases off their ledger row or expected outcome: {wrong}"


def test_every_projects_ledger_row_has_success_and_refusal() -> None:
    cases = _cases()
    ledger = set(pilot_family.ledger_keys())
    rows = (*ROWS, *TOOL_ROWS)
    assert set(rows) <= ledger, (
        f"projects rows absent from the ledger: {sorted(set(rows) - ledger)}"
    )
    unrecordable = [str(row["item"]) for row in pilot_policy.cannot_record_index()]
    missing: list[str] = []
    for row in rows:
        matching = [case for case in cases if case.get("ledger_key") == row]
        if row in NO_WIRE_SUCCESS:
            if NO_WIRE_SUCCESS[row] not in unrecordable:
                missing.append(f"{row}: no cannot-record row for its success")
            if any(pilot_family.succeeded(case) for case in matching):
                missing.append(f"{row}: a recorded success its cannot-record row denies")
        elif not any(pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no success")
        if not any(not pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no refusal")
    assert not missing, f"projects ledger rows short of their cases: {missing}"


def test_projects_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the projects pin module is absent"
    assert sorted(pinned) == sorted(files), "the projects pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "projects is not in the full pin"


def test_cross_project_reads_and_writes_run_on_their_own_daemon() -> None:
    by_name = _by_name()
    wrong = [name for name in OWN_DAEMON if by_name.get(name, {}).get("daemon") != "own"]
    assert not wrong, f"projects cases listing every project outside a daemon of their own: {wrong}"
    grouped = sorted(name for name, case in by_name.items() if case.get("group") is not None)
    assert not grouped, f"projects cases on a group: {grouped}"


def test_checkout_cases_send_the_seeded_root_and_keep_the_placeholder() -> None:
    by_name = _by_name()
    wrong: list[str] = []
    for name in CHECKOUT_CASES:
        case = by_name.get(name) or {}
        body = _pointer(case, "/request/body") or {}
        if CHECKOUT_PLACEHOLDER not in body.values():
            wrong.append(f"{name}: request body {body}")
        if not pilot_family.succeeded(case):
            wrong.append(f"{name}: answered {pilot_family.http_status(case)}")
        if _pointer(case, _ROOT) != CHECKOUT_PLACEHOLDER:
            wrong.append(f"{name}: answered the checkout root {_pointer(case, _ROOT)!r}")
    added = _delta_rows(by_name.get("projects_register_new_checkout"), "project_checkouts", "added")
    if len(added) != 1:
        wrong.append(f"a new checkout adds {added}")
    for name in ("projects_register_same_root", "projects_rebind_same_root"):
        if pilot_family.has_recorded_delta(by_name.get(name) or {}):
            wrong.append(f"{name}: a same-root retry wrote a row")
    assert not wrong, f"the checkout cases record {wrong}"


def test_every_echoed_checkout_root_is_compared_as_its_placeholder() -> None:
    by_name = _by_name()
    found = {
        name: {pointer: _pointer(by_name.get(name), pointer) for pointer in pointers}
        for name, pointers in ROOT_PATHS.items()
    }
    assert found == ROOT_PATHS, f"the echoed checkout roots are written as {found}"
    masked = sorted(
        f"{case['name']}: {pointer}"
        for case in by_name.values()
        for pointer in case.get("mask", [])
        if pointer.endswith("/root_path")
    )
    assert not masked, f"projects cases mask a checkout root: {masked}"


def test_metadata_refusals_answer_invalid_and_write_no_row() -> None:
    by_name = _by_name()
    found = {
        name: (
            pilot_family.http_status(by_name.get(name) or {}),
            _pointer(by_name.get(name), "/response/body"),
            pilot_family.has_recorded_delta(by_name.get(name) or {}),
        )
        for name in METADATA_REFUSALS
    }
    expected = dict.fromkeys(METADATA_REFUSALS, (422, INVALID_METADATA, False))
    assert found == expected, f"the metadata refusals answer {found}"


def test_lenient_reads_and_renames_over_malformed_metadata() -> None:
    by_name = _by_name()
    detail = _pointer(by_name.get("projects_get_detail_malformed_metadata"), "/response/body")
    listed = _pointer(by_name.get("projects_list_malformed_metadata"), "/response/body/2")
    renamed = by_name.get("projects_patch_rename_malformed_metadata")
    found = (
        [
            (_pointer(doc, "/approval_rules"), _pointer(doc, "/validation_detection"))
            for doc in (detail, listed)
        ],
        pilot_family.http_status(renamed or {}),
        [row.get("column") for row in _delta_rows(renamed, "projects", "changed")],
    )
    assert found == ([([], None), ([], None)], 200, ["name", "updated_at"]), (
        f"reads and a rename over malformed metadata answer {found}"
    )


def test_listings_hide_system_names_by_their_own_rules() -> None:
    by_name = _by_name()
    listed = _pointer(by_name.get("projects_list_default"), "/response/body") or []
    names = tuple(str(item.get("name")) for item in listed if isinstance(item, Mapping))
    display = {str(item.get("name")): item.get("display_name") for item in listed}
    hub = _hub_names(by_name.get("projects_hub_list_all_default"))
    every = _hub_names(by_name.get("projects_hub_list_all_include_system"))
    found = (
        names,
        display.get("_personal"),
        sorted(name for name in hub if name.startswith("_")),
        sorted(name for name in every if name in SYSTEM_NAMES),
    )
    expected: tuple[tuple[str, ...], str, list[str], list[str]] = (
        (*LISTED_NAMES, "projects_list_default"),
        PERSONAL_DISPLAY,
        [],
        sorted(SYSTEM_NAMES),
    )
    assert found == expected, f"the listings show (names, personal, hub system, all system) {found}"


def test_soft_deleted_and_protected_projects_are_refused() -> None:
    by_name = _by_name()
    found = (
        _pointer(by_name.get("projects_register_soft_deleted"), "/response/body/detail/error"),
        _pointer(by_name.get("projects_rebind_foreign_machine"), "/response/body/detail/error"),
        _pointer(by_name.get("projects_purge_protected"), "/response/body/detail/status"),
        pilot_family.has_recorded_delta(by_name.get("projects_register_soft_deleted") or {}),
    )
    assert found == (
        "SoftDeletedProjectRejectedError",
        "MachineOwnershipMismatchError",
        "protected",
        False,
    ), f"the soft-deleted, foreign-machine and protected refusals answer {found}"


def test_delete_and_failed_purge_both_soft_delete_and_unregister() -> None:
    by_name = _by_name()
    found: dict[str, Any] = {}
    for name in SOFT_DELETES:
        case = by_name.get(name)
        changed = _delta_rows(case, "projects", "changed")
        deleted = [row for row in changed if row.get("column") == "deleted_at"]
        found[name] = (
            [row.get("column") for row in changed],
            [(row.get("before"), row.get("after") is not None) for row in deleted],
            len(_delta_rows(case, "project_checkouts", "removed")),
        )
    found["purge_status"] = _pointer(
        by_name.get("projects_purge_live"), "/response/body/detail/status"
    )
    soft_delete = (["deleted_at", "updated_at"], [(None, True)], 1)
    assert found == {
        **dict.fromkeys(SOFT_DELETES, soft_delete),
        "purge_status": "failed",
    }, f"delete and the failed purge record {found}"


def test_stdio_init_project_always_refuses() -> None:
    by_name = _by_name()
    named = _pointer(
        by_name.get("projects_stdio_init_project_named"), "/response/result/content/0/text"
    )
    answer = json.loads(named) if isinstance(named, str) else None
    found = (
        isinstance(answer, Mapping) and answer.get("success"),
        _pointer(by_name.get("projects_stdio_init_project"), "/response/result/isError"),
    )
    assert found == (False, True), f"stdio init_project answers (success, unnamed isError) {found}"


def test_projects_cases_pass_pilot_lint() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    # The stdio tool cases take no seed, principal or placeholder, so they are sent the landed
    # way, as the landed stdio cases are; the pilot lint covers every other case.
    stdio = [case for case in cases if _pointer(case, "/invocation/transport") == "stdio"]
    names = sorted(str(case["name"]) for case in stdio)
    assert names == sorted(STDIO_CASES), f"projects stdio cases: {names}"
    piloted = sorted(str(case["name"]) for case in stdio if recorder_v3_case.is_pilot(case))
    assert not piloted, f"projects stdio cases that need the pilot send: {piloted}"
    problems = {
        str(case["name"]): found
        for case in cases
        if case not in stdio and (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"projects cases break the pilot lint: {problems}"


def test_projects_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the projects family policy file is absent"
    named = str(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the projects family policy names an activation route"
    )
    effective = pilot_policy.effective_policy(policy, families)
    routes = [pair for pairs in effective.get("routes", {}).values() for pair in pairs]
    tools = [entry for entries in effective.get("tools", {}).values() for entry in entries]
    refused: list[str] = []
    for case in cases:
        invocation = case.get("invocation")
        if isinstance(invocation, Mapping):
            pair = {"server": invocation.get("server"), "tool": invocation.get("tool")}
            if not any(
                entry.get("server") == pair["server"] and entry.get("tool") == pair["tool"]
                for entry in tools
            ):
                refused.append(f"{case['name']}: {pair['server']}:{pair['tool']}")
            continue
        request = case.get("request") or {}
        method, path = str(request.get("method")), str(request.get("path"))
        if not any(
            pair.get("method") == method and pilot_policy.route_matches(pair["route"], path)
            for pair in routes
        ):
            refused.append(f"{case['name']}: {method} {path}")
    assert not refused, f"projects requests the send policy refuses: {refused}"


def test_projects_bundled_name_scan() -> None:
    cases = _cases()
    names = sorted(pilot_family.bundled_definition_names())
    assert names, "no bundled definition name was found"
    by_file = {f"{case['name']}.json": case for case in cases}
    texts = [
        (
            path.name,
            pilot_family.name_scan_text(by_file[path.name])
            if path.parent == pilot_family.V3_DIR and path.name in by_file
            else path.read_text(),
        )
        for path in pilot_family.family_files(cases, FAMILIES)
    ]
    findings = rules_corpus.find_bundled_name_mentions_in_texts(texts, names)
    assert not findings, f"projects files name bundled definitions: {findings}"


def test_sentinel_projects_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"projects files hold refused shapes: {hits}"
