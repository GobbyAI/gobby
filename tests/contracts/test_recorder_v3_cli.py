"""The CLI sandbox contract: what every recorded or replayed CLI case runs inside.

The probes are POSIX sh scripts that use shell builtins and absolute paths only. They print
what the child saw (stdin, cwd, home and daemon URL) and never dial the URL they are given.
"""

from __future__ import annotations

import json
import os
import secrets
import shutil
import sys
import time
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import httpx
import pytest
from psycopg.conninfo import conninfo_to_dict

from gobby.config.bootstrap import load_bootstrap
from gobby.install.bin_generations import read_state
from gobby.utils.daemon_url import resolve_daemon_url
from gobby.utils.local_token import read_local_api_token
from tests.contracts import corpus_v3, pilot_writer, recorder_v3, recorder_v3_cli
from tests.contracts.cli_send_policy import CliSendRefusedError
from tests.contracts.cli_text_aliases import alias_texts
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_daemon_v3 import recorder_daemon
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.contracts.recorder_v3_cli_fixtures import SYNTHETIC_ONLY_KEY
from tests.contracts.recorder_v3_isolation import SYSTEM_PATH_DIRS, real_home
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.fixtures.gdaemon_binary import build_checkout_gdaemon, checkout_debug_dir
from tests.fixtures.hub_guard import TEST_HUB_PORTS, TEST_HUB_USER, harness_database_name

pytestmark = pytest.mark.unit

FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
SANDBOX_GOBBY_KEYS = {
    "GOBBY_HOME",
    "GOBBY_DAEMON_URL",
    "GOBBY_TEST_PROTECT",
    "GOBBY_E2E_ISOLATED_HOME",
}
FOREIGN_ENV = {
    "GOBBY_PORT": "60887",
    "GOBBY_DAEMON_PORT": "60887",
    "GOBBY_DATABASE_URL": f"{HUB}/gobby_test",
    "GOBBY_AGENT_API_TOKEN": "foreign-agent-token",
    "GOBBY_SESSION_ID": "foreign-session",
    "GOBBY_NATIVE_BIN_DIR": "/nonexistent/bin",
    "DATABASE_URL": f"{HUB}/gobby_test",
    "PGHOST": "127.0.0.1",
    "PGPASSWORD": "foreign-password",
    "PGSERVICE": "foreign-service",
}
PROBE = """#!/bin/sh
while IFS= read -r line; do printf 'stdin=%s\\n' "$line"; done
printf 'cwd=%s\\n' "$(pwd)"
printf 'home=%s\\n' "$HOME"
printf 'url=%s\\n' "$GOBBY_DAEMON_URL"
: > "$HOME/probe-wrote"
exit 3
"""
SLEEPER = """#!/bin/sh
exec /bin/sleep 30
"""
# Every external tool a CLI verb shells out to, the local-model services among them.
REQUIRED_STUB_TOOLS = (
    "launchctl",
    "docker",
    "brew",
    "systemctl",
    "tailscale",
    "pg_ctl",
    "initdb",
    "psql",
    "cargo",
    "npm",
    "security",
    "lms",
    "ollama",
)
# A launchctl domain of a uid that is not this account's, so no account uid alias applies to it.
OTHER_DOMAIN = f"gui/{os.getuid() + 1}"
# Calls each tool through PATH, but only once every one of them resolves under @ROOT@ (the
# sandbox root), so a tool that would reach the host is never executed.
TOOL_CALLER = """#!/bin/sh
for tool in launchctl docker brew; do
  case "$(command -v "$tool")" in
    "@ROOT@"/*) ;;
    *) printf 'unstubbed %s\\n' "$tool" >&2; exit 9 ;;
  esac
done
launchctl bootstrap @DOMAIN@ com.example.probe.plist
docker run --name 'two words' probe
brew --version
launchctl print @DOMAIN@
exit 0
""".replace("@DOMAIN@", OTHER_DOMAIN)
LAUNCHCTL_CALLS = [
    {"tool": "launchctl", "argv": ["bootstrap", OTHER_DOMAIN, "com.example.probe.plist"]},
    {"tool": "launchctl", "argv": ["print", OTHER_DOMAIN]},
]
REAL_TOOL = """#!/bin/sh
: > "@MARKER@"
exit 0
"""
# Prints what differs per run (its home, cwd, daemon URL and clock) beside a fixed id and SHA,
# and names the id again on stderr.
RUN_TEXT_PROBE = """#!/bin/sh
printf 'home=%s\\n' "$HOME"
printf 'cwd=%s\\n' "$(pwd)"
printf 'url=%s\\n' "$GOBBY_DAEMON_URL"
printf 'at=%s\\n' "$(/bin/date -u +%Y-%m-%dT%H:%M:%SZ)"
printf 'id=11111111-1111-4111-8111-111111111111 sha=0123456789abcdef0123456789abcdef01234567\\n'
printf 'again=11111111-1111-4111-8111-111111111111\\n' >&2
exit 0
"""
# Reports what the home's managed bin directory holds as its gdaemon.
GDAEMON_PROBE = """#!/bin/sh
g="$HOME/.gobby/bin/gdaemon"
if [ -L "$g" ]; then printf 'gdaemon=symlink\\n'
elif [ -x "$g" ]; then printf 'gdaemon=installed\\n'
else printf 'gdaemon=absent\\n'; fi
exit 0
"""
# Asks the CLI's own resolver where gdaemon is, as a CLI that opens the hub does.
RESOLVE_GDAEMON = (
    "from gobby.utils.native_bin import resolve_native_bin; print(resolve_native_bin('gdaemon'))"
)
# Asks the CLI's own resolver which machine it runs as, as a CLI that reads a checkout does.
RESOLVE_MACHINE_ID = "from gobby.utils.machine_id import get_machine_id; print(get_machine_id())"
# The machine every sealed CLI home holds, in Python and in the Rust replay: its isolated daemon's.
SANDBOX_MACHINE_ID = "21000000-0000-4000-8000-000000000002"
# Prints paths under the checkout, its venv and the interpreter prefix, as a traceback does.
HOST_TEXT_PROBE = """#!/bin/sh
printf 'checkout=%s\\n' '@CHECKOUT@/src/gobby/cli/app.py'
printf 'venv=%s\\n' '@CHECKOUT@/.venv/bin/gobby'
printf 'interpreter=%s\\n' '@PREFIX@/lib/subprocess.py' >&2
exit 0
"""
# The base prefix a stand-in venv interpreter reports, unlike any real interpreter's.
VENV_BASE_PREFIX = "/opt/gobby-venv-base-prefix"
# Stands in for gdaemon: logs the path it was run as, the database a schema action names and its
# argv, then runs the real build.
LOGGING_GDAEMON = """#!/bin/sh
printf '%s\\t%s\\t%s\\n' "$0" "$GOBBY_DATABASE_URL" "$*" >> '{log}'
exec '{real}' "$@"
"""
# Names each argument it was given, and whether it is an existing directory.
# The managed-database refusal `gobby postgres backup` prints in a sealed home, once aliased: the
# run's database name and the hub user (which the refusal also prints as a protected database's
# name) become run placeholders.
MANAGED_DATABASE_REFUSAL = (
    "Error: PostgreSQL backup and restore require the Gobby-managed production database or "
    "protected @run:hub_user@ database; got host=127.0.0.1, port=60892, user=@run:hub_user@, "
    "database=@run:database@.\n"
)
ARGV_PROBE = """#!/bin/sh
for arg in "$@"; do
  if [ -d "$arg" ]; then printf 'dir=%s\\n' "$arg"; else printf 'arg=%s\\n' "$arg"; fi
done
: > "$HOME/probe-wrote"
exit 0
"""


