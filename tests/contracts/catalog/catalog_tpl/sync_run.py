"""The ``sync`` replay target: one synthetic template tree through ordered sync steps.

A case's kwargs are ``{"tree": {path: text}, "tables": [...], "steps": [...]}``. The named
registry tables are emptied first, so the case answers the same on a fresh hub database and
after any other case. Each step is one of:

- ``{"files": {path: text | null}}``: change the tree (``null`` removes the file);
- ``{"unreadable": [path, ...]}``: drop every permission bit of those files;
- ``{"run": <entry point>, "kwargs": {...}, "logs": [logger, ...], "patch": {...}}``: call one
  sync entry point (``ENTRY_POINTS``) and record its answer or the error it raised, plus the
  records the named loggers emitted when ``logs`` is given; ``patch`` wraps one callable
  for the step (``fail_from_call`` raises from the given call on, ``sql_after_call`` runs a
  statement after the first call returns, ``answer`` returns the given answer instead);
- ``{"call": {"registry", "method", "row"?, "args"?, "kwargs"?}}``: call a registry storage
  method, passing the id of the row named ``row`` first;
- ``{"sql": text, "params": [...]}``: run one statement;
- ``{"git": "commit"}``: make the tree a git checkout holding one commit of every file;
- ``{"revisions": true}``: record each definition domain's revision change since the case
  started.

Kwargs strings starting ``<tree>`` become paths in the tree, ``<project>`` the case project and
``<template:NAME>`` the id of that global MCP template. The answer is ``{"steps": [...],
"rows": {table: [...]}}`` with every id, timestamp and the tree's location labelled.
"""

from __future__ import annotations

import asyncio
import importlib
import logging
import os
import subprocess
from collections.abc import Callable, Iterator, Mapping
from contextlib import ExitStack, contextmanager, nullcontext
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.projects import GLOBAL_PROJECT_ID, LocalProjectManager
from tests.contracts.catalog.catalog_tpl import fixture_tree

TABLE_QUERIES = {
    "rule_definitions": "SELECT * FROM rule_definitions ORDER BY name, project_id",
    "agent_definitions": "SELECT * FROM agent_definitions ORDER BY name, project_id",
    "agent_step_workflows": (
        "SELECT w.* FROM agent_step_workflows w JOIN agent_definitions a"
        " ON a.id = w.agent_definition_id ORDER BY a.name, a.project_id"
    ),
    "pipeline_definitions": "SELECT * FROM pipeline_definitions ORDER BY name, project_id",
    "session_variable_defaults": (
        "SELECT * FROM session_variable_defaults ORDER BY name, project_id"
    ),
    "prompts": "SELECT * FROM prompts ORDER BY name, scope, project_id",
    "mcp_server_templates": "SELECT * FROM mcp_server_templates ORDER BY name, project_id",
    "mcp_servers": "SELECT * FROM mcp_servers ORDER BY name, project_id",
    "detection_manifests": "SELECT * FROM detection_manifests ORDER BY provider_id",
}
CLEAR_ORDER = (
    "agent_step_workflows",
    "agent_definitions",
    "rule_definitions",
    "pipeline_definitions",
    "session_variable_defaults",
    "prompts",
    "mcp_servers",
    "mcp_server_templates",
    "detection_manifests",
)
DROPPED_COLUMNS = frozenset({"created_at", "updated_at"})
REGISTRIES = {
    "rules": "gobby.storage.definitions.rules:RuleDefinitionManager",
    "agents": "gobby.storage.definitions.agents:AgentDefinitionManager",
    "pipelines": "gobby.storage.definitions.pipelines:PipelineDefinitionManager",
    "variables": "gobby.storage.definitions.variables:SessionVariableDefaultManager",
    "mcp": "gobby.storage.mcp:LocalMCPManager",
}
ENTRY_POINTS = {
    "rules": "gobby.workflows.sync_rules:sync_bundled_rules",
    "rule_file": "gobby.workflows.sync_rules:sync_rule_file",
    "migrate_dispositions": "gobby.sync_registry:migrate_rule_delivery_dispositions",
    "pipelines": "gobby.workflows.sync_pipelines:sync_bundled_pipelines",
    "variables": "gobby.workflows.sync_variables:sync_bundled_variables",
    "agents": "gobby.agents.sync:sync_bundled_agents",
    "prompts": "gobby.prompts.sync:sync_bundled_prompts",
    "mcp_templates": "gobby.mcp_proxy.sync_templates:sync_bundled_mcp_templates",
    "detection": "gobby.agents.detection.registry:sync_bundled_detection_manifests",
    "user_detection": "gobby.agents.detection.registry:save_user_detection_manifest",
    "all": "gobby.sync_registry:sync_bundled_content_to_db",
}
STANDARD_RECORD_KEYS = frozenset(vars(logging.LogRecord("", 0, "", 0, "", None, None)))
STANDARD_RECORD_KEYS = STANDARD_RECORD_KEYS | {"message", "asctime", "taskName"}


