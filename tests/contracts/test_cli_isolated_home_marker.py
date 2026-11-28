"""The sandboxed CLI child names its sealed home as the isolated e2e home.

Under test protection the CLI's daemon stop takes its real path only when the isolated-home
marker names the daemon home, so a sandboxed ``gobby stop`` with no daemon reports that the
daemon is not running. With the marker, the stop reads pid files only under the sealed home,
never sweeps for daemons or asks the service manager, and signals a pid only while it holds the
sealed home's daemon lock.

The shared ``cli_child_env.json`` pins the child's home-bound env. The Rust sealed observer's
child carries the same env (``http_replay/cli_observe/env_tests.rs``).

The probes are POSIX sh scripts that use shell builtins only.
"""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path
from typing import Any

import psutil
import pytest

from gobby.cli import utils as cli_utils
from gobby.cli.installers import service
from gobby.utils.env import E2E_ISOLATED_HOME_ENV
from tests.contracts import recorder_v3, recorder_v3_cli
from tests.contracts.cli_text_aliases import alias_cli_response
from tests.contracts.recorder_daemon_v3 import recorder_daemon
from tests.contracts.recorder_v3_cli import CliSandbox
from tests.contracts.recorder_v3_cli_fixtures import SYNTHETIC_ONLY_KEY
from tests.contracts.test_recorder_v3_cli import _started_edge
from tests.contracts.test_recorder_v3_cli_fixtures import _case, _sandbox

CHILD_ENV_FILE = Path(__file__).with_name("cli_child_env.json")
NOT_RUNNING = "Stopping Gobby daemon...\n  + Daemon is not running\n"


def _child_env() -> dict[str, str]:
    data = json.loads(CHILD_ENV_FILE.read_text(encoding="utf-8"))
    assert isinstance(data, dict) and data, f"{CHILD_ENV_FILE} holds no child env"
    return {str(name): str(value) for name, value in data.items()}


def _probe(directory: Path, names: list[str]) -> Path:
    body = "".join(f"printf '{name}=%s\\n' \"${{{name}:-unset}}\"\n" for name in names)
    path = directory / "env-probe.sh"
    path.write_text(f"#!/bin/sh\n{body}exit 0\n")
    path.chmod(0o755)
    return path


class _Signals:
    """Records every signal, spawn, sweep and service-manager call a stop makes."""

    def __init__(self, monkeypatch: pytest.MonkeyPatch) -> None:
        self.sent: list[tuple[int, int]] = []
        self.reached: list[str] = []
        real_kill = os.kill

        def kill(pid: int, sig: int) -> None:
            if sig != 0:
                self.sent.append((pid, sig))
                return
            real_kill(pid, sig)

        def killpg(pid: int, sig: int) -> None:
            self.sent.append((pid, sig))

        def process_signal(process: psutil.Process, *args: Any) -> None:
            self.sent.append((process.pid, -1))

        def spawn(argv: Any, **kwargs: Any) -> None:
            self.reached.append(f"spawn {argv}")

        def sweep(*args: Any, **kwargs: Any) -> int:
            self.reached.append("sweep")
            return 0

        def service_status(*args: Any, **kwargs: Any) -> dict[str, Any]:
            self.reached.append("service")
            return {}

        monkeypatch.setattr(os, "kill", kill)
        monkeypatch.setattr(os, "killpg", killpg)
        for method in ("send_signal", "terminate", "kill"):
            monkeypatch.setattr(psutil.Process, method, process_signal)
        monkeypatch.setattr(subprocess, "Popen", spawn)
        monkeypatch.setattr(cli_utils, "kill_all_gobby_daemons", sweep)
        monkeypatch.setattr(service, "get_service_status", service_status)


def _enter_child_env(sandbox: CliSandbox, monkeypatch: pytest.MonkeyPatch) -> None:
    """This process takes the CLI child's home-bound env, so the stop runs in-process."""
    env = recorder_v3_cli.cli_env(sandbox)
    for name in ("HOME", "GOBBY_HOME", "GOBBY_TEST_PROTECT"):
        monkeypatch.setenv(name, env[name])
    if E2E_ISOLATED_HOME_ENV in env:
        monkeypatch.setenv(E2E_ISOLATED_HOME_ENV, env[E2E_ISOLATED_HOME_ENV])
    else:
        monkeypatch.delenv(E2E_ISOLATED_HOME_ENV, raising=False)