def _run_database() -> RunDatabase:
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return RunDatabase(name=name, url=f"{HUB}/{name}", base_url=f"{HUB}/gobby_test")


def _credential() -> str:
    return f"cli-{uuid4().hex}"


def _sandbox(tmp_path: Path, *, run: RunDatabase | None = None) -> tuple[CliSandbox, str]:
    credential = _credential()
    sandbox = recorder_v3_cli.open_cli_sandbox(
        tmp_path / "run",
        run=run if run is not None else _run_database(),
        daemon_url=FAMILY_DAEMON_URL,
        credential=credential,
    )
    return sandbox, credential


def _script(tmp_path: Path, name: str, text: str) -> Path:
    path = tmp_path / name
    path.write_text(text)
    path.chmod(0o755)
    return path


def _no_http_client() -> httpx.Client:
    """A client whose every request fails the test: a cli case sends no HTTP request."""

    def refuse(request: httpx.Request) -> httpx.Response:
        raise AssertionError(f"a cli case sent {request.method} {request.url}")

    return httpx.Client(base_url="http://127.0.0.1:9", transport=httpx.MockTransport(refuse))


def _lines(stdout: str, prefix: str) -> list[str]:
    return [line[len(prefix) :] for line in stdout.splitlines() if line.startswith(prefix)]


def test_the_sealed_home_names_the_family_port_the_run_database_and_a_run_time_credential(
    tmp_path: Path,
) -> None:
    run = _run_database()
    sandbox, credential = _sandbox(tmp_path, run=run)
    path = sandbox.home / "bootstrap.yaml"
    assert path.is_file(), f"the CLI home {sandbox.home} holds no bootstrap.yaml"
    assert path.stat().st_mode & 0o777 == 0o600
    assert sandbox.home.is_relative_to(tmp_path / "run")
    bootstrap = load_bootstrap(str(path), resolve_database_url=True)
    assert bootstrap.bind_host == "127.0.0.1"
    assert bootstrap.daemon_port == 61234
    assert bootstrap.database_url == run.url
    assert read_local_api_token(path) == credential


