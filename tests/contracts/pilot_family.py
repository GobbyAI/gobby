"""One pilot family of the v3 corpus: its cases, its files, its startup and its inventory.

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
from typing import Any

import yaml

from tests.fixtures.bundled_references import bundled_references

CONTRACTS_DIR = Path(__file__).resolve().parent
V3_DIR = CONTRACTS_DIR / "v3"
MANIFEST_PATH = V3_DIR / "manifest.json"
REPO_ROOT = CONTRACTS_DIR.parents[1]
LEDGER_PATH = REPO_ROOT / "docs" / "port" / "ledger.md"
PIN_PACKAGE = "tests.contracts.v3_pins"
UNDECLARED_PROBE_RULE = "synthetic-undeclared-probe"
DISCOVERY_TOOLS = frozenset({"list_tools", "get_tool_schema"})
DISCOVERY_TEXT_FIELDS = frozenset({"brief", "description", "inputSchema"})
REST_TOOL_LISTING = "/api/mcp/tools"
REST_SERVER_TOOL_LISTING = re.compile(r"/api/mcp/[^/]+/tools")
REST_TOOL_SCHEMA = "/api/mcp/tools/schema"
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
    active: set[int] = set()
    pending = [(node, False)]
    while pending:
        current, leaving = pending.pop()
        if leaving:
            active.remove(id(current))
            continue
        if isinstance(current, (Mapping, list)):
            identity = id(current)
            if identity in active:
                raise ValueError("cyclic container in YAML reference scan")
            active.add(identity)
            pending.append((current, True))
        if isinstance(current, Mapping):
            pending.extend((child, False) for child in reversed(tuple(current.values())))
        elif isinstance(current, list):
            pending.extend((child, False) for child in reversed(current))
        elif isinstance(current, str) and current.endswith((".yaml", ".yml")):
            path = (V3_DIR / current).resolve()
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
            if isinstance(step, Mapping) and "sql" in step:
                from tests.contracts.recorder_v3_support import seed_sql_path

                files.add(seed_sql_path(step["sql"], seed_dir=V3_DIR / "seeds"))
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
    """What counts as naming a bundled item, from the shared scan source; never ``default``."""
    return set(bundled_references().excluding({"default"}).exact())


def _is_rest_discovery_route(method: Any, path: Any) -> bool:
    if not isinstance(path, str):
        return False
    if method == "GET":
        return path == REST_TOOL_LISTING or REST_SERVER_TOOL_LISTING.fullmatch(path) is not None
    return method == "POST" and path == REST_TOOL_SCHEMA


def is_discovery_case(case: Mapping[str, Any]) -> bool:
    """Whether a case reads the product's tool listing or a tool schema.

    That is a ``/mcp`` call of the gobby server's ``list_tools`` or ``get_tool_schema``, or a
    REST ``GET`` of the full or one server's tool listing, or a ``POST`` of the tool schema route.
    """
    invocation = case.get("invocation")
    request = case.get("request")
    if case.get("kind") == "http" and isinstance(request, Mapping):
        return _is_rest_discovery_route(request.get("method"), request.get("path"))
    return (
        case.get("kind") == "mcp"
        and isinstance(invocation, Mapping)
        and invocation.get("transport") == "http"
        and invocation.get("server") == "gobby"
        and invocation.get("tool") in DISCOVERY_TOOLS
    )


def _blank_discovery_text(node: Any) -> Any:
    root: list[Any] = [None]
    active: set[int] = set()
    pending: list[tuple[dict[Any, Any] | list[Any] | None, Any, Any]] = [(root, 0, node)]
    while pending:
        parent, key, value = pending.pop()
        if parent is None:
            active.remove(id(value))
            continue
        if isinstance(value, (Mapping, list)):
            identity = id(value)
            if identity in active:
                raise ValueError("cyclic container in discovery text scan")
            active.add(identity)
            pending.append((None, None, value))
        if isinstance(value, Mapping):
            mapping: dict[Any, Any] = {}
            parent[key] = mapping
            pending.extend(
                (mapping, child_key, "" if child_key in DISCOVERY_TEXT_FIELDS else child)
                for child_key, child in reversed(tuple(value.items()))
            )
        elif isinstance(value, list):
            sequence = [None] * len(value)
            parent[key] = sequence
            pending.extend((sequence, index, value[index]) for index in reversed(range(len(value))))
        else:
            parent[key] = value
    return root[0]


def _blank_text_content(item: Any) -> Any:
    text = item.get("text") if isinstance(item, Mapping) else None
    if not isinstance(text, str):
        return item
    try:
        parsed = json.loads(text)
    except ValueError:
        return item
    return {**item, "text": json.dumps(_blank_discovery_text(parsed), ensure_ascii=False)}


def name_scan_copy(case: Mapping[str, Any]) -> Mapping[str, Any]:
    """The case as the name scan reads it.

    In a discovery case the product's own tool text is no reference to a definition, so every
    ``brief``, ``description`` and ``inputSchema`` value is blanked in the answer: in a REST case
    its response body, in a ``/mcp`` case both copies, the JSON text content and the structured
    content. The request and every other part are kept as recorded.
    """
    response = case.get("response")
    if not is_discovery_case(case) or not isinstance(response, Mapping):
        return case
    if case.get("kind") == "http":
        if "body" not in response:
            return case
        return {**case, "response": {**response, "body": _blank_discovery_text(response["body"])}}
    result = response.get("result")
    if not isinstance(result, Mapping):
        return case
    blanked = dict(result)
    if isinstance(result.get("content"), list):
        blanked["content"] = [_blank_text_content(item) for item in result["content"]]
    if "structuredContent" in result:
        blanked["structuredContent"] = _blank_discovery_text(result["structuredContent"])
    return {**case, "response": {**response, "result": blanked}}


_CONTAINERS = (Mapping, list, tuple, set, frozenset)


def _decoded_strings(node: Any, seen: dict[int, Any] | None = None) -> Iterator[str]:
    """Every key and string value of a decoded document; a string holding JSON is opened.

    Mappings, lists, tuples and sets are each descended once, so an alias cycle ends. ``seen``
    holds every visited container, which keeps its id from being reused by a later one.
    """
    seen = {} if seen is None else seen
    pending = [(node, False)]
    while pending:
        current, is_key = pending.pop()
        if is_key:
            yield str(current)
            continue
        if isinstance(current, _CONTAINERS):
            if id(current) in seen:
                continue
            seen[id(current)] = current
        if isinstance(current, Mapping):
            for key, value in reversed(tuple(current.items())):
                pending.append((value, False))
                pending.append((key, True))
        elif isinstance(current, _CONTAINERS):
            pending.extend((item, False) for item in reversed(tuple(current)))
        elif isinstance(current, str):
            try:
                parsed = json.loads(current)
            except ValueError:
                parsed = None
            if isinstance(parsed, (Mapping, list)):
                pending.append((parsed, False))
            else:
                yield current


def _yaml_scan_text(path: Path, text: str) -> str:
    """A YAML file's raw text followed by the decoded keys and strings of each document.

    The raw text covers comments, anchor and alias labels and any node the decoded walk misses;
    the decoded strings cover a name behind an escape. A file that fails to load in any way is
    refused with its name, since only its raw text would be left to scan.
    """
    try:
        documents = list(yaml.safe_load_all(text))
    except Exception as error:
        raise ValueError(
            f"{path.name} does not load as YAML, so the bundled-name scan refuses it: {error}"
        ) from error
    decoded = "\n".join(line for document in documents for line in _decoded_strings(document))
    return f"{text}\n{decoded}"


def _scan_text(path: Path) -> str:
    text = path.read_text()
    if path.suffix in (".yaml", ".yml"):
        return _yaml_scan_text(path, text)
    if path.suffix != ".json":
        return text
    try:
        document = json.loads(text)
    except ValueError:
        return text
    if path.parent == V3_DIR and isinstance(document, Mapping):
        return name_scan_text(document)
    return "\n".join(_decoded_strings(document))


def name_scan_text(case: Mapping[str, Any]) -> str:
    """The text the name scan reads for a case: its decoded strings, one per line.

    Word boundaries come from the decoded values, never from escaped JSON text, so a name right
    after a newline, a tab or a non-ASCII character is still a whole token.
    """
    return "\n".join(_decoded_strings(name_scan_copy(case)))


def bundled_name_findings(cases: Sequence[Mapping[str, Any]], families: Sequence[str]) -> list[str]:
    """One finding per family file that names a bundled definition.

    Every JSON file is read as its decoded keys and strings, a case file through
    ``name_scan_text``; a YAML file as its raw text plus its decoded strings. A YAML file that
    fails to load raises ``ValueError`` naming the file.
    """
    from tests.contracts import rules_corpus

    return rules_corpus.find_bundled_name_mentions_in_texts(
        ((path.name, _scan_text(path)) for path in family_files(cases, families)),
        sorted(bundled_definition_names()),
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


def undeclared_rows(entry: Mapping[str, Any], inventory: Mapping[str, Sequence[str]]) -> list[str]:
    """Each inventory row, as ``<kind>: <name>``, that the startup entry does not declare."""
    return _undeclared(entry, inventory)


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
            recorder_v3_startup.apply_family_startup(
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
