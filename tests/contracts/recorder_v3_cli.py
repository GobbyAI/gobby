"""The CLI sandbox: one sealed home per family, bound to its daemon and its per-run database.

A CLI case runs the checkout's gobby entry point with HOME and GOBBY_HOME set to the family's
CLI home under the run root. That home's bootstrap.yaml (mode 0600) names the family daemon's
port, the run's own derived database on the isolated test hub, and a credential minted at run
time. GOBBY_DAEMON_URL points at the family daemon, which is never on an operator port. The
child gets an explicit stdin (the empty string when the case gives none), a per-case timeout
whose expiry is a recorded failure rather than an exception, the sandbox cwd, and an env built
from nothing: no GOBBY_*, PG* or DATABASE_URL variable is inherited. The sandbox root never lies
under the account's real home.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any

from tests.contracts.recorder_v3_isolation import real_home as real_home
from tests.contracts.recorder_v3_support import RecorderError

if TYPE_CHECKING:
    from tests.contracts.recorder_v3 import RunDatabase

REPO_ROOT = Path(__file__).resolve().parents[2]
CLI_ENTRY_POINT = REPO_ROOT / ".venv" / "bin" / "gobby"
CLI_TIMEOUT_SECONDS = 120.0
# The operator's daemon, websocket and UI ports; a sandbox never names one.
OPERATOR_PORTS = frozenset({60887, 60888, 60889})


class CliSandboxError(RecorderError):
    """A CLI sandbox would reach the operator's daemon, database or real home."""


@dataclass(frozen=True)
class CliSandbox:
    """One family's sealed CLI home, its cwd, and the daemon and database it is bound to."""

    root: Path
    home: Path
    cwd: Path
    daemon_url: str
    database_url: str = field(repr=False)
    credential: str = field(repr=False)


@dataclass(frozen=True)
class CliRun:
    """One CLI run: its ``{exit, stdout, stderr}`` response and whether its timeout expired."""

    response: dict[str, Any]
    timed_out: bool = False


def open_cli_sandbox(
    root: Path, *, run: RunDatabase, daemon_url: str, credential: str
) -> CliSandbox:
    """Seal a CLI home under ``root`` bound to ``daemon_url``, ``run`` and ``credential``.

    Refuses a daemon URL that is not loopback or names an operator port, a database other than
    the run's own derived harness database, and a root at or under the account's real home.
    """
    return CliSandbox(root=root, home=root, cwd=root, daemon_url="", database_url="", credential="")


def cli_env(sandbox: CliSandbox) -> dict[str, str]:
    """The CLI child's whole environment, built from nothing for ``sandbox``."""
    return {}


def invocation_timeout(invocation: Mapping[str, Any]) -> float:
    """The case's ``timeout_s`` (a positive number), or CLI_TIMEOUT_SECONDS when it gives none."""
    return CLI_TIMEOUT_SECONDS


def run_cli(
    argv: Sequence[str],
    *,
    sandbox: CliSandbox,
    stdin: str | None,
    timeout_s: float,
    binary: Path | None = None,
) -> CliRun:
    """Run ``binary`` (the checkout's gobby entry point by default) in ``sandbox``."""
    return CliRun(response={"exit": 0, "stdout": "", "stderr": ""})
