"""Replay target for the catalog_tpl dry-run vectors and the name-free tree generator.

``catalog/catalog_tpl/dryrun.json`` holds synthetic definitions, each run through one dry run
with its full output recorded: the generic rule path (rule_validation_yaml.py:36-65), the sync
rule path (sync_rules.py:337-467), the agent and pipeline dry runs (workflows/dry_run.py) and
the variables, MCP template and prompt parsers. ``catalog/catalog_tpl/generator.json`` holds
synthetic trees run through ``dryrun.generate``. The live tests run the generator over the
bundled tree and check it against the sync enumerators; no per-file output of the bundled tree
is committed.
"""

from __future__ import annotations

import hashlib
import json
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any
from unittest.mock import patch

import pytest

from gobby.agents.sync import get_bundled_agents_path, sync_bundled_agents
from gobby.mcp_proxy.templates import get_bundled_templates_path
from gobby.paths import get_install_dir
from gobby.prompts.sync import get_bundled_prompts_path, sync_bundled_prompts
from gobby.workflows.sync_pipelines import get_bundled_pipelines_path, iter_bundled_pipeline_files
from gobby.workflows.sync_rules import get_bundled_rules_path
from gobby.workflows.sync_variables import get_bundled_variables_path, sync_bundled_variables
from tests.contracts import pilot_family, rules_corpus
from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_tpl import dryrun, targets

pytestmark = pytest.mark.unit

FAMILY = "catalog_tpl"
DRYRUN_FILE = "dryrun.json"
GENERATOR_FILE = "generator.json"

DRYRUN_CASE_IDS = (
    # Generic rule path: every issue code validate_rule_yaml and validate_rule emit.
    "dryrun_rule_valid_effect_trace",
    "dryrun_rule_multi_entry_mixed",
    "dryrun_rule_file_defaults_applied",
    "dryrun_rule_yaml_syntax_error",
    "dryrun_rule_yaml_duplicate_key",
    "dryrun_rule_document_not_mapping",
    "dryrun_rule_rules_mapping_empty",
    "dryrun_rule_entry_not_mapping",
    "dryrun_rule_entry_name_not_text",
    "dryrun_rule_effect_and_effects",
    "dryrun_rule_sources_not_list",
    "dryrun_rule_schema_unknown_field",
    "dryrun_rule_label_too_long",
    "dryrun_rule_when_expression_error",
    "dryrun_rule_when_unresolved_name_warning",
    "dryrun_rule_when_evaluation_error",
    "dryrun_rule_template_error",
    "dryrun_rule_regex_error",
    "dryrun_rule_disabled_entry_validated",
    "dryrun_rule_context_variables_resolved",
    "dryrun_rule_event_live_field_unresolved",
    "dryrun_rule_template_local_macro",
    # validate_rule entered directly: the schema arms the grouped YAML path validates first.
    "dryrun_rule_body_valid_mapping",
    "dryrun_rule_body_schema_field_error",
    "dryrun_rule_body_json_valid",
    "dryrun_rule_body_json_not_object",
    "dryrun_rule_body_json_malformed",
    # Sync rule path, labelled apart from the generic path.
    "dryrun_rule_sync_valid",
    "dryrun_rule_sync_unresolved_warning_filtered",
    "dryrun_rule_sync_placeholder_resolved",
    "dryrun_rule_sync_expression_error",
    # Agent dry run: every code evaluate_agent_definition reaches.
    "dryrun_agent_no_step_workflow",
    "dryrun_agent_invalid_body",
    "dryrun_agent_steps_valid_trace",
    "dryrun_agent_no_steps",
    "dryrun_agent_duplicate_step_name",
    "dryrun_agent_undefined_transition_target",
    "dryrun_agent_unreachable_step",
    "dryrun_agent_dead_end_step",
    "dryrun_agent_circular_only_path",
    "dryrun_agent_undefined_variable_ref",
    "dryrun_agent_tool_restriction_conflict",
    "dryrun_agent_mcp_tool_restriction_conflict",
    "dryrun_agent_invalid_condition_syntax",
    "dryrun_agent_condition_unknown_name",
    "dryrun_agent_action_not_executed",
    "dryrun_agent_unknown_native_tool",
    "dryrun_agent_mcp_ref_in_native_gate",
    "dryrun_agent_malformed_mcp_tool_ref",
    "dryrun_agent_semantic_checks_skipped",
    "dryrun_agent_unknown_mcp_server",
    "dryrun_agent_unknown_mcp_tool",
    "dryrun_agent_unknown_mcp_handler_target",
    "dryrun_agent_mcp_query_failed",
    "dryrun_agent_step_mcp_query_failed",
    "dryrun_agent_step_mcp_refs_resolved",
    "dryrun_agent_mcp_handler_ref_shapes",
    "dryrun_agent_declared_variable_ref",
    "dryrun_agent_tool_lists_disjoint",
    # Pipeline dry run (load only, dry_run.py:139-182).
    "dryrun_pipeline_valid",
    "dryrun_pipeline_load_error",
    "dryrun_pipeline_not_found",
    # Verdict-only families.
    "dryrun_variables_valid",
    "dryrun_variables_invalid_value",
    "dryrun_mcp_template_valid",
    "dryrun_mcp_template_invalid",
    "dryrun_prompt_frontmatter_valid",
    "dryrun_prompt_frontmatter_invalid",
)

