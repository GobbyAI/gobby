"""The projects, files and hub document parity inventory, its case index and its waiver fixture.

``projects_files_inventory.json`` lists the family's scoped ledger keys: every project, file,
hub document and chat attachment row with its recorded cases, and the CLI rows as pointers to
the CLI corpus. The node checkout row is excluded by name, and the two additive native routes
are listed apart from the Python rows. ``projects_files_cases.json`` points each recorded row at
its v3 case names. The waiver checks run over ``projects_files_waivers.json``, a fixture copy of
the shared waiver manifest, so the shared manifest gains no entry here. Every test first
requires the inventory, so none passes while it is absent.
"""

from __future__ import annotations

import copy
import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from scripts import parity_waivers
from tests.contracts import pilot_family

CONTRACTS_DIR = Path(__file__).resolve().parent
INVENTORY_PATH = CONTRACTS_DIR / "projects_files_inventory.json"
CASES_PATH = CONTRACTS_DIR / "projects_files_cases.json"
WAIVER_FIXTURE = CONTRACTS_DIR / "projects_files_waivers.json"

# The family's ledger selectors: its project, file, attachment and tool rows, and the CLI rows.
SELECTORS = (
    re.compile(r"^HTTP (POST|PUT|PATCH|DELETE) /api/projects"),
    re.compile(r"^HTTP GET /api/projects(/\{project_id\}(/checkouts)?)?$"),
    re.compile(r"^HTTP \S+ /api/files/"),
    re.compile(r"^HTTP \S+ /api/chat/attachments"),
    re.compile(r"^MCP gobby-hub:list_all_projects$"),
    re.compile(r"^MCP stdio gobby:init_project$"),
    re.compile(r"^CLI gobby (projects|files)( |$)"),
)
INVENTORY_SIZE = 36
CLI_POINTERS = 11
# The node checkout row matches no selector; the inventory still names it as excluded, because
# its node endpoint owner records it.
EXCLUDED = ("HTTP POST /api/nodes/checkouts",)
API_DOCS = re.compile(r"/(docs|redoc|openapi\.json)(/|$)")
ADDITIVE = ("HTTP GET /api/projects/_inventory", "HTTP POST /api/nodes/admission")
PROJECT_ROUTE_KEYS = (
    "HTTP GET /api/projects",
    "HTTP POST /api/projects/init",
    "HTTP GET /api/projects/{project_id}",
    "HTTP GET /api/projects/{project_id}/checkouts",
    "HTTP POST /api/projects/{project_id}/checkouts",
    "HTTP POST /api/projects/{project_id}/checkouts/{machine_id}/rebind",
    "HTTP PUT /api/projects/{project_id}",
    "HTTP PATCH /api/projects/{project_id}",
    "HTTP DELETE /api/projects/{project_id}",
    "HTTP POST /api/projects/{project_id}/purge",
    "MCP gobby-hub:list_all_projects",
    "MCP stdio gobby:init_project",
)
FILE_ROUTE_KEYS = (
    "HTTP GET /api/files/projects",
    "HTTP GET /api/files/tree",
    "HTTP GET /api/files/read",
    "HTTP GET /api/files/image",
    "HTTP POST /api/files/write",
    "HTTP GET /api/files/git-status",
    "HTTP GET /api/files/git-diff",
    "HTTP GET /api/files/user-md",
    "HTTP PUT /api/files/user-md",
    "HTTP POST /api/chat/attachments",
    "HTTP GET /api/chat/attachments/limits",
    "HTTP GET /api/chat/attachments/{attachment_id}/content",
    "HTTP DELETE /api/chat/attachments/{attachment_id}",
)
FILES_FAMILY = "files_hub"
DIVERGENCES = {
    "projects.projects-put.cross-store-recovery": "HTTP PUT /api/projects/{project_id}",
    "projects.projects-patch.cross-store-recovery": "HTTP PATCH /api/projects/{project_id}",
}
_TREE, _READ, _WRITE = (
    "HTTP GET /api/files/tree",
    "HTTP GET /api/files/read",
    "HTTP POST /api/files/write",
)
_CONTENT = "HTTP GET /api/chat/attachments/{attachment_id}/content"
# Every planned divergence of the contract's table, each with the surface it changes. The waiver
# fixture holds only the project-route ones; the rest land with their own activation commits.
PLANNED = {
    **DIVERGENCES,
    "projects.attachment-content.held-descriptor": _CONTENT,
    "projects.files-tree.held-descriptor": _TREE,
    "projects.files-read.held-descriptor": _READ,
    "projects.files-image.held-descriptor": "HTTP GET /api/files/image",
    "projects.files-write.held-descriptor": _WRITE,
    "projects.files-tree.nul-membership": _TREE,
    "projects.files-tree.non-utf8-refusal": _TREE,
    "projects.files-read.safe-io-error": _READ,
    "projects.files-write.safe-io-error": _WRITE,
    "projects.files-write.atomic-publication": _WRITE,
    "projects.files-git-status.safe-spawn-error": "HTTP GET /api/files/git-status",
    "projects.files-git-diff.safe-spawn-error": "HTTP GET /api/files/git-diff",
    "projects.user-get.hub-namespace": "HTTP GET /api/files/user-md",
    "projects.user-put.hub-namespace": "HTTP PUT /api/files/user-md",
    "projects.attachment-upload.hub-namespace-layout": "HTTP POST /api/chat/attachments",
    "projects.attachment-limits.hub-namespace": "HTTP GET /api/chat/attachments/limits",
    "projects.attachment-content.hub-namespace-layout": _CONTENT,
    "projects.attachment-delete.hub-namespace-layout": (
        "HTTP DELETE /api/chat/attachments/{attachment_id}"
    ),
    "projects.files-migrate.final-layout": "CLI gobby files migrate",
}
# The metadata refusals are Python's own answers once the writers refuse, so no entry waives them.
UNWAIVED = (
    "projects.projects-put.metadata-refusal",
    "projects.projects-patch.metadata-refusal",
)


