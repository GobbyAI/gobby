"""Startup appliers for pilot families: definitions, MCP servers, git histories and pre-start SQL.

Every rule is created with the tag ``synthetic`` and never ``default``; a rule entry may carry
``source`` and ``enabled``. Agents and pipelines are written through their own managers. Each
definition is validated through its model first and refused when the model would change it.
Every daemon-side call a definition declares is checked against the send policy's
``daemon_side`` list before the daemon starts.

MCP server rows are stored as global servers through the server manager, with ``@python@``
resolved to the running interpreter and ``@fixtures@`` to the contracts directory on a copy, so
the declared entry keeps its placeholders. Startup ``sql`` files run in listed order, each in
its own transaction, after the rows above are written and before the daemon starts.

``break_glass: true`` ensures the run home's break-glass credential before the daemon starts,
so the registry seeded from the run home holds its value before the first case.

``files_home_files`` writes its files under the run home's files root before the daemon starts
(``recorder_v3_files_home``).
"""

from __future__ import annotations

import json
import sys
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any

import psycopg

from gobby.storage.hub.postgres import PostgresHubDatabase

# A startup key that leaves the family project holding no bundled definition copy.
SYNTHETIC_ONLY_KEY = "synthetic_only"
PILOT_STARTUP_KEYS = frozenset(
    {
        "definitions",
        "mcp_servers",
        "break_glass",
        "git_histories",
        "sql",
        "engines",
        "code_index_project",
        "files_home_files",
        SYNTHETIC_ONLY_KEY,
    }
)
DEFINITION_KINDS = ("rules", "agents", "pipelines")
# Startup keys applied as daemon environment variables, never as rows: key to (variable, value).
DAEMON_VARIABLE_KEYS = {"keep_cors_origins": ("GOBBY_TEST_KEEP_CORS_ORIGINS", "1")}
SYNTHETIC_TAG = "synthetic"
CONTRACTS_DIR = Path(__file__).resolve().parent
# The run-time placeholders a startup MCP server's command and arguments may hold.
RUN_PLACEHOLDERS = {"@python@": sys.executable, "@fixtures@": str(CONTRACTS_DIR)}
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


def _resolve_run_placeholders(text: str) -> str:
    for placeholder, value in RUN_PLACEHOLDERS.items():
        text = text.replace(placeholder, value)
    return text


def mcp_server_upsert_arguments(row: Mapping[str, Any]) -> dict[str, Any]:
    """The server manager ``upsert`` arguments of one startup row, placeholders resolved.

    The row is read, never changed; a key outside the loader's list is refused.
    """
    from gobby.storage.projects import GLOBAL_PROJECT_ID
    from tests.contracts.corpus_v3 import STARTUP_MCP_KEYS

    unknown = sorted(set(row) - STARTUP_MCP_KEYS)
    if unknown:
        raise StartupError(f"the mcp_servers row takes no key {unknown[0]!r}")
    if not all(isinstance(row.get(key), str) and row[key] for key in ("name", "transport")):
        raise StartupError("an mcp_servers row needs a name and a transport")
    arguments: dict[str, Any] = {key: row[key] for key in sorted(row)}
    arguments["project_id"] = GLOBAL_PROJECT_ID
    if "command" in row:
        arguments["command"] = _resolve_run_placeholders(str(row["command"]))
    if "args" in row:
        arguments["args"] = [_resolve_run_placeholders(str(arg)) for arg in row["args"]]
    return arguments


def _startup_sql_paths(names: Any, seed_dir: Path) -> list[tuple[str, Path]]:
    """Each listed startup sql file under ``seed_dir``; a misnamed or missing file is refused."""
    if not isinstance(names, list):
        raise StartupError("the sql startup key lists .sql file names")
    found: list[tuple[str, Path]] = []
    for name in names:
        relative = isinstance(name, str) and name.endswith(".sql") and "\\" not in name
        parts = PurePosixPath(name).parts if relative else ()
        if not relative or PurePosixPath(name).is_absolute() or ".." in parts:
            raise StartupError(f"the startup sql file {name!r} is not a relative .sql name")
        path = seed_dir / name
        if not path.is_file():
            raise StartupError(f"the startup sql file {name} does not exist")
        found.append((name, path))
    return found


def _apply_startup_sql(database: PostgresHubDatabase, files: list[tuple[str, Path]]) -> None:
    for name, path in files:
        text = path.read_text()
        try:
            with database.transaction() as connection:
                connection.execute(text)
        except psycopg.Error as error:
            raise StartupError(f"the startup sql file {name} failed: {error}") from error


