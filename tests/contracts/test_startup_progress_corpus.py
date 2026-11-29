"""Guards for Python's recordings of the startup-progress bodies and the content order.

Each guard re-runs Python's own code with the recorder's fixed inputs, so a change to the
route, the tracker or the content sync order fails here before a native port compares
against a stale recording. Nothing here opens a database or starts a daemon.
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from scripts.port.record_startup_progress import (
    CONTENT_PATH,
    PROGRESS_PATH,
    record_content_order,
    render_progress,
)

PROGRESS: dict[str, Any] = json.loads(PROGRESS_PATH.read_text(encoding="utf-8"))
CONTENT: dict[str, Any] = json.loads(CONTENT_PATH.read_text(encoding="utf-8"))
PYTHON_CASES = [case for case in PROGRESS["cases"] if case["source"] == "python"]
# The hub step and the five initialize phase ids: the public names the recorded Python cases
# use. The native row also serializes the two recovery record names, which no case records.
PUBLIC_STEP_NAMES = {
    "PostgreSQL hub initialized",
    "storage_and_config",
    "content_refusal",
    "startup_content",
    "config_runtime",
    "runtime_services",
}


@pytest.mark.parametrize("case", PYTHON_CASES, ids=lambda case: case["name"])
def test_python_route_renders_each_recorded_case(case: dict[str, Any]) -> None:
    rendered = render_progress(case["inputs"])

    assert rendered["status"] == case["response"]["status"] == 200
    assert rendered["content_type"] == case["response"]["content_type"] == "application/json"
    assert rendered["body_bytes"] == case["response"]["body_bytes"]


def test_python_cases_use_only_public_step_names() -> None:
    for case in PYTHON_CASES:
        inputs = case["inputs"]
        names = [*inputs["completed"], *inputs["scheduled"]]
        names += [entry["subsystem"] for entry in inputs["errors"]]
        assert set(names) <= PUBLIC_STEP_NAMES, case["name"]


@pytest.mark.parametrize("case", CONTENT["cases"], ids=lambda case: case["name"])
def test_content_sync_order_matches_recording(case: dict[str, Any]) -> None:
    assert record_content_order(case["dev_mode"]) == case["calls"]


def test_content_sync_recording_is_the_planned_order() -> None:
    orders = {case["name"]: case["calls"] for case in CONTENT["cases"]}

    assert orders == {
        "dev_on": [
            "bundled",
            "import",
            "project_skills",
            "migration",
            "prompt_manager(dev_mode=true)",
            "skill_manager",
        ],
        "dev_off": [
            "import",
            "project_skills",
            "migration",
            "prompt_manager(dev_mode=false)",
            "skill_manager",
        ],
    }


def test_refused_case_names_its_source() -> None:
    sources = {case["name"]: case["source"] for case in PROGRESS["cases"]}

    assert sources == {
        "starting": "python",
        "steps_and_error": "python",
        "done_recovery_ready": "python",
        "error_text_encoding": "python",
        "refused_503": "gdaemon",
    }
    refused = next(case for case in PROGRESS["cases"] if case["name"] == "refused_503")
    assert refused["response"]["status"] == 503
    assert refused["response"]["retry_after"] == "1"
    assert json.loads(refused["response"]["body_bytes"]) == {
        "error": "backend_refused",
        "status": "unavailable",
        "backend": {
            "state": "refused",
            "refusal": "database schema does not match this binary; see the daemon log",
            "target": "127.0.0.1:1",
        },
    }


def test_sanitized_fields_name_only_error_text() -> None:
    assert PROGRESS["sanitized_fields"] == ["errors[].error"]