def _inventory() -> dict[str, Any]:
    assert INVENTORY_PATH.is_file(), "the projects and files inventory is not written"
    document = json.loads(INVENTORY_PATH.read_text())
    assert isinstance(document, dict), "the projects and files inventory is not an object"
    return document


def _rows(inventory: Mapping[str, Any]) -> list[dict[str, Any]]:
    rows = inventory.get("rows")
    assert isinstance(rows, list), "the inventory has no row list"
    return [row for row in rows if isinstance(row, dict)]


def _index() -> dict[str, list[str]]:
    assert CASES_PATH.is_file(), "the projects and files case index is not written"
    document = json.loads(CASES_PATH.read_text())
    cases = document.get("cases") if isinstance(document, dict) else None
    assert isinstance(cases, dict), "the case index has no cases object"
    return {str(key): [str(name) for name in names] for key, names in cases.items()}


def _expected_keys() -> set[str]:
    return {key for key in pilot_family.ledger_keys() if any(s.match(key) for s in SELECTORS)}


def _recorded() -> dict[str, dict[str, Any]]:
    cases = pilot_family.family_cases("projects")
    return {str(case["name"]): case for case in cases}


def _surfaces(inventory: Mapping[str, Any]) -> set[str]:
    return {str(row.get("key")) for row in _rows(inventory)}


def _write_fixture(tmp_path: Path, entries: list[dict[str, Any]]) -> Path:
    path = tmp_path / "waivers.json"
    path.write_text(json.dumps({"schema_version": 1, "waivers": entries}))
    return path


def _fixture_entries() -> list[dict[str, Any]]:
    document = json.loads(WAIVER_FIXTURE.read_text())
    entries: list[dict[str, Any]] = document["waivers"]
    return entries


def _refused_copies(
    tmp_path: Path, checks: Mapping[str, tuple[list[dict[str, Any]], set[str]]], surfaces: set[str]
) -> dict[str, bool]:
    """Whether the loader refuses each fixture copy, written to its own directory."""
    refused: dict[str, bool] = {}
    for label, (entries, additive) in checks.items():
        directory = tmp_path / label
        directory.mkdir()
        refused[label] = _refused(_write_fixture(directory, entries), surfaces, additive)
    return refused


def _refused(path: Path, surfaces: set[str], additive: set[str]) -> bool:
    try:
        parity_waivers.load_waivers(path, surfaces=surfaces, additive_surfaces=additive)
    except parity_waivers.WaiverError:
        return True
    return False