def test_the_cli_env_is_built_from_nothing_and_names_only_the_sandbox(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    for key, value in FOREIGN_ENV.items():
        monkeypatch.setenv(key, value)
    sandbox, credential = _sandbox(tmp_path)
    env = recorder_v3_cli.cli_env(sandbox)
    assert env.get("HOME") == str(sandbox.home)
    assert env.get("GOBBY_HOME") == str(sandbox.home)
    assert env.get("GOBBY_DAEMON_URL") == FAMILY_DAEMON_URL
    assert env.get("GOBBY_TEST_PROTECT") == "1"
    gobby_keys = {key for key in env if key.startswith("GOBBY_")}
    assert gobby_keys == SANDBOX_GOBBY_KEYS, f"inherited or extra GOBBY_* keys: {gobby_keys}"
    assert [key for key in env if key.startswith("PG") or key == "DATABASE_URL"] == []
    assert [key for key, value in env.items() if "60887" in value or credential in value] == []
    assert resolve_daemon_url(env=env) == FAMILY_DAEMON_URL


@pytest.mark.parametrize(
    "daemon_url",
    ["http://127.0.0.1:60887", "http://localhost:60888", "http://192.0.2.10:61234"],
    ids=["operator-daemon-port", "operator-websocket-port", "not-loopback"],
)
def test_a_sandbox_refuses_a_daemon_url_off_loopback_or_on_an_operator_port(
    tmp_path: Path, daemon_url: str
) -> None:
    with pytest.raises(CliSandboxError, match="daemon"):
        recorder_v3_cli.open_cli_sandbox(
            tmp_path / "run", run=_run_database(), daemon_url=daemon_url, credential=_credential()
        )
    assert not (tmp_path / "run" / "bootstrap.yaml").exists()


@pytest.mark.parametrize(
    "run",
    [
        RunDatabase(name="gobby_test", url=f"{HUB}/gobby_test", base_url=f"{HUB}/gobby_test"),
        RunDatabase(
            name=harness_database_name(4242, "0123456789ab"),
            url=f"{HUB}/gobby_test",
            base_url=f"{HUB}/gobby_test",
        ),
    ],
    ids=["shared-test-database", "url-names-another-database"],
)
def test_a_sandbox_refuses_any_database_but_the_runs_own(tmp_path: Path, run: RunDatabase) -> None:
    with pytest.raises(CliSandboxError, match="database"):
        recorder_v3_cli.open_cli_sandbox(
            tmp_path / "run", run=run, daemon_url=FAMILY_DAEMON_URL, credential=_credential()
        )


def test_a_sandbox_root_under_the_real_home_is_refused(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    account = tmp_path / "account"
    account.mkdir()
    monkeypatch.setattr(recorder_v3_cli, "real_home", lambda: account)
    with pytest.raises(CliSandboxError, match="real home"):
        recorder_v3_cli.open_cli_sandbox(
            account / "run",
            run=_run_database(),
            daemon_url=FAMILY_DAEMON_URL,
            credential=_credential(),
        )
    assert list(account.iterdir()) == []


def test_a_cli_run_gets_an_explicit_stdin_the_sandbox_cwd_and_writes_only_under_its_home(
    tmp_path: Path,
) -> None:
    sandbox, _credential_value = _sandbox(tmp_path)
    probe = _script(tmp_path, "probe.sh", PROBE)
    silent = recorder_v3_cli.run_cli(
        ["status"], sandbox=sandbox, stdin=None, timeout_s=10.0, binary=probe
    )
    assert silent.timed_out is False, "a case with no stdin waited on an inherited stdin"
    assert silent.response["exit"] == 3, silent.response
    assert _lines(silent.response["stdout"], "stdin=") == []
    assert _lines(silent.response["stdout"], "cwd=") == [str(sandbox.cwd)]
    assert _lines(silent.response["stdout"], "home=") == [str(sandbox.home)]
    assert _lines(silent.response["stdout"], "url=") == [FAMILY_DAEMON_URL]
    assert (sandbox.home / "probe-wrote").is_file()
    given = recorder_v3_cli.run_cli(
        ["status"], sandbox=sandbox, stdin="first\nsecond\n", timeout_s=10.0, binary=probe
    )
    assert _lines(given.response["stdout"], "stdin=") == ["first", "second"]


def test_an_expired_timeout_is_a_recorded_failure_not_an_exception(tmp_path: Path) -> None:
    sandbox, _credential_value = _sandbox(tmp_path)
    sleeper = _script(tmp_path, "sleeper.sh", SLEEPER)
    started = time.monotonic()
    result = recorder_v3_cli.run_cli(
        ["status"], sandbox=sandbox, stdin="", timeout_s=0.5, binary=sleeper
    )
    assert time.monotonic() - started < 10
    assert result.timed_out is True
    assert result.response["exit"] != 0
    assert "timed out after 0.5" in result.response["stderr"]


def test_a_timed_out_cli_case_notice_names_its_raw_argv_never_the_run_database(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sleeper = _script(tmp_path, "sleeper.sh", SLEEPER)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", sleeper)
    run = _run_database()
    daemon = SimpleNamespace(http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=_credential)
    case = {
        "kind": "cli",
        "family": "cli_probe",
        "invocation": {
            "argv": ["postgres", "restore", "@run:database_url@"],
            "sandbox": "test_hub",
            "timeout_s": 0.5,
        },
    }
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli", case, client, daemon, operator={}, scratch=tmp_path, run=run
        )
    assert "timed out after 0.5" in response["stderr"]
    assert run.name not in response["stderr"]
    assert "gobby postgres restore @run:database_url@ timed out" in response["stderr"]


def test_a_case_timeout_comes_from_its_invocation() -> None:
    assert recorder_v3_cli.invocation_timeout({"argv": ["status"], "timeout_s": 5}) == 5.0
    assert recorder_v3_cli.invocation_timeout({"argv": ["status"], "timeout_s": 2.5}) == 2.5
    assert recorder_v3_cli.invocation_timeout({"argv": ["status"]}) == (
        recorder_v3_cli.CLI_TIMEOUT_SECONDS
    )


@pytest.mark.parametrize("value", [0, -1, "5", True, None], ids=str)
def test_a_case_timeout_that_is_not_a_positive_number_is_refused(value: object) -> None:
    with pytest.raises(CorpusError, match="timeout_s"):
        recorder_v3_cli.invocation_timeout({"argv": ["status"], "timeout_s": value})


def test_the_recorder_sends_a_cli_case_in_its_familys_sealed_home(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe = _script(tmp_path, "probe.sh", PROBE)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", probe)
    run = _run_database()
    credential = _credential()
    daemon = SimpleNamespace(
        http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=lambda: credential
    )
    case = {
        "kind": "cli",
        "family": "cli_probe",
        "invocation": {"argv": ["status"], "stdin": "typed\n", "timeout_s": 10},
    }
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli", case, client, daemon, operator={}, scratch=tmp_path, run=run
        )
    home = tmp_path.resolve() / "cli" / "cli_probe" / "home"
    assert response["exit"] == 3, response
    assert _lines(response["stdout"], "stdin=") == ["typed"]
    # The recorder aliases the sandbox's roots and ports in CLI output, so the printed home is
    # exactly the family home and the URL names exactly the family daemon's port.
    assert _lines(response["stdout"], "home=") == ["@root:home@"]
    assert _lines(response["stdout"], "url=") == ["http://127.0.0.1:@port:daemon@"]
    bootstrap = load_bootstrap(str(home / "bootstrap.yaml"), resolve_database_url=True)
    assert (bootstrap.database_url, bootstrap.daemon_port) == (run.url, 61234)
    assert bootstrap.websocket_port == 61235
    assert read_local_api_token(home / "bootstrap.yaml") == credential


def test_the_recorder_refuses_a_cli_case_without_its_run_database(tmp_path: Path) -> None:
    daemon = SimpleNamespace(http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=_credential)
    case = {"kind": "cli", "family": "cli_probe", "invocation": {"argv": ["status"]}}
    with (
        _no_http_client() as client,
        pytest.raises(recorder_v3.RecorderError, match="run database"),
    ):
        recorder_v3._send("cli", case, client, daemon, operator={}, scratch=tmp_path)
    assert not (tmp_path / "cli").exists()


def _venv_entry_point(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, text: str) -> Path:
    """Put the CLI entry point (and so the PATH's venv entry) in a test-owned directory."""
    venv_bin = tmp_path / "venv" / "bin"
    venv_bin.mkdir(parents=True)
    entry = _script(venv_bin, "gobby", text)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", entry)
    return entry


def test_the_cli_path_is_the_stub_directory_then_the_venv_then_the_isolated_system_dirs(
    tmp_path: Path,
) -> None:
    sandbox, _credential_value = _sandbox(tmp_path)
    path = recorder_v3_cli.cli_env(sandbox)["PATH"].split(os.pathsep)
    assert path == [
        str(recorder_v3_cli.stub_dir(sandbox)),
        str(recorder_v3_cli.CLI_ENTRY_POINT.parent),
        *SYSTEM_PATH_DIRS,
    ]
    assert recorder_v3_cli.stub_dir(sandbox).is_relative_to(sandbox.root)
    assert not recorder_v3_cli.stub_dir(sandbox).is_relative_to(sandbox.home)


def test_every_external_tool_resolves_to_an_executable_stub_in_a_fresh_sandbox(
    tmp_path: Path,
) -> None:
    missing = sorted(set(REQUIRED_STUB_TOOLS) - set(recorder_v3_cli.CLI_STUB_TOOLS))
    assert missing == [], f"the CLI stub set leaves out {missing}"
    sandbox, _credential_value = _sandbox(tmp_path)
    path = recorder_v3_cli.cli_env(sandbox)["PATH"]
    resolved = {tool: shutil.which(tool, path=path) for tool in REQUIRED_STUB_TOOLS}
    stubs = recorder_v3_cli.stub_dir(sandbox)
    assert {tool: str(stubs / tool) for tool in REQUIRED_STUB_TOOLS} == resolved


def test_a_stub_records_its_argv_in_call_order_for_the_tools_a_case_names(tmp_path: Path) -> None:
    sandbox, _credential_value = _sandbox(tmp_path)
    path = recorder_v3_cli.cli_env(sandbox)["PATH"].split(os.pathsep)
    assert path[0] == str(recorder_v3_cli.stub_dir(sandbox)), f"no stub directory leads {path}"
    caller = _script(tmp_path, "caller.sh", TOOL_CALLER.replace("@ROOT@", str(sandbox.root)))
    with recorder_v3_cli.external_argv_capture(sandbox.root, ["launchctl", "docker"]) as capture:
        result = recorder_v3_cli.run_cli(
            ["service", "install"], sandbox=sandbox, stdin=None, timeout_s=10.0, binary=caller
        )
        captured = capture.drain()
    assert result.response["exit"] == 0, result.response
    assert captured == [
        LAUNCHCTL_CALLS[0],
        {"tool": "docker", "argv": ["run", "--name", "two words", "probe"]},
        LAUNCHCTL_CALLS[1],
    ]
    with recorder_v3_cli.external_argv_capture(sandbox.root, ["launchctl"]) as later:
        assert later.drain() == [], "a new capture view replayed an earlier case's calls"


@pytest.mark.parametrize(
    ("tool", "planted"),
    [("docker", True), ("ollama", False)],
    ids=["real-tool-shadows-its-stub", "stub-missing"],
)
def test_a_run_is_refused_when_an_external_tool_resolves_outside_the_stub_directory(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, tool: str, planted: bool
) -> None:
    entry = _venv_entry_point(tmp_path, monkeypatch, PROBE)
    marker = tmp_path / "real-tool-ran"
    if planted:
        _script(entry.parent, tool, REAL_TOOL.replace("@MARKER@", str(marker)))
    sandbox, _credential_value = _sandbox(tmp_path)
    (recorder_v3_cli.stub_dir(sandbox) / tool).unlink(missing_ok=True)
    with pytest.raises(CliSandboxError, match=tool):
        recorder_v3_cli.run_cli(["status"], sandbox=sandbox, stdin=None, timeout_s=10.0)
    assert not (sandbox.home / "probe-wrote").exists(), "the refused run still started its child"
    assert not marker.exists()


def test_the_recorder_records_a_cli_cases_external_argv_as_its_side_effect(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    assert "external_argv" in corpus_v3.CHANNELS, "the corpus has no external_argv channel"
    root = tmp_path.resolve() / recorder_v3_cli.CLI_ROOT_NAME / "cli_probe"
    _venv_entry_point(tmp_path, monkeypatch, TOOL_CALLER.replace("@ROOT@", str(root)))
    daemon = SimpleNamespace(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        operator_token=_credential,
        home=tmp_path / "daemon-home",
    )
    case = {
        "name": "cli_probe_external_argv",
        "kind": "cli",
        "family": "cli_probe",
        "credential": "none",
        "invocation": {"argv": ["service", "install"], "stdin": None},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "side_effects": [{"channel": "external_argv", "match": {"tools": ["launchctl"]}}],
        "mask": [],
    }
    observation, _window = recorder_v3._run_case(
        _run_database(), daemon, case, operator={}, scratch=tmp_path
    )
    assert observation.response["exit"] == 0, observation.response
    assert observation.side_effects == [LAUNCHCTL_CALLS]


def test_a_recorded_cli_cases_output_aliases_its_run_roots_daemon_port_ids_and_clock(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _venv_entry_point(tmp_path, monkeypatch, RUN_TEXT_PROBE)
    daemon = SimpleNamespace(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        operator_token=_credential,
        home=tmp_path / "daemon-home",
    )
    case = {
        "name": "cli_probe_run_text",
        "kind": "cli",
        "family": "cli_probe",
        "credential": "none",
        "invocation": {"argv": ["status"], "stdin": None},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "mask": [],
    }
    observation, _window = recorder_v3._run_case(
        _run_database(), daemon, case, operator={}, scratch=tmp_path
    )
    assert observation.response == {
        "exit": 0,
        "stdout": (
            "home=@root:home@\n"
            "cwd=@root:cwd@\n"
            "url=http://127.0.0.1:@port:daemon@\n"
            "at=@ts:1@\n"
            "id=@uuid:1@ sha=@sha:1@\n"
        ),
        "stderr": "again=@uuid:1@\n",
    }


def _built_gdaemon(tmp_path: Path) -> Path:
    """A stand-in for the checkout's gdaemon build, with content unique to this test."""
    return _script(tmp_path, "built-gdaemon", f"#!/bin/sh\n# build {uuid4().hex}\nexit 0\n")


def test_a_sandbox_installs_its_gdaemon_where_the_cli_resolves_its_native_binaries(
    tmp_path: Path,
) -> None:
    built = _built_gdaemon(tmp_path)
    sandbox = recorder_v3_cli.open_cli_sandbox(
        tmp_path / "run",
        run=_run_database(),
        daemon_url=FAMILY_DAEMON_URL,
        credential=_credential(),
        gdaemon=built,
    )
    installed = sandbox.home / ".gobby" / "bin" / "gdaemon"
    interpreter = Path(sys.executable)
    resolved = recorder_v3_cli.run_cli(
        ["-c", RESOLVE_GDAEMON], sandbox=sandbox, stdin=None, timeout_s=30.0, binary=interpreter
    )
    assert resolved.response["stdout"] == f"{installed}\n", resolved.response
    assert not installed.is_symlink(), "the sandbox gdaemon links out of the sandbox"
    assert installed.read_bytes() == built.read_bytes()
    assert os.access(installed, os.X_OK)


def test_a_reopened_sealed_home_is_pinned_back_to_its_isolated_daemon_machine(
    tmp_path: Path,
) -> None:
    # A home reopened over a machine id of its own is pinned back to the isolated daemon's, so
    # the CLI and its daemon keep running as the one machine a family seed registers.
    _sandbox(tmp_path)
    stray = tmp_path / "run" / "home" / "machine_id"
    stray.write_text(str(uuid4()))
    sandbox, _credential_value = _sandbox(tmp_path)
    resolved = recorder_v3_cli.run_cli(
        ["-c", RESOLVE_MACHINE_ID],
        sandbox=sandbox,
        stdin=None,
        timeout_s=30.0,
        binary=Path(sys.executable),
    )
    assert resolved.response["stdout"] == f"{SANDBOX_MACHINE_ID}\n", resolved.response
    identity = sandbox.home / "machine_id"
    assert identity.read_text().strip() == SANDBOX_MACHINE_ID
    assert identity.stat().st_mode & 0o777 == 0o600


def test_the_recorder_installs_the_checkout_built_gdaemon_in_a_cli_cases_home(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    built = _built_gdaemon(tmp_path)
    builds: list[tuple[Path, str]] = []

    def build(repo_root: Path, env: object, binary_name: str) -> Path:
        builds.append((repo_root, binary_name))
        return built

    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", build)
    _venv_entry_point(tmp_path, monkeypatch, GDAEMON_PROBE)
    daemon = SimpleNamespace(http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=_credential)
    case = {"kind": "cli", "family": "cli_probe", "invocation": {"argv": ["status"], "stdin": None}}
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli", case, client, daemon, operator={}, scratch=tmp_path, run=_run_database()
        )
    assert _lines(response["stdout"], "gdaemon=") == ["installed"], response
    assert set(builds) == {(recorder_v3_cli.REPO_ROOT, "gdaemon")}
    home = tmp_path.resolve() / "cli" / "cli_probe" / "home"
    assert (home / ".gobby" / "bin" / "gdaemon").read_bytes() == built.read_bytes()


def test_a_recorded_cli_cases_output_aliases_the_checkout_its_venv_and_the_interpreter_prefix(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe = HOST_TEXT_PROBE.replace("@CHECKOUT@", str(recorder_v3_cli.REPO_ROOT))
    prefix = recorder_v3_cli.venv_base_prefix(recorder_v3_cli.CHECKOUT_VENV)
    _venv_entry_point(tmp_path, monkeypatch, probe.replace("@PREFIX@", prefix))
    daemon = SimpleNamespace(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        operator_token=_credential,
        home=tmp_path / "daemon-home",
    )
    case = {
        "name": "cli_probe_host_text",
        "kind": "cli",
        "family": "cli_probe",
        "credential": "none",
        "invocation": {"argv": ["status"], "stdin": None},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "mask": [],
    }
    observation, _window = recorder_v3._run_case(
        _run_database(), daemon, case, operator={}, scratch=tmp_path
    )
    assert observation.response == {
        "exit": 0,
        "stdout": ("checkout=@root:checkout@/src/gobby/cli/app.py\nvenv=@root:venv@/bin/gobby\n"),
        "stderr": "interpreter=@root:interpreter@/lib/subprocess.py\n",
    }


def test_the_interpreter_root_is_the_checkout_venvs_base_prefix_not_the_recorders(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    venv = tmp_path / "checkout-venv"
    (venv / "bin").mkdir(parents=True)
    _script(venv / "bin", "python", f"#!/bin/sh\nprintf '%s\\n' '{VENV_BASE_PREFIX}'\n")
    monkeypatch.setattr(recorder_v3_cli, "CHECKOUT_VENV", venv)
    sandbox, _credential_value = _sandbox(tmp_path)
    printed = f"{VENV_BASE_PREFIX}/lib/subprocess.py {sys.base_prefix}/lib/subprocess.py\n"
    aliased = alias_texts([printed], recorder_v3_cli.cli_run_text(sandbox))
    assert aliased == [
        f"@root:interpreter@/lib/subprocess.py {sys.base_prefix}/lib/subprocess.py\n"
    ]


def _hold_token_template(argv: list[str]) -> dict[str, Any]:
    return {
        "name": "cli_probe_hold_token",
        "kind": "cli",
        "family": "cli_probe",
        "credential": "none",
        "invocation": {"argv": argv, "stdin": None},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "mask": [],
    }


def _record(
    tmp_path: Path, template: Mapping[str, Any], *, run: RunDatabase | None = None
) -> dict[str, Any]:
    """Record ``template`` as the recorder does, against ``run`` or a fresh run database name."""
    daemon = SimpleNamespace(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        operator_token=_credential,
        home=tmp_path / "daemon-home",
    )
    case, _tags = recorder_v3.observe_template(
        run if run is not None else _run_database(), daemon, template, operator={}, scratch=tmp_path
    )
    return case


def _write(tmp_path: Path, case: Mapping[str, Any]) -> str:
    """Write ``case`` through the committed-case writer and return the file it wrote."""
    out = tmp_path / "recorded"
    target = out / f"{case['name']}.json"
    pilot_writer.write_committed(target, case, registry=SecretRegistry(), scratch_root=out)
    return target.read_text(encoding="utf-8")


def _record_and_write(tmp_path: Path, template: Mapping[str, Any]) -> tuple[dict[str, Any], str]:
    """Record ``template`` as the recorder does and write it through the committed-case writer."""
    case = _record(tmp_path, template)
    return case, _write(tmp_path, case)


def test_a_recorded_hold_set_case_carries_no_raw_hold_token(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    built = _built_gdaemon(tmp_path)
    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", lambda *_args: built)
    template = _hold_token_template(["rollback", "hold", "set", "--task", "#1", "--until", "+1h"])
    case, recorded = _record_and_write(tmp_path, template)
    bin_dir = tmp_path.resolve() / "cli" / "cli_probe" / "home" / ".gobby" / "bin"
    token = read_state(bin_dir)["hold"]["token"]
    assert len(token) == 43, "the sandbox's generation store holds no minted hold token"
    assert token not in recorded, "the recorded case file carries the raw hold token"
    assert case["response"]["exit"] == 0, case["response"]
    assert _lines(case["response"]["stdout"], "hold token: ") == ["@token:1@"], case["response"]


def test_a_recorded_case_masks_hold_tokens_in_json_output_on_stdout_and_stderr(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    first, second = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
    stdout = json.dumps({"hold_token": first, "note": f"set\n{second}\t{first}"})
    stderr = json.dumps({"error": f"held by\r{second}", "again": f"é{first}"})
    probe = f"#!/bin/sh\nprintf '%s\\n' '{stdout}'\nprintf '%s\\n' '{stderr}' >&2\nexit 4\n"
    built = _built_gdaemon(tmp_path)
    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", lambda *_args: built)
    _venv_entry_point(tmp_path, monkeypatch, probe)
    case, recorded = _record_and_write(tmp_path, _hold_token_template(["status"]))
    assert first not in recorded and second not in recorded, "a raw token reached the case file"
    response = case["response"]
    assert response["exit"] == 4, response
    assert json.loads(response["stdout"]) == {
        "hold_token": "@token:1@",
        "note": "set\n@token:2@\t@token:1@",
    }
    assert json.loads(response["stderr"]) == {"error": "held by\r@token:2@", "again": "é@token:1@"}


def test_a_recorded_managed_database_refusal_names_the_run_database_and_hub_user_by_alias(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # The real CLI refuses before it connects, because the sandbox's database URL names the run's
    # own database rather than the protected shared one.
    built = _built_gdaemon(tmp_path)
    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", lambda *_args: built)
    run = _run_database()
    template = {**_hold_token_template(["postgres", "backup"]), "name": "cli_probe_managed_refusal"}
    case = _record(tmp_path, template, run=run)
    assert case["response"] == {"exit": 1, "stdout": "", "stderr": MANAGED_DATABASE_REFUSAL}
    recorded = _write(tmp_path, case)
    assert run.name not in recorded, "the recorded case file carries the run database name"
    assert TEST_HUB_USER not in recorded, "the recorded case file carries the hub user"
    assert json.loads(recorded)["response"] == case["response"]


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
def test_a_test_hub_cli_case_applies_schema_to_the_run_database_with_the_checkout_gdaemon(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls = tmp_path / "gdaemon-calls.log"
    built: list[Path] = []

    def logging_build(repo_root: Path, env: Mapping[str, str], binary_name: str) -> Path:
        # The checkout build, behind a wrapper that logs each call's database and argv.
        real = build_checkout_gdaemon(repo_root, env, binary_name)
        built.append(real)
        return _script(tmp_path, "logging-gdaemon", LOGGING_GDAEMON.format(log=calls, real=real))

    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", logging_build)
    case = {
        "name": "cli_probe_opens_hub",
        "kind": "cli",
        "family": "cli_probe",
        "ledger_key": "CLI gobby cron list",
        "invocation": {
            "argv": ["cron", "list", "--json"],
            "stdin": None,
            "sandbox": "test_hub",
            "cwd": "scratch",
        },
    }
    startup = {SYNTHETIC_ONLY_KEY: True}
    with (
        _started_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_daemon(
            base_url=run.base_url, database_url=run.url, startup=startup, edge=edge
        ) as daemon,
    ):
        response = recorder_v3_cli.send_cli_case(case, run=run, daemon=daemon, scratch=tmp_path)
    assert "gdaemon is required" not in response["stderr"], response
    assert response["exit"] == 0, response
    # The gdaemon the CLI ran is the worktree's own build, never one under the real ~/.gobby/bin.
    assert built == [checkout_debug_dir(recorder_v3_cli.REPO_ROOT, os.environ) / "gdaemon"]
    assert not built[0].resolve().is_relative_to(real_home().resolve() / ".gobby" / "bin")
    home = tmp_path.resolve() / "cli" / "cli_probe" / "home"
    logged = [line.split("\t") for line in calls.read_text(encoding="utf-8").splitlines()]
    applies = [(invoked, url) for invoked, url, argv in logged if argv.startswith("schema apply")]
    assert applies, f"the CLI ran no gdaemon schema apply: {logged}"
    # Every schema apply ran the sandbox's installed copy against the run's own database, which
    # lies on the isolated test hub.
    assert {invoked for invoked, _url in applies} == {str(home / ".gobby" / "bin" / "gdaemon")}
    run_database = _database(run.url)
    assert run_database[0] == "127.0.0.1" and run_database[2] == run.name, run_database
    assert run_database[1] in {str(port) for port in TEST_HUB_PORTS}, run_database
    assert {_database(url) for _invoked, url in applies} == {run_database}
    assert [url for _invoked, url, _argv in logged if url and _database(url) != run_database] == []


def _database(dsn: str) -> tuple[str, str, str]:
    """The host, port and database name a connection string (URL or keywords) names."""
    parts = conninfo_to_dict(dsn)
    return str(parts.get("host")), str(parts.get("port")), str(parts.get("dbname"))


def _argv_case(argv: list[str]) -> dict[str, object]:
    return {
        "name": "cli_probe_send_policy",
        "kind": "cli",
        "family": "cli_probe",
        "ledger_key": "CLI gobby tasks import",
        "invocation": {"argv": argv, "stdin": None},
    }


def test_the_recorder_refuses_a_cli_case_whose_argv_leaves_the_run_home_before_it_runs(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _venv_entry_point(tmp_path, monkeypatch, ARGV_PROBE)
    daemon = SimpleNamespace(http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=_credential)
    case = _argv_case(["tasks", "import", "/etc/hosts"])
    with (
        _no_http_client() as client,
        pytest.raises(CliSendRefusedError, match="cli_probe_send_policy"),
    ):
        recorder_v3._send(
            "cli", case, client, daemon, operator={}, scratch=tmp_path, run=_run_database()
        )
    home = tmp_path.resolve() / "cli" / "cli_probe" / "home"
    assert not (home / "probe-wrote").exists(), "the refused cli case still started its child"


def test_the_recorder_runs_a_cli_case_with_its_run_placeholders_expanded(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _venv_entry_point(tmp_path, monkeypatch, ARGV_PROBE)
    daemon = SimpleNamespace(http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=_credential)
    case = _argv_case(["tasks", "import", "@root:home@/files"])
    with _no_http_client() as client:
        response = recorder_v3._send(
            "cli", case, client, daemon, operator={}, scratch=tmp_path, run=_run_database()
        )
    assert response["exit"] == 0, response
    # The child saw the home's real files directory, which the output aliases back.
    assert _lines(response["stdout"], "dir=") == ["@root:home@/files"]
    assert _lines(response["stdout"], "arg=") == ["tasks", "import"]
