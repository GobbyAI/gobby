"""Startup appliers for pilot families: definitions, MCP servers, git histories and pre-start SQL.

Every rule is created with the tag ``synthetic`` and never ``default``; a rule entry may carry
``source`` and ``enabled``. Every daemon-side call a definition declares is checked against the
send policy's ``daemon_side`` list before the daemon starts.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase

PILOT_STARTUP_KEYS = frozenset(
    {"definitions", "mcp_servers", "break_glass", "git_histories", "sql"}
)
DEFINITION_KINDS = ("rules", "agents", "pipelines")
SYNTHETIC_TAG = "synthetic"


class StartupError(ValueError):
    """A startup entry is unknown, a definition would change under the model, or a call is unlisted."""


def validate_definition(kind: str, body: Mapping[str, Any]) -> None:
    """Refuse a definition whose model dump differs from what was declared."""
    if kind != "rules":
        raise StartupError(f"definitions of kind {kind!r} are applied by their family")
    from pydantic import ValidationError

    from gobby.workflows.definitions import RuleDefinitionBody

    try:
        model = RuleDefinitionBody.model_validate(dict(body))
    except ValidationError as error:
        raise StartupError(
            f"the rule body does not validate: {error.errors()[0]['msg']}"
        ) from error
    dumped = model.model_dump(mode="json", exclude_unset=True)
    if json.dumps(dumped, sort_keys=True) != json.dumps(dict(body), sort_keys=True):
        raise StartupError("the rule body changes under the model")


def rule_create_arguments(entry: Mapping[str, Any]) -> dict[str, Any]:
    """The keyword arguments a rule entry passes to the rule manager's ``create``."""
    arguments: dict[str, Any] = {
        "name": str(entry["name"]),
        "definition_json": dict(entry["definition"]),
        "tags": [SYNTHETIC_TAG],
    }
    if "source" in entry:
        arguments["source"] = entry["source"]
    if "enabled" in entry:
        arguments["enabled"] = bool(entry["enabled"])
    return arguments


def _daemon_side_entries(definitions: Mapping[str, Any]) -> list[dict[str, Any]]:
    found: list[dict[str, Any]] = []
    for entry in definitions.get("rules", []) or []:
        for effect in (entry.get("definition") or {}).get("effects", []) or []:
            if effect.get("type") == "mcp_call":
                found.append(
                    {"kind": "mcp_call", "server": effect.get("server"), "tool": effect.get("tool")}
                )
            elif effect.get("type") == "run_command":
                found.append({"kind": "run_command", "argv": list(effect.get("argv") or [])})
    for entry in definitions.get("pipelines", []) or []:
        for step in (entry.get("definition") or {}).get("steps", []) or []:
            mcp = step.get("mcp")
            if isinstance(mcp, Mapping):
                found.append(
                    {
                        "kind": "pipeline_mcp_step",
                        "server": mcp.get("server"),
                        "tool": mcp.get("tool"),
                    }
                )
    return found


def check_daemon_side_calls(
    definitions: Mapping[str, Any], *, policy: Mapping[str, Any]
) -> list[str]:
    """Every ``mcp_call``, pipeline mcp step and ``run_command`` not on the ``daemon_side`` list."""
    listed = [dict(item) for item in policy.get("daemon_side", [])]
    problems: list[str] = []
    for call in _daemon_side_entries(definitions):
        if not any(all(item.get(key) == value for key, value in call.items()) for item in listed):
            problems.append(f"the daemon-side call {call} is not on the daemon_side list")
    return problems


def apply_pilot_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    policy: Mapping[str, Any] | None = None,
) -> None:
    """Apply the pilot startup keys of ``entry`` before the daemon starts."""
    from gobby.storage.definitions.rules import RuleDefinitionManager
    from tests.contracts import pilot_policy

    unknown = sorted(set(entry) - PILOT_STARTUP_KEYS)
    if unknown:
        raise StartupError(f"unknown startup key {unknown[0]!r}")
    definitions = entry.get("definitions", {}) or {}
    for kind in definitions:
        if kind not in DEFINITION_KINDS:
            raise StartupError(f"unknown definition kind {kind!r}")
    problems = check_daemon_side_calls(
        definitions, policy=policy if policy is not None else pilot_policy.load_policy()
    )
    if problems:
        raise StartupError(problems[0])
    for other in ("mcp_servers", "break_glass", "git_histories", "sql"):
        if other in entry:
            raise StartupError(f"the {other} startup key is applied by the family that declares it")
    rules = RuleDefinitionManager(database)
    for rule in definitions.get("rules", []) or []:
        validate_definition("rules", rule["definition"])
        rules.create(**rule_create_arguments(rule))
    for kind in ("agents", "pipelines"):
        if definitions.get(kind):
            validate_definition(kind, {})


def definition_inventory(database: PostgresHubDatabase) -> dict[str, list[str]]:
    """The definition names present in the run database by kind."""
    with database.transaction() as connection:
        rows = connection.execute(
            "SELECT name FROM rule_definitions WHERE deleted_at IS NULL ORDER BY name"
        ).fetchall()
    return {"rules": [str(row["name"]) for row in rows]}
