"""Differential coverage and read-only behavior for the B0-READ owned surfaces."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any, cast

import pytest

from scripts.parity_waivers import cite_waiver, load_waivers
from tests.contracts import pilot_family, pilot_replay
from tests.fixtures.build_timeout import outside_test_timeout

FIXTURES = Path(__file__).with_name("fixtures") / "b0_read"
DETAIL_CASE = "tasks_http_get_uuid"
RELAY_COUNTS = {"default": (1, 0), "proxy": (1, 0), "compare": (1, 1), "native": (0, 1)}
OBSERVATION_TEST = "tasks_read::tasks_differential_observations"
OBSERVATION_PREFIX = "B0-READ observations "
OBSERVATION_TIMEOUT_SECONDS = 90
SUITE_BUILD_TIMEOUT_SECONDS = 1800
CONFINEMENT_CASES = {
    "tasks.http-detail.foreign-object": "tasks_http_get_browser_cross_project",
    "tasks.http-comments.foreign-object": "tasks_http_comments_list_browser_cross_project",
    "tasks.http-dependencies.foreign-root": "tasks_http_dependencies_foreign_browser_root",
    "tasks.http-dependencies.foreign-branch": "tasks_http_dependencies_foreign_browser_branch",
}
# The shared SQL seeds and request headers carry UUIDs derived from these case names.
CONFINEMENT_SEED_NAMES = {
    "tasks_http_comments_list_browser_cross_project": "tasks_http_get_browser_cross_project",
    "tasks_http_dependencies_foreign_browser_root": "tasks_http_get_browser_cross_project",
    "tasks_http_dependencies_foreign_browser_branch": "tasks_http_dependencies_list_browser",
}


@dataclass(frozen=True)
class Observation:
    response: object
    db_delta: tuple[object, ...]
    side_effects: tuple[object, ...]
    relays: int
    native_reads: int
    compare_matched: bool
    compare_native_status: int | None
    compare_diff: bool


def _owned_keys() -> set[str]:
    record = pilot_family.REPO_ROOT / "docs" / "port" / "record.md"
    b0_read = record.read_text(encoding="utf-8").split("### B0-READ:", 1)[1]
    owned = b0_read.split("#### Owned rows", 1)[1].split("\n#### ", 1)[0]
    return {line[3:-1] for line in owned.splitlines() if line.startswith("- `")}


def _matrix() -> dict[str, str]:
    path = FIXTURES / "matrix.json"
    if not path.exists():
        return {}
    return cast("dict[str, str]", json.loads(path.read_text(encoding="utf-8")))


def _case(name: str) -> dict[str, Any]:
    supplemental = FIXTURES / f"{name}.json"
    path = supplemental if supplemental.exists() else pilot_family.V3_DIR / f"{name}.json"
    return cast("dict[str, Any]", json.loads(path.read_text(encoding="utf-8")))


@pytest.fixture(scope="session")
def replay_suite() -> Path:
    """Build the owning integration suite once, then invoke its adapter on each seed."""
    with outside_test_timeout():
        try:
            listed = subprocess.run(
                [
                    "cargo",
                    "nextest",
                    "list",
                    "--locked",
                    "-p",
                    "gobby-daemon",
                    "--test",
                    "suite",
                    "--list-type",
                    "binaries-only",
                    "--message-format",
                    "json",
                ],
                cwd=pilot_family.REPO_ROOT,
                check=False,
                capture_output=True,
                text=True,
                timeout=SUITE_BUILD_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired:
            pytest.fail(
                f"Preparing the Rust replay suite exceeded {SUITE_BUILD_TIMEOUT_SECONDS}s "
                "before any confinement case ran",
                pytrace=False,
            )
    assert listed.returncode == 0, listed.stderr
    binaries = json.loads(listed.stdout)["rust-binaries"]
    paths = [
        Path(entry["binary-path"]) for entry in binaries.values() if entry["binary-name"] == "suite"
    ]
    assert len(paths) == 1, "the daemon integration suite must have exactly one binary"
    return paths[0]


@pytest.fixture
def task_http_recorder(monkeypatch: pytest.MonkeyPatch) -> None:
    original = pilot_replay.group_startup

    def startup(group: str, family: str, manifest: Mapping[str, Any]) -> Mapping[str, Any]:
        entry = dict(original(group, family, manifest) or {})
        # These HTTP cases never use a terminal. Keep recorder startup independent of gterm.
        entry["config"] = {**(entry.get("config") or {}), "terminal_host.enabled": False}
        return entry

    monkeypatch.setattr(pilot_replay, "group_startup", startup)


def _isolated_observations(
    case: Mapping[str, Any], *, scratch: Path, suite: Path
) -> Mapping[str, Observation]:
    """Seed and replay Python, then send the same case through each Rust door."""
    groups = pilot_replay.ReplayGroups((str(case["family"]),), scratch=scratch)
    try:
        daemon = groups.daemon_for(case)
        assert isinstance(daemon, pilot_replay.GroupDaemon)
        baseline = pilot_replay.collect_redact_normalize(
            case, daemon=daemon, after_pass_observation=None, response_secret_fields=None
        )
        assert baseline.response == case["response"], case["name"]
        assert not baseline.db_delta, case["name"]
        assert not baseline.side_effects, case["name"]
        launch = daemon.daemon.launch
        assert launch is not None, "the recorder has a supervised daemon"
        instance, _ = launch
        # The Python runner renews its embedding lease in this database while alive.
        daemon.stop_daemon()
        assert not instance.is_alive(), "stop the recorder before the Rust database census"
        try:
            run = subprocess.run(
                [str(suite), "--ignored", "--exact", "--nocapture", OBSERVATION_TEST],
                cwd=pilot_family.REPO_ROOT,
                env={**os.environ, "GOBBY_HOME": str(daemon.daemon.home)},
                input=json.dumps(
                    {
                        "case": case["name"],
                        "database_url": daemon.run.url,
                        "http_case": case if case["kind"] == "http" else None,
                        "response": baseline.response,
                    }
                ),
                capture_output=True,
                text=True,
                check=False,
                timeout=OBSERVATION_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired:
            pytest.fail(
                f"{case.get('waiver', case['name'])}: Python replay and shutdown completed; "
                f"Rust observations exceeded {OBSERVATION_TIMEOUT_SECONDS}s",
                pytrace=False,
            )
        assert run.returncode == 0, f"{case['name']}\n{run.stdout}\n{run.stderr}"
        lines = [
            line.removeprefix(OBSERVATION_PREFIX)
            for line in run.stdout.splitlines()
            if line.startswith(OBSERVATION_PREFIX)
        ]
        assert len(lines) == 1, "the replay suite must emit one observation document"
        return {
            mode: Observation(
                response=observed["response"],
                db_delta=tuple(observed["db_delta"]),
                side_effects=tuple(observed["side_effects"]),
                relays=observed["relays"],
                native_reads=observed["native_reads"],
                compare_matched=observed["compare_matched"],
                compare_native_status=observed.get("compare_native_status"),
                compare_diff=observed.get("compare_diff", False),
            )
            for mode, observed in json.loads(lines[0]).items()
        }
    finally:
        groups.close()


def test_each_b0_read_has_isolated_dual_replay() -> None:
    matrix = _matrix()
    expected = _owned_keys()
    assert len(expected) == 19
    assert matrix.keys() == expected, f"missing replay rows: {sorted(expected - matrix.keys())}"
    for key, name in matrix.items():
        case = _case(name)
        assert case["ledger_key"] == key, name
        assert pilot_family.succeeded(case), name
        assert not pilot_family.has_recorded_delta(case), name

    waivers = load_waivers(FIXTURES / "parity-waivers.json", surfaces=expected)
    assert waivers.keys() == CONFINEMENT_CASES.keys()


def test_b0_read_activation_profile_names_the_owned_rows() -> None:
    path = FIXTURES / "activation.json"
    assert path.exists(), "the dormant B0 read activation profile is missing"
    profile = json.loads(path.read_text(encoding="utf-8"))
    assert (profile["family"], profile["backend"]) == ("tasks", "proxy")
    http, mcp = set(profile["http"]), set(profile["mcp"])
    assert len(http) == len(profile["http"]) and len(mcp) == len(profile["mcp"])
    assert all(key.startswith("HTTP GET ") for key in http)
    assert all(key.startswith("MCP ") for key in mcp)
    assert http | mcp == _owned_keys()
    assert http == {key for key in _matrix() if key.startswith("HTTP ")}


@pytest.mark.parametrize("name", sorted({DETAIL_CASE, *_matrix().values()}))
def test_b0_read_replay_preserves_database_and_proxy_authority(
    name: str, tmp_path: Path, replay_suite: Path
) -> None:
    case = _case(name)
    observations = _isolated_observations(case, scratch=tmp_path, suite=replay_suite)
    assert observations.keys() == RELAY_COUNTS.keys(), f"missing backend replay for {name}"
    for mode, observed in observations.items():
        label = f"{name} ({mode})"
        assert observed.response == case["response"], label
        assert observed.db_delta == (), label
        assert observed.side_effects == (), label
        assert (observed.relays, observed.native_reads) == RELAY_COUNTS[mode], label
        assert observed.compare_matched == (mode == "compare"), label


def _confinement_case(waiver_id: str) -> dict[str, Any]:
    name = CONFINEMENT_CASES[waiver_id]
    path = pilot_family.V3_DIR / f"{name}.json"
    case = cast("dict[str, Any]", json.loads(path.read_text(encoding="utf-8")))
    assert case["name"] == name
    case["name"] = CONFINEMENT_SEED_NAMES.get(name, name)
    return case


@pytest.mark.parametrize("waiver_id", tuple(CONFINEMENT_CASES))
@pytest.mark.usefixtures("task_http_recorder")
def test_b0_read_replays_approved_confinement_difference(
    waiver_id: str, tmp_path: Path, replay_suite: Path
) -> None:
    case = _confinement_case(waiver_id)
    assert case["waiver"] == waiver_id
    request = case["request"]
    waivers = load_waivers(FIXTURES / "parity-waivers.json", surfaces=_owned_keys())
    waiver = cite_waiver(
        waivers, waiver_id, kind="http", method=request["method"], path=request["path"]
    )
    assert case["ledger_key"] == waiver.surface
    response = case["response"]
    native = case["native_response"]

    observations = _isolated_observations(case, scratch=tmp_path, suite=replay_suite)
    assert observations.keys() == RELAY_COUNTS.keys()
    for mode, observed in observations.items():
        assert observed.response == (native if mode == "native" else response), mode
        assert observed.compare_diff == (mode == "compare"), mode
        assert not observed.compare_matched, mode
        assert not observed.db_delta, mode
        assert not observed.side_effects, mode
        assert (observed.relays, observed.native_reads) == RELAY_COUNTS[mode], mode
    assert observations["compare"].compare_native_status == native["status"]
