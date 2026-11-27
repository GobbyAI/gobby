"""Replay target for the catalog_cron in-process cases: schedule vectors and storage services.

``catalog/catalog_cron/schedules.json`` holds pure schedule vectors: one ``CronJob`` evaluated
under a fixed instant. ``catalog/catalog_cron/services.json`` holds storage-layer scenarios run
on the isolated test hub. Each case id below must be recorded, with nothing else in its file,
and must replay to its recorded ``expect`` block.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from tests.contracts.catalog import corpus, recorder
from tests.contracts.catalog.catalog_cron import lifecycle_targets, targets
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

FAMILY = "catalog_cron"
SCHEDULES_FILE = "schedules.json"
SERVICES_FILE = "services.json"

SCHEDULE_CASE_IDS = (
    "schedule_cron_daily_0200",
    "schedule_cron_every_15_minutes",
    "schedule_cron_weekday_range_1_5",
    "schedule_cron_weekday_names_mon_fri",
    "schedule_cron_month_name_jan",
    "schedule_cron_alias_hourly",
    "schedule_cron_alias_daily",
    "schedule_cron_alias_weekly",
    "schedule_cron_alias_monthly",
    "schedule_cron_alias_yearly",
    "schedule_cron_alias_midnight",
    "schedule_cron_six_fields_seconds",
    "schedule_cron_seven_fields_year",
    "schedule_cron_day_of_month_and_day_of_week",
    "schedule_cron_leap_day",
    "schedule_cron_dst_spring_gap_eve",
    "schedule_cron_dst_spring_gap_morning",
    "schedule_cron_dst_fall_fold_first",
    "schedule_cron_dst_fall_fold_second",
    "schedule_cron_minute_61",
    "schedule_interval_1",
    "schedule_interval_59",
    "schedule_interval_60",
    "schedule_interval_61",
    "schedule_interval_none",
    "schedule_interval_0",
    "schedule_once_run_at_future",
    "schedule_once_run_at_past",
    "schedule_once_run_at_missing",
    "schedule_disabled",
    "schedule_timezone_mars_olympus",
)

SERVICE_CASE_IDS = (
    "service_create_cron",
    "service_create_interval",
    "service_create_once",
    "service_create_cron_expr_missing",
    "service_create_interval_seconds_missing",
    "service_create_once_run_at_missing",
    "service_create_cron_minute_61",
    "service_create_display_name_whitespace",
    "service_create_timezone_mars_olympus",
    "service_create_timezone_omitted",
    "service_create_project_explicit",
    "service_create_project_unknown",
    "service_create_no_project_context",
    "service_create_name_taken_in_other_project",
    "service_create_handler_action",
    "service_update_field_none",
    "service_update_no_fields",
    "service_update_cron_minute_61",
    "service_update_cron_expr_only",
    "service_update_display_name_empty",
    "service_update_system_row",
    "service_toggle_once_run_at_past",
    "service_toggle_disable_then_enable",
    "service_delete_existing",
    "service_delete_missing",
    "service_delete_system_row",
    "service_list_fifty_five_jobs",
    "service_list_retired_rows",
    "service_list_equal_created_at",
    "service_get_missing",
    "service_get_malformed_id",
    "service_runs_list_agent_run_child",
    "service_runs_list_pipeline_execution_child",
    "service_run_get",
    "display_name_gobby_prefix",
    "display_name_project_uuid_segment",
    "display_name_monitor_pattern",
    "display_name_multi_segment_words",
)


def _file_cases() -> dict[str, dict[str, dict[str, Any]]]:
    """Each recorded catalog_cron file's cases by id, keyed by file name."""
    return {
        path.name: {str(case["id"]): case for case in document["cases"]}
        for path, document in corpus.load_family_files(FAMILY)
    }


FILE_CASES = _file_cases()
SCHEDULES = FILE_CASES.get(SCHEDULES_FILE, {})
SERVICES = FILE_CASES.get(SERVICES_FILE, {})


def test_catalog_cron_has_schedule_and_service_cases() -> None:
    assert SCHEDULES, f"{FAMILY} records no case in {SCHEDULES_FILE}"
    assert SERVICES, f"{FAMILY} records no case in {SERVICES_FILE}"


def test_catalog_cron_records_exactly_the_named_cases() -> None:
    recorded = {SCHEDULES_FILE: list(SCHEDULES), SERVICES_FILE: list(SERVICES)}
    assert recorded == {
        SCHEDULES_FILE: list(SCHEDULE_CASE_IDS),
        SERVICES_FILE: list(SERVICE_CASE_IDS),
    }, f"{FAMILY} records other cases than the named ones: {recorded}"


@pytest.mark.parametrize("case_id", SCHEDULE_CASE_IDS)
def test_schedule_vector_replays(case_id: str) -> None:
    assert case_id in SCHEDULES, f"{SCHEDULES_FILE} records no case {case_id}"
    case = SCHEDULES[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    observed = corpus.replay_case(case, targets=targets.schedule_targets())
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"


@pytest.mark.parametrize("case_id", SERVICE_CASE_IDS)
def test_service_case_replays(case_id: str, request: pytest.FixtureRequest) -> None:
    assert case_id in SERVICES, f"{SERVICES_FILE} records no case {case_id}"
    case = SERVICES[case_id]
    assert "expect" in case, f"{case_id} carries no recorded expect block"
    db = request.getfixturevalue("temp_db")
    observed = corpus.replay_case(case, targets=targets.service_targets(db))
    assert observed == case["expect"], f"{case_id} replays differently: {observed}"


def test_forward_and_reverse_recordings_agree(
    tmp_path: Path, request: pytest.FixtureRequest
) -> None:
    named = {f"{FAMILY}/{SCHEDULES_FILE}", f"{FAMILY}/{SERVICES_FILE}"}
    recorded = {f"{FAMILY}/{name}" for name in FILE_CASES}
    assert named <= recorded, f"{FAMILY} has no recorded file to compare: {sorted(recorded)}"
    db = request.getfixturevalue("temp_db")
    check = recorder.forward_reverse_check(
        FAMILY,
        registry=SecretRegistry(),
        scratch_root=tmp_path,
        targets={
            **targets.schedule_targets(),
            **targets.service_targets(db),
            **targets.route_targets(db),
            **lifecycle_targets.lifecycle_targets(db),
        },
    )
    assert named <= set(check.files), f"the recordings hold {check.files}"
    assert check.differing == (), f"forward and reverse recordings differ in {check.differing}"