def test_inventory_is_complete() -> None:
    inventory = _inventory()
    rows = _rows(inventory)
    keys = [str(row.get("key")) for row in rows]
    expected = _expected_keys()
    assert len(expected) == INVENTORY_SIZE, f"the ledger selectors give {len(expected)} keys"
    assert len(keys) == len(set(keys)), "the inventory lists a key twice"
    assert set(keys) == expected, (
        f"inventory keys differ: missing {sorted(expected - set(keys))}, "
        f"extra {sorted(set(keys) - expected)}"
    )
    excluded = [str(row.get("key")) for row in inventory.get("excluded", [])]
    assert excluded == list(EXCLUDED), f"the inventory excludes {excluded}"
    assert not set(EXCLUDED) & expected, "an excluded key matches a selector"
    assert not [key for key in keys if API_DOCS.search(key)], "the inventory lists API docs rows"
    wrong: list[str] = []
    for row in rows:
        cli = str(row.get("key")).startswith("CLI ")
        pointer = row.get("pointer")
        if cli and (row.get("cases") is not False or not isinstance(pointer, str) or not pointer):
            wrong.append(f"{row.get('key')}: a CLI row is not a pointer")
        if not cli and (row.get("cases") is not True or pointer is not None):
            wrong.append(f"{row.get('key')}: a recorded row carries no cases")
    assert not wrong, f"inventory rows of the wrong form: {wrong}"
    pointers = [row for row in rows if row.get("cases") is False]
    assert len(pointers) == CLI_POINTERS, f"the inventory has {len(pointers)} CLI pointers"
    additive = [str(entry.get("surface")) for entry in inventory.get("additive", [])]
    assert sorted(additive) == sorted(ADDITIVE), f"the inventory's additive surfaces: {additive}"
    assert not set(additive) & (set(keys) | set(pilot_family.ledger_keys())), (
        "an additive surface has a Python ledger row"
    )


def test_python_cases_match() -> None:
    inventory = _inventory()
    index = _index()
    recorded = _recorded()
    rows = {str(row.get("key")): row for row in _rows(inventory)}
    stray = sorted(key for key in index if rows.get(key, {}).get("cases") is not True)
    assert not stray, f"the case index names rows the inventory does not record: {stray}"
    wrong: list[str] = []
    for key in PROJECT_ROUTE_KEYS:
        names = index.get(key, [])
        if not names:
            wrong.append(f"{key}: no case")
        for name in names:
            case = recorded.get(name)
            if case is None:
                wrong.append(f"{key}: {name} is not a recorded projects case")
            elif case.get("ledger_key") != key:
                wrong.append(f"{key}: {name} records {case.get('ledger_key')}")
            elif "waiver" in case:
                wrong.append(f"{key}: {name} is waived, not exact")
    unlisted = sorted(
        name
        for name, case in recorded.items()
        if name not in index.get(str(case.get("ledger_key")), [])
    )
    if unlisted:
        wrong.append(f"recorded projects cases missing from the index: {unlisted}")
    assert not wrong, f"the case index does not match the recorded cases: {wrong}"


def test_file_and_attachment_rows_point_at_their_recorded_cases() -> None:
    inventory = _inventory()
    index = _index()
    recorded = {str(case["name"]): case for case in pilot_family.family_cases(FILES_FAMILY)}
    owners = {str(row.get("key")): row.get("owner") for row in _rows(inventory)}
    wrong = [
        f"{key}: owned by {owners.get(key)}"
        for key in FILE_ROUTE_KEYS
        if owners.get(key) != FILES_FAMILY
    ]
    for key in FILE_ROUTE_KEYS:
        names = index.get(key, [])
        if not names:
            wrong.append(f"{key}: no case")
        for name in names:
            case = recorded.get(name)
            if case is None:
                wrong.append(f"{key}: {name} is not a recorded {FILES_FAMILY} case")
            elif case.get("ledger_key") != key:
                wrong.append(f"{key}: {name} records {case.get('ledger_key')}")
            elif "waiver" in case or "native_response" in case:
                wrong.append(f"{key}: {name} is waived, not exact")
    unlisted = sorted(
        name
        for name, case in recorded.items()
        if name not in index.get(str(case.get("ledger_key")), [])
    )
    if not recorded:
        wrong.append(f"no {FILES_FAMILY} case is recorded")
    if unlisted:
        wrong.append(f"recorded {FILES_FAMILY} cases missing from the index: {unlisted}")
    assert not wrong, f"the file and attachment rows do not match their cases: {wrong}"


