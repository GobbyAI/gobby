"""Check that the worker's step table covers the periodic inventory."""

import json
from pathlib import Path
from unittest.mock import Mock

from gobby.scheduler.scheduler import CronScheduler
from gobby.worker.periodic.automation import SystemAutomationLoop
from gobby.worker.periodic.families import CapabilityRefreshCoordinator
from gobby.worker.periodic.steps import build_groups

PERIODIC = Path(__file__).parent / "periodic"


def test_worker_steps_match_the_loop_list() -> None:
    inventory = json.loads((PERIODIC / "loop_list.json").read_text())
    expected = {
        row["group"]: tuple(
            step["step"] for segment in row["segments"] for step in segment["steps"]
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
    active.code_index.symbol_summary.enabled = False
    active.code_index.community_label.enabled = False
    groups = build_groups(owner)
    assert len(groups) == len(expected)
    assert {group.name: tuple(step.name for step in group.steps) for group in groups} == expected


def test_every_operation_group_has_corpus_cases() -> None:
    inventory = json.loads((PERIODIC / "loop_list.json").read_text())
    expected = {
        row["group"]
        for row in inventory["groups"]
        if any(step["kind"] == "op" for segment in row["segments"] for step in segment["steps"])
    }
    covered = set()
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
    assert expected == covered
