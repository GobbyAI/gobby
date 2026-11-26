"""CLI case fixtures: the cwd a case runs in, the files it writes, and synthetic-only startups.

A cli case's ``invocation.cwd`` names a fixture from cli_cwd_fixtures.json. ``git`` is a fresh
one-commit repository under the CLI home whose HEAD is the file's pinned ``head``, and
``project`` is the family daemon's project directory. A ``cli_files_write`` side effect records
what the child wrote under the CLI home or the case's cwd, and nothing the sandbox wrote. A family
startup that declares ``synthetic_only`` starts a daemon whose database and project directory
hold no bundled definition. The Rust replay pins its half in
``http_replay/cli_observe/cwd_tests.rs``.

The probes are POSIX sh scripts that use shell builtins and absolute paths only.
"""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import httpx
import pytest
import yaml

from tests.contracts import (
    cli_send_policy,
    corpus_v3,
    pilot_family,
    recorder_v3,
    recorder_v3_cli,
    recorder_v3_cli_fixtures,
)
from tests.contracts.recorder_daemon_v3 import recorder_daemon
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.contracts.recorder_v3_startup import definition_inventory
from tests.e2e import conftest as e2e
from tests.fixtures.hub_guard import harness_database_name

FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
FIXTURES = json.loads(recorder_v3_cli_fixtures.FIXTURES_FILE.read_text(encoding="utf-8"))
GIT_FIXTURE = FIXTURES["git"]
# The system definitions code may name (ruling 39), read from the gate's data, never spelled here.
GATE_FILE = Path(__file__).resolve().parents[1] / "ci" / "rust_bundled_definition_gate.json"
SYSTEM_DEFINITIONS = frozenset(
    json.loads(GATE_FILE.read_text(encoding="utf-8"))["system_definitions"]
)
# Reports the cwd the child runs in and which fixture marks it holds.
CWD_PROBE = """#!/bin/sh
printf 'cwd=%s\\n' "$(pwd)"
if [ -d .git ]; then printf 'git=yes\\n'; else printf 'git=no\\n'; fi
if [ -f .gobby/project.json ]; then printf 'project=yes\\n'; else printf 'project=no\\n'; fi
case "$(pwd)" in "$HOME"/*) printf 'under=home\\n' ;; *) printf 'under=elsewhere\\n' ;; esac
exit 0
"""
# Writes one file under the home, creates one under the cwd and changes the cwd's README.
WRITER_PROBE = """#!/bin/sh
/bin/mkdir -p "$HOME/Library/LaunchAgents" out
printf 'plist\\n' > "$HOME/Library/LaunchAgents/probe.plist"
printf 'report\\n' > out/report.txt
printf 'changed\\n' >> README.md
exit 0
"""
QUIET_PROBE = """#!/bin/sh
exit 0
"""


def _run_database() -> RunDatabase:
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return RunDatabase(name=name, url=f"{HUB}/{name}", base_url=f"{HUB}/gobby_test")


def _credential() -> str:
    return f"cli-{uuid4().hex}"


def _sandbox(tmp_path: Path) -> CliSandbox:
    return recorder_v3_cli.open_cli_sandbox(
        tmp_path / "run",
        run=_run_database(),
        daemon_url=FAMILY_DAEMON_URL,
        credential=_credential(),
    )


def _script(directory: Path, name: str, text: str) -> Path:
    path = directory / name
    path.write_text(text)
    path.chmod(0o755)
    return path


def _venv_entry_point(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, text: str) -> Path:
    """Put the CLI entry point (and so the PATH's venv entry) in a test-owned directory."""
    venv_bin = tmp_path / "venv" / "bin"
    venv_bin.mkdir(parents=True)
    entry = _script(venv_bin, "gobby", text)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", entry)
    return entry


def _project(tmp_path: Path) -> Path:
    project = tmp_path / "project"
    (project / ".gobby").mkdir(parents=True)
    (project / ".gobby" / "project.json").write_text(json.dumps({"id": str(uuid4())}))
    return project.resolve()


def _daemon(tmp_path: Path, project_dir: Path | None = None) -> SimpleNamespace:
    return SimpleNamespace(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        operator_token=_credential,
        home=tmp_path / "daemon-home",
        project_dir=project_dir,
    )