GENERATOR_CASE_IDS = (
    "generator_tree_empty",
    "generator_tree_one_file_per_family",
    "generator_tree_deprecated_rule_dir_skipped",
    "generator_tree_deprecated_mcp_template_dir_skipped",
    "generator_tree_nested_agent_not_enumerated",
    "generator_tree_nested_variables_not_enumerated",
    "generator_tree_nested_prompt_enumerated",
    "generator_tree_workflows_root_yaml_is_pipeline",
    "generator_tree_identical_bytes_one_key",
    "generator_tree_rule_error_and_warning_both_paths",
)

SHA256_HEX = frozenset("0123456789abcdef")


def _file_cases() -> dict[str, dict[str, dict[str, Any]]]:
    """Each recorded catalog_tpl file's cases by id, keyed by file name."""
    return {
        path.name: {str(case["id"]): case for case in document["cases"]}
        for path, document in corpus.load_family_files(FAMILY)
    }


FILE_CASES = _file_cases()
DRYRUN = FILE_CASES.get(DRYRUN_FILE, {})
GENERATOR = FILE_CASES.get(GENERATOR_FILE, {})


class _ReadTraced(Exception):
    """Raised for each traced file read, so the sync loop records the file and moves on."""


def _files_the_sync_reads(root: Path, sync: Callable[[], Any], manager: str) -> set[Path]:
    """The files under ``root`` that the real ``sync`` loop opens, with its registry stubbed.

    The agents, variables and prompts syncs walk inline, with no enumerator to call, so the
    sync itself runs. Every read under ``root`` is recorded and then refused; the loop logs the
    refusal per file and continues, and a sync with errors writes nothing and sweeps nothing.
    """
    read: set[Path] = set()
    original = Path.read_text

    def traced(self: Path, *args: Any, **kwargs: Any) -> str:
        if self.is_relative_to(root):
            read.add(self)
            raise _ReadTraced(str(self))
        return original(self, *args, **kwargs)

    with patch.object(Path, "read_text", traced), patch(manager, lambda *args, **kwargs: None):
        answer = sync()
    assert answer["errors"], f"the sync under {root} read nothing"
    return read


def _sync_enumeration() -> dict[str, set[Path]]:
    """The bundled files each family's sync reads.

    Pipelines call the sync's own enumerator. Agents, variables and prompts run the real sync
    loop and record what it opens. Rules and MCP templates restate the recursive walk with its
    deprecated-directory skip, so the generator's call of the sync enumerator is checked against
    an independent statement of it.
    """
    rules_root = get_bundled_rules_path()
    templates_root = get_bundled_templates_path()
    no_db: Any = None
    return {
        "rules": {
            path
            for path in rules_root.rglob("*.yaml")
            if "deprecated" not in path.relative_to(rules_root).parts
        },
        "agents": _files_the_sync_reads(
            get_bundled_agents_path(),
            lambda: sync_bundled_agents(no_db),
            "gobby.agents.sync.AgentDefinitionManager",
        ),
        "pipelines": set(iter_bundled_pipeline_files(get_bundled_pipelines_path())),
        "variables": _files_the_sync_reads(
            get_bundled_variables_path(),
            lambda: sync_bundled_variables(no_db),
            "gobby.workflows.sync_variables.SessionVariableDefaultManager",
        ),
        "mcp_templates": {
            path
            for path in templates_root.rglob("*.yaml")
            if "deprecated" not in path.relative_to(templates_root).parts
        },
        "prompts": _files_the_sync_reads(
            get_bundled_prompts_path(),
            lambda: sync_bundled_prompts(no_db),
            "gobby.storage.prompts.LocalPromptManager",
        ),
    }