def resolve(name: str) -> Any:
    """The object a ``"<module>:<attribute>[.<attribute>]"`` name points at."""
    module_name, _, path = name.partition(":")
    found: Any = importlib.import_module(module_name)
    for part in path.split("."):
        found = getattr(found, part)
    return found


def ensure_case_project(db: HubDatabase) -> None:
    """Create the case project once; later cases reuse it."""
    projects = LocalProjectManager(db)
    if projects.get(fixture_tree.CASE_PROJECT_ID) is None:
        projects.create(name="catalog-tpl-case-project", project_id=fixture_tree.CASE_PROJECT_ID)


def _argument(value: Any, root: Path, db: HubDatabase) -> Any:
    if isinstance(value, list):
        return [_argument(item, root, db) for item in value]
    if isinstance(value, dict):
        return {key: _argument(item, root, db) for key, item in value.items()}
    if not isinstance(value, str):
        return value
    if value.startswith(fixture_tree.TREE_LABEL):
        return root / value[len(fixture_tree.TREE_LABEL) :].lstrip("/")
    if value == fixture_tree.CASE_PROJECT_LABEL:
        ensure_case_project(db)
        return fixture_tree.CASE_PROJECT_ID
    if value.startswith("<template:") and value.endswith(">"):
        store = resolve(REGISTRIES["mcp"])(db)
        template = store.get_template(value[len("<template:") : -1], project_id=GLOBAL_PROJECT_ID)
        return None if template is None else template.id
    return value


class _Records(logging.Handler):
    def __init__(self) -> None:
        super().__init__(logging.DEBUG)
        self.seen: list[dict[str, Any]] = []

    def emit(self, record: logging.LogRecord) -> None:
        extra = {k: v for k, v in vars(record).items() if k not in STANDARD_RECORD_KEYS}
        entry: dict[str, Any] = {"level": record.levelname, "message": record.getMessage()}
        if extra:
            entry["extra"] = extra
        self.seen.append(entry)


@contextmanager
def _logs(names: list[str]) -> Iterator[_Records]:
    handler = _Records()
    loggers = [logging.getLogger(name) for name in names]
    levels = [logger.level for logger in loggers]
    for logger in loggers:
        logger.addHandler(handler)
        logger.setLevel(logging.DEBUG)
    try:
        yield handler
    finally:
        for logger, level in zip(loggers, levels, strict=True):
            logger.removeHandler(handler)
            logger.setLevel(level)