def _case(name: str, *, cwd: str | None = None, side_effects: Any = None) -> dict[str, Any]:
    invocation: dict[str, Any] = {"argv": ["status"], "stdin": None}
    if cwd is not None:
        invocation["cwd"] = cwd
    case: dict[str, Any] = {
        "name": name,
        "kind": "cli",
        "family": "cli_probe",
        "credential": "none",
        "invocation": invocation,
        "response": {"exit": 0, "stdout": "", "stderr": ""},
    }
    if side_effects is not None:
        case["side_effects"] = side_effects
    case["mask"] = []
    return case


def _git_head(directory: Path) -> str:
    """The HEAD commit of the repository at exactly ``directory``, or "" when it is none."""
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(directory),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CEILING_DIRECTORIES": str(directory.parent),
    }
    done = subprocess.run(
        ["git", "rev-parse", "--show-toplevel", "HEAD"],
        cwd=directory,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    lines = done.stdout.split()
    if done.returncode != 0 or len(lines) != 2 or Path(lines[0]).resolve() != directory.resolve():
        return ""
    return lines[1]


def _lines(stdout: str, prefix: str) -> list[str]:
    return [line[len(prefix) :] for line in stdout.splitlines() if line.startswith(prefix)]


def _no_http_client() -> httpx.Client:
    """A client whose every request fails the test: a cli case sends no HTTP request."""

    def refuse(request: httpx.Request) -> httpx.Response:
        raise AssertionError(f"a cli case sent {request.method} {request.url}")

    return httpx.Client(base_url="http://127.0.0.1:9", transport=httpx.MockTransport(refuse))


@pytest.mark.unit
def test_a_git_cwd_is_a_fresh_fixture_repo_under_the_cli_home_at_the_shared_head(
    tmp_path: Path,
) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_git_cwd", cwd="git")
    cwd = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    expected = sandbox.home / GIT_FIXTURE["dir"] / case["name"]
    assert cwd == expected, f"the git cwd {cwd} is not {expected}, under the CLI home"
    assert _git_head(cwd) == GIT_FIXTURE["head"], "the git cwd is not the shared fixture commit"
    (cwd / "left-over.txt").write_text("an earlier run's write\n")
    again = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    assert again == cwd
    assert not (again / "left-over.txt").exists(), "a reopened git cwd kept an earlier run's file"
    assert _git_head(again) == GIT_FIXTURE["head"]


@pytest.mark.unit
def test_a_project_cwd_is_the_family_daemons_project_directory(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    project = _project(tmp_path)
    case = _case("cli_probe_project_cwd", cwd="project")
    cwd = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=project)
    assert cwd == project, f"the project cwd {cwd} is not the family project {project}"


@pytest.mark.unit
def test_a_project_cwd_without_a_family_project_is_refused(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_project_cwd", cwd="project")
    with pytest.raises(CliSandboxError, match="family project"):
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)


@pytest.mark.unit
@pytest.mark.parametrize(
    ("fixture", "marks"),
    [
        ("git", {"git=": ["yes"], "project=": ["no"], "under=": ["home"]}),
        ("project", {"git=": ["no"], "project=": ["yes"], "under=": ["elsewhere"]}),
    ],
    ids=["git", "project"],
)
def test_the_recorder_runs_a_cwd_fixture_case_in_that_fixture(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fixture: str, marks: dict[str, list[str]]
) -> None:
    assert recorder_v3_cli_fixtures.CWD_KEY in cli_send_policy.INVOCATION_KEYS, (
        "the CLI send policy does not admit a cwd fixture key"
    )
    _venv_entry_point(tmp_path, monkeypatch, CWD_PROBE)
    daemon = _daemon(tmp_path, _project(tmp_path))
    case = _case(f"cli_probe_{fixture}_cwd", cwd=fixture)
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli", case, client, daemon, operator={}, scratch=tmp_path, run=_run_database()
        )
    assert response["exit"] == 0, response
    # The case's fixture is the cwd the output aliases.
    assert _lines(response["stdout"], "cwd=") == ["@root:cwd@"], response
    for prefix, expected in marks.items():
        assert _lines(response["stdout"], prefix) == expected, response


