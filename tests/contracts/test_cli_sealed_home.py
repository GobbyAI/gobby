"""The sealed CLI home: what it holds besides its bootstrap, and what it refuses to write.

The CLI and its isolated daemon each load the secret store's envelope key from the
``.secret_kek`` file of their own home (``gobby.storage.secrets``). The daemon wraps the store's
data key with its home's key, so a CLI whose home holds a different key cannot unwrap it, and
``gobby secrets`` refuses. The sealed home therefore holds the same synthetic, run-scoped key
the isolated daemon's home holds, never a key of the account's real home.

``gobby install`` and its component installs check for an install under ``GOBBY_HOME/bin``
(``gobby.cli.install_components.require_installed``), while a CLI that opens the hub resolves
its native binaries through ``gobby.utils.native_bin``. Both must name the one gdaemon the
sealed home holds, inside the run root.

Every refusal comes before anything is written under the root. The Rust sealed observer pins
the same home (``http_replay/cli_observe/sealed_home_tests.rs``).
"""

from __future__ import annotations

import json
import os
import sys
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import TypedDict
from uuid import uuid4

import pytest
from cryptography.fernet import Fernet

from tests.contracts import recorder_v3, recorder_v3_cli
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.recorder_daemon_v3 import _write_home, recorder_daemon
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_cli import CliSandbox, CliSandboxError
from tests.contracts.recorder_v3_cli_fixtures import SYNTHETIC_ONLY_KEY
from tests.contracts.recorder_v3_redact import KEK_NAME
from tests.fixtures.hub_guard import harness_database_name

HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
# Runs the CLI's own install check, then asks whether the gdaemon it checks for is the one the
# CLI's native binary resolver finds, and where that file really lies.
INSTALL_LAYOUT = """\
import os
from gobby.cli.install_components import require_installed
from gobby.paths import get_gobby_home
from gobby.utils.native_bin import resolve_native_bin
require_installed()
checked = get_gobby_home() / "bin" / "gdaemon"
resolved = resolve_native_bin("gdaemon")
same = resolved is not None and os.path.samefile(checked, resolved)
print("native=" + ("same" if same else "differs"))
print("real=" + os.path.realpath(checked))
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


def _synthetic_key(directory: Path) -> Path:
    """A synthetic envelope key file at mode 0600, as an isolated daemon's home holds one."""
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / KEK_NAME
    path.write_bytes(Fernet.generate_key())
    path.chmod(0o600)
    return path


def _open(
    root: Path,
    *,
    credential: str | None = None,
    gdaemon: Path | None = None,
    envelope_key: Path | None = None,
) -> CliSandbox:
    return recorder_v3_cli.open_cli_sandbox(
        root,
        run=_run_database(),
        daemon_url=FAMILY_DAEMON_URL,
        credential=f"cli-{uuid4().hex}" if credential is None else credential,
        gdaemon=gdaemon,
        envelope_key=envelope_key,
    )


class Overrides(TypedDict, total=False):
    """What one refusal changes in an otherwise admitted sandbox."""

    credential: str
    envelope_key: Path


def _same_bytes(left: Path, right: Path) -> bool:
    """Whether two key files hold the same bytes, compared without printing either."""
    return left.read_bytes() == right.read_bytes()