@pytest.mark.unit
def test_the_cli_child_env_is_the_shared_child_env(tmp_path: Path) -> None:
    expected = _child_env()
    assert expected.get(E2E_ISOLATED_HOME_ENV) == "@root:home@", (
        f"{CHILD_ENV_FILE} does not bind the product's isolated-home marker to the sealed home"
    )
    sandbox = _sandbox(tmp_path)
    names = sorted(expected)
    probe = _probe(tmp_path, names)
    ran = recorder_v3_cli.run_cli(
        ["status"], sandbox=sandbox, stdin="", timeout_s=10.0, binary=probe
    )
    response = alias_cli_response(ran.response, recorder_v3_cli.cli_run_text(sandbox))
    assert response["stdout"] == "".join(f"{name}={expected[name]}\n" for name in names), (
        "the sandboxed CLI child's home-bound env is not the shared child env"
    )


@pytest.mark.unit
def test_a_sandboxed_stop_with_no_daemon_reports_not_running_and_signals_nothing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    sandbox = _sandbox(tmp_path)
    outside = tmp_path / "outside-home"
    outside.mkdir()
    child = subprocess.Popen(["/bin/sleep", "60"], stdin=subprocess.DEVNULL)
    try:
        (outside / "gobby.pid").write_text(f"{child.pid}\n")
        # The UI stop never reads this file under test protection.
        (sandbox.home / "ui.pid").write_text(f"{child.pid}\n")
        _enter_child_env(sandbox, monkeypatch)
        calls = _Signals(monkeypatch)
        stopped = cli_utils.stop_daemon(quiet=False)
        out = capsys.readouterr()
        assert (stopped, out.out) == (True, NOT_RUNNING), (
            f"a sandboxed stop with no daemon does not report not-running: {out}"
        )
        assert calls.sent == [], f"the sandboxed stop sent the signals {calls.sent}"
        assert calls.reached == [], f"the sandboxed stop reached {calls.reached}"
        assert child.poll() is None, "a process outside the sandbox was stopped"
    finally:
        monkeypatch.undo()
        child.kill()
        child.wait()


@pytest.mark.unit
def test_a_sandboxed_stop_refuses_a_sealed_pid_file_naming_a_process_outside_the_sandbox(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    sandbox = _sandbox(tmp_path)
    child = subprocess.Popen(["/bin/sleep", "60"], stdin=subprocess.DEVNULL)
    try:
        (sandbox.home / "gobby.pid").write_text(f"{child.pid}\n")
        _enter_child_env(sandbox, monkeypatch)
        calls = _Signals(monkeypatch)
        stopped = cli_utils.stop_daemon(quiet=False)
        out = capsys.readouterr()
        assert stopped is False, f"the sandboxed stop did not refuse a lockless pid: {out}"
        assert "does not hold the daemon lock" in out.err, out
        assert calls.sent == [], f"the sandboxed stop sent the signals {calls.sent}"
        assert calls.reached == [], f"the sandboxed stop reached {calls.reached}"
        assert child.poll() is None, "the process the sealed pid file names was stopped"
    finally:
        monkeypatch.undo()
        child.kill()
        child.wait()


@pytest.mark.e2e
def test_a_real_sandboxed_stop_reports_not_running_and_leaves_the_family_daemon_up(
    tmp_path: Path,
) -> None:
    # The family daemon runs from a home of its own, so the sealed CLI home holds no pid file.
    case = _case("cli_probe_stop_not_running")
    case["ledger_key"] = "CLI gobby stop"
    case["invocation"].update({"argv": ["stop"], "stdin": None, "sandbox": "test_hub"})
    with (
        _started_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_daemon(
            base_url=run.base_url,
            database_url=run.url,
            startup={SYNTHETIC_ONLY_KEY: True},
            edge=edge,
        ) as daemon,
    ):
        response = recorder_v3_cli.send_cli_case(case, run=run, daemon=daemon, scratch=tmp_path)
        assert psutil.pid_exists(daemon.pid), "the sandboxed stop stopped the family daemon"
    assert (response["exit"], response["stdout"]) == (0, NOT_RUNNING), response
    assert "stop_daemon called during test" not in response["stderr"], response
