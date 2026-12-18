"""Check that the worker's step table covers the periodic inventory."""

import json
from pathlib import Path
from unittest.mock import Mock

from gobby.providers.capabilities.refresh import CapabilityRefreshCoordinator
from gobby.scheduler.scheduler import CronScheduler
from gobby.system_automation import SystemAutomationLoop
from gobby.worker.periodic.steps import build_groups
from tests.contracts import test_periodic_families as family_cases

PERIODIC = Path(__file__).parent / "periodic"


def test_worker_steps_match_the_loop_list() -> None:
    inventory = json.loads((PERIODIC / "loop_list.json").read_text())
    # The flag's type is compared too: a listed 1 equals True in Python but is not a flag.
    expected = {
        row["group"]: tuple(
            (
                step["step"],
                type(step["skip_rest_on_error"]),
                step["skip_rest_on_error"],
                step["error_scope"],
            )
            for segment in row["segments"]
            for step in segment["steps"]
        )
        for row in inventory["groups"]
        if any(segment["kind"] == "python" for segment in row["segments"])
    }
    owner = Mock()
    owner.bootstrap_config.run_mode.return_value = "hub"
    owner.cron_scheduler = Mock(spec=CronScheduler)
    owner.system_automation_loop = Mock(spec=SystemAutomationLoop)
    owner.http_server.services.provider_capability_service = Mock(spec=CapabilityRefreshCoordinator)
    owner.http_server.services.provider_capability_service._interval_seconds = 3600
    active = owner.config_runtime.capture.return_value.snapshot.active
    active.code_index.maintenance_interval_seconds = 3600
    active.code_index.symbol_summary.enabled = False
    active.code_index.community_label.enabled = False
    groups = build_groups(owner)
    assert len(groups) == len(expected)
    assert {
        group.name: tuple(
            (step.name, type(step.skip_rest_on_error), step.skip_rest_on_error, step.error_scope)
            for step in group.steps
        )
        for group in groups
    } == expected


def test_every_operation_group_has_corpus_cases() -> None:
    inventory = json.loads((PERIODIC / "loop_list.json").read_text())
    expected = {
        row["group"]
        for row in inventory["groups"]
        if any(step["kind"] == "op" for segment in row["segments"] for step in segment["steps"])
    }
    covered: set[str] = set()
    for path in (PERIODIC / "cases").glob("*.json"):
        corpus = json.loads(path.read_text())
        covered.update(name for name, cases in corpus.get("groups", {}).items() if cases)
        if corpus.get("group"):
            covered.add(corpus["group"])
        for case in corpus.get("cases", []):
            if case.get("group"):
                covered.add(case["group"])
    cron = json.loads((PERIODIC / "cases" / "cron.json").read_text())
    covered.update(f"cron-{name}" for name in ("tick", "cleanup") if cron[name])
    # These groups expose effects through observed calls rather than table deltas. Keep
    # their handwritten cases tied to the inventory through the actual test functions.
    call_cases = {
        family_cases.OAUTH_KEEPALIVE: (
            family_cases.test_oauth_keepalive_runs_exactly_once_per_iteration,
            family_cases.test_oauth_keepalive_pass_failure_is_caught_and_the_next_iteration_runs,
        ),
        family_cases.CODE_INDEX: (
            family_cases.test_code_index_maintenance_runs_one_pass_per_iteration,
            family_cases.test_code_index_maintenance_failure_is_caught_and_the_next_iteration_runs,
            family_cases.test_code_index_gate_withholds_the_group,
        ),
        family_cases.SERVICE_HEALTH: (
            family_cases.test_service_health_marks_an_unanswered_ping_and_clears_it_on_recovery,
            family_cases.test_service_health_marks_a_hung_graph_service_within_its_bound,
        ),
    }
    assert covered.isdisjoint(call_cases)
    covered.update(call_cases)
    assert expected == covered