def _patched(spec: Mapping[str, Any], db: HubDatabase) -> Any:
    target = spec["target"]
    original = resolve(target)
    seen = {"calls": 0}

    def wrapper(*args: Any, **kwargs: Any) -> Any:
        seen["calls"] += 1
        if spec["mode"] == "fail_from_call" and seen["calls"] >= int(spec["call"]):
            raise RuntimeError(str(spec["error"]))
        if spec["mode"] == "answer":
            return spec["answer"]
        answer = original(*args, **kwargs)
        if spec["mode"] == "sql_after_call" and seen["calls"] == 1:
            db.execute(spec["sql"], tuple(spec.get("params", [])))
        return answer

    module_name, _, path = target.partition(":")
    owner_path, _, attribute = path.rpartition(".")
    owner = (
        resolve(f"{module_name}:{owner_path}")
        if owner_path
        else importlib.import_module(module_name)
    )
    return patch.object(owner, attribute, wrapper)


def _run(step: Mapping[str, Any], root: Path, db: HubDatabase) -> dict[str, Any]:
    entry = step["run"]
    kwargs = _argument(step.get("kwargs", {}), root, db)
    local: dict[str, Callable[..., Any]] = {
        "purge": _purge,
        "refresh_instances": _refresh_instances,
        "integrity": _integrity,
        "dev_refusal": _dev_refusal,
        "start_publish": _start_publish,
    }
    function = local[entry] if entry in local else resolve(ENTRY_POINTS[entry])
    patcher = _patched(step["patch"], db) if "patch" in step else nullcontext()
    with _logs(step.get("logs", [])) as records, patcher:
        try:
            answer: dict[str, Any] = {"result": function(db, **kwargs)}
        except Exception as raised:
            answer = {"raises": {"type": type(raised).__name__, "message": str(raised)}}
    if "logs" in step:
        answer["logs"] = records.seen
    return answer


def _purge(db: HubDatabase) -> None:
    from gobby.sessions.lifecycle import SessionLifecycleManager

    owner: Any = SimpleNamespace(db=db)
    asyncio.run(SessionLifecycleManager._purge_soft_deleted_definitions(owner))


def _integrity(db: HubDatabase, *, install_dir: Path, environ: dict[str, str]) -> str | None:
    from gobby.sync.integrity import dirty_bundled_content_refusal

    return dirty_bundled_content_refusal(install_dir, database=db, environ=environ)


def _dev_refusal(db: HubDatabase, *, dev_mode: bool) -> str | None:
    from gobby.runner_init.storage import bundled_content_refusal
    from gobby.sync.integrity import DIRTY_BUNDLED_CONTENT_OVERRIDE_ENV

    runner: Any = SimpleNamespace(database=db)
    environ = {k: v for k, v in os.environ.items() if k != DIRTY_BUNDLED_CONTENT_OVERRIDE_ENV}
    with (
        patch.dict(os.environ, environ, clear=True),
        patch("gobby.utils.dev.is_dev_mode", return_value=dev_mode),
    ):
        return bundled_content_refusal(runner)


def _start_publish(db: HubDatabase, *, dev_mode: bool) -> list[str]:
    from gobby.runner_init.storage import run_startup_content_sync

    called: list[str] = []
    stubs = {
        "gobby.sync_registry.sync_bundled_content_to_db": {"total_synced": 0},
        "gobby.workflows.imports.sync_imported_workflows": None,
        "gobby.skills.project_sync.sync_project_skills": None,
        "gobby.sync_registry.migrate_rule_delivery_dispositions": {"success": True},
    }

    def stub(name: str, answer: Any) -> Callable[..., Any]:
        def record(*args: Any, **kwargs: Any) -> Any:
            called.append(name.rpartition(".")[2])
            return answer

        return record

    runner: Any = SimpleNamespace(database=db, _dev_mode=None)
    with ExitStack() as stack:
        stack.enter_context(patch("gobby.utils.dev.is_dev_mode", return_value=dev_mode))
        for name, answer in stubs.items():
            stack.enter_context(patch(name, stub(name, answer)))
        run_startup_content_sync(runner)
    return called