@pytest.mark.unit
def test_the_recorder_records_the_files_a_cli_case_writes_under_its_home_and_cwd(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    channel = recorder_v3_cli_fixtures.CLI_FILES_CHANNEL
    assert channel in corpus_v3.CHANNELS, f"the corpus has no {channel} channel"
    _venv_entry_point(tmp_path, monkeypatch, WRITER_PROBE)
    case = _case(
        "cli_probe_files_write",
        cwd="git",
        side_effects=[
            {"channel": channel, "match": {"root": "home", "glob": "Library/**/*"}},
            {"channel": channel, "match": {"root": "cwd", "glob": "**/*"}},
        ],
    )
    observation, _window = recorder_v3._run_case(
        _run_database(), _daemon(tmp_path), case, operator={}, scratch=tmp_path
    )
    assert observation.response["exit"] == 0, observation.response
    assert observation.side_effects == [
        [{"change": "created", "path": "Library/LaunchAgents/probe.plist"}],
        [
            {"change": "created", "path": "out/report.txt"},
            {"change": "modified", "path": "README.md"},
        ],
    ]


@pytest.mark.unit
def test_a_cli_files_capture_records_none_of_the_sandboxs_own_writes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    channel = recorder_v3_cli_fixtures.CLI_FILES_CHANNEL
    assert channel in corpus_v3.CHANNELS, f"the corpus has no {channel} channel"
    _venv_entry_point(tmp_path, monkeypatch, QUIET_PROBE)
    # The sandbox writes its bootstrap.yaml and files directory and builds the git fixture
    # before the child starts; a child that writes nothing records nothing under either root.
    case = _case(
        "cli_probe_files_quiet",
        cwd="git",
        side_effects=[
            {"channel": channel, "match": {"root": "home", "glob": "**/*"}},
            {"channel": channel, "match": {"root": "cwd", "glob": "**/*"}},
        ],
    )
    observation, _window = recorder_v3._run_case(
        _run_database(), _daemon(tmp_path), case, operator={}, scratch=tmp_path
    )
    assert observation.response["exit"] == 0, observation.response
    assert observation.side_effects == [[], []]


def _named_definitions(workflows: Path) -> set[str]:
    """The definition names the YAML files under ``workflows`` declare."""
    names: set[str] = set()
    for path in sorted(workflows.rglob("*.yaml")):
        body = yaml.safe_load(path.read_text())
        if isinstance(body, dict) and isinstance(body.get("name"), str):
            names.add(body["name"])
        if isinstance(body, dict) and isinstance(body.get("rules"), dict):
            names.update(str(name) for name in body["rules"])
    return names


@pytest.mark.unit
def test_a_synthetic_only_startup_leaves_no_bundled_definition_in_the_family_project(
    tmp_path: Path,
) -> None:
    root = tmp_path / "project"
    root.mkdir()
    e2e.build_e2e_project(root, git=False)
    recorder_v3_cli_fixtures.strip_bundled_definitions(root)
    bundled = pilot_family.bundled_definition_names() - SYSTEM_DEFINITIONS
    left = sorted(_named_definitions(root / ".gobby") & bundled)
    assert left == [], f"the family project still holds the bundled definitions {left}"


@pytest.mark.e2e
def test_a_synthetic_only_family_daemon_and_its_project_hold_no_bundled_definition() -> None:
    from gobby.storage.hub.postgres import PostgresHubDatabase

    startup = {recorder_v3_cli_fixtures.SYNTHETIC_ONLY_KEY: True}
    with (
        recorder_v3.open_run_database() as run,
        recorder_daemon(base_url=run.base_url, database_url=run.url, startup=startup) as daemon,
    ):
        # A project cwd case runs in this directory, so a verb that reads its definition files
        # would list what it holds.
        in_project = _named_definitions(daemon.project_dir / ".gobby")
        database = PostgresHubDatabase(run.url)
        try:
            inventory = definition_inventory(database)
        finally:
            database.close()
    bundled = pilot_family.bundled_definition_names() - SYSTEM_DEFINITIONS
    left = sorted(in_project & bundled)
    assert left == [], f"the synthetic-only family project holds the bundled definitions {left}"
    found = {kind: sorted(set(names) & bundled) for kind, names in inventory.items()}
    assert found == {kind: [] for kind in inventory}, (
        f"a synthetic-only family daemon holds the bundled definitions {found}"
    )
