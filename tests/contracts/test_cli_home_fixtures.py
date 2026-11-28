"""Pin declared fixtures staged under the sealed CLI home."""

from __future__ import annotations

import gzip
import hashlib
import json
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import recorder_v3, recorder_v3_cli
from tests.contracts.cli_send_policy import CliSendRefusedError, check_cli_send
from tests.contracts.recorder_daemon_v3 import _apply_schema
from tests.contracts.recorder_v3_cli_fixtures import FIXTURES_FILE, CliFilesCapture
from tests.contracts.test_recorder_v3_cli_fixtures import _daemon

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
