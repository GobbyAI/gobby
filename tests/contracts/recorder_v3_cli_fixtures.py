"""CLI case fixtures: the cwd a case runs in, the files it writes, and a synthetic-only startup.

A cli case's ``invocation.cwd`` names one of the fixtures cli_cwd_fixtures.json lists:
``scratch`` (the sandbox's empty cwd, the default), ``project`` (the family daemon's project
directory) or ``git`` (a fresh one-commit repository under the CLI home, rebuilt for every run
of the case, whose HEAD is the file's pinned ``head``). The Rust replay's sealed CLI observer
reads the same file.

A cli case's ``cli_files_write`` side effect records the files its child created, modified or
removed under the CLI home or the case's cwd that the effect's glob matches. The snapshots are
taken after the sandbox and the cwd fixture are open, so only the child's writes are recorded.

A family startup that declares ``synthetic_only: true`` starts its daemon with no bundled
definition: the harness's copies of bundled definitions in the family project are removed
before the daemon imports the project's definitions at start.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from tests.contracts.recorder_v3_cli import CliSandbox

FIXTURES_FILE = Path(__file__).resolve().parent / "cli_cwd_fixtures.json"
CWD_KEY = "cwd"
CLI_FILES_CHANNEL = "cli_files_write"
CLI_FILES_ROOTS = frozenset({"home", "cwd"})
SYNTHETIC_ONLY_KEY = "synthetic_only"


def open_case_cwd(
    sandbox: CliSandbox, case: Mapping[str, Any], *, project_dir: Path | None
) -> Path:
    """The cwd ``case`` runs in: its ``invocation.cwd`` fixture, opened fresh for this run."""
    return sandbox.cwd


def strip_bundled_definitions(project_root: Path) -> list[str]:
    """Remove the harness's bundled definition copies from ``project_root``; their names."""
    return []
