"""Name-free dry-run generator for a template tree (REC-CATALOG ruling K4).

``enumerate_tree`` walks an install directory's ``shared`` tree with each family's sync
enumerator, never a test glob: rules recursively with the deprecated skip (sync_rules.py:51-59),
agents non-recursively (agents/sync.py:118), pipelines from the workflows root and the
pipelines directory (sync_pipelines.py:41-46), variables non-recursively (sync_variables.py:86),
MCP templates recursively with the deprecated skip (mcp_proxy/sync_templates.py:120-126) and
prompts recursively (prompts/sync.py:74).

``generate`` answers ``{family: {sha256 of the file bytes: canonical output}}`` for every
enumerated file. The output never carries a file path or file name: a definition's own name
becomes ``<name>``, a rule's ``<rule>``, and a parser message that quotes the file names it as
``<file>``. Each canonical output holds an ``error_count``; a rule file's output holds both
rule paths, labelled ``generic`` (rule_validation_yaml.py:36-65) and ``sync``
(sync_rules.py:337-467, run through the real ``_sync_rule_file`` over a registry stub that holds
no row, so every entry takes the create branch). Definition text quotes other files' names, so
the generator keeps each create and each traced effect's fields as a sha256 digest. The
agent dry run gets no MCP inventory, as the bundled agent check passes none. No per-file output
of the bundled tree is committed: it is compared live with the Rust generator's output for the
same tree.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import tempfile
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

import yaml
from pydantic import ValidationError

from gobby.mcp_proxy import sync_templates
from gobby.mcp_proxy.templates import load_template_file
from gobby.prompts.models import parse_frontmatter
from gobby.prompts.sync import _extract_variables
from gobby.utils.strict_yaml import load_strict_yaml
from gobby.workflows import sync_rules
from gobby.workflows.definitions import (
    AgentDefinitionBody,
    PipelineDefinition,
    VariableDefinitionBody,
)
from gobby.workflows.dry_run import evaluate_agent_definition, evaluate_pipeline_definition
from gobby.workflows.rule_validation_yaml import validate_rule_yaml
from gobby.workflows.sync_pipelines import iter_bundled_pipeline_files
from tests.contracts.catalog.catalog_tpl.support import PYDANTIC_LINK
from tests.contracts.catalog.corpus import jsonable

DRYRUN_FAMILIES = ("rules", "agents", "pipelines", "variables", "mcp_templates", "prompts")
# Each family's root under the install directory, as its get_bundled_*_path helper builds it.
PATHS_IN_INSTALL = {
    "rules": ("shared", "workflows", "rules"),
    "agents": ("shared", "workflows", "agents"),
    "pipelines": ("shared", "workflows", "pipelines"),
    "variables": ("shared", "workflows", "variables"),
    "mcp_templates": ("shared", "mcp", "templates"),
    "prompts": ("shared", "prompts"),
}


def _digest(value: Any) -> str:
    text = json.dumps(jsonable(value), sort_keys=True, separators=(",", ":"), default=str)
    return hashlib.sha256(text.encode()).hexdigest()


def scrub(value: Any, replacements: Mapping[str, str]) -> Any:
    """``value`` with each replacement applied to every string, longest first."""
    if isinstance(value, str):
        for old in sorted(replacements, key=len, reverse=True):
            if old:
                value = value.replace(old, replacements[old])
        return PYDANTIC_LINK.sub("", value)
    if isinstance(value, Mapping):
        return {scrub(str(k), replacements): scrub(v, replacements) for k, v in value.items()}
    if isinstance(value, list | tuple):
        return [scrub(item, replacements) for item in value]
    return value


def _file_names(path: Path) -> dict[str, str]:
    return {str(path): "<file>", str(path.resolve()): "<file>", path.name: "<file>"}


def _rule_names(text: str) -> dict[str, str]:
    try:
        data = load_strict_yaml(text)
    except yaml.YAMLError:
        return {}
    entries = data.get("rules") if isinstance(data, dict) else None
    if not isinstance(entries, dict):
        return {}
    return {f"'{name}'": "'<rule>'" for name in entries if isinstance(name, str)}


class _NoRowRegistry:
    """A rule registry stub that holds no row and keeps what the sync would create."""

    def __init__(self) -> None:
        self.created: list[dict[str, Any]] = []

    def get_by_name(self, *args: Any, **kwargs: Any) -> None:
        return None

    def create(self, **fields: Any) -> None:
        self.created.append(fields)


def rule_generic(text: str) -> dict[str, Any]:
    """The generic rule path: every report of ``validate_rule_yaml`` without name or source."""
    reports = []
    for report in validate_rule_yaml(text):
        dumped = jsonable(report)
        reports.append({"issues": dumped["issues"], "trace": dumped["trace"]})
    errors = sum(1 for report in reports for issue in report["issues"] if issue["level"] == "error")
    return {"reports": reports, "error_count": errors}


def rule_sync_path(rules_root: Path, rule_file: Path) -> dict[str, Any]:
    """The sync rule path over one file: its result counts and what it would create."""
    registry = _NoRowRegistry()
    result = sync_rules._new_rules_sync_result()
    manager: Any = registry
    sync_rules._sync_rule_file(
        manager=manager,
        current_rules_path=rules_root,
        yaml_file=rule_file,
        tag="gobby",
        result=result,
    )
    created = [{k: v for k, v in fields.items() if k != "name"} for fields in registry.created]
    return {
        "synced": result["synced"],
        "skipped": result["skipped"],
        "errors": result["errors"],
        "warnings": result.get("warnings", []),
        "created": created,
    }


def rule_file_output(rules_root: Path, rule_file: Path, *, digests: bool) -> dict[str, Any]:
    """Both labelled rule paths over one file, with each path's errors counted."""
    text = rule_file.read_text(encoding="utf-8")
    generic = rule_generic(text)
    sync = rule_sync_path(rules_root, rule_file)
    if digests:
        # Definition text quotes other files' names, so the generator keeps it as digests.
        sync["created"] = [_digest(fields) for fields in sync["created"]]
        for report in generic["reports"]:
            report["trace"] = [
                {"effect_type": effect["effect_type"], "fields_sha256": _digest(effect["fields"])}
                for effect in report["trace"]
            ]
    output = {
        "generic": generic,
        "sync": sync,
        "error_count": generic["error_count"] + len(sync["errors"]),
    }
    return dict(scrub(output, {**_rule_names(text), **_file_names(rule_file)}))