def _git_commit(root: Path) -> None:
    environ = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
    for command in (
        ["git", "init", "-q", "-b", "main"],
        ["git", "add", "-A"],
        [
            "git",
            "-c",
            "user.name=catalog",
            "-c",
            "user.email=catalog@example.invalid",
            "commit",
            "-q",
            "-m",
            "tree",
        ],
    ):
        subprocess.run(command, cwd=root, env=environ, check=True, capture_output=True)


def _refresh_instances(db: HubDatabase) -> dict[str, Any]:
    from gobby.mcp_proxy.templates import MCPServerTemplate, expand_template

    def expand(template_row: Any, server: Any) -> dict[str, Any]:
        template = MCPServerTemplate.from_definition(template_row.definition)
        expanded = expand_template(
            template,
            name=server.name,
            project_id=str(server.project_id),
            values={},
            description=server.description,
            secret_exists=lambda name: False,
        )
        fields = ("transport", "url", "command", "args", "env", "headers", "connect_timeout")
        config = {field: getattr(expanded.config, field, None) for field in fields}
        config["runtime_hook"] = template_row.definition.get("runtime_hook")
        return config

    answer: dict[str, Any] = resolve(REGISTRIES["mcp"])(db).refresh_template_instances(expand)
    return answer


def _call(spec: Mapping[str, Any], root: Path, db: HubDatabase) -> None:
    store = resolve(REGISTRIES[spec["registry"]])(db)
    args = list(_argument(spec.get("args", []), root, db))
    if "row" in spec:
        row = store.get_by_name(spec["row"], include_deleted=True)
        args.insert(0, row.id)
    getattr(store, spec["method"])(*args, **_argument(spec.get("kwargs", {}), root, db))


def _revisions(db: HubDatabase) -> dict[str, int]:
    rows = db.fetchall("SELECT domain, revision FROM definition_revisions ORDER BY domain")
    return {str(row["domain"]): int(row["revision"]) for row in rows}


def _rows(db: HubDatabase, table: str) -> list[dict[str, Any]]:
    return [
        {key: value for key, value in dict(row).items() if key not in DROPPED_COLUMNS}
        for row in db.fetchall(TABLE_QUERIES[table])
    ]


def run_sync_case(
    db: HubDatabase,
    *,
    tree: Mapping[str, str],
    tables: list[str],
    steps: list[Mapping[str, Any]],
) -> dict[str, Any]:
    """Run ``steps`` over the synthetic ``tree`` and answer each step and the final rows."""
    unknown = sorted(set(tables) - set(TABLE_QUERIES))
    if unknown:
        raise ValueError(f"unknown registry tables {unknown}")
    for table in CLEAR_ORDER:
        if table in tables:
            if table == "mcp_servers":
                db.execute("DELETE FROM tools")
            db.execute(f"DELETE FROM {table}")
    baseline = _revisions(db)
    observed: list[Any] = []
    with fixture_tree.synthetic_tree(tree) as root:
        label = fixture_tree.Labeller(root)
        for step in steps:
            if "files" in step:
                fixture_tree.write_tree(root, step["files"])
                observed.append("files")
            elif "unreadable" in step:
                for relative in step["unreadable"]:
                    os.chmod(root / relative, 0)
                observed.append("unreadable")
            elif "run" in step:
                observed.append(_run(step, root, db))
            elif "call" in step:
                _call(step["call"], root, db)
                observed.append("call")
            elif "git" in step:
                _git_commit(root)
                observed.append("git")
            elif "sql" in step:
                db.execute(step["sql"], tuple(step.get("params", [])))
                observed.append("sql")
            elif "revisions" in step:
                now = _revisions(db)
                observed.append(
                    {domain: now[domain] - baseline.get(domain, 0) for domain in sorted(now)}
                )
            else:
                raise ValueError(f"unknown sync step {sorted(step)}")
        rows = {table: _rows(db, table) for table in tables}
        answer: dict[str, Any] = label({"steps": observed, "rows": rows})
    return answer
