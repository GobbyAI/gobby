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

import hashlib
import json
import os
import subprocess
import sys
import tarfile
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import httpx
import psutil
import pytest
import yaml

from gobby.cli import pack
from gobby.cli import utils as cli_utils
from gobby.cli.installers.service import get_service_status
from gobby.cli.postgres_backup import POSTGRES_BACKUP_ARCHIVE_PREFIX
from gobby.utils.env import E2E_ISOLATED_HOME_ENV
from tests.contracts import (
    cli_send_policy,
    corpus_v3,
    pilot_family,
    recorder_v3,
    recorder_v3_cli,
    recorder_v3_cli_fixtures,
)
from tests.contracts.comms.fake_edge import FakeEdge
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
ARCHIVE_FIXTURE = FIXTURES["archive"]
PLAN_FIXTURE = FIXTURES["plan"]
# The system definitions code may name, read from the gate's data, never spelled here.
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
# Reports the archive fixture's path beside the cwd, whether it is there, and where the cwd is.
ARCHIVE_PROBE = f"""#!/bin/sh
printf 'archive=%s\\n' "$(pwd)/{ARCHIVE_FIXTURE["file"]}"
if [ -f '{ARCHIVE_FIXTURE["file"]}' ]; then printf 'exists=yes\\n'; else printf 'exists=no\\n'; fi
case "$(pwd)" in "$HOME"/*) printf 'under=home\\n' ;; *) printf 'under=elsewhere\\n' ;; esac
exit 0
"""
# Reports the plan fixture's path beside the cwd, whether it and the project file are there, and
# where the cwd is.
PLAN_PROBE = f"""#!/bin/sh
printf 'plan=%s\\n' "$(pwd)/{PLAN_FIXTURE["file"]}"
if [ -f '{PLAN_FIXTURE["file"]}' ]; then printf 'exists=yes\\n'; else printf 'exists=no\\n'; fi
if [ -f .gobby/project.json ]; then printf 'project=yes\\n'; else printf 'project=no\\n'; fi
case "$(pwd)" in "$HOME"/*) printf 'under=home\\n' ;; *) printf 'under=elsewhere\\n' ;; esac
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


def _case(
    name: str, *, cwd: str | None = None, side_effects: Any = None, archive: str | None = None
) -> dict[str, Any]:
    invocation: dict[str, Any] = {"argv": ["status"], "stdin": None}
    if cwd is not None:
        invocation["cwd"] = cwd
    if archive is not None:
        invocation[cli_send_policy.ARCHIVE_KEY] = archive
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
def test_a_project_cwd_whose_family_project_directory_is_missing_is_refused(
    tmp_path: Path,
) -> None:
    sandbox = _sandbox(tmp_path)
    missing = tmp_path / "daemon-project"
    case = _case("cli_probe_project_cwd", cwd="project")
    with pytest.raises(CliSandboxError, match="family project"):
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=missing)
    assert not missing.exists(), "refusing the missing project directory created it"


@pytest.mark.unit
def test_a_missing_family_project_directory_refusal_names_the_missing_path(
    tmp_path: Path,
) -> None:
    # The family project is open; only its directory is gone, so the refusal names that path.
    sandbox = _sandbox(tmp_path)
    missing = tmp_path / "daemon-project"
    case = _case("cli_probe_project_cwd", cwd="project")
    with pytest.raises(CliSandboxError) as refused:
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=missing)
    message = str(refused.value)
    assert str(missing) in message, f"the refusal does not name the missing directory: {message}"
    assert "no family project is open" not in message, message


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


def _sha256(path: Path) -> str:
    """The sha256 of the file at ``path``, or of no bytes when it is no file."""
    return hashlib.sha256(path.read_bytes() if path.is_file() else b"").hexdigest()


def _archive_members(path: Path) -> list[str]:
    """The member names of the gzip tar archive at ``path``, or [] when it is no file."""
    if not path.is_file():
        return []
    with tarfile.open(path, "r:gz") as archive:
        return archive.getnames()


def _archived_manifest(path: Path) -> Any:
    """The parsed ``gobby/manifest.json`` of the archive at ``path``, or None when it has none."""
    if "gobby/manifest.json" not in _archive_members(path):
        return None
    with tarfile.open(path, "r:gz") as archive:
        handle = archive.extractfile("gobby/manifest.json")
        return json.loads(handle.read()) if handle is not None else None


@pytest.mark.unit
@pytest.mark.parametrize("variant", sorted(ARCHIVE_FIXTURE["variants"]))
def test_an_archive_cwd_is_a_fresh_directory_under_the_cli_home_holding_the_pinned_archive(
    tmp_path: Path, variant: str
) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_archive_cwd", cwd="archive", archive=variant)
    cwd = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    expected = sandbox.home / ARCHIVE_FIXTURE["dir"] / case["name"]
    assert cwd == expected, f"the archive cwd {cwd} is not {expected}, under the CLI home"
    pinned = ARCHIVE_FIXTURE["variants"][variant]["sha256"]
    assert _sha256(cwd / ARCHIVE_FIXTURE["file"]) == pinned, (
        f"the {variant} archive is not the pinned archive"
    )
    (cwd / "left-over.txt").write_text("an earlier run's write\n")
    again = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    assert again == cwd
    assert sorted(path.name for path in again.iterdir()) == [ARCHIVE_FIXTURE["file"]], (
        "a reopened archive cwd holds more than its archive"
    )
    assert _sha256(again / ARCHIVE_FIXTURE["file"]) == pinned


@pytest.mark.unit
def test_the_archive_holds_a_fixed_manifest_one_synthetic_file_and_no_datastore_member(
    tmp_path: Path,
) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_archive_members", cwd="archive")
    cwd = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    archive = cwd / ARCHIVE_FIXTURE["file"]
    members = _archive_members(archive)
    assert members == ["gobby/manifest.json", *sorted(ARCHIVE_FIXTURE["files"])], (
        "the default archive does not hold its manifest and then its fixture files"
    )
    manifest = _archived_manifest(archive)
    assert manifest == ARCHIVE_FIXTURE["manifest"], "the archived manifest is not the fixed one"
    assert (manifest["created_at"], manifest["hostname"]) == (
        "2026-01-01T00:00:00+00:00",
        "cli-fixture-host",
    ), "the archived manifest does not carry the fixed creation time and host"
    datastore = [
        name
        for name in members
        if name.startswith((f"{POSTGRES_BACKUP_ARCHIVE_PREFIX}/", "gobby/docker-volumes/"))
    ]
    assert datastore == [], f"the archive carries the datastore members {datastore}"


@pytest.mark.unit
def test_the_manifestless_archive_holds_only_the_fixture_files(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_archive_bare", cwd="archive", archive="without_manifest")
    cwd = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    assert _archive_members(cwd / ARCHIVE_FIXTURE["file"]) == sorted(ARCHIVE_FIXTURE["files"])


@pytest.mark.unit
def test_the_recorder_runs_an_archive_cwd_case_beside_its_archive_and_aliases_its_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _venv_entry_point(tmp_path, monkeypatch, ARCHIVE_PROBE)
    case = _case("cli_probe_archive_run", cwd="archive")
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli",
            case,
            client,
            _daemon(tmp_path),
            operator={},
            scratch=tmp_path,
            run=_run_database(),
        )
    assert response["exit"] == 0, response
    assert _lines(response["stdout"], "archive=") == ["@root:archive@"], response
    assert _lines(response["stdout"], "exists=") == ["yes"], response
    assert _lines(response["stdout"], "under=") == ["home"], response


@pytest.mark.unit
def test_a_real_unpack_in_the_sandbox_stops_and_starts_nothing_and_restores_under_its_home(
    tmp_path: Path,
) -> None:
    # unpack stops a daemon only when <GOBBY_HOME>/gobby.pid names a live process, and the
    # Docker services only when <GOBBY_HOME>/services/docker-compose.yml exists. The archive cwd
    # refuses a home holding the pid file, the sealed home holds no services directory, and every
    # service and container tool resolves to an argv-capturing stub. A fresh home holds none of
    # the archive's files, so unpack asks no overwrite question and needs no --force.
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_archive_unpack", cwd="archive")
    case["invocation"]["argv"] = ["unpack", ARCHIVE_FIXTURE["file"], "--no-docker", "--no-postgres"]
    opened = replace(
        sandbox, cwd=recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    )
    assert not (opened.home / "gobby.pid").exists(), "the sealed home holds a daemon pid file"
    assert not (opened.home / "services").exists(), "the sealed home holds a services directory"
    sent = cli_send_policy.check_cli_send(
        case, home=opened.home, cwd=opened.cwd, database_url=opened.database_url
    )
    with recorder_v3_cli.external_argv_capture(
        opened.root, recorder_v3_cli.CLI_STUB_TOOLS
    ) as capture:
        run = recorder_v3_cli.run_cli(
            sent.argv, sandbox=opened, stdin="", timeout_s=recorder_v3_cli.CLI_TIMEOUT_SECONDS
        )
        calls = capture.drain()
    response = run.response
    assert response["exit"] == 0, response
    assert "daemon" not in response["stdout"].lower(), response
    assert "Docker services" not in response["stdout"], response
    assert calls == [], f"unpack reached the external tools {calls}"
    targets = {name: opened.home / name.removeprefix("gobby/") for name in ARCHIVE_FIXTURE["files"]}
    restored = {
        name: target.read_text(encoding="utf-8")
        for name, target in targets.items()
        if target.is_file()
    }
    assert restored == ARCHIVE_FIXTURE["files"], "unpack did not restore the fixture files"
    assert not (opened.home / "gobby.pid").exists(), "unpack left a daemon pid file"


@pytest.mark.unit
@pytest.mark.parametrize(
    "variant", ["zip", ["with_manifest"], None], ids=["unlisted", "non-string", "null"]
)
def test_an_archive_cwd_naming_no_listed_variant_is_refused_before_it_is_built(
    tmp_path: Path, variant: Any
) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_archive_variant", cwd="archive")
    case["invocation"][cli_send_policy.ARCHIVE_KEY] = variant
    with pytest.raises(CliSandboxError, match="archive variant"):
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    built = sandbox.home / ARCHIVE_FIXTURE["dir"] / case["name"]
    assert not built.exists(), f"a refused archive variant {variant!r} still built {built}"


@pytest.mark.unit
def test_an_archive_cwd_is_refused_when_the_cli_home_holds_a_daemon_pid_file(
    tmp_path: Path,
) -> None:
    # unpack stops the daemon <GOBBY_HOME>/gobby.pid names and, once done, starts a detached
    # daemon process, so the archive cwd runs only in a home with no pid file.
    sandbox = _sandbox(tmp_path)
    (sandbox.home / "gobby.pid").write_text(f"{os.getpid()}\n")
    case = _case("cli_probe_archive_pid", cwd="archive")
    with pytest.raises(CliSandboxError, match="gobby.pid"):
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)


def _text(path: Path) -> str:
    """The text of the file at ``path``, or "" when it is no file."""
    return path.read_text(encoding="utf-8") if path.is_file() else ""


def _plan_case(name: str, variant: str | None = None) -> dict[str, Any]:
    """A ``plan`` cwd case, naming the plan file ``variant`` when one is given."""
    case = _case(name, cwd="plan")
    if variant is not None:
        case["invocation"][cli_send_policy.PLAN_KEY] = variant
    return case


@pytest.mark.unit
@pytest.mark.parametrize("variant", sorted(PLAN_FIXTURE["variants"]))
def test_a_plan_cwd_is_a_fresh_project_directory_under_the_cli_home_holding_its_plan_file(
    tmp_path: Path, variant: str
) -> None:
    sandbox = _sandbox(tmp_path)
    case = _plan_case("cli_probe_plan_cwd", variant)
    cwd = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    expected = sandbox.home / PLAN_FIXTURE["dir"] / case["name"]
    assert cwd == expected, f"the plan cwd {cwd} is not {expected}, under the CLI home"
    written = {name: _text(cwd / name) for name in PLAN_FIXTURE["files"]}
    assert written == PLAN_FIXTURE["files"], "the plan cwd does not hold the fixture's files"
    assert _text(cwd / PLAN_FIXTURE["file"]) == PLAN_FIXTURE["variants"][variant]["text"], (
        f"the plan cwd does not hold the {variant} plan file"
    )
    (cwd / "left-over.txt").write_text("an earlier run's write\n")
    again = recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    assert again == cwd
    assert not (again / "left-over.txt").exists(), "a reopened plan cwd kept an earlier write"
    assert _text(again / PLAN_FIXTURE["file"]) == PLAN_FIXTURE["variants"][variant]["text"]


@pytest.mark.unit
def test_a_plan_cwd_without_a_variant_holds_the_default_plan_file(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    cwd = recorder_v3_cli_fixtures.open_case_cwd(
        sandbox, _plan_case("cli_probe_plan_default"), project_dir=None
    )
    default = PLAN_FIXTURE["variants"][PLAN_FIXTURE["default_variant"]]["text"]
    assert _text(cwd / PLAN_FIXTURE["file"]) == default, "the plan cwd lacks the default plan"


@pytest.mark.unit
@pytest.mark.parametrize(
    "variant", ["draft", ["valid"], None], ids=["unlisted", "non-string", "null"]
)
def test_a_plan_cwd_naming_no_listed_variant_is_refused_before_it_is_built(
    tmp_path: Path, variant: Any
) -> None:
    sandbox = _sandbox(tmp_path)
    case = _case("cli_probe_plan_variant", cwd="plan")
    case["invocation"][cli_send_policy.PLAN_KEY] = variant
    with pytest.raises(CliSandboxError, match="plan variant"):
        recorder_v3_cli_fixtures.open_case_cwd(sandbox, case, project_dir=None)
    built = sandbox.home / PLAN_FIXTURE["dir"] / case["name"]
    assert not built.exists(), f"a refused plan variant {variant!r} still built {built}"


@pytest.mark.unit
def test_the_recorder_runs_a_plan_cwd_case_beside_its_plan_file_in_its_project(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _venv_entry_point(tmp_path, monkeypatch, PLAN_PROBE)
    case = _plan_case("cli_probe_plan_run")
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli",
            case,
            client,
            _daemon(tmp_path),
            operator={},
            scratch=tmp_path,
            run=_run_database(),
        )
    assert response["exit"] == 0, response
    assert _lines(response["stdout"], "plan=") == [f"@root:cwd@/{PLAN_FIXTURE['file']}"], response
    assert _lines(response["stdout"], "exists=") == ["yes"], response
    assert _lines(response["stdout"], "project=") == ["yes"], response
    assert _lines(response["stdout"], "under=") == ["home"], response


@pytest.mark.e2e
def test_a_real_plans_validate_in_the_sandbox_accepts_the_default_plan_file(
    tmp_path: Path,
) -> None:
    # plans validate reads the plan relative to its cwd and resolves completed sections through
    # the cwd's project, so the plan cwd carries its own project file. The run opens the run's
    # own database with the checkout gdaemon; no daemon is started.
    case = _plan_case("cli_probe_plans_validate")
    case["ledger_key"] = "CLI gobby plans validate"
    case["invocation"].update(
        {"argv": ["plans", "validate", PLAN_FIXTURE["file"]], "stdin": "", "sandbox": "test_hub"}
    )
    with recorder_v3.open_run_database() as run, _no_http_client() as client:
        response = recorder_v3._send(
            "cli", case, client, _daemon(tmp_path), operator={}, scratch=tmp_path, run=run
        )
    assert response["exit"] == 0, response
    assert response["stdout"] == (
        f"Plan: @root:cwd@/{PLAN_FIXTURE['file']}\nPhases: 1\n  1: Setup\n"
    ), response


@pytest.mark.unit
def test_the_unpack_stop_path_reads_only_the_sealed_home_and_signals_nothing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """unpack's stop path, run in-process under the CLI child's own environment.

    It reads the daemon pid file only from the sealed home. Under the sealed env's test
    protection, with the isolated-home marker naming that home, its daemon stop asks the UI
    server stop (which returns under test protection), reads only the sealed pid file, and
    refuses a pid that does not hold the sealed home's daemon lock, so it sends no signal and
    never asks the service manager or sweeps for daemons. The restart half is the hazard the
    archive cwd's pid-file refusal guards: once a live pid file marks the daemon stopped, unpack
    spawns a detached daemon process, which no case timeout reaps. This test passes on the
    product as it is; no real daemon process is started.
    """
    sandbox = _sandbox(tmp_path)
    env = recorder_v3_cli.cli_env(sandbox)
    assert env["GOBBY_TEST_PROTECT"] == "1", "the CLI child runs without test protection"
    assert env.get(E2E_ISOLATED_HOME_ENV) == str(sandbox.home), (
        "the CLI child's isolated-home marker does not name the sealed home"
    )
    for name in ("HOME", "GOBBY_HOME", "GOBBY_TEST_PROTECT", E2E_ISOLATED_HOME_ENV):
        monkeypatch.setenv(name, env[name])
    outside = tmp_path / "outside-home"
    outside.mkdir()
    child = subprocess.Popen(["/bin/sleep", "60"], stdin=subprocess.DEVNULL)
    try:
        (outside / "gobby.pid").write_text(f"{child.pid}\n")
        signals: list[tuple[int, int]] = []
        spawned: list[tuple[Any, dict[str, Any]]] = []
        real_kill = os.kill

        def kill(pid: int, sig: int) -> None:
            if sig != 0:
                signals.append((pid, sig))
                return
            real_kill(pid, sig)

        def record_signal(pid: int, sig: int) -> None:
            signals.append((pid, sig))

        def record_spawn(argv: Any, **kwargs: Any) -> None:
            spawned.append((argv, kwargs))

        def record_process_signal(process: psutil.Process, *args: Any) -> None:
            signals.append((process.pid, -1))

        monkeypatch.setattr(os, "kill", kill)
        monkeypatch.setattr(os, "killpg", record_signal)
        for method in ("send_signal", "terminate", "kill"):
            monkeypatch.setattr(psutil.Process, method, record_process_signal)
        monkeypatch.setattr(subprocess, "Popen", record_spawn)
        reached: list[str] = []
        for helper in ("stop_ui_server", "kill_all_gobby_daemons"):
            monkeypatch.setattr(
                cli_utils, helper, lambda *args, _name=helper, **kwargs: reached.append(_name)
            )

        assert cli_utils.get_gobby_home() == sandbox.home
        assert not pack._daemon_is_running(), "unpack read a pid file outside the sealed home"
        (sandbox.home / "gobby.pid").write_text(f"{child.pid}\n")
        assert pack._daemon_is_running(), "unpack does not read the sealed home's pid file"
        assert cli_utils.stop_daemon(quiet=True) is False, (
            "the sealed daemon stop did not refuse a pid without the sealed daemon lock"
        )
        assert signals == [], f"the sealed daemon stop sent the signals {signals}"
        assert reached == ["stop_ui_server"], f"the sealed daemon stop reached {reached}"
        assert child.poll() is None, "the process the sealed pid file names was stopped"
        assert get_service_status()["installed"] is False, (
            "the service manager status is read from outside the sealed home"
        )
        pack._start_daemon()
        assert [argv for argv, _ in spawned] == [[sys.executable, "-m", "gobby.runner"]], (
            f"the restart half spawned {spawned}"
        )
        assert spawned[0][1].get("start_new_session") is True
    finally:
        monkeypatch.undo()
        child.kill()
        child.wait()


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


@contextmanager
def _started_edge(root: Path) -> Iterator[FakeEdge]:
    """A loopback provider edge under ``root``, started for the block: a daemon needs one."""
    root.mkdir(parents=True, exist_ok=True)
    edge = FakeEdge(root)
    edge.start()
    try:
        yield edge
    finally:
        edge.stop()


@pytest.mark.e2e
def test_a_synthetic_only_family_daemon_and_its_project_hold_no_bundled_definition(
    tmp_path: Path,
) -> None:
    from gobby.storage.hub.postgres import PostgresHubDatabase

    startup = {recorder_v3_cli_fixtures.SYNTHETIC_ONLY_KEY: True}
    with (
        _started_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_daemon(
            base_url=run.base_url, database_url=run.url, startup=startup, edge=edge
        ) as daemon,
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
