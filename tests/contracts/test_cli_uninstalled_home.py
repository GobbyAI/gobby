"""A cli case may run in a case-scoped uninstalled home, and in nothing wider.

The ``uninstalled_home`` invocation key (``true`` is its one admitted value) runs the case in its
family's sealed home with that home's ``bootstrap.yaml`` and ``bin/gdaemon`` removed, the two files
the CLI's install check (``gobby.cli.install_components.require_installed``) reads. The key names
no path: every other value is refused, and the sandbox refuses to remove either file through a
link, so no use of the key reaches outside the case's own home. The next case of the family gets
both files back when its home is reopened. The Rust sealed observer pins the same key
(``http_replay/cli_sandbox/tests.rs`` and ``http_replay/cli_send_policy/tests.rs``).
"""

from __future__ import annotations

import os
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from uuid import uuid4

import pytest

from tests.contracts import cli_send_policy, recorder_v3_cli
from tests.contracts.cli_send_policy import UNINSTALLED_HOME_KEY, CliSendRefusedError
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
FAMILY = "cli_probe"
# The files the key removes, relative to the sealed home.
UNINSTALLED = (Path("bootstrap.yaml"), Path("bin") / "gdaemon")
# The home files the key never removes.
KEPT = (Path("machine_id"), Path(".gobby") / "bin" / "gdaemon")
# Values that are not the key's one admitted value, path-shaped ones among them.
MALFORMED = [
    False,
    None,
    1,
    "true",
    "/etc",
    "..",
    "../home/bootstrap.yaml",
    "bootstrap.yaml",
    ["bootstrap.yaml", "bin/gdaemon"],
    {"path": "bin/gdaemon"},
]
MALFORMED_IDS = [
    "false",
    "null",
    "one",
    "string-true",
    "absolute",
    "dotdot",
    "relative-escape",
    "file-name",
    "list",
    "object",
]
# Keys that are not the declared one.
NEAR_MISSES = ["uninstalled-home", "uninstall_home", "uninstalledHome", "home_uninstalled"]
# Runs the CLI's own install check, as `gobby install`'s component installs do.
INSTALL_CHECK = """\
from gobby.cli.install_components import require_installed
require_installed()
print("installed")
"""


def _run_database() -> RunDatabase:
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return RunDatabase(name=name, url=f"{HUB}/{name}", base_url=f"{HUB}/gobby_test")


def _built_gdaemon(directory: Path) -> Path:
    """A stand-in for the checkout's gdaemon build, with content unique to this test."""
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / "built-gdaemon"
    path.write_text(f"#!/bin/sh\n# build {uuid4().hex}\nexit 0\n")
    path.chmod(0o755)
    return path


def _sandbox(tmp_path: Path) -> CliSandbox:
    return recorder_v3_cli.open_cli_sandbox(
        tmp_path / "run",
        run=_run_database(),
        daemon_url=FAMILY_DAEMON_URL,
        credential=f"cli-{uuid4().hex}",
        gdaemon=_built_gdaemon(tmp_path / "build"),
    )


def _invocation(value: object) -> dict[str, Any]:
    return {"argv": ["install"], "stdin": None, UNINSTALLED_HOME_KEY: value}


def _refusal(tmp_path: Path, invocation: dict[str, Any]) -> str | None:
    """The policy's refusal of a case with ``invocation``, or None when it admits the case."""
    case = {"name": "cli_probe_uninstalled", "invocation": invocation}
    try:
        cli_send_policy.check_cli_send(case, home=tmp_path, cwd=tmp_path, database_url="")
    except CliSendRefusedError as error:
        return str(error)
    return None


def _present(home: Path, relatives: tuple[Path, ...]) -> list[str]:
    """The ``relatives`` that exist under ``home``, links included, as POSIX paths."""
    return [path.as_posix() for path in relatives if os.path.lexists(home / path)]


def test_the_uninstalled_home_key_is_a_declared_cli_invocation_key(tmp_path: Path) -> None:
    assert UNINSTALLED_HOME_KEY in cli_send_policy.INVOCATION_KEYS, (
        "the CLI send policy does not declare the uninstalled home key"
    )
    refusal = _refusal(tmp_path, _invocation(True))
    assert refusal is None, f"the declared uninstalled home is refused: {refusal}"
    for near_miss in NEAR_MISSES:
        invocation = {"argv": ["install"], "stdin": None, near_miss: True}
        refusal = _refusal(tmp_path, invocation)
        assert refusal is not None and "which a cli invocation does not have" in refusal, (
            f"the undeclared key {near_miss!r} is not refused as such: {refusal}"
        )


@pytest.mark.parametrize("value", MALFORMED, ids=MALFORMED_IDS)
def test_the_policy_refuses_an_uninstalled_home_that_is_not_true(
    tmp_path: Path, value: object
) -> None:
    refusal = _refusal(tmp_path, _invocation(value))
    assert refusal is not None and f"{UNINSTALLED_HOME_KEY} must be true" in refusal, (
        f"the uninstalled home {value!r} is not refused as a malformed key: {refusal}"
    )