def agent_output(text: str, mcp_manager: Any = None) -> dict[str, Any]:
    """The agent dry run after the sync's own parse (agents/sync.py:121-133)."""
    data = load_strict_yaml(text)
    if not isinstance(data, dict):
        return {"skipped": "not a mapping", "error_count": 0}
    name = data.get("name")
    try:
        agent = AgentDefinitionBody.model_validate(data)
    except ValidationError as error:
        invalid = [
            {"loc": list(item["loc"]), "type": item["type"], "msg": item["msg"]}
            for item in error.errors(include_url=False)
        ]
        return {"invalid": invalid, "error_count": len(invalid)}
    evaluation = asyncio.run(evaluate_agent_definition(agent, mcp_manager=mcp_manager)).to_dict()
    evaluation.pop("workflow_name", None)
    errors = sum(1 for item in evaluation.get("items", []) if item.get("level") == "error")
    names = {str(name): "<name>"} if isinstance(name, str) and name else {}
    return dict(scrub({"evaluation": evaluation, "error_count": errors}, names))


class _TextLoader:
    """A pipeline loader over named YAML texts, parsed as the pipeline sync parses them."""

    def __init__(self, texts: Mapping[str, str]) -> None:
        self.texts = dict(texts)

    async def load_pipeline(self, name: str, project_id: str | None = None) -> Any:
        if name not in self.texts:
            return None
        data = load_strict_yaml(self.texts[name])
        if not isinstance(data, dict) or data.get("type") != "pipeline":
            raise ValueError("not a pipeline definition")
        return PipelineDefinition(**data)


def pipeline_output(texts: Mapping[str, str], name: str) -> dict[str, Any]:
    """The pipeline dry run (dry_run.py:139-182) of ``name`` over ``texts``."""
    loader: Any = _TextLoader(texts)
    evaluation = asyncio.run(evaluate_pipeline_definition(name, loader)).to_dict()
    evaluation.pop("workflow_name", None)
    errors = sum(1 for item in evaluation.get("items", []) if item.get("level") == "error")
    return dict(scrub({"evaluation": evaluation, "error_count": errors}, {name: "<name>"}))


def _pipeline_file_output(path: Path) -> dict[str, Any]:
    text = path.read_text(encoding="utf-8")
    data = load_strict_yaml(text)
    name = data.get("name") if isinstance(data, dict) else None
    if not isinstance(name, str) or not name:
        return {"skipped": "no name", "error_count": 1}
    return pipeline_output({name: text}, name)


