"""The sandboxed CLI runs as the same machine as the isolated daemon of its run.

The CLI and the daemon each resolve their machine from the ``machine_id`` file of their own
home. When the two differ, a verb that checks ownership (``gobby worktrees claim``, ``delete``,
``release`` and ``sync``) refuses on one side or the other, because each side sees the other's
rows as another machine's.

The shared ``cli_machine_identity.json`` pins the machine the isolated daemon runs as. The Rust
sealed observer's CLI home resolves the same machine
(``http_replay/cli_sandbox/tests.rs``).
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from uuid import uuid4

import pytest

from tests.contracts import recorder_v3_cli
from tests.contracts.recorder_daemon_v3 import _write_home
from tests.contracts.recorder_v3 import RunDatabase
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

IDENTITY_FILE = Path(__file__).with_name("cli_machine_identity.json")
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
# Asks the resolver which machine its home names, as the CLI and the daemon each do.
RESOLVE_MACHINE_ID = "from gobby.utils.machine_id import get_machine_id; print(get_machine_id())"


def _pinned_machine() -> str:
    data = json.loads(IDENTITY_FILE.read_text(encoding="utf-8"))
    machine = data.get("machine_id") if isinstance(data, dict) else None
    assert isinstance(machine, str) and machine, f"{IDENTITY_FILE} pins no machine id"
    return machine


def _run_database() -> RunDatabase:
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return RunDatabase(name=name, url=f"{HUB}/{name}", base_url=f"{HUB}/gobby_test")


def _daemon_machine(home: Path) -> str:
    """The machine the daemon whose home is ``home`` resolves, through the same resolver."""
    env = {
        "HOME": str(home),
        "GOBBY_HOME": str(home),
        "GOBBY_TEST_PROTECT": "1",
        "PATH": "/usr/bin:/bin",
    }
    resolved = subprocess.run(
        [sys.executable, "-c", RESOLVE_MACHINE_ID],
        env=env,
        cwd=str(home),
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    return resolved.stdout.strip()


def test_the_sealed_cli_resolves_the_machine_its_isolated_daemon_runs_as(tmp_path: Path) -> None:
    pinned = _pinned_machine()
    run = _run_database()
    daemon_home = tmp_path / "daemon" / ".gobby-home"
    _write_home(daemon_home, database_url=run.url, http_port=61234, ws_port=61334)
    daemon_machine = _daemon_machine(daemon_home)
    assert daemon_machine == pinned, (
        f"the isolated daemon runs as {daemon_machine}, not the pinned machine {pinned}"
    )
    sandbox = recorder_v3_cli.open_cli_sandbox(
        tmp_path / "run",
        run=run,
        daemon_url=FAMILY_DAEMON_URL,
        credential=f"cli-{uuid4().hex}",
    )
    resolved = recorder_v3_cli.run_cli(
        ["-c", RESOLVE_MACHINE_ID],
        sandbox=sandbox,
        stdin=None,
        timeout_s=30.0,
        binary=Path(sys.executable),
    )
    assert resolved.response["exit"] == 0, resolved.response
    assert resolved.response["stdout"] == f"{daemon_machine}\n", (
        f"the sealed CLI does not run as its isolated daemon's machine {daemon_machine}: "
        f"{resolved.response['stdout']!r}"
    )
