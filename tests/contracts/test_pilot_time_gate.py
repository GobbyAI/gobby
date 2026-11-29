"""The aggregate time gate over the six pilot replay junit files."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

from tests.contracts import pilot_time_gate
from tests.contracts.pilot_time_gate import TARGETS

GATE = Path(pilot_time_gate.__file__).resolve()


def _suite(tests: int, seconds: float) -> str:
    return f'<testsuite name="pytest" tests="{tests}" time="{seconds}"></testsuite>'


def _write(scratch: Path, times: dict[str, float], *, tests: int = 3) -> None:
    scratch.mkdir(parents=True, exist_ok=True)
    for target, seconds in times.items():
        body = f"<testsuites>{_suite(tests, seconds)}</testsuites>"
        (scratch / f"pilot-{target}.xml").write_text(body)


def _all(seconds: float) -> dict[str, float]:
    return dict.fromkeys(TARGETS, seconds)


def test_gate_passes_six_targets_under_both_limits(tmp_path: Path) -> None:
    _write(tmp_path, _all(250.0))
    files = pilot_time_gate.junit_files(tmp_path)
    assert [path.name for path in files] == [f"pilot-{target}.xml" for target in TARGETS]
    assert pilot_time_gate.check_times(files) == [], "six targets under both limits fail"


def test_gate_fails_a_target_over_its_limit(tmp_path: Path) -> None:
    _write(tmp_path, {**_all(100.0), "gateway": 600.5})
    problems = pilot_time_gate.check_times(pilot_time_gate.junit_files(tmp_path))
    assert problems and all("pilot-gateway.xml" in line for line in problems), problems


def test_gate_fails_a_total_over_its_limit(tmp_path: Path) -> None:
    _write(tmp_path, _all(301.0))
    problems = pilot_time_gate.check_times(pilot_time_gate.junit_files(tmp_path))
    assert problems == [problems[0]] and "together" in problems[0], problems


@pytest.mark.parametrize(
    ("body", "reason"),
    [
        (None, "missing"),
        ("<testsuites>", "not readable XML"),
        (f"<testsuites>{_suite(0, 1.0)}</testsuites>", "reports no test"),
        ('<testsuite tests="x" time="1"></testsuite>', "not a number"),
        (f'<testsuites>{_suite(3, 1.0)}<testsuite tests="3"></testsuite></testsuites>', "no time"),
        (f"<testsuites>{_suite(3, 400.0)}{_suite(3, -350.0)}</testsuites>", "negative time"),
        (f"<testsuites>{_suite(3, float('nan'))}</testsuites>", "not finite"),
        (f"<testsuites>{_suite(3, float('inf'))}</testsuites>", "not finite"),
        (f"<testsuites>{_suite(3, float('-inf'))}</testsuites>", "not finite"),
        (f"<testsuites>{_suite(-2, 1.0)}{_suite(3, 1.0)}</testsuites>", "negative test count"),
    ],
    ids=[
        "missing",
        "malformed",
        "empty",
        "non-numeric",
        "no-time",
        "negative-time",
        "nan-time",
        "infinite-time",
        "negative-infinite-time",
        "negative-test-count",
    ],
)
def test_gate_fails_a_missing_or_unusable_file(
    tmp_path: Path, body: str | None, reason: str
) -> None:
    _write(tmp_path, {target: 10.0 for target in TARGETS if target != "callers"})
    if body is not None:
        (tmp_path / "pilot-callers.xml").write_text(body)
    problems = pilot_time_gate.check_times(pilot_time_gate.junit_files(tmp_path))
    assert len(problems) == 1, problems
    assert problems[0].startswith("pilot-callers.xml: ") and reason in problems[0], problems


def test_gate_runs_as_a_script_on_the_scratch_directory(tmp_path: Path) -> None:
    _write(tmp_path, _all(10.0))
    passing = subprocess.run(
        [sys.executable, "-I", str(GATE), str(tmp_path)], capture_output=True, text=True
    )
    assert passing.returncode == 0, passing.stderr
    assert "total: 60.0 s" in passing.stdout, passing.stdout
    (tmp_path / "pilot-a1.xml").unlink()
    failing = subprocess.run(
        [sys.executable, "-I", str(GATE), str(tmp_path)], capture_output=True, text=True
    )
    assert failing.returncode == 1 and "pilot-a1.xml" in failing.stderr, failing.stderr


def test_check_times_reads_only_the_second_set_files_it_is_given(tmp_path: Path) -> None:
    second = pilot_time_gate.SESSIONS_AGENTS_TARGETS
    assert second and not set(second) & set(TARGETS), second
    # The pilot's six are far over the sum; the second set's files alone are read.
    _write(tmp_path, {**_all(599.0), **dict.fromkeys(second, 100.0)})
    files = pilot_time_gate.junit_files(tmp_path, second)
    assert [path.name for path in files] == [f"pilot-{target}.xml" for target in second]
    assert pilot_time_gate.check_times(files) == [], "the second set passes under both limits"
    _write(tmp_path, {second[0]: 600.5})
    problems = pilot_time_gate.check_times(pilot_time_gate.junit_files(tmp_path, second))
    assert problems and f"pilot-{second[0]}.xml" in problems[0], problems
