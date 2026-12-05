"""Exercise service reservations through the sandboxed checkout CLI."""

from __future__ import annotations

import sys
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, cast

import pytest

from tests.contracts import recorder_v3_cli
from tests.contracts.cli_send_policy import CliSendRefusedError, check_cli_send
from tests.contracts.test_recorder_v3_cli import FAMILY_DAEMON_URL, _credential, _run_database

if TYPE_CHECKING:
    from tests.contracts.recorder_daemon_v3 import RecorderDaemon


@pytest.mark.parametrize("value", ["true", 1, None])
def test_service_reservation_reset_requires_a_boolean(tmp_path: Path, value: object) -> None:
    case = {"invocation": {"argv": ["service", "enable"], "reset_service_start": value}}
    with pytest.raises(CliSendRefusedError) as refused:
        check_cli_send(case, home=tmp_path, cwd=tmp_path, database_url="")
    assert "reset_service_start must be a boolean" in str(refused.value)


@pytest.mark.parametrize("value", [True, False])
def test_service_reservation_reset_is_admitted(tmp_path: Path, value: bool) -> None:
    argv = ["service", "enable"]
    case = {"invocation": {"argv": argv, "reset_service_start": value}}
    try:
        sent = check_cli_send(case, home=tmp_path, cwd=tmp_path, database_url="")
    except CliSendRefusedError as error:
        pytest.fail(f"the CLI send policy refused a boolean reset: {error}")
    assert sent.argv == argv


@pytest.mark.skipif(sys.platform != "darwin", reason="exercises the launchd service branch")
def test_service_install_then_enable_needs_a_declared_reset(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    entry_point = tmp_path / "gobby"
    entry_point.write_text(
        f"#!{sys.executable}\n"
        "from gobby import runner_pid_file, runner_pid_record\n"
        "from gobby.cli import cli\n"
        "runner_pid_file.current_time = runner_pid_record.current_time = lambda: 1790000000.0\n"
        "cli()\n"
    )
    entry_point.chmod(0o755)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", entry_point)
    run = _run_database()
    daemon = cast(
        "RecorderDaemon",
        SimpleNamespace(http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=_credential),
    )

    def send(verb: str, **invocation: bool) -> dict[str, object]:
        case = {
            "name": f"cli_service_{verb}",
            "kind": "cli",
            "family": "cli_service_probe",
            "invocation": {"argv": ["service", verb], **invocation},
        }
        try:
            return recorder_v3_cli.send_cli_case(case, run=run, daemon=daemon, scratch=tmp_path)
        except CliSendRefusedError as error:
            pytest.fail(f"the CLI send policy refused the service case: {error}")

    installed = send("install")
    assert installed["exit"] == 0, installed
    refused = send("enable")
    assert refused["exit"] == 1, refused
    assert "a service start reservation is already live" in str(refused["stderr"])
    enabled = send("enable", reset_service_start=True)
    assert enabled["exit"] == 0, enabled
