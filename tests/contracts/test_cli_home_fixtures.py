"""Pin declared fixtures staged under the sealed CLI home."""

from __future__ import annotations

import gzip
import hashlib
import json
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import recorder_v3, recorder_v3_cli
from tests.contracts.cli_send_policy import CliSendRefusedError, check_cli_send
from tests.contracts.recorder_daemon_v3 import RecorderDaemon, _apply_schema, _write_envelope_key
from tests.contracts.recorder_v3_redact import KEK_NAME
from tests.contracts.recorder_v3_cli_fixtures import (
    FIXTURES_FILE,
    CliFilesCapture,
    stage_transcript_archive,
)
from tests.contracts.test_recorder_v3_cli_fixtures import (
    FAMILY_DAEMON_URL,
    _credential,
    _run_database,
    _sandbox,
    _script,
)


@dataclass(frozen=True)
class _FixtureDaemon(RecorderDaemon):
    """A daemon record that no process backs; its bearer is a fresh synthetic credential."""

    def operator_token(self) -> str:
        return _credential()


def _daemon(tmp_path: Path) -> RecorderDaemon:
    # A daemon's home holds the synthetic envelope key its sealed CLI home is given.
    home = tmp_path / "daemon-home"
    home.mkdir(parents=True, exist_ok=True)
    _write_envelope_key(home / KEK_NAME)
    return _FixtureDaemon(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        home=home,
        project_dir=tmp_path / "daemon-project",
        pid=0,
    )


_TRANSCRIPT_KEY = "transcript_archive"
_EXTERNAL_ID = "cli-fixture-transcript"
_SESSION_ID = "5a4db0c5-0000-4000-8000-00000000c121"
_PROJECT_ID = "5a4db0c5-0000-4000-8000-00000000c122"
_USER_ID = "5a4db0c5-0000-4000-8000-00000000c123"
_MACHINE_ID = recorder_v3_cli.SANDBOX_MACHINE_ID


def _transcript_case(variant: object) -> dict[str, Any]:
    return {
        "name": "cli_fixture_restore",
        "kind": "cli",
        "family": "cli_home_probe",
        "ledger_key": "CLI gobby sessions restore",
        "invocation": {
            "argv": ["sessions", "restore", _SESSION_ID, "--path", "@root:home@/restored.jsonl"],
            "sandbox": "test_hub",
            _TRANSCRIPT_KEY: variant,
        },
    }


def test_send_policy_admits_the_declared_transcript_archive(tmp_path: Path) -> None:
    try:
        sent = check_cli_send(
            _transcript_case(_EXTERNAL_ID), home=tmp_path, cwd=tmp_path, database_url=""
        )
    except CliSendRefusedError as error:
        pytest.fail(f"the policy refused the listed transcript id: {error}")
    assert sent.argv[-1] == str(tmp_path / "restored.jsonl")


@pytest.mark.parametrize("variant", ["not-listed", "../outside", 3, None])
def test_send_policy_refuses_undeclared_transcript_archives(
    tmp_path: Path, variant: object
) -> None:
    with pytest.raises(CliSendRefusedError) as refused:
        check_cli_send(_transcript_case(variant), home=tmp_path, cwd=tmp_path, database_url="")
    assert "variant" in str(refused.value) and _TRANSCRIPT_KEY in str(refused.value)


def _transcript_dir(home: Path) -> Path:
    directory = json.loads(FIXTURES_FILE.read_text())[_TRANSCRIPT_KEY]["dir"]
    assert isinstance(directory, str), "the transcript archive dir is not a name"
    return home / directory


