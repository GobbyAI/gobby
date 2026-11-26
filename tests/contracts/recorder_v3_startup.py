"""Startup appliers for pilot families: definitions, MCP servers, git histories and pre-start SQL.

Every rule is created with the tag ``synthetic`` and never ``default``; a rule entry may carry
``source`` and ``enabled``. Agents and pipelines are written through their own managers. Each
definition is validated through its model first and refused when the model would change it.
Every daemon-side call a definition declares is checked against the send policy's
``daemon_side`` list before the daemon starts.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase

PILOT_STARTUP_KEYS = frozenset(
    {
        "definitions",
        "mcp_servers",
        "break_glass",
        "git_histories",
        "sql",
        "engines",
        "code_index_project",
    }
)
DEFINITION_KINDS = ("rules", "agents", "pipelines")
# Startup keys applied as daemon environment variables, never as rows: key to (variable, value).
DAEMON_VARIABLE_KEYS = {"keep_cors_origins": ("GOBBY_TEST_KEEP_CORS_ORIGINS", "1")}
SYNTHETIC_TAG = "synthetic"
_INVENTORY_TABLES = {
    "rules": "rule_definitions",
    "agents": "agent_definitions",
    "pipelines": "pipeline_definitions",
}


class StartupError(ValueError):
    """A startup entry is unknown, a definition would change under the model, or a call is unlisted."""


def _model(kind: str) -> Any:
    if kind == "rules":
        from gobby.workflows.definitions import RuleDefinitionBody

        return RuleDefinitionBody
    if kind == "agents":
        from gobby.workflows.agent_models import AgentDefinitionBody

        return AgentDefinitionBody
    if kind == "pipelines":
        from gobby.workflows.pipeline_models import PipelineDefinition

        return PipelineDefinition
    raise StartupError(f"unknown definition kind {kind!r}")


def validate_definition(kind: str, body: Mapping[str, Any]) -> None:
    """Refuse a definition whose model dump differs from what was declared."""
    from pydantic import ValidationError

    model = _model(kind)
    try:
        validated = model.model_validate(dict(body))
    except ValidationError as error:
        raise StartupError(
            f"the {kind} body does not validate: {error.errors()[0]['msg']}"
        ) from error
    dumped = validated.model_dump(mode="json", exclude_unset=True)
    if json.dumps(dumped, sort_keys=True) != json.dumps(dict(body), sort_keys=True):
        raise StartupError(f"the {kind} body changes under the model")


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
                found.append({"kind": "run_command", "argv": list(effect.get("command") or [])})
    for entry in definitions.get("pipelines", []) or []:
        for step in (entry.get("definition") or {}).get("steps", []) or []:
            mcp = step.get("mcp")
            if isinstance(mcp, Mapping):
                found.append(
                    {
                        "kind": "pipeline_mcp_step",
                        "pipeline": entry.get("name"),
                        "server": mcp.get("server"),
                        "tool": mcp.get("tool"),
                    }
                )
    return found


def check_daemon_side_calls(
    definitions: Mapping[str, Any], *, policy: Mapping[str, Any]
) -> list[str]:
    """Every ``mcp_call``, pipeline mcp step and ``run_command`` not on the ``daemon_side`` list.

    A listed entry admits a call when every key the entry names has the call's value. Every
    call entry names at least its server and tool, and a pipeline step entry may also name its
    pipeline, so a call that differs in any named key stays refused.
    """
    listed = [dict(item) for item in policy.get("daemon_side", [])]
    problems: list[str] = []
    for call in _daemon_side_entries(definitions):
        if not any(all(call.get(key) == value for key, value in item.items()) for item in listed):
            problems.append(f"the daemon-side call {call} is not on the daemon_side list")
    return problems


def _create_arguments(entry: Mapping[str, Any]) -> dict[str, Any]:
    """The manager ``create`` arguments of an agent or pipeline entry."""
    arguments: dict[str, Any] = {
        "name": str(entry["name"]),
        "definition_json": dict(entry["definition"]),
        "tags": [SYNTHETIC_TAG],
    }
    for key in ("source", "enabled"):
        if key in entry:
            arguments[key] = entry[key]
    return arguments


def apply_pilot_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    policy: Mapping[str, Any] | None = None,
) -> None:
    """Apply the pilot startup keys of ``entry`` before the daemon starts.

    Every definition is validated before any is written, so a refused entry writes no row.
    """
    from gobby.storage.definitions.agents import AgentDefinitionManager
    from gobby.storage.definitions.pipelines import PipelineDefinitionManager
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
    for other in ("mcp_servers", "break_glass", "sql"):
        if other in entry:
            raise StartupError(f"the {other} startup key is applied by the family that declares it")
    if "git_histories" in entry:
        from tests.contracts.recorder_v3_git import GitHistoryError, apply_git_histories

        try:
            apply_git_histories(entry["git_histories"] or {}, run_root=project_root)
        except GitHistoryError as error:
            raise StartupError(str(error)) from error
    for kind in DEFINITION_KINDS:
        for item in definitions.get(kind, []) or []:
            validate_definition(kind, item["definition"])
    rules = RuleDefinitionManager(database)
    for rule in definitions.get("rules", []) or []:
        rules.create(**rule_create_arguments(rule))
    agents = AgentDefinitionManager(database)
    for agent in definitions.get("agents", []) or []:
        agents.create(**_create_arguments(agent))
    pipelines = PipelineDefinitionManager(database)
    for pipeline in definitions.get("pipelines", []) or []:
        pipelines.create(**_create_arguments(pipeline))
    if "engines" in entry:
        from tests.contracts.recorder_v3_engines import apply_engines

        apply_engines(
            entry["engines"],
            database=database,
            home=home,
            project_root=project_root,
            machine_id=machine_id,
        )
    if "code_index_project" in entry:
        from tests.contracts.recorder_v3_code_index import prepare_code_index_project

        prepare_code_index_project(
            entry["code_index_project"],
            database=database,
            run_root=project_root,
            machine_id=machine_id,
        )


def apply_family_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
) -> None:
    """Apply one daemon's whole startup entry: the landed keys, then the pilot keys.

    The code-index family applies its own ``sql`` seed files, last, against the database the
    other keys have written; for any other family ``sql`` stays with the pilot applier.
    """
    from tests.contracts.recorder_v3_support import apply_startup

    landed = {
        key: value
        for key, value in entry.items()
        if key not in PILOT_STARTUP_KEYS and key not in DAEMON_VARIABLE_KEYS
    }
    own_sql = "code_index_project" in entry
    pilot = {
        key: value
        for key, value in entry.items()
        if key in PILOT_STARTUP_KEYS and not (own_sql and key == "sql")
    }
    apply_startup(landed, database=database, home=home, machine_id=machine_id)
    if pilot:
        apply_pilot_startup(
            pilot,
            database=database,
            home=home,
            project_root=project_root,
            machine_id=machine_id,
        )
    if own_sql and entry.get("sql"):
        from tests.contracts.recorder_v3_code_index import apply_startup_sql

        apply_startup_sql(entry["sql"], database=database)


def daemon_variables(entry: Mapping[str, Any] | None) -> dict[str, str]:
    """The child-map variables a startup entry adds to its daemon's environment."""
    return dict(
        DAEMON_VARIABLE_KEYS[key]
        for key in sorted(DAEMON_VARIABLE_KEYS)
        if (entry or {}).get(key) is True
    )


def definition_inventory(database: PostgresHubDatabase) -> dict[str, list[str]]:
    """The live definition names in the run database, by kind."""
    inventory: dict[str, list[str]] = {}
    with database.transaction() as connection:
        for kind, table in _INVENTORY_TABLES.items():
            rows = connection.execute(
                f"SELECT name FROM {table} WHERE deleted_at IS NULL ORDER BY name"
            ).fetchall()
            inventory[kind] = [str(row["name"]) for row in rows]
    return inventory