def variables_output(text: str) -> dict[str, Any]:
    """Each entry through ``VariableDefinitionBody``, as sync_variables.py:176 checks it."""
    data = load_strict_yaml(text)
    entries = data.get("variables") if isinstance(data, dict) else None
    if not isinstance(entries, dict):
        return {"skipped": "no variables mapping", "error_count": 0}
    checked: list[dict[str, Any]] = []
    for name, entry in entries.items():
        if not isinstance(entry, dict):
            checked.append({"error": "not a mapping"})
            continue
        try:
            VariableDefinitionBody(
                variable=name, value=entry.get("value"), description=entry.get("description")
            )
        except ValidationError as error:
            checked.append({"error": [item["type"] for item in error.errors(include_url=False)]})
            continue
        checked.append({"value_type": type(entry.get("value")).__name__})
    errors = sum(1 for item in checked if "error" in item)
    return {"entries": checked, "error_count": errors}


def mcp_template_output(path: Path) -> dict[str, Any]:
    """``load_template_file`` (mcp_proxy/templates.py:166-176) of one template file."""
    try:
        template = load_template_file(path)
    except ValueError as error:
        return dict(scrub({"error": str(error), "error_count": 1}, _file_names(path)))
    fields = {k: v for k, v in jsonable(template).items() if k not in {"name", "description"}}
    return {"template": fields, "error_count": 0}


def prompt_output(text: str) -> dict[str, Any]:
    """The prompt sync's parse (prompts/sync.py:77-92): frontmatter, variables, body digest."""
    try:
        frontmatter, body = parse_frontmatter(text)
    except (ValueError, yaml.YAMLError) as error:
        return {"error": f"{type(error).__name__}: {error}", "error_count": 1}
    kept = {k: v for k, v in frontmatter.items() if k not in {"name", "description"}}
    return {
        "frontmatter": jsonable(kept),
        "variables": _extract_variables(frontmatter),
        "body_sha256": hashlib.sha256(body.strip().encode()).hexdigest(),
        "error_count": 0,
    }


def enumerate_tree(install_dir: Path) -> dict[str, tuple[Path, ...]]:
    """The files each family's sync enumerator reads under ``install_dir``, keyed by family."""
    roots = {family: install_dir.joinpath(*parts) for family, parts in PATHS_IN_INSTALL.items()}

    def existing(root: Path, walk: Callable[[Path], list[Path]]) -> tuple[Path, ...]:
        return tuple(walk(root)) if root.is_dir() else ()

    pipelines_root = roots["pipelines"]
    return {
        "rules": tuple(path for _, path in sync_rules._iter_active_rule_files([roots["rules"]])),
        "agents": existing(roots["agents"], lambda root: sorted(root.glob("*.yaml"))),
        "pipelines": (
            tuple(iter_bundled_pipeline_files(pipelines_root))
            if pipelines_root.parent.is_dir()
            else ()
        ),
        "variables": existing(roots["variables"], lambda root: sorted(root.glob("*.yaml"))),
        "mcp_templates": existing(roots["mcp_templates"], sync_templates._iter_yaml_files),
        "prompts": existing(roots["prompts"], lambda root: sorted(root.rglob("*.md"))),
    }


def _file_output(family: str, path: Path, install_dir: Path) -> dict[str, Any]:
    if family == "rules":
        rules_root = install_dir.joinpath(*PATHS_IN_INSTALL["rules"])
        return rule_file_output(rules_root, path, digests=True)
    if family == "mcp_templates":
        return mcp_template_output(path)
    text = path.read_text(encoding="utf-8")
    try:
        if family == "pipelines":
            return _pipeline_file_output(path)
        if family == "agents":
            return agent_output(text)
        if family == "variables":
            return variables_output(text)
    except yaml.YAMLError as error:
        return dict(scrub({"parse_error": str(error), "error_count": 1}, _file_names(path)))
    return prompt_output(text)


def generate(install_dir: Path) -> dict[str, dict[str, Any]]:
    """The canonical dry-run output of every enumerated file, keyed by family and content hash."""
    output: dict[str, dict[str, Any]] = {}
    for family, paths in enumerate_tree(install_dir).items():
        output[family] = {
            hashlib.sha256(path.read_bytes()).hexdigest(): _file_output(family, path, install_dir)
            for path in paths
        }
    return output


def generate_tree(files: Mapping[str, str]) -> dict[str, dict[str, Any]]:
    """``generate`` over a synthetic tree of install-relative paths and texts."""
    with tempfile.TemporaryDirectory(prefix="catalog-tpl-gen-") as scratch:
        root = Path(scratch)
        for relative, text in files.items():
            target = root / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8")
        return generate(root)