def test_transcript_archive_directory_symlink_is_refused(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir()
    _transcript_dir(sandbox.home).symlink_to(outside)
    with pytest.raises(recorder_v3_cli.CliSandboxError, match="sealed CLI home"):
        stage_transcript_archive(sandbox, {_TRANSCRIPT_KEY: _EXTERNAL_ID})
    assert list(outside.iterdir()) == []


def test_transcript_archive_file_symlink_is_refused(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    target = tmp_path / "outside.jsonl.gz"
    target.write_bytes(b"outside")
    directory = _transcript_dir(sandbox.home)
    directory.mkdir()
    (directory / f"{_EXTERNAL_ID}.jsonl.gz").symlink_to(target)
    with pytest.raises(recorder_v3_cli.CliSandboxError, match="sealed CLI home"):
        stage_transcript_archive(sandbox, {_TRANSCRIPT_KEY: _EXTERNAL_ID})
    assert target.read_bytes() == b"outside"


@pytest.mark.e2e
def test_sandboxed_sessions_restore_captures_the_transcript_write(tmp_path: Path) -> None:
    spec = json.loads(FIXTURES_FILE.read_text())[_TRANSCRIPT_KEY]
    variant = spec["variants"][_EXTERNAL_ID]
    capture = CliFilesCapture("home", "restored.jsonl")
    case = _transcript_case(_EXTERNAL_ID)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, tmp_path)
        with run.connect() as connection:
            connection.execute(
                "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
                (_USER_ID, "cli-restore@example.invalid", "CLI Fixture", "fixture-hash"),
            )
            connection.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)",
                (_MACHINE_ID, _USER_ID),
            )
            connection.execute(
                "INSERT INTO projects (id, name) VALUES (%s, %s)", (_PROJECT_ID, "cli-fixture")
            )
            connection.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id) "
                "VALUES (%s, %s, %s, %s, %s)",
                (_SESSION_ID, _EXTERNAL_ID, _MACHINE_ID, "codex", _PROJECT_ID),
            )
        try:
            response = recorder_v3_cli.send_cli_case(
                case, run=run, daemon=_daemon(tmp_path), scratch=tmp_path, cli_files=[capture]
            )
        except CliSendRefusedError as error:
            pytest.fail(f"the CLI recorder refused the transcript fixture: {error}")

    assert response["exit"] == 0, response
    assert "@root:home@/restored.jsonl" in response["stdout"]
    assert capture.drain() == [{"change": "created", "path": "restored.jsonl"}]
    home = recorder_v3_cli.cli_sandbox_root(tmp_path, case["family"]) / "home"
    archive = home / spec["dir"] / f"{_EXTERNAL_ID}.jsonl.gz"
    compressed = archive.read_bytes()
    assert hashlib.sha256(compressed).hexdigest() == variant["sha256"]
    assert gzip.decompress(compressed) == variant["jsonl"].encode()
    assert (home / "restored.jsonl").read_bytes() == variant["jsonl"].encode()


_BUILD_KEY = "aged_build_cache"
_BUILD_NAME = "cli-fixture-stale"


def _build_case(variant: object) -> dict[str, Any]:
    return {
        "name": "cli_fixture_build_sweep",
        "kind": "cli",
        "family": "cli_home_probe",
        "ledger_key": "CLI gobby build-sweep",
        "invocation": {
            "argv": ["build-sweep", "--apply", "--json"],
            "sandbox": "test_hub",
            _BUILD_KEY: variant,
        },
    }


@pytest.mark.parametrize("variant", ["not-listed", "../outside", 3, None])
def test_send_policy_refuses_undeclared_aged_build_folders(tmp_path: Path, variant: object) -> None:
    with pytest.raises(CliSendRefusedError) as refused:
        check_cli_send(_build_case(variant), home=tmp_path, cwd=tmp_path, database_url="")
    assert "variant" in str(refused.value) and _BUILD_KEY in str(refused.value)


def test_the_declared_aged_build_folder_has_shared_bytes_and_times(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    entry_point = _script(tmp_path, "gobby", "#!/bin/sh\nexit 0\n")
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", entry_point)
    case = _build_case(_BUILD_NAME)
    try:
        response = recorder_v3_cli.send_cli_case(
            case, run=_run_database(), daemon=_daemon(tmp_path), scratch=tmp_path
        )
    except CliSendRefusedError as error:
        pytest.fail(f"the CLI recorder refused the listed build fixture: {error}")
    assert response["exit"] == 0, response
    spec = json.loads(FIXTURES_FILE.read_text())[_BUILD_KEY]
    variant = spec["variants"][_BUILD_NAME]
    home = recorder_v3_cli.cli_sandbox_root(tmp_path, case["family"]) / "home"
    folder = home / spec["dir"] / _BUILD_NAME
    built = folder / variant["file"]
    assert built.is_file(), "the build fixture was never staged"
    assert built.read_bytes() == variant["text"].encode()
    assert built.stat().st_mtime_ns == folder.stat().st_mtime_ns == spec["mtime"] * 10**9


@pytest.mark.e2e
def test_sandboxed_build_sweep_captures_the_aged_build_removal(tmp_path: Path) -> None:
    spec = json.loads(FIXTURES_FILE.read_text())[_BUILD_KEY]
    folder = f"{spec['dir']}/{_BUILD_NAME}"
    built = f"{folder}/{spec['variants'][_BUILD_NAME]['file']}"
    capture = CliFilesCapture("home", f"{folder}/*")
    case = _build_case(_BUILD_NAME)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, tmp_path)
        try:
            response = recorder_v3_cli.send_cli_case(
                case, run=run, daemon=_daemon(tmp_path), scratch=tmp_path, cli_files=[capture]
            )
        except CliSendRefusedError as error:
            pytest.fail(f"the CLI recorder refused the build fixture: {error}")
    assert response["exit"] == 0, response
    findings = json.loads(response["stdout"])
    assert {(row["action"], row["path"]) for row in findings} == {
        ("removed", f"@root:home@/{folder}")
    }
    assert capture.drain() == [{"change": "removed", "path": built}]