def test_the_key_removes_only_the_install_files_of_the_case_home(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    assert _present(sandbox.home, UNINSTALLED) == ["bootstrap.yaml", "bin/gdaemon"]
    recorder_v3_cli.uninstall_case_home(sandbox, {"argv": ["install"], "stdin": None})
    assert _present(sandbox.home, UNINSTALLED) == ["bootstrap.yaml", "bin/gdaemon"], (
        "a case without the key lost its install"
    )
    recorder_v3_cli.uninstall_case_home(sandbox, _invocation(True))
    assert _present(sandbox.home, UNINSTALLED) == [], "the uninstalled home still holds an install"
    assert _present(sandbox.home, KEPT) == ["machine_id", ".gobby/bin/gdaemon"], (
        "the key removed a home file other than the install"
    )


@pytest.mark.parametrize("value", MALFORMED, ids=MALFORMED_IDS)
def test_the_sandbox_refuses_a_malformed_uninstalled_home(tmp_path: Path, value: object) -> None:
    sandbox = _sandbox(tmp_path)
    with pytest.raises(CliSandboxError, match=UNINSTALLED_HOME_KEY):
        recorder_v3_cli.uninstall_case_home(sandbox, _invocation(value))
    assert _present(sandbox.home, UNINSTALLED) == ["bootstrap.yaml", "bin/gdaemon"]


@pytest.mark.parametrize("linked", ["bin", "bootstrap.yaml", "bin/gdaemon"])
def test_the_sandbox_refuses_to_uninstall_through_a_link(tmp_path: Path, linked: str) -> None:
    sandbox = _sandbox(tmp_path)
    outside = tmp_path / "outside"
    (outside / "bin").mkdir(parents=True)
    for target in (outside / "bootstrap.yaml", outside / "gdaemon", outside / "bin" / "gdaemon"):
        target.write_text("outside the case home\n")
    planted = sandbox.home / linked
    if planted.is_dir():
        for child in planted.iterdir():
            child.unlink()
        planted.rmdir()
    else:
        planted.unlink()
    planted.symlink_to(outside / Path(linked).name, target_is_directory=linked == "bin")
    with pytest.raises(CliSandboxError, match="link"):
        recorder_v3_cli.uninstall_case_home(sandbox, _invocation(True))
    assert sorted(path.relative_to(outside).as_posix() for path in outside.rglob("*")) == [
        "bin",
        "bin/gdaemon",
        "bootstrap.yaml",
        "gdaemon",
    ], "the refused uninstall touched a file outside the case home"


def test_the_sandbox_refuses_to_uninstall_from_a_home_that_is_a_link(tmp_path: Path) -> None:
    sandbox = _sandbox(tmp_path)
    moved = tmp_path / "outside" / "home"
    moved.parent.mkdir()
    sandbox.home.rename(moved)
    sandbox.home.symlink_to(moved, target_is_directory=True)
    with pytest.raises(CliSandboxError, match="link"):
        recorder_v3_cli.uninstall_case_home(sandbox, _invocation(True))
    assert _present(moved, UNINSTALLED) == ["bootstrap.yaml", "bin/gdaemon"], (
        "the refused uninstall removed a file through the home link"
    )


def test_an_uninstalled_home_case_fails_the_install_check_and_the_next_case_passes_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    built = _built_gdaemon(tmp_path / "build")
    monkeypatch.setattr(recorder_v3_cli, "build_checkout_gdaemon", lambda *_args: built)
    venv_bin = tmp_path / "venv" / "bin"
    venv_bin.mkdir(parents=True)
    entry = venv_bin / "gobby"
    entry.write_text(f"#!{sys.executable}\n{INSTALL_CHECK}")
    entry.chmod(0o755)
    monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", entry)
    # Only the attributes a cli send reads; the probe never dials the URL.
    daemon = cast(
        RecorderDaemon,
        SimpleNamespace(
            http_url=FAMILY_DAEMON_URL, ws_port=61235, operator_token=lambda: f"cli-{uuid4().hex}"
        ),
    )
    run = _run_database()

    def send(name: str, invocation: dict[str, Any]) -> dict[str, Any]:
        case = {"name": name, "kind": "cli", "family": FAMILY, "invocation": invocation}
        try:
            return recorder_v3_cli.send_cli_case(case, run=run, daemon=daemon, scratch=tmp_path)
        except CliSendRefusedError as error:
            pytest.fail(f"the CLI send policy refused the case {name}: {error}")

    uninstalled = send("cli_probe_uninstalled", _invocation(True))
    assert uninstalled["exit"] != 0, uninstalled
    assert "Gobby is not installed" in str(uninstalled["stderr"]), uninstalled
    installed = send("cli_probe_installed", {"argv": ["install"], "stdin": None})
    assert (installed["exit"], installed["stdout"]) == (0, "installed\n"), (
        f"the next case of the family does not get its install back: {installed}"
    )