def _drifted_bootstrap(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Overrides:
    shared = recorder_v3_cli.SEALED_BOOTSTRAP_FILE
    drifted = tmp_path / "drifted-sealed-bootstrap.json"
    data = json.loads(shared.read_text(encoding="utf-8"))
    drifted.write_text(json.dumps({**data, "unshared_bootstrap_key": "x"}), encoding="utf-8")
    monkeypatch.setattr(recorder_v3_cli, "SEALED_BOOTSTRAP_FILE", drifted)
    return {}


def _no_credential(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Overrides:
    return {"credential": ""}


def _key_under_the_real_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Overrides:
    # A stand-in account home, so no test ever names the account's real key file.
    account = tmp_path / "account"
    monkeypatch.setattr(recorder_v3_cli, "real_home", lambda: account)
    return {"envelope_key": _synthetic_key(account / ".gobby")}


def _linked_key(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Overrides:
    target = _synthetic_key(tmp_path / "daemon-home")
    link = tmp_path / "linked" / KEK_NAME
    link.parent.mkdir(parents=True)
    link.symlink_to(target)
    return {"envelope_key": link}


Refusal = Callable[[Path, pytest.MonkeyPatch], Overrides]


@pytest.mark.unit
@pytest.mark.parametrize(
    "refusal",
    [_drifted_bootstrap, _no_credential, _key_under_the_real_home, _linked_key],
    ids=["shared-bootstrap", "credential", "envelope-under-real-home", "envelope-symlink"],
)
def test_a_refused_sandbox_writes_nothing_under_its_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, refusal: Refusal
) -> None:
    overrides = refusal(tmp_path, monkeypatch)
    root = tmp_path / "run"
    with pytest.raises(CliSandboxError):
        _open(
            root,
            credential=overrides.get("credential"),
            gdaemon=_built_gdaemon(tmp_path / "build"),
            envelope_key=overrides.get("envelope_key"),
        )
    assert not root.exists(), f"the refused sandbox wrote under its root: {sorted(root.rglob('*'))}"


@pytest.mark.unit
def test_an_isolated_daemon_home_holds_a_synthetic_run_scoped_envelope_key(
    tmp_path: Path,
) -> None:
    keys = []
    for name in ("first", "second"):
        home = tmp_path / name / ".gobby-home"
        _write_home(home, database_url=_run_database().url, http_port=61234, ws_port=61334)
        key = home / KEK_NAME
        assert key.is_file() and not key.is_symlink(), (
            f"the isolated daemon home {name} holds no envelope key of its own"
        )
        assert key.stat().st_mode & 0o777 == 0o600, f"the {name} envelope key is not owner-only"
        Fernet(key.read_bytes().strip())
        keys.append(key)
    assert not _same_bytes(keys[0], keys[1]), "two runs' daemon homes share one envelope key"


@pytest.mark.unit
def test_the_sealed_home_holds_the_isolated_daemons_envelope_key_owner_only(
    tmp_path: Path,
) -> None:
    key = _synthetic_key(tmp_path / "daemon-home")
    sandbox = _open(tmp_path / "run", envelope_key=key)
    held = sandbox.home / KEK_NAME
    assert held.is_file(), "the sealed home holds no envelope key"
    assert not held.is_symlink(), "the sealed home's envelope key links out of the home"
    assert _same_bytes(held, key), "the sealed home's envelope key is not its daemon's"
    assert held.stat().st_mode & 0o777 == 0o600, "the sealed home's envelope key is not 0600"


@pytest.mark.unit
def test_the_install_check_and_the_native_resolver_name_one_gdaemon_inside_the_run_root(
    tmp_path: Path,
) -> None:
    sandbox = _open(tmp_path / "run", gdaemon=_built_gdaemon(tmp_path / "build"))
    result = recorder_v3_cli.run_cli(
        ["-c", INSTALL_LAYOUT],
        sandbox=sandbox,
        stdin=None,
        timeout_s=60.0,
        binary=Path(sys.executable),
    )
    response = result.response
    assert response["exit"] == 0, f"the sealed home fails the CLI's install check: {response}"
    lines = dict(line.split("=", 1) for line in str(response["stdout"]).splitlines())
    assert lines.get("native") == "same", (
        f"the install check and the native resolver name different gdaemons: {response}"
    )
    real = Path(lines.get("real", ""))
    assert real.is_relative_to(sandbox.root), f"the checked gdaemon {real} leaves the run root"


@pytest.mark.unit
@pytest.mark.parametrize("layout", ["bin", ".gobby/bin"])
def test_a_sandbox_refuses_a_bin_directory_that_leaves_the_run_root(
    tmp_path: Path, layout: str
) -> None:
    outside = tmp_path / "outside"
    outside.mkdir()
    planted = tmp_path / "run" / "home" / layout
    planted.parent.mkdir(parents=True)
    planted.symlink_to(outside, target_is_directory=True)
    with pytest.raises(CliSandboxError, match="run root"):
        _open(tmp_path / "run", gdaemon=_built_gdaemon(tmp_path / "build"))
    assert list(outside.iterdir()) == [], "the sandbox wrote through a bin link out of its root"


@pytest.mark.unit
@pytest.mark.parametrize("linked", ["home", "cwd"])
def test_a_sandbox_refuses_a_home_or_cwd_that_is_a_link_out_of_the_run_root(
    tmp_path: Path, linked: str
) -> None:
    outside = tmp_path / "outside"
    outside.mkdir()
    planted = tmp_path / "run" / linked
    planted.parent.mkdir(parents=True)
    planted.symlink_to(outside, target_is_directory=True)
    with pytest.raises(CliSandboxError, match="run root"):
        _open(tmp_path / "run", gdaemon=_built_gdaemon(tmp_path / "build"))
    assert list(outside.iterdir()) == [], f"the sandbox wrote through its {linked} link"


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
def test_a_sandboxed_secrets_command_unwraps_the_envelope_its_isolated_daemon_wrapped(
    tmp_path: Path,
) -> None:
    # The startup secret makes the harness wrap the store's data key with the daemon home's
    # envelope key before the daemon starts, so the CLI's set must unwrap that same key.
    startup = {SYNTHETIC_ONLY_KEY: True, "secrets": ["cli_envelope_seeded"]}
    case = {
        "name": "cli_probe_secrets_set",
        "kind": "cli",
        "family": "cli_probe",
        "ledger_key": "CLI gobby secrets set",
        "invocation": {
            "argv": ["secrets", "set", "cli_envelope_probe", "--stdin", "--global"],
            "stdin": "synthetic-envelope-value\n",
            "sandbox": "test_hub",
            "cwd": "scratch",
        },
    }
    with (
        _started_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_daemon(
            base_url=run.base_url, database_url=run.url, startup=startup, edge=edge
        ) as daemon,
    ):
        response = recorder_v3_cli.send_cli_case(case, run=run, daemon=daemon, scratch=tmp_path)
        daemon_key = daemon.home / KEK_NAME
        cli_key = tmp_path.resolve() / "cli" / "cli_probe" / "home" / KEK_NAME
        shared = daemon_key.is_file() and cli_key.is_file() and _same_bytes(daemon_key, cli_key)
    assert response["exit"] == 0, (
        f"the sandboxed secrets set cannot unwrap the envelope: {response}"
    )
    assert "Stored secret 'cli_envelope_probe'" in response["stdout"], response
    assert shared, "the sealed CLI home and its isolated daemon hold different envelope keys"
