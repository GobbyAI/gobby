"""Replay targets for the catalog_tpl in-process cases.

A case names its target by a short name. ``sync_targets`` answers the target of ``sync.json``:
``sync`` (``sync_run.run_sync_case``) builds a synthetic template tree in a temporary directory
from the case's plain JSON (install-relative path to file text), points the sync entry points
at that tree, runs the case's steps on the given hub database, and answers each step's result
plus the registry rows the case reads, with generated ids and timestamps replaced by stable
labels. Each case starts from empty registry tables for the families it touches, so no case
depends on a case recorded before it.

``dryrun_targets`` answers the targets of ``dryrun.json`` (one synthetic definition through
the rule validation paths, the agent and pipeline dry runs, or the variables, MCP template and
prompt parsers) and ``generator.json`` (a synthetic tree through ``dryrun.generate``). They need
no database. ``record_family`` takes one mapping, so a recording passes the union of both.
"""

from __future__ import annotations

import functools
import tempfile
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

from gobby.storage.hub.protocol import HubDatabase
from gobby.workflows.rule_validation_yaml import validate_rule_yaml
from tests.contracts.catalog.catalog_tpl import dryrun, sync_run
from tests.contracts.catalog.corpus import jsonable


class _Inventory:
    """An MCP inventory a case scripts: servers and tools, or a failing query."""

    def __init__(self, spec: Mapping[str, Any]) -> None:
        self.spec = spec

    def get_available_servers(self) -> list[str]:
        if "fail" in self.spec:
            raise ConnectionError(str(self.spec["fail"]))
        return list(self.spec.get("tools", {}))

    async def list_tools(self) -> dict[str, list[dict[str, Any]]]:
        if "fail" in self.spec:
            raise ConnectionError(str(self.spec["fail"]))
        tools: Mapping[str, list[str]] = self.spec.get("tools", {})
        return {server: [{"name": name} for name in names] for server, names in tools.items()}


def _rule_generic(text: str, context: Mapping[str, Any] | None = None) -> list[Any]:
    reports = dryrun.scrub(jsonable(validate_rule_yaml(text, context=context)), {})
    return [{key: value for key, value in report.items() if key != "source"} for report in reports]


def _rule_sync(text: str, relative: str = "group/rule.yaml") -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="catalog-tpl-rule-") as scratch:
        root = Path(scratch)
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return dryrun.rule_file_output(root, path, digests=False)


def _agent(text: str, mcp: Mapping[str, Any] | None = None) -> dict[str, Any]:
    return dryrun.agent_output(text, None if mcp is None else _Inventory(mcp))


def _mcp_template(text: str) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="catalog-tpl-mcp-") as scratch:
        path = Path(scratch) / "template.yaml"
        path.write_text(text, encoding="utf-8")
        return dryrun.mcp_template_output(path)


def sync_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The targets ``sync.json`` names, each bound to ``db``, keyed by target name."""
    return {"sync": functools.partial(sync_run.run_sync_case, db)}


def dryrun_targets() -> dict[str, Callable[..., Any]]:
    """The targets ``dryrun.json`` and ``generator.json`` name, keyed by target name."""
    return {
        "rule_generic": _rule_generic,
        "rule_sync": _rule_sync,
        "agent": _agent,
        "pipeline": dryrun.pipeline_output,
        "variables": dryrun.variables_output,
        "mcp_template": _mcp_template,
        "prompt": dryrun.prompt_output,
        "generator": dryrun.generate_tree,
    }
