"""The argv a recorded CLI case's stubbed external tools received, aliased as its response is.

A stub tool's recorded argv names the same run paths the response text names: the sealed home,
the case's cwd fixture, an archive beside it and the checkout. Each becomes the root alias the
response uses, and the account uid in launchctl's per-user domain (``gui/<uid>``) becomes
``@account:uid@``, so a recording made under one temp directory and one account replays under
another. The probe is a POSIX sh script that calls the stubs and prints its cwd. The real
``gobby service install`` runs on macOS only, where it calls launchctl.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from urllib.parse import urlsplit
from uuid import uuid4

import pytest

from tests.contracts import pilot_writer, recorder_v3, recorder_v3_cli, recorder_v3_cli_fixtures
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.fixtures.hub_guard import harness_database_name, hub_database_url

pytestmark = pytest.mark.unit

FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
ACCOUNT_DOMAIN = f"gui/{os.getuid()}"
# A launchctl domain of a uid that is not this account's; it stays literal.
OTHER_DOMAIN = f"gui/{os.getuid() + 1}"
PLIST = "Library/LaunchAgents/com.gobby.daemon.plist"
# Calls launchctl and docker with the sealed home, the archive cwd, the archive beside it and a
# checkout path, then prints its cwd as a verb's output would.
ARGV_PROBE = """#!/bin/sh
uid="$(/usr/bin/id -u)"
launchctl bootout "gui/$uid/com.gobby.daemon"
launchctl bootstrap "gui/$uid" "$HOME/@PLIST@"
docker run -v "$(pwd)/@ARCHIVE@:/a" -v "$(pwd):/w" -v '@CHECKOUT@/src:/src' probe
launchctl print '@OTHER@'
printf 'cwd=%s\\n' "$(pwd)"
exit 0
"""


def _run_database(hub: str = HUB) -> RunDatabase:
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return RunDatabase(name=name, url=f"{hub}/{name}", base_url=f"{hub}/gobby_test")


def _run_hub() -> str:
    """The run's own test hub, written as HUB is. The real `gobby service install` reads its
    configuration from the hub its home names, so that home names this run's hub."""
    endpoint = urlsplit(hub_database_url()).netloc.rpartition("@")[2]
    return f"postgresql://gobby_test:gobby_test@{endpoint}"


def _credential() -> str:
    return f"cli-{uuid4().hex}"


def _daemon(tmp_path: Path) -> SimpleNamespace:
    return SimpleNamespace(
        http_url=FAMILY_DAEMON_URL,
        ws_port=61235,
        operator_token=_credential,
        home=tmp_path / "daemon-home",
    )


def _script(directory: Path, name: str, text: str) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / name
    path.write_text(text)
    path.chmod(0o755)
    return path


def _stand_in_gdaemon(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Install a stand-in for the checkout's gdaemon build; no case here opens the hub."""
    built = _script(tmp_path, "built-gdaemon", f"#!/bin/sh\n# build {uuid4().hex}\nexit 0\n")
    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", lambda *_args: built)


def _template(name: str, argv: list[str], **invocation: Any) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "cli",
        "family": "cli_probe",
        "credential": "none",
        "invocation": {"argv": argv, "stdin": None, **invocation},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "side_effects": [{"channel": "external_argv", "match": {"tools": ["launchctl", "docker"]}}],
        "mask": [],
    }


def _raw_run_text(recorded: str, tmp_path: Path) -> list[str]:
    """The run values the recorded text still names raw: the temp root and the account domain."""
    return [raw for raw in (str(tmp_path.resolve()), ACCOUNT_DOMAIN) if raw in recorded]


def test_a_recorded_stub_argv_names_the_cases_roots_and_account_uid_as_its_response_does(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _stand_in_gdaemon(tmp_path, monkeypatch)
    fixtures = json.loads(recorder_v3_cli_fixtures.FIXTURES_FILE.read_text(encoding="utf-8"))
    archive = fixtures["archive"]["file"]
    probe = (
        ARGV_PROBE.replace("@PLIST@", PLIST)
        .replace("@ARCHIVE@", archive)
        .replace("@CHECKOUT@", str(recorder_v3_cli.REPO_ROOT))
        .replace("@OTHER@", OTHER_DOMAIN)
    )
    entry = _script(tmp_path / "venv" / "bin", "gobby", probe)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", entry)
    case = _template("cli_probe_argv_roots", ["service", "install"], cwd="archive")
    observation, _window = recorder_v3._run_case(
        _run_database(), _daemon(tmp_path), case, operator={}, scratch=tmp_path
    )
    assert observation.response["stdout"] == "cwd=@root:cwd@\n", observation.response
    assert observation.side_effects == [
        [
            {"tool": "launchctl", "argv": ["bootout", "gui/@account:uid@/com.gobby.daemon"]},
            {
                "tool": "launchctl",
                "argv": ["bootstrap", "gui/@account:uid@", f"@root:home@/{PLIST}"],
            },
            {
                "tool": "docker",
                "argv": [
                    "run",
                    "-v",
                    "@root:archive@:/a",
                    "-v",
                    "@root:cwd@:/w",
                    "-v",
                    "@root:checkout@/src:/src",
                    "probe",
                ],
            },
            {"tool": "launchctl", "argv": ["print", OTHER_DOMAIN]},
        ]
    ]
    assert _raw_run_text(json.dumps(observation.side_effects), tmp_path) == []


@pytest.mark.skipif(sys.platform != "darwin", reason="service install calls launchctl on macOS")
def test_a_recorded_service_install_names_the_launchctl_domain_and_plist_by_alias(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _stand_in_gdaemon(tmp_path, monkeypatch)
    template = _template("cli_probe_service_install", ["service", "install"])
    template["side_effects"] = [{"channel": "external_argv", "match": {"tools": ["launchctl"]}}]
    case, _tags = recorder_v3.observe_template(
        _run_database(_run_hub()), _daemon(tmp_path), template, operator={}, scratch=tmp_path
    )
    assert case["response"]["exit"] == 0, case["response"]
    assert [effect.get("recorded") for effect in case["side_effects"]] == [
        [
            {"tool": "launchctl", "argv": ["bootout", "gui/@account:uid@/com.gobby.daemon"]},
            {
                "tool": "launchctl",
                "argv": ["bootstrap", "gui/@account:uid@", f"@root:home@/{PLIST}"],
            },
        ]
    ]
    out = tmp_path / "recorded"
    target = out / f"{case['name']}.json"
    pilot_writer.write_committed(target, case, registry=SecretRegistry(), scratch_root=out)
    assert _raw_run_text(target.read_text(encoding="utf-8"), tmp_path) == []
