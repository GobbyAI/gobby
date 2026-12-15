"""Every MCP tool a bundled definition calls is one the gateway serves.

Bundled pipelines and rules are example content. The engine runs whatever they name, so a
structured reference to a tool the gateway no longer lists would fail only at run time.
The tool list is the recorded gateway contract (``GET /api/mcp/tools``); a server absent
from that recording is outside this check. Files are enumerated, never named.
"""

from __future__ import annotations

import json
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
import yaml

from gobby.workflows.sync_pipelines import get_bundled_pipelines_path, iter_bundled_pipeline_files
from gobby.workflows.sync_rules import _iter_active_rule_files, get_bundled_rules_paths

pytestmark = pytest.mark.unit

GATEWAY_TOOLS = Path(__file__).parents[1] / "contracts" / "v3" / "gateway_tools_all.json"


def _served_tools() -> dict[str, set[str]]:
    case = json.loads(GATEWAY_TOOLS.read_text())
    tools: dict[str, list[dict[str, Any]]] = case["response"]["body"]["tools"]
    return {server: {entry["name"] for entry in entries} for server, entries in tools.items()}


def _pipeline_refs(node: object) -> Iterator[tuple[str, str]]:
    if isinstance(node, dict):
        mcp = node.get("mcp")
        if isinstance(mcp, dict) and isinstance(mcp.get("server"), str):
            yield mcp["server"], str(mcp.get("tool"))
        for value in node.values():
            yield from _pipeline_refs(value)
    elif isinstance(node, list):
        for value in node:
            yield from _pipeline_refs(value)


def _rule_refs(node: object) -> Iterator[tuple[str, str]]:
    if isinstance(node, dict):
        if node.get("type") == "mcp_call" and isinstance(node.get("server"), str):
            yield node["server"], str(node.get("tool"))
        for value in node.values():
            yield from _rule_refs(value)
    elif isinstance(node, list):
        for value in node:
            yield from _rule_refs(value)


def _bundled_refs() -> Iterator[tuple[Path, str, str]]:
    for path in iter_bundled_pipeline_files(get_bundled_pipelines_path()):
        for server, tool in _pipeline_refs(yaml.safe_load(path.read_text())):
            yield path, server, tool
    for _, path in _iter_active_rule_files(get_bundled_rules_paths()):
        for server, tool in _rule_refs(yaml.safe_load(path.read_text())):
            yield path, server, tool


def test_bundled_mcp_references_resolve_on_the_gateway() -> None:
    served = _served_tools()
    checked = 0
    unresolved: list[str] = []
    for path, server, tool in _bundled_refs():
        if server not in served:
            continue
        checked += 1
        if tool not in served[server]:
            unresolved.append(f"{path.name}: {server}:{tool}")
    assert checked > 0, "no bundled MCP reference was checked"
    assert not unresolved, unresolved