def _strings(value: Any) -> Iterator[str]:
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for key, item in value.items():
            yield str(key)
            yield from _strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from _strings(item)


def test_catalog_tpl_has_dryrun_and_generator_cases() -> None:
    assert DRYRUN, f"{FAMILY} records no case in {DRYRUN_FILE}"
    assert GENERATOR, f"{FAMILY} records no case in {GENERATOR_FILE}"


def test_catalog_tpl_dryrun_records_exactly_the_named_cases() -> None:
    recorded = {DRYRUN_FILE: list(DRYRUN), GENERATOR_FILE: list(GENERATOR)}
    assert recorded == {
        DRYRUN_FILE: list(DRYRUN_CASE_IDS),
        GENERATOR_FILE: list(GENERATOR_CASE_IDS),
    }, f"{FAMILY} records other cases than the named ones: {recorded}"


@pytest.mark.parametrize("case_id", DRYRUN_CASE_IDS)
def test_dryrun_vector_replays(case_id: str) -> None:
    assert case_id in DRYRUN, f"{DRYRUN_FILE} records no case {case_id}"
    case = DRYRUN[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    observed = corpus.replay_case(case, targets=targets.dryrun_targets())
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"


@pytest.mark.parametrize("case_id", GENERATOR_CASE_IDS)
def test_generator_tree_replays(case_id: str) -> None:
    assert case_id in GENERATOR, f"{GENERATOR_FILE} records no case {case_id}"
    case = GENERATOR[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    observed = corpus.replay_case(case, targets=targets.dryrun_targets())
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"


def test_generator_enumerates_what_the_syncs_read() -> None:
    expected = _sync_enumeration()
    assert all(expected.values()), f"a sync enumerator finds no bundled file: {expected.keys()}"
    found = {
        family: set(paths) for family, paths in dryrun.enumerate_tree(get_install_dir()).items()
    }
    assert found == expected, (
        f"the generator enumerates {sorted((k, len(v)) for k, v in found.items())}, "
        f"the syncs read {sorted((k, len(v)) for k, v in expected.items())}"
    )


def test_generator_keys_every_bundled_file_by_its_content_hash() -> None:
    hashes = {
        family: {hashlib.sha256(path.read_bytes()).hexdigest() for path in paths}
        for family, paths in _sync_enumeration().items()
    }
    output = dryrun.generate(get_install_dir())
    keys = {family: set(entries) for family, entries in output.items()}
    assert keys == hashes, f"the generator keys {sorted(keys)} differ from the file hashes"
    for family, entries in output.items():
        for key in entries:
            assert len(key) == 64 and set(key) <= SHA256_HEX, f"{family} key {key!r} is no sha256"


def test_generator_bundled_tree_has_no_error() -> None:
    output = dryrun.generate(get_install_dir())
    assert set(output) == set(dryrun.DRYRUN_FAMILIES), f"the generator covers {sorted(output)}"
    errors = {
        family: sum(int(entry["error_count"]) for entry in entries.values())
        for family, entries in output.items()
    }
    assert not any(errors.values()), f"the bundled tree dry-runs with errors: {errors}"


def test_generator_rule_output_labels_both_paths() -> None:
    rules = dryrun.generate(get_install_dir()).get("rules", {})
    assert rules, "the generator answers no rule file"
    unlabelled = [key for key, entry in rules.items() if not {"generic", "sync"} <= set(entry)]
    assert not unlabelled, f"rule outputs without both labelled paths: {unlabelled}"


def test_generator_output_names_no_bundled_file() -> None:
    install_dir = get_install_dir()
    output = dryrun.generate(install_dir)
    assert output, "the generator answers nothing for the bundled tree"
    relative = {
        path.relative_to(install_dir).as_posix()
        for paths in _sync_enumeration().values()
        for path in paths
    }
    names = {Path(item).name for item in relative}
    text = "\n".join(_strings(output))
    found = sorted(item for item in relative | names if item in text)
    assert not found, f"the generator output carries file paths or names: {found[:10]}"


def test_catalog_tpl_inproc_files_name_no_bundled_definition() -> None:
    files = sorted(path for path, _ in corpus.load_family_files(FAMILY))
    assert files, f"{FAMILY} has no in-process case file to scan"
    names = sorted(pilot_family.bundled_definition_names())
    assert names, "no bundled definition name was found"
    findings = rules_corpus.find_bundled_name_mentions_in_texts(
        ((path.name, "\n".join(_strings(json.loads(path.read_text())))) for path in files), names
    )
    assert not findings, f"{FAMILY} in-process files name bundled definitions: {findings}"
