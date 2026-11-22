"""One pilot family of the v3 corpus: its cases, its files, its startup and its replay groups.

Case files are read raw and in manifest order, so a family with no recorded case gives an empty
list rather than an error; each family test opens by requiring its list to be non-empty. The
pin modules are resolved by name at call time, because the pin package is written with the
first recorded family.
"""

from __future__ import annotations

import importlib
import json
import re
import uuid
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

import yaml

if TYPE_CHECKING:
    from tests.contracts.pilot_replay import CaseDaemon

CONTRACTS_DIR = Path(__file__).resolve().parent
V3_DIR = CONTRACTS_DIR / "v3"
MANIFEST_PATH = V3_DIR / "manifest.json"
REPO_ROOT = CONTRACTS_DIR.parents[1]
BUNDLED_WORKFLOWS_DIR = REPO_ROOT / "src" / "gobby" / "install" / "shared" / "workflows"
LEDGER_PATH = REPO_ROOT / "docs" / "port" / "ledger.md"
PIN_PACKAGE = "tests.contracts.v3_pins"
UNDECLARED_PROBE_RULE = "synthetic-undeclared-probe"
_LEDGER_ROW = re.compile(r"^\| `([^`]+)` \|", re.MULTILINE)


def manifest() -> dict[str, Any]:
    """The v3 manifest as committed."""
    document: dict[str, Any] = json.loads(MANIFEST_PATH.read_text())
    return document


def family_cases(*families: str) -> list[dict[str, Any]]:
    """The committed cases of ``families``, in manifest order."""
    cases: list[dict[str, Any]] = []
    for file_name in manifest().get("cases", []):
        case: dict[str, Any] = json.loads((V3_DIR / str(file_name)).read_text())
        if case.get("family") in families:
            cases.append(case)
    return cases


def case_file_names(cases: Sequence[Mapping[str, Any]]) -> list[str]:
    """The case file name of each case."""
    return [f"{case['name']}.json" for case in cases]


def _referenced_yaml(node: Any) -> Iterator[Path]:
    if isinstance(node, Mapping):
        for value in node.values():
            yield from _referenced_yaml(value)
    elif isinstance(node, list):
        for value in node:
            yield from _referenced_yaml(value)
    elif isinstance(node, str) and node.endswith((".yaml", ".yml")):
        path = (V3_DIR / node).resolve()
        if path.is_file() and path.is_relative_to(V3_DIR):
            yield path


def family_files(cases: Sequence[Mapping[str, Any]], families: Sequence[str]) -> list[Path]:
    """Every file a family's cases are built from, the manifest and any YAML they name."""
    files: set[Path] = {MANIFEST_PATH}
    for case in cases:
        name = str(case["name"])
        files.add(V3_DIR / f"{name}.json")
        template = V3_DIR / "templates" / f"{name}.json"
        if template.is_file():
            files.add(template)
        for step in case.get("seed", []) or []:
            if isinstance(step, Mapping) and isinstance(step.get("sql"), str):
                files.add(V3_DIR / "seeds" / step["sql"])
        files.update(_referenced_yaml(case))
    document = manifest()
    for family in families:
        files.update(_referenced_yaml(document.get("startup", {}).get(family, {})))
        files.update(_referenced_yaml(document.get("groups", {}).get(family, {})))
    return sorted(path for path in files if path.is_file())


def startup(family: str) -> dict[str, Any]:
    """The family's startup entry, empty when the manifest declares none."""
    entry: dict[str, Any] = manifest().get("startup", {}).get(family, {}) or {}
    return entry


def groups(family: str) -> dict[str, dict[str, Any]]:
    """The family's named startup groups and their additions."""
    declared: dict[str, dict[str, Any]] = manifest().get("groups", {}).get(family, {}) or {}
    return declared


def definitions(entry: Mapping[str, Any], kind: str) -> list[dict[str, Any]]:
    """The definitions of one kind (``rules``, ``agents``, ``pipelines``) in a startup entry."""
    found = (entry.get("definitions") or {}).get(kind) or []
    return [dict(item) for item in found if isinstance(item, Mapping)]


def definition_names(entry: Mapping[str, Any], kind: str) -> set[str]:
    """The names of one kind of definition in a startup entry."""
    return {str(item.get("name")) for item in definitions(entry, kind)}


def bundled_definition_names() -> set[str]:
    """The names of the bundled rules, agents and pipelines, ``default`` excepted."""
    names: set[str] = set()
    for path in (BUNDLED_WORKFLOWS_DIR / "rules").rglob("*.yaml"):
        body = yaml.safe_load(path.read_text())
        if isinstance(body, dict) and isinstance(body.get("rules"), dict):
            names.update(str(name) for name in body["rules"])
    for subdir in ("agents", "pipelines"):
        for path in (BUNDLED_WORKFLOWS_DIR / subdir).rglob("*.yaml"):
            body = yaml.safe_load(path.read_text())
            if isinstance(body, dict) and isinstance(body.get("name"), str):
                names.add(body["name"])
    names.discard("default")
    return names


def bundled_name_findings(cases: Sequence[Mapping[str, Any]], families: Sequence[str]) -> list[str]:
    """One finding per family file that names a bundled definition."""
    from tests.contracts import rules_corpus

    return rules_corpus.find_bundled_name_mentions(
        family_files(cases, families), sorted(bundled_definition_names())
    )


def ledger_keys() -> list[str]:
    """Every surface key of the port ledger."""
    return _LEDGER_ROW.findall(LEDGER_PATH.read_text())