def apply_pilot_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    policy: Mapping[str, Any] | None = None,
    seed_dir: Path | None = None,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> None:
    """Apply the pilot startup keys of ``entry`` before the daemon starts.

    Every definition, server row and sql file name is checked before any is written, so an entry
    refused by those checks writes no row. A sql file that fails as it runs is refused by its
    name, after the rows and the files listed before it are written. Startup ``sql`` names files
    under ``seed_dir``, the corpus seed directory when omitted. ``families`` are the loaded
    family policy files (read from the family policy directory when None); their daemon-side
    entries join the pilot's for the daemon-side call check. A ``synthetic_only`` entry also
    removes the harness's bundled definition copies from the project, so the daemon starts with
    only the entry's synthetic definitions.
    """
    from gobby.storage.definitions.agents import AgentDefinitionManager
    from gobby.storage.definitions.pipelines import PipelineDefinitionManager
    from gobby.storage.definitions.rules import RuleDefinitionManager
    from tests.contracts import pilot_policy
    from tests.contracts.recorder_v3_stores import refuse_engine_owned_keys

    unknown = sorted(set(entry) - PILOT_STARTUP_KEYS)
    if unknown:
        raise StartupError(f"unknown startup key {unknown[0]!r}")
    definitions = entry.get("definitions", {}) or {}
    for kind in definitions:
        if kind not in DEFINITION_KINDS:
            raise StartupError(f"unknown definition kind {kind!r}")
    base = policy if policy is not None else pilot_policy.load_policy()
    if families is None:
        families = pilot_policy.load_family_policies(policy=base)
    # A startup entry carries no family, so every family's daemon-side entries count.
    problems = check_daemon_side_calls(
        definitions, policy=pilot_policy.effective_policy(base, families)
    )
    if problems:
        raise StartupError(problems[0])
    break_glass = entry.get("break_glass", False)
    if not isinstance(break_glass, bool):
        raise StartupError("the break_glass startup key is true or false")
    servers = [mcp_server_upsert_arguments(row) for row in entry.get("mcp_servers", []) or []]
    if seed_dir is None:
        from tests.contracts.corpus_v3 import V3_DIR

        seed_dir = V3_DIR / "seeds"
    sql_files = _startup_sql_paths(entry.get("sql", []) or [], seed_dir)
    refuse_engine_owned_keys(entry, seed_dir=seed_dir)
    if "files_home_files" in entry:
        from tests.contracts.recorder_v3_files_home import FilesHomeStartupError, checked_files

        try:
            checked_files(entry["files_home_files"])
        except FilesHomeStartupError as error:
            raise StartupError(str(error)) from error
    if "git_histories" in entry:
        from tests.contracts.recorder_v3_git import GitHistoryError, apply_git_histories

        try:
            apply_git_histories(entry["git_histories"] or {}, run_root=project_root)
        except GitHistoryError as error:
            raise StartupError(str(error)) from error
    if entry.get(SYNTHETIC_ONLY_KEY) is True:
        from tests.contracts.recorder_v3_cli_fixtures import strip_bundled_definitions

        strip_bundled_definitions(project_root)
    for kind in DEFINITION_KINDS:
        for item in definitions.get(kind, []) or []:
            validate_definition(kind, item["definition"])
    if break_glass:
        from gobby.utils.break_glass import ensure_break_glass_credential

        # The daemon keeps an existing credential at start, so this value is the run's.
        ensure_break_glass_credential(home)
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
    if "files_home_files" in entry:
        from tests.contracts.recorder_v3_files_home import write_files_home_files

        write_files_home_files(entry["files_home_files"], home=home)
    if servers:
        from gobby.storage.mcp import LocalMCPManager

        manager = LocalMCPManager(database)
        for arguments in servers:
            manager.upsert(**arguments)
    _apply_startup_sql(database, sql_files)


def apply_family_startup(
    entry: Mapping[str, Any],
    *,
    database: PostgresHubDatabase,
    home: Path,
    project_root: Path,
    machine_id: str,
    seed_dir: Path | None = None,
    signer_secrets: Mapping[str, str] | None = None,
) -> None:
    """Apply one daemon's whole startup entry: the landed keys, then the pilot keys.

    The code-index family applies its own ``sql`` seed files, last, against the database the
    other keys have written; for any other family ``sql`` stays with the pilot applier.
    ``signer_secrets`` are the daemon's halves of the run's signer keys, by secret name. An
    entry with ``engines`` that also declares a key the engines own is refused before any write.
    """
    from tests.contracts.catalog.harness_startup import HARNESS_STARTUP_KEYS
    from tests.contracts.recorder_v3_stores import refuse_engine_owned_keys
    from tests.contracts.recorder_v3_support import apply_startup

    # The harness keys are applied by the recorder daemon, which removes them before this call;
    # one that reaches here would otherwise be dropped silently with the landed passthrough.
    harness = sorted(HARNESS_STARTUP_KEYS & set(entry))
    if harness:
        raise StartupError(f"the {harness[0]} startup key is applied by the recorder daemon")
    refuse_engine_owned_keys(entry, seed_dir=seed_dir)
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
    apply_startup(
        landed,
        database=database,
        home=home,
        machine_id=machine_id,
        signer_secrets=signer_secrets,
    )
    if pilot:
        apply_pilot_startup(
            pilot,
            database=database,
            home=home,
            project_root=project_root,
            machine_id=machine_id,
            seed_dir=seed_dir,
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
