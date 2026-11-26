"""Replay target for the catalog_tpl template sync cases (read-tpl.md section 4, K13).

``catalog/catalog_tpl/sync.json`` holds the sync scenarios, each run in process against a
synthetic template tree on the isolated test hub: rules, pipelines, variables, agent
definitions, prompts, MCP templates, detection manifests, the integrity and start-publish
gates, the whole-set runs and the soft-delete purge. The CLI exit-code row (section 4 item 36)
belongs to REC-CLI (K13) and is not named. Each case id below must be recorded, with nothing
else in its file, and must replay to its recorded ``expect`` block.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from tests.contracts.catalog import corpus, recorder
from tests.contracts.catalog.catalog_tpl import targets
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

FAMILY = "catalog_tpl"
SYNC_FILE = "sync.json"

# Item numbers refer to read-tpl.md section 4.
SYNC_CASE_IDS = (
    "sync_rules_first_full",  # 1
    "sync_rules_repeat_no_write",  # 2
    "sync_rules_enabled_default_flip",  # 3
    "sync_rules_explicit_disable_preserved",  # 3
    "sync_rules_user_row_not_overwritten",  # 4
    "sync_rules_override_takes_template_name",  # 4
    "sync_rules_soft_deleted_template_row_restored",  # 5
    "sync_rules_soft_deleted_user_row_adopted",  # 5
    "sync_rules_orphan_soft_deleted",  # 6
    "sync_rules_invalid_when_siblings_written",  # 7
    "sync_rules_invalid_tags_type",  # 8
    "sync_rules_invalid_sources_type",  # 8
    "sync_rules_entry_not_mapping",  # 8
    "sync_rules_missing_rules_mapping",  # 8
    "sync_rules_duplicate_key_file_refused",  # 9
    "sync_rules_delivery_disposition_migrated",  # 10
    "sync_rules_unresolved_warning_filtered",  # 11
    "sync_rules_ambiguous_row_rolls_back",  # 12
    "sync_rules_partial_write_failure_rolls_back",  # 12
    "sync_rules_concurrent_edit_rolls_back",  # 12
    "sync_rules_project_root_scoped",  # 13
    "sync_pipelines_first",  # 14
    "sync_pipelines_repeat_no_write",  # 15
    "sync_pipelines_removed_file_soft_deleted",  # 16
    "sync_pipelines_invalid_definition",  # 17
    "sync_pipelines_incomplete_scan_keeps_orphans",  # 18
    "sync_pipelines_workflows_root_yaml",  # 19
    "sync_variables_first",  # 20
    "sync_variables_repeat_no_write",  # 20
    "sync_variables_value_changed",  # 20
    "sync_variables_invalid_value",  # 20
    "sync_agents_first_with_step_workflow",  # 21
    "sync_agents_repeat_no_write",  # 22
    "sync_agents_step_workflow_changed",  # 22
    "sync_agents_step_workflow_removed",  # 22
    "sync_agents_swept_row_restored",  # 23
    "sync_agents_invalid_body",  # 24
    "sync_agents_enabled_excluded_from_drift",  # 24
    "sync_prompts_create",  # 25
    "sync_prompts_repeat_no_write",  # 25
    "sync_prompts_update_on_change",  # 25
    "sync_prompts_removed_file_deleted",  # 25
    "sync_prompts_frontmatter_variables",  # 26
    "sync_mcp_templates_global_and_project_override_guard",  # 27
    "sync_mcp_templates_adopt_exact_legacy_rows",  # 28
    "sync_mcp_templates_project_rows_not_adopted",  # 29
    "sync_mcp_templates_removed_file_pruned",  # 30
    "sync_mcp_templates_last_file_removed_pruned",  # 31
    "sync_mcp_templates_missing_root_no_prune",  # 31
    "sync_mcp_templates_instance_hook_retrofitted",  # 32
    "sync_detection_manifests_written",  # 33
    "sync_detection_user_manifest_saved",  # 33
    "sync_integrity_dirty_tree_refused_dev_mode",  # 34
    "sync_integrity_clean_tree_proceeds",  # 34
    "sync_integrity_exact_override_bypasses",  # 35
    "sync_bundled_logging_changed_info",  # 37
    "sync_bundled_logging_noop_debug",  # 37
    "sync_bundled_logging_failure",  # 37
    "sync_all_families_first_run",  # 38
    "sync_all_families_second_run_no_revision_bump",  # 39
    "sync_start_publish_dev_mode_only",  # 40 (K6)
    "sync_purge_soft_deleted_over_30_days",  # 41
    "sync_purge_soft_deleted_under_30_days_kept",  # 41
)


def _file_cases() -> dict[str, dict[str, dict[str, Any]]]:
    """Each recorded catalog_tpl file's cases by id, keyed by file name."""
    return {
        path.name: {str(case["id"]): case for case in document["cases"]}
        for path, document in corpus.load_family_files(FAMILY)
    }


FILE_CASES = _file_cases()
SYNC = FILE_CASES.get(SYNC_FILE, {})


def test_catalog_tpl_has_sync_cases() -> None:
    assert SYNC, f"{FAMILY} records no case in {SYNC_FILE}"


def test_catalog_tpl_sync_records_exactly_the_named_cases() -> None:
    assert list(SYNC) == list(SYNC_CASE_IDS), (
        f"{SYNC_FILE} records other cases than the named ones: {list(SYNC)}"
    )


@pytest.mark.parametrize("case_id", SYNC_CASE_IDS)
def test_sync_case_replays(case_id: str, request: pytest.FixtureRequest) -> None:
    assert case_id in SYNC, f"{SYNC_FILE} records no case {case_id}"
    case = SYNC[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    db = request.getfixturevalue("temp_db")
    observed = corpus.replay_case(case, targets=targets.sync_targets(db))
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"


def test_sync_forward_and_reverse_recordings_agree(
    tmp_path: Path, request: pytest.FixtureRequest
) -> None:
    recorded = {f"{FAMILY}/{name}" for name in FILE_CASES}
    named = f"{FAMILY}/{SYNC_FILE}"
    assert named in recorded, f"{FAMILY} has no recorded {SYNC_FILE} to compare: {recorded}"
    db = request.getfixturevalue("temp_db")
    check = recorder.forward_reverse_check(
        FAMILY,
        registry=SecretRegistry(),
        scratch_root=tmp_path,
        targets={**targets.sync_targets(db), **targets.dryrun_targets()},
    )
    assert named in check.files, f"the recordings hold {check.files}"
    assert check.differing == (), f"forward and reverse recordings differ in {check.differing}"