def pin(module: str | None, name: str) -> tuple[str, ...] | None:
    """A pinned file list of the pin package, or None while the module does not exist."""
    target = PIN_PACKAGE if module is None else f"{PIN_PACKAGE}.{module}"
    try:
        loaded = importlib.import_module(target)
    except ModuleNotFoundError:
        return None
    value = getattr(loaded, name, None)
    return None if value is None else tuple(str(item) for item in value)


def case_project_id(name: str) -> str:
    """The fixed project id a case's ``project`` seed creates."""
    from tests.contracts.recorder_v3_seeds import case_project_id as seeded

    return seeded(name)


def http_status(case: Mapping[str, Any]) -> int | None:
    """The recorded HTTP status of an http case."""
    response = case.get("response")
    status = response.get("status") if isinstance(response, Mapping) else None
    return status if isinstance(status, int) else None


def _tool_result(response: Any) -> Any:
    """The tool answer inside an MCP response: a REST body, or a JSON-RPC text content."""
    if isinstance(response, Mapping) and "result" in response and "jsonrpc" in response:
        result = response["result"]
        if isinstance(result, Mapping) and result.get("isError"):
            return {"success": False}
        for item in (result.get("content") if isinstance(result, Mapping) else None) or []:
            text = item.get("text") if isinstance(item, Mapping) else None
            if isinstance(text, str):
                try:
                    return json.loads(text)
                except ValueError:
                    return text
        return result
    return response


def succeeded(case: Mapping[str, Any]) -> bool:
    """Whether a recorded case shows the success of its surface rather than a refusal."""
    if case.get("kind") == "http":
        status = http_status(case)
        return status is not None and status < 400
    response = case.get("response")
    if isinstance(response, Mapping) and "error" in response and "jsonrpc" in response:
        return False
    answer = _tool_result(response)
    if isinstance(answer, Mapping):
        return answer.get("success") is not False and "error" not in answer
    return answer is not None


def recorded_rows(case: Mapping[str, Any], part: str) -> Iterator[tuple[str, Mapping[str, Any]]]:
    """Each recorded db_delta row of ``part`` (added, removed or changed) with its table."""
    for entry in case.get("db_delta", []) or []:
        recorded = entry.get("recorded") if isinstance(entry, Mapping) else None
        if not isinstance(recorded, Mapping):
            continue
        for row in recorded.get(part, []) or []:
            if isinstance(row, Mapping):
                yield str(entry.get("table")), row


def has_recorded_delta(case: Mapping[str, Any]) -> bool:
    """Whether any db_delta entry of the case recorded a row."""
    return any(
        True for part in ("added", "removed", "changed") for _row in recorded_rows(case, part)
    )


def request_body(case: Mapping[str, Any]) -> Any:
    """The body of an http case's request."""
    request = case.get("request")
    return request.get("body") if isinstance(request, Mapping) else None


@dataclass(frozen=True)
class InventoryCheck:
    """What a startup left in a migrated run database, and whether the control was seen."""

    undeclared: tuple[str, ...]
    control_flagged: bool


def _undeclared(entry: Mapping[str, Any], inventory: Mapping[str, Sequence[str]]) -> list[str]:
    found: list[str] = []
    for kind, names in inventory.items():
        declared = definition_names(entry, kind)
        found.extend(f"{kind}: {name}" for name in names if name not in declared)
    return found


def check_inventory(entry: Mapping[str, Any], scratch: Path) -> InventoryCheck:
    """Apply ``entry`` to a migrated run database and list each row it does not declare.

    A negative control then seeds one undeclared rule row; the check must name it.
    """
    from gobby.storage.definitions.rules import RuleDefinitionManager
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from tests.contracts import recorder_v3_startup
    from tests.contracts.recorder_daemon_v3 import _apply_schema
    from tests.contracts.recorder_v3 import open_run_database

    home = scratch / "schema-home"
    home.mkdir(parents=True, exist_ok=True)
    with open_run_database() as run:
        _apply_schema(run.url, home)
        database = PostgresHubDatabase(run.url)
        try:
            recorder_v3_startup.apply_pilot_startup(
                entry,
                database=database,
                home=scratch / "home",
                project_root=scratch / "project",
                machine_id=str(uuid.uuid4()),
            )
            undeclared = _undeclared(entry, recorder_v3_startup.definition_inventory(database))
            RuleDefinitionManager(database).create(
                UNDECLARED_PROBE_RULE,
                {"event": "before_tool", "effects": [{"type": "block", "reason": "probe"}]},
                tags=[recorder_v3_startup.SYNTHETIC_TAG],
            )
            control = _undeclared(entry, recorder_v3_startup.definition_inventory(database))
        finally:
            database.close()
    return InventoryCheck(
        undeclared=tuple(undeclared),
        control_flagged=any(UNDECLARED_PROBE_RULE in item for item in control),
    )


class ReplayGroups:
    """A module-scoped cache of group daemons for one replay target.

    The first case of a daemon group starts that group's run database and daemon from the
    family startup and the group's additions; ``close`` stops every daemon it started.
    """

    def __init__(self, families: Sequence[str], *, scratch: Path) -> None:
        self.families = tuple(families)
        self.scratch = scratch

    def daemon_for(self, case: Mapping[str, Any]) -> CaseDaemon:
        """The running daemon of the case's group, started on first use."""
        raise NotImplementedError("the group replay driver is not built yet")

    def close(self) -> None:
        """Stop every group daemon this cache started."""
        return None