def test_waivers_are_specific_and_keep_cases_exact(tmp_path: Path) -> None:
    inventory = _inventory()
    surfaces = _surfaces(inventory)
    marked = {
        str(entry.get("id")): str(entry.get("surface"))
        for entry in inventory.get("divergences", [])
        if isinstance(entry, Mapping) and entry.get("lands_in")
    }
    assert marked == PLANNED, f"the inventory marks the divergences {marked}"
    waivers = parity_waivers.load_waivers(WAIVER_FIXTURE, surfaces=surfaces)
    assert set(waivers) == set(DIVERGENCES), f"the waiver fixture holds {sorted(waivers)}"
    assert not set(UNWAIVED) & set(waivers), "the fixture waives a metadata refusal"
    index = _index()
    recorded = _recorded()
    wrong: list[str] = []
    for waiver_id, surface in DIVERGENCES.items():
        for key, names in index.items():
            for name in names:
                request = recorded.get(name, {}).get("request") or {}
                method, path = str(request.get("method", "")), str(request.get("path", ""))
                try:
                    parity_waivers.cite_waiver(
                        waivers, waiver_id, kind="http", method=method, path=path
                    )
                    cited = True
                except parity_waivers.WaiverError:
                    cited = False
                if cited != (key == surface):
                    wrong.append(f"{waiver_id} cited by {name}: {cited}")
    assert not wrong, f"the waivers cover the wrong cases: {wrong}"
    broad = copy.deepcopy(_fixture_entries())
    broad[0]["surface"] = "HTTP PUT /api/projects"
    uncited = copy.deepcopy(_fixture_entries())
    uncited[0]["decision"] = "plan section 4.6"
    unknown = copy.deepcopy(_fixture_entries())
    unknown[0]["surface"] = "HTTP PUT /api/projects/{project_id}/name"
    checks: dict[str, tuple[list[dict[str, Any]], set[str]]] = {
        "broad": (broad, set()),
        "uncited": (uncited, set()),
        "unknown": (unknown, set()),
    }
    refused = _refused_copies(tmp_path, checks, surfaces)
    assert refused == {"broad": True, "uncited": True, "unknown": True}, (
        f"the loader refuses malformed fixture copies: {refused}"
    )


def test_native_extensions_have_explicit_provenance(tmp_path: Path) -> None:
    inventory = _inventory()
    surfaces = _surfaces(inventory)
    additive = [entry for entry in inventory.get("additive", []) if isinstance(entry, Mapping)]
    unproven = [
        str(entry.get("surface"))
        for entry in additive
        if entry.get("built") is not False or not str(entry.get("evidence") or "").strip()
    ]
    assert not unproven, f"additive surfaces without an unbuilt state and evidence: {unproven}"
    native = [entry for entry in _fixture_entries() if entry["id"].endswith(".native-extension")]
    assert not native, "the waiver fixture holds a native-extension entry for an unbuilt route"
    declared = {str(entry.get("surface")) for entry in additive}
    entry: dict[str, Any] = {
        "id": "projects.projects-inventory.native-extension",
        "surface": ADDITIVE[0],
        "behaviour": "The native daemon answers the inventory route that Python never had",
        "decision": ".gobby/plans/gdaemon-projects-files-docs-family.md#4.1",
        "replacement": "The native inventory test is the readiness evidence",
    }
    on_python_row = {**entry, "surface": PROJECT_ROUTE_KEYS[0]}
    bad_citation = {**entry, "decision": "4.1"}
    checks: dict[str, tuple[list[dict[str, Any]], set[str]]] = {
        "uncovered": (_fixture_entries(), declared),
        "python_row": ([*_fixture_entries(), on_python_row], {PROJECT_ROUTE_KEYS[0]}),
        "bad_citation": ([*_fixture_entries(), bad_citation], {ADDITIVE[0]}),
        "undeclared": ([*_fixture_entries(), entry], set()),
    }
    checks["provenanced"] = ([*_fixture_entries(), entry], {ADDITIVE[0]})
    refused = _refused_copies(tmp_path, checks, surfaces)
    assert refused == {**dict.fromkeys(checks, True), "provenanced": False}, (
        f"the loader refuses native-extension entries without provenance: {refused}"
    )
