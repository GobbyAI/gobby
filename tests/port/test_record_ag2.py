"""Bounded AG-2 oracle: deterministic failure taxonomy, with synthetic inputs only."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from gobby.failure_categories import classify_exception, classify_failure

pytestmark = pytest.mark.unit

FIXTURE = Path(__file__).parent / "fixtures" / "ag2" / "failure_categories.json"


def record_failure_categories() -> str:
    """Record product category strings without reading transcripts or running agents."""
    observations = {
        "code": classify_failure("lint diagnostic", command="ruff"),
        "test": classify_failure("assertion failed", command="pytest"),
        "environment": classify_failure("connection refused"),
        "dependency": classify_failure("dependency resolution failed"),
        "provider": classify_failure("rate limit"),
        "timeout": classify_failure("operation failed", timed_out=True),
        "timeout_precedence": classify_failure("rate limit", timed_out=True),
        "provider_precedence": classify_failure("rate limit; connection refused"),
        "dependency_precedence": classify_failure("dependency resolution; connection refused"),
        "empty": classify_failure(),
    }
    cause = RuntimeError("connection refused")
    error = RuntimeError("operation failed")
    error.__cause__ = cause
    observations["exception_cause"] = classify_exception(error)
    return json.dumps(observations, indent=2, sort_keys=True) + "\n"


def test_ag2_failure_recording_is_repeatable() -> None:
    first = record_failure_categories()
    second = record_failure_categories()
    assert first == second == FIXTURE.read_text(encoding="utf-8")
